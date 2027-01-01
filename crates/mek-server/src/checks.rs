//! A commit's checks and combined status in GitHub's shapes, from mek's runs (docs/github-api.md),
//! so that `gh api` and waaagh's scripts read them from mek as from GitHub:
//!
//! - `GET /repos/{owner}/{repo}/commits/{ref}/check-runs`: `total_count` and `check_runs`, each with
//!   `name`, `status`, `conclusion`, `started_at`, `completed_at`, `details_url` and `output`.
//! - `GET /repos/{owner}/{repo}/commits/{ref}/status`: the combined `state`, `statuses` and `total_count`.
//!
//! The checks are the ones mek posts on GitHub, with the same names and verdicts: `mek` for a run, and
//! one per job (`mek_github::check_name`), each run's newest first. `ref` is a full commit id: mek
//! keeps no branches or tags (#51), and a commit without a run is a 404, as GitHub answers for a
//! commit it doesn't know.
//!
//! The routes are there only with `MEK_API_TOKENS` and a run store. The token comes first (401, as
//! `Authorization: Bearer TOKEN` or `token TOKEN`, which `gh` sends); a token of another tenant gets a
//! 404, as GitHub hides a repository from whoever may not read it; an agent's token without the
//! separate, read-only `checks:read` grant, a 403 whatever repository or commit it asks for, so that
//! the answer says nothing of whether they exist. Errors are GitHub's `{"message": ...}`. A
//! parameter mek doesn't serve (`app_id`) is a 501, never ignored.
#![deny(clippy::arithmetic_side_effects)]

use crate::github_api::linked;
use crate::settings::{ACTING_AS, Action, ApiTokens, Grant, allows, presented};
use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use mek_runs::{Commit, Job, Listed, Log, Run, Times};
use mek_settings::store::Scope;
use serde_json::{Value, json};
use std::sync::Arc;

/// GitHub's default page size.
const PER_PAGE: usize = 30;

/// GitHub's largest page.
const MAX_PER_PAGE: usize = 100;

/// The check-runs and status routes' state: the tokens of `MEK_API_TOKENS` and the runs.
pub struct ChecksApi {
    tokens: Arc<ApiTokens>,
    runs: Arc<dyn mek_runs::Store>,
}

impl ChecksApi {
    /// `tokens` may be shared with the settings routes.
    pub fn new(tokens: impl Into<Arc<ApiTokens>>, runs: Arc<dyn mek_runs::Store>) -> Self {
        ChecksApi { tokens: tokens.into(), runs }
    }
}

/// GitHub's error body.
pub(crate) fn refuse(status: StatusCode, message: &str) -> Response {
    let body = json!({ "message": message, "documentation_url": "https://github.com/tinkworks/mek/blob/main/docs/github-api.md" });
    (status, Json(body)).into_response()
}

/// One check, as mek has it: a run's verdict or a job's.
struct Check {
    /// Unique among checks: `2 × job` for a job, `2 × run + 1` for a run's verdict.
    id: Option<i64>,
    name: String,
    head: String,
    files: String,
    round: i32,
    /// `None` while it runs.
    conclusion: Option<&'static str>,
    title: Option<String>,
    summary: Option<String>,
    times: Times,
    /// The job, when its log is still to be read ([`Check::read_log`]).
    job: Option<Job>,
}

impl Check {
    fn verdict(listed: &Listed, head: &str) -> Check {
        let run: &Run = &listed.run;
        let done = run.outcome.is_some().then(|| mek_github::run_verdict(run));
        Check {
            id: run.id.checked_mul(2).and_then(|id| id.checked_add(1)),
            name: mek_github::VERDICT.to_owned(),
            head: head.to_owned(),
            files: run.about.files.as_str().to_owned(),
            round: run.about.round,
            conclusion: done.as_ref().map(|v| v.conclusion.as_str()),
            title: done.as_ref().map(|v| v.title.clone()),
            summary: done.map(|v| v.summary),
            times: listed.times,
            job: None,
        }
    }

    fn job(run: &Run, job: &Job, times: Times, head: &str) -> Check {
        let done = job.answer.is_some().then(|| mek_github::job_verdict(job));
        Check {
            id: job.id.checked_mul(2),
            name: mek_github::check_name(job),
            head: head.to_owned(),
            files: run.about.files.as_str().to_owned(),
            round: run.about.round,
            conclusion: done.as_ref().map(|v| v.conclusion.as_str()),
            title: done.as_ref().map(|v| v.title.clone()),
            summary: done.map(|v| v.summary),
            times,
            job: job.answer.as_ref().is_some_and(|answer| matches!(answer.log, Some(Log::Key(_)))).then(|| job.clone()),
        }
    }

    /// Puts the job's log in the summary, for a check that is in the answer.
    async fn read_log(&mut self, runs: &dyn mek_runs::Store) {
        if let Some(job) = self.job.take() {
            self.summary = Some(mek_github::job_verdict(&mek_runs::with_log(runs, job).await).summary);
        }
    }

    fn status(&self) -> &'static str {
        if self.conclusion.is_some() { "completed" } else { "in_progress" }
    }

    /// A check run as GitHub's API has it.
    fn check_run(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "head_sha": self.head,
            "external_id": mek_github::with_round(&mek_github::external_id(&self.files), self.round),
            "url": null,
            "html_url": null,
            "details_url": null,
            "status": self.status(),
            "conclusion": self.conclusion,
            "started_at": self.times.started_ms.and_then(utc),
            "completed_at": self.conclusion.and(self.times.ended_ms).and_then(utc),
            "output": {
                "title": self.title,
                "summary": self.summary,
                "text": null,
                "annotations_count": 0,
                "annotations_url": null,
            },
            "check_suite": null,
            "app": { "slug": "mek", "name": "mek" },
            "pull_requests": [],
        })
    }

    /// A commit status as GitHub's API has it: a neutral check counts as success, as GitHub's own
    /// rollup counts it.
    fn state(&self) -> &'static str {
        match self.conclusion {
            None => "pending",
            Some("success" | "neutral") => "success",
            Some(_) => "failure",
        }
    }

    fn commit_status(&self) -> Value {
        json!({
            "id": self.id,
            "state": self.state(),
            "description": self.title,
            "target_url": null,
            "context": self.name,
            "avatar_url": null,
            "created_at": self.times.started_ms.and_then(utc),
            "updated_at": self.times.ended_ms.or(self.times.started_ms).and_then(utc),
        })
    }
}

/// What a request asks for, besides the commit.
#[derive(Debug, PartialEq, Eq)]
struct Asked {
    per_page: usize,
    page: usize,
    /// GitHub's `filter=latest`, the default: the newest check of each name. `filter=all`: every one.
    latest: bool,
    check_name: Option<String>,
    status: Option<String>,
}

impl Asked {
    /// Whether `total` items go on after this page.
    fn more(&self, total: usize) -> bool {
        self.page.checked_mul(self.per_page).is_some_and(|sent| sent < total)
    }
}

/// The query as GitHub reads it: `per_page` 1 to 100 (more is 100), `page` from 1, other values and
/// unknown parameters ignored. Only a `filter` that is neither `latest` nor `all` is refused.
fn asked(query: Option<&str>) -> Result<Asked, &'static str> {
    let mut asked = Asked { per_page: PER_PAGE, page: 1, latest: true, check_name: None, status: None };
    for pair in query.unwrap_or_default().split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = decoded(value);
        match name {
            "per_page" => {
                if let Ok(n) = value.parse::<usize>()
                    && n > 0
                {
                    asked.per_page = n.min(MAX_PER_PAGE);
                }
            }
            "page" => {
                if let Ok(n) = value.parse::<usize>()
                    && n > 0
                {
                    asked.page = n;
                }
            }
            "filter" => match value.as_str() {
                "latest" => asked.latest = true,
                "all" => asked.latest = false,
                _ => return Err("`filter` is `latest` or `all`"),
            },
            "check_name" => asked.check_name = Some(value),
            "status" => asked.status = Some(value),
            _ => {}
        }
    }
    Ok(asked)
}

/// Whether the query names `param`: a parameter mek doesn't serve (`app_id`, as mek's checks all
/// come from one app) must be refused, not ignored, so that no answer is of other checks than asked for.
fn names(query: Option<&str>, param: &str) -> bool {
    query.unwrap_or_default().split('&').any(|pair| decoded(pair.split_once('=').map_or(pair, |(name, _)| name)) == param)
}

/// A query value with its `%XX` escapes and `+` decoded; a broken escape stays as it was.
pub(crate) fn decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&b) = bytes.get(at) {
        let hex = bytes.get(at.saturating_add(1)..at.saturating_add(3)).and_then(|h| std::str::from_utf8(h).ok());
        match (b, hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at = at.saturating_add(3);
            }
            (b'+', _) => {
                out.push(b' ');
                at = at.saturating_add(1);
            }
            _ => {
                out.push(b);
                at = at.saturating_add(1);
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The items of page `page` of size `per_page`; none past the end, also where the offset doesn't fit.
fn page<T>(items: Vec<T>, asked: &Asked) -> Vec<T> {
    let Some(skip) = asked.page.checked_sub(1).and_then(|n| n.checked_mul(asked.per_page)) else { return Vec::new() };
    items.into_iter().skip(skip).take(asked.per_page).collect()
}

/// A moment in milliseconds since the Unix epoch as GitHub writes it, `2026-12-17T09:30:00Z`; `None`
/// outside the years 1970 to 9999.
#[expect(clippy::arithmetic_side_effects, reason = "the range is checked first, so nothing below can overflow")]
pub(crate) fn utc(ms: i64) -> Option<String> {
    if !(0..=253_402_300_799_999).contains(&ms) {
        return None;
    }
    let seconds = ms / 1000;
    let (days, of_day) = (seconds / 86_400, seconds % 86_400);
    // Days to a date, from 0000-03-01 so that the leap day is a year's last (H. Hinnant's civil_from_days).
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    Some(format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", of_day / 3600, of_day / 60 % 60, of_day % 60))
}

/// Whether the request's token may do `action` to `owner/repo`, in the order of GitHub's answers: 401 without a
/// token, 404 for another tenant's, 403 for a grant that doesn't name it. The repository's name when it may; whether
/// there is such a repository isn't asked here, so that no refusal says it.
pub(crate) fn authorized(state: &AppState, headers: &HeaderMap, owner: &str, repo: &str, action: Action) -> Result<String, Response> {
    let Some(api) = &state.0.checks else { return Err(crate::error::ApiError::not_found().into_response()) };
    let Some(grant) = presented(headers, true).and_then(|p| api.tokens.grant(p)) else {
        return Err(refuse(StatusCode::UNAUTHORIZED, "Bad credentials"));
    };
    let Ok(scope) = Scope::repository(owner, repo) else { return Err(refuse(StatusCode::NOT_FOUND, "Not Found")) };
    let (tenant, grant): (&Scope, Grant) = grant;
    // An agent with its person's token is an agent, and no agent's grant reads a repository.
    let acting = action == Action::ReadRepository && headers.get(ACTING_AS).is_some_and(|v| v == "agent");
    if acting || !allows(tenant, grant, action, &scope) {
        return Err(if scope.owner() == *tenant {
            refuse(StatusCode::FORBIDDEN, "Resource not accessible by this token")
        } else {
            refuse(StatusCode::NOT_FOUND, "Not Found")
        });
    }
    Ok(format!("{owner}/{repo}"))
}

/// The checks on a commit, after the token and names are checked: GitHub's 401, 404 and 403.
async fn checks(state: &AppState, headers: &HeaderMap, owner: &str, repo: &str, reference: &str) -> Result<Vec<Check>, Response> {
    let name = authorized(state, headers, owner, repo, Action::ReadChecks)?;
    let Some(api) = &state.0.checks else { return Err(crate::error::ApiError::not_found().into_response()) };
    let no_commit = || refuse(StatusCode::NOT_FOUND, "No commit found for this ref");
    let Some(head) = Commit::new(&reference.to_ascii_lowercase()) else { return Err(no_commit()) };
    let listed = api.runs.at_head(&name, &head).await.map_err(|e| {
        tracing::error!(error = %e, "the run store failed");
        refuse(StatusCode::SERVICE_UNAVAILABLE, "The run store failed; try again")
    })?;
    // Main's own run (#475) ran the jobs that write the cache and none of the rest: it is no verdict on the commit,
    // which `ci.yml` and a merge group's run give, and a `mek: success` from it would be a false one.
    let listed: Vec<Listed> = listed.into_iter().filter(|l| !l.run.about.is_push()).collect();
    if listed.is_empty() {
        return Err(no_commit());
    }
    let mut checks = Vec::new();
    for l in &listed {
        checks.push(Check::verdict(l, head.as_str()));
        checks.extend(l.jobs.iter().map(|(job, times)| Check::job(&l.run, job, *times, head.as_str())));
    }
    Ok(checks)
}

/// Keeps the checks a request asks for: by name and status, and the newest of each name unless it
/// asks for all.
fn chosen(checks: Vec<Check>, asked: &Asked) -> Vec<Check> {
    let mut seen = std::collections::BTreeSet::new();
    checks
        .into_iter()
        .filter(|c| asked.check_name.as_ref().is_none_or(|n| *n == c.name))
        .filter(|c| asked.status.as_ref().is_none_or(|s| s == c.status()))
        .filter(|c| !asked.latest || seen.insert(c.name.clone()))
        .collect()
}

/// `GET /repos/{owner}/{repo}/commits/{ref}/check-runs`.
pub(crate) async fn check_runs(
    State(s): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path((owner, repo, reference)): Path<(String, String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let all = match checks(&s, &headers, &owner, &repo, &reference).await {
        Ok(all) => all,
        Err(r) => return r,
    };
    if names(query.as_deref(), "app_id") {
        let why = "`app_id` is not served: every check here is mek's own, so leave it out (docs/github-api.md)";
        return refuse(StatusCode::NOT_IMPLEMENTED, why);
    }
    let asked = match asked(query.as_deref()) {
        Ok(asked) => asked,
        Err(why) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, why),
    };
    let chosen = chosen(all, &asked);
    let total = chosen.len();
    let mut page = page(chosen, &asked);
    if let Some(api) = &s.0.checks {
        futures_util::future::join_all(page.iter_mut().map(|check| check.read_log(&*api.runs))).await;
    }
    let runs: Vec<Value> = page.iter().map(Check::check_run).collect();
    let answer = Json(json!({ "total_count": total, "check_runs": runs })).into_response();
    linked(answer, &uri, &headers, asked.more(total))
}

/// `GET /repos/{owner}/{repo}/commits/{ref}/status`: the newest check of each name as a status, and
/// their combined state, as GitHub combines statuses: `failure` if one failed, else `pending` if one
/// runs, else `success`.
pub(crate) async fn status(
    State(s): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path((owner, repo, reference)): Path<(String, String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let all = match checks(&s, &headers, &owner, &repo, &reference).await {
        Ok(all) => all,
        Err(r) => return r,
    };
    // Statuses take only the page; a combined status is always of the newest of each name.
    let mut asked = match asked(query.as_deref()) {
        Ok(asked) => asked,
        Err(why) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, why),
    };
    (asked.latest, asked.check_name, asked.status) = (true, None, None);
    let chosen = chosen(all, &asked);
    let states: Vec<&str> = chosen.iter().map(Check::state).collect();
    let state = if states.contains(&"failure") {
        "failure"
    } else if states.contains(&"pending") {
        "pending"
    } else {
        "success"
    };
    let sha = chosen.first().map(|c| c.head.clone());
    let total = chosen.len();
    let statuses: Vec<Value> = page(chosen, &asked).iter().map(Check::commit_status).collect();
    let answer = Json(json!({ "state": state, "sha": sha, "total_count": total, "statuses": statuses })).into_response();
    linked(answer, &uri, &headers, asked.more(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moments_are_written_as_github_writes_them() {
        for (ms, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_825_600_000, "2000-02-29T12:00:00Z"),
            (1_735_689_599_999, "2024-12-31T23:59:59Z"),
            (1_797_170_709_000, "2026-12-13T14:05:09Z"),
            (253_402_300_799_999, "9999-12-31T23:59:59Z"),
        ] {
            assert_eq!(utc(ms).as_deref(), Some(text), "{ms}");
        }
        for out in [-1, 253_402_300_800_000, i64::MAX, i64::MIN] {
            assert_eq!(utc(out), None, "{out}");
        }
    }

    #[test]
    fn a_page_says_whether_more_follow() {
        let more = |query: &str, total: usize| asked(Some(query)).expect("a query").more(total);
        assert!(more("per_page=2", 3) && !more("per_page=2", 2) && !more("per_page=2&page=2", 4) && more("", 31));
        assert!(!more(&format!("page={}", usize::MAX), 3));
    }

    /// A completed check run, with a job's answer.
    fn recorded_check() -> Check {
        let times = Times { started_ms: Some(1_525_396_492_000), ended_ms: Some(1_525_396_492_000) };
        Check {
            id: Some(8),
            name: "mek / lint".to_owned(),
            head: "ce587453ced02b1526dfb4cb910479d431683101".to_owned(),
            files: "00".repeat(20),
            round: 1,
            conclusion: Some("success"),
            title: Some("Clean".to_owned()),
            summary: Some("No warnings.".to_owned()),
            times,
            job: None,
        }
    }

    /// The answer has the shape of one GitHub recorded (`testdata/github-check-runs.json`: the example of
    /// its REST documentation for a commit's check runs, which holds no private data): the same
    /// envelope, no key GitHub's check run lacks, and each value of GitHub's type or `null`. What mek
    /// has no value for is `null`, never another type.
    #[test]
    fn a_check_run_has_the_shape_github_recorded() {
        let recorded: Value = serde_json::from_str(include_str!("../testdata/github-check-runs.json")).expect("json");
        let theirs = &recorded["check_runs"][0];
        let ours = recorded_check().check_run();
        let kind = |v: &Value| match v {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        let compare = |ours: &Value, theirs: &Value, at: &str| {
            let (ours, theirs) = (ours.as_object().expect("an object"), theirs.as_object().expect("an object"));
            for (key, value) in ours {
                let other = theirs.get(key).unwrap_or_else(|| panic!("{at}{key} is not in GitHub's answer"));
                assert!(value.is_null() || kind(value) == kind(other), "{at}{key}: {value} against {other}");
            }
            let missing: Vec<&String> = theirs.keys().filter(|k| !ours.contains_key(*k)).collect();
            (missing.into_iter().cloned().collect::<Vec<_>>(), at.to_owned())
        };
        // `node_id` is GraphQL's id, which mek has none of.
        assert_eq!(compare(&ours, theirs, "").0, ["node_id"]);
        assert_eq!(compare(&ours["output"], &theirs["output"], "output.").0, Vec::<String>::new());
        assert_eq!(compare(&ours["app"], &theirs["app"], "app.").0, ["id"]);
        let envelope = json!({ "total_count": 1, "check_runs": [ours] });
        assert_eq!(
            envelope.as_object().expect("an object").keys().collect::<Vec<_>>(),
            recorded.as_object().expect("an object").keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_parameter_that_is_not_served_is_named() {
        assert!(names(Some("per_page=2&app_id=15368"), "app_id"));
        assert!(names(Some("app_id"), "app_id") && names(Some("%61pp_id=1"), "app_id"));
        assert!(!names(Some("check_name=app_id&x=app_id"), "app_id"));
        assert!(!names(None, "app_id") && !names(Some(""), "app_id"));
    }

    #[test]
    fn a_query_is_read_as_github_reads_it() {
        let read = |q: &str| asked(Some(q)).expect("read");
        assert_eq!(asked(None), Ok(Asked { per_page: 30, page: 1, latest: true, check_name: None, status: None }));
        assert_eq!(read("per_page=100&page=3").per_page, 100);
        assert_eq!(read("per_page=101").per_page, 100, "more than 100 is 100");
        for ignored in ["per_page=0", "per_page=x", "per_page=-1", "per_page=99999999999999999999999", "per_page"] {
            assert_eq!(read(ignored).per_page, 30, "{ignored}");
        }
        for ignored in ["page=0", "page=x", "page=", "page=99999999999999999999999"] {
            assert_eq!(read(ignored).page, 1, "{ignored}");
        }
        assert!(!read("filter=all").latest);
        assert_eq!(asked(Some("filter=newest")), Err("`filter` is `latest` or `all`"));
        assert_eq!(read("check_name=mek+%2F%20lint&app_id=1").check_name.as_deref(), Some("mek / lint"));
        assert_eq!(decoded("%zz%4"), "%zz%4", "a broken escape stays");
        assert_eq!(decoded("%e2%9c%93"), "\u{2713}");
    }

    /// A page past the end, also one whose offset doesn't fit in a `usize`, is empty.
    #[test]
    fn pages_never_overflow() {
        let at = |page, per_page| Asked { per_page, page, latest: true, check_name: None, status: None };
        assert_eq!(page((0..5).collect(), &at(1, 2)), [0, 1]);
        assert_eq!(page((0..5).collect(), &at(3, 2)), [4]);
        assert_eq!(page((0..5).collect::<Vec<_>>(), &at(4, 2)), Vec::<i32>::new());
        assert_eq!(page((0..5).collect::<Vec<_>>(), &at(usize::MAX, 100)), Vec::<i32>::new());
    }

    mod props {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        /// Any query reads without a panic, and its page size is always GitHub's 1 to 100.
        #[test]
        fn any_query_reads() {
            property(gens::vec(gens::u8_range(0..=255), 0..=64), |_cx, bytes: Vec<u8>| {
                let text = String::from_utf8_lossy(&bytes);
                if let Ok(asked) = asked(Some(&text)) {
                    assert!((1..=MAX_PER_PAGE).contains(&asked.per_page) && asked.page >= 1);
                }
                let _ = decoded(&text);
            });
        }
    }
}
