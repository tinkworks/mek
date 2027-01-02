//! `GET /api/app/...`: what `/runs/` shows, as JSON for the app (`mek_ux::wire`), with each job's log. Only for an
//! admin signed in through Cloudflare Access: the routes exist only when Access is configured and there is a run
//! store, the gate refuses every request without an admin's token, and each handler asks for the admin it found.
//!
//! Nothing here is more than mek's checks say: a job's log is the summary of its check (`mek_github::job_verdict`),
//! masked as that is. A job's value (its cost, its machine) never leaves. Each request reads the database once, and
//! nothing reads it on a timer.
#![deny(clippy::arithmetic_side_effects)]

use crate::access::Admin;
use crate::error::ApiError;
use crate::runs::valid_repo;
use crate::state::AppState;
use axum::Json;
use axum::extract::{FromRequestParts, Path, RawQuery, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use mek_runs::{Error, Job, Listed, MAX_RECENT, Run, Scope, Store, Times, Trace};
use mek_telemetry::metrics::Part;
use mek_ux::wire;
use serde::Serialize;
use std::sync::Arc;

/// The longest title sent, in characters. mek's own are a few words.
const MAX_TITLE: usize = 500;

/// The request came through the gate with an admin's token.
pub(crate) struct SignedIn;

impl<S: Send + Sync> FromRequestParts<S> for SignedIn {
    type Rejection = Response;

    fn from_request_parts(parts: &mut Parts, _: &S) -> impl Future<Output = Result<Self, Response>> + Send {
        std::future::ready(match parts.extensions.get::<Admin>() {
            Some(_) => Ok(SignedIn),
            None => Err(no_store(ApiError::new(StatusCode::FORBIDDEN, "forbidden", "sign in through mek's Cloudflare Access"))),
        })
    }
}

/// An answer no cache keeps.
pub(crate) fn no_store(answer: impl IntoResponse) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], answer).into_response()
}

fn json(body: impl Serialize) -> Response {
    no_store(Json(body))
}

fn bad(message: &str) -> Response {
    no_store(ApiError::new(StatusCode::BAD_REQUEST, "bad_request", message))
}

fn missing() -> Response {
    no_store(ApiError::new(StatusCode::NOT_FOUND, "not_found", "no such run or job"))
}

fn unread(error: &Error) -> Response {
    tracing::warn!(%error, "could not read the runs for the app");
    no_store(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "the runs can't be read now"))
}

fn store(state: &AppState) -> Result<Arc<dyn Store>, Response> {
    state.0.runs.clone().ok_or_else(missing)
}

pub(crate) async fn repositories(_: SignedIn, State(state): State<AppState>) -> Response {
    let runs = match store(&state) {
        Ok(runs) => runs,
        Err(response) => return response,
    };
    let newest = match runs.repositories().await {
        Ok(newest) => newest,
        Err(error) => return unread(&error),
    };
    // Without a turn for git, the list comes all the same, without the mirrors.
    let mirrors = match &state.0.code {
        Some(code) => code.mirrors().await.map_or_else(Vec::new, |all| all.mirrors),
        None => Vec::new(),
    };
    let repositories = newest
        .iter()
        .map(|(run, times)| {
            let name = run.about.repository.name.clone();
            let mirror = mirrors.iter().find(|m| m.repository.eq_ignore_ascii_case(&name)).cloned();
            wire::Repository { name, latest: run_row(run, *times), mirror }
        })
        .collect();
    json(wire::Repositories { repositories })
}

/// The git mirrors' state, for an admin.
pub(crate) async fn mirrors(_: SignedIn, state: State<AppState>) -> Response {
    all_mirrors(state).await
}

/// The same on the internal listener, which the network guards.
pub(crate) async fn all_mirrors(State(state): State<AppState>) -> Response {
    let Some(code) = state.0.code.clone() else { return no_store(ApiError::not_found()) };
    match code.mirrors().await {
        Some(mirrors) => json(mirrors),
        None => no_store(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "busy", "too many reads at once: ask again")),
    }
}

/// What a page of runs is asked by.
#[derive(Debug, Default, PartialEq, Eq)]
struct Asked {
    repo: Option<String>,
    before: Option<i64>,
    limit: usize,
}

/// `repo=owner/name`, `before=<run id>` and `limit=<n>` (more than [`MAX_RECENT`] is that many). Unknown names are
/// ignored; a value that doesn't read is refused, never taken for no value.
fn asked(query: Option<&str>) -> Result<Asked, &'static str> {
    let mut asked = Asked { limit: wire::PAGE, ..Asked::default() };
    for pair in query.unwrap_or_default().split('&') {
        match pair.split_once('=') {
            Some(("repo", value)) => {
                let name = value.replace("%2F", "/").replace("%2f", "/");
                asked.repo = Some(Some(name).filter(|n| valid_repo(n)).ok_or("`repo` is `owner/name`")?);
            }
            Some(("before", value)) => asked.before = Some(value.parse().ok().ok_or("`before` is a run's number")?),
            Some(("limit", value)) => {
                let limit: usize = value.parse().ok().filter(|n| *n > 0).ok_or("`limit` is a number from 1")?;
                asked.limit = limit.min(MAX_RECENT);
            }
            _ => {}
        }
    }
    Ok(asked)
}

pub(crate) async fn runs(_: SignedIn, State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let asked = match asked(query.as_deref()) {
        Ok(asked) => asked,
        Err(why) => return bad(why),
    };
    let runs = match store(&state) {
        Ok(runs) => runs,
        Err(response) => return response,
    };
    match runs.history(asked.repo.as_deref(), asked.before, asked.limit).await {
        Ok(page) => {
            // A full page may have more after it.
            let next = (page.len() >= asked.limit).then(|| page.last().map(|(run, _)| run.id)).flatten();
            json(wire::Runs { runs: page.iter().map(|(run, times)| run_row(run, *times)).collect(), next })
        }
        Err(error) => unread(&error),
    }
}

/// The run that the path names, with its jobs.
async fn listed(state: &AppState, run: &str) -> Result<Listed, Response> {
    let id: i64 = run.parse().map_err(|_| missing())?;
    match store(state)?.one(id).await {
        Ok(Some(listed)) => Ok(listed),
        Ok(None) => Err(missing()),
        Err(error) => Err(unread(&error)),
    }
}

pub(crate) async fn run(_: SignedIn, State(state): State<AppState>, Path(run): Path<String>) -> Response {
    let listed = match listed(&state, &run).await {
        Ok(listed) => listed,
        Err(response) => return response,
    };
    let mut detail = run_detail(&listed);
    if let Some(why) = fell_back(&state, listed.run.id).await {
        detail.summary = if detail.summary.is_empty() { why } else { format!("{why}\n\n{}", detail.summary) };
    }
    json(detail)
}

/// Why the newest kept attempt that ran `run`'s program read from GitHub's API instead of mek's mirror, from its trace.
/// `None` when it didn't, or the traces can't be read: the run is shown all the same.
async fn fell_back(state: &AppState, run: i64) -> Option<String> {
    let traces = state.0.runs.as_ref()?.traces(run).await.ok()?;
    // An attempt that only posted an ended run's verdict again ran nothing, and has no say.
    let ran = |trace: &&Trace| trace.spans().any(|(_, span)| span.name == Part::Jobs.as_str());
    let newest = traces.iter().rev().find(ran)?;
    newest.spans().find_map(|(_, span)| span.attributes.get(mek_github::MIRROR_FALLBACK).cloned())
}

/// A run with its jobs, as the app has it.
pub(crate) fn run_detail(listed: &Listed) -> wire::RunDetail {
    let open = listed.run.outcome.is_none();
    let names = names(listed);
    wire::RunDetail {
        run: run_row(&listed.run, listed.times),
        summary: listed.run.summary.clone().unwrap_or_default(),
        jobs: listed.jobs.iter().zip(names).map(|((job, times), name)| job_row(job, name, *times, open)).collect(),
    }
}

/// Its jobs' names, in order, as the check `mek` has them.
fn names(listed: &Listed) -> Vec<String> {
    mek_github::job_names(listed.jobs.iter().map(|(job, _)| job))
}

pub(crate) async fn log(_: SignedIn, State(state): State<AppState>, Path((run, job)): Path<(String, String)>) -> Response {
    let listed = match listed(&state, &run).await {
        Ok(listed) => listed,
        Err(response) => return response,
    };
    let asked = job.parse::<i64>().ok();
    let Some(((job, times), name)) = listed.jobs.iter().zip(names(&listed)).find(|((job, _), _)| Some(job.id) == asked) else {
        return missing();
    };
    let open = listed.run.outcome.is_none();
    let going = open && job.answer.is_none();
    let runs = match store(&state) {
        Ok(runs) => runs,
        Err(response) => return response,
    };
    let job = &mek_runs::with_log(&*runs, job.clone()).await;
    json(wire::Log {
        run: listed.run.id,
        job: job_row(job, name, *times, open),
        // The check's own summary: masked, and without amounts.
        text: (!going).then(|| mek_github::job_verdict(job).summary),
    })
}

fn cut(text: &str) -> String {
    text.chars().take(MAX_TITLE).collect()
}

fn run_row(run: &Run, times: Times) -> wire::Run {
    let what = match run.about.scope {
        Scope::Main if run.about.is_push() => "main, cache only".to_owned(),
        Scope::Main => "main".to_owned(),
        Scope::Pull(n) if run.about.checks().is_some() => format!("gh-{n}, check of local answers"),
        Scope::Pull(n) => format!("gh-{n}"),
        Scope::Group(0) => "merge group".to_owned(),
        Scope::Unpushed(_) => "work not pushed".to_owned(),
        Scope::Group(n) => format!("merge group of gh-{n}"),
    };
    let verdict = run.outcome.map(|_| mek_github::run_verdict(run));
    wire::Run {
        id: run.id,
        repository: run.about.repository.name.clone(),
        what,
        commit: run.about.head.as_ref().unwrap_or(&run.about.files).as_str().to_owned(),
        conclusion: verdict.as_ref().map_or("running", |v| v.conclusion.as_str()).to_owned(),
        title: verdict.as_ref().map_or_else(|| "running".to_owned(), |v| cut(&v.title)),
        started_ms: times.started_ms,
        ended_ms: times.ended_ms,
        push_to_verdict_ms: run.timing.as_ref().and_then(|t| t.push_to_verdict_ms),
    }
}

/// A job as its run's table has it; `open` while the run goes on.
fn job_row(job: &Job, name: String, times: Times, open: bool) -> wire::Job {
    let going = open && job.answer.is_none();
    let (conclusion, title) = mek_github::job_title(job);
    wire::Job {
        id: job.id,
        name,
        conclusion: if going { "running" } else { conclusion.as_str() }.to_owned(),
        title: if going { "running".to_owned() } else { cut(&title) },
        source: job.source().as_str().to_owned(),
        started_ms: times.started_ms,
        ended_ms: times.ended_ms,
        time: mek_github::job_time_line(job),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::tests::{NOW, access, claims, sign, token};
    use crate::{AppState, Config, router};
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use mek_runs::{Answer, Call, Commit, Ending, MemStore, NewRun, Opened, Outcome, Repository};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    /// A store with three runs of `o/r` and one of `o/other`; the first run's job printed a secret and was stored
    /// unmasked, as a mek before #550 did.
    async fn store() -> Arc<MemStore> {
        let store = Arc::new(MemStore::with_clock(Arc::new(mek_core::clock::Fake::at_unix(NOW))));
        let boot = store.boot().await.expect("boot");
        for (repository, files) in [("o/r", 1), ("o/r", 2), ("o/r", 3), ("o/other", 4)] {
            let about = NewRun {
                repository: Repository { id: repository.len() as u64, name: repository.to_owned() },
                scope: Scope::Pull(7),
                files: Commit::new(&format!("{files:040x}")).expect("a commit"),
                head: None,
                round: 1,
            };
            let Opened::New(held) = store.open(boot, &about).await.expect("open") else { panic!("a new run") };
            let call = Call::new("test", json!([]), true, None).expect("a call");
            let job = store.call(held, &call).await.expect("call");
            if files == 3 {
                continue; // Still running.
            }
            let value = json!({"title": "Failed with exit code 1", "cents": 7, "machine": "an-internal-machine-id"});
            let said = "error: it broke\nAPI_TOKEN=hunter2\n";
            let answer = Answer::new(Outcome::Failed, value, said).expect("an answer");
            store.finish(held, job.id, 1, &answer).await.expect("finish");
            store.end(held, Ending::Done, "").await.expect("end");
        }
        store
    }

    async fn app(with_access: bool, with_runs: bool) -> Router {
        let gate = with_access.then(|| Arc::new(access(mek_core::clock::Fake::at_unix(NOW)).0));
        let runs = if with_runs { Some(store().await as Arc<dyn Store>) } else { None };
        router(AppState::new(Config { access: gate, runs, ..Config::default() }))
    }

    async fn get(app: &Router, path: &str, token: Option<&str>) -> (StatusCode, String, String) {
        let mut req = Request::builder().uri(path);
        if let Some(token) = token {
            req = req.header(crate::access::HEADER, token);
        }
        let response = app.clone().oneshot(req.body(Body::empty()).expect("request")).await.expect("response");
        let status = response.status();
        let cache = response.headers().get("cache-control").and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
        (status, cache, String::from_utf8_lossy(&body).into_owned())
    }

    const PATHS: &[&str] = &["/api/app/repositories", "/api/app/runs", "/api/app/runs/1", "/api/app/runs/1/jobs/1/log"];

    /// Every route refuses whoever the pages refuse, and says nothing of what there is.
    #[tokio::test]
    async fn only_an_admins_token_reads() {
        let app = app(true, true).await;
        let stranger = token("stranger@example.com");
        let mut expired = claims("owner@example.com");
        expired["exp"] = json!(NOW - 3600);
        let expired = sign(&json!({"alg": "RS256", "kid": "k1"}), &expired);
        let admin = token("owner@example.com");
        // Unknown runs and bad parameters too: a refusal comes first.
        let others = ["/api/app/runs/99", "/api/app/runs?limit=x", "/api/app/runs/1/jobs/99/log"];
        for path in PATHS.iter().chain(&others) {
            for refused in [None, Some("not a token"), Some(stranger.as_str()), Some(expired.as_str())] {
                let (status, cache, body) = get(&app, path, refused).await;
                assert_eq!((status, cache.as_str()), (StatusCode::FORBIDDEN, "no-store"), "{path} {refused:?}");
                assert!(body.contains("forbidden") && !body.contains("o/r") && !body.contains("error: it"), "{path}: {body}");
            }
        }
        for path in PATHS {
            let (status, cache, body) = get(&app, path, Some(&admin)).await;
            assert_eq!((status, cache.as_str()), (StatusCode::OK, "no-store"), "{path}: {body}");
        }
    }

    /// Without Access, or without runs, there is nothing to read: never an open route.
    #[tokio::test]
    async fn without_access_or_runs_there_are_no_routes() {
        let admin = token("owner@example.com");
        for app in [app(false, true).await, app(true, false).await] {
            for path in PATHS {
                for token in [None, Some(admin.as_str())] {
                    assert_eq!(get(&app, path, token).await.0, StatusCode::NOT_FOUND, "{path}");
                }
            }
        }
    }

    /// The list says of each repository what mek knows of its mirror, and a run that read from GitHub's API because of
    /// it says so, whatever a later attempt that ran nothing kept.
    #[tokio::test]
    async fn an_admin_sees_the_mirrors_state_and_which_runs_did_without_it() {
        let runs = store().await;
        let mut ran = Trace::new("push to verdict", 0);
        let jobs = ran.record(ran.root(), Part::Jobs.as_str(), 0, 1);
        ran.note(jobs, mek_github::MIRROR_FALLBACK, "read from the API.");
        ran.close_all(1);
        runs.record_trace(1, &ran).await.expect("trace");
        let mut posted = Trace::new("push to verdict", 2);
        posted.close_all(3);
        runs.record_trace(1, &posted).await.expect("trace");

        let scratch = mek_testkit::Scratch::new("read-api-mirrors");
        let clock = Arc::new(mek_core::clock::System);
        let code = crate::code_api::CodeApi::new(mek_git::Store::new(scratch.join("git")), &["o/r".to_owned()], clock);
        let gate = Some(Arc::new(access(mek_core::clock::Fake::at_unix(NOW)).0));
        let config = Config { access: gate, runs: Some(runs), code: Some(Arc::new(code)), ..Config::default() };
        let app = router(AppState::new(config));
        let admin = token("owner@example.com");

        let (_, _, body) = get(&app, "/api/app/repositories", Some(&admin)).await;
        let listed: wire::Repositories = serde_json::from_str(&body).expect("repositories");
        let states: Vec<_> = listed.repositories.iter().map(|r| (r.name.as_str(), r.mirror.as_ref().map(|m| m.state.as_str()))).collect();
        assert_eq!(states, [("o/other", None), ("o/r", Some("missing"))]);

        let summary = async |path: &str| {
            let (_, _, body) = get(&app, path, Some(&admin)).await;
            serde_json::from_str::<wire::RunDetail>(&body).expect("a run").summary
        };
        assert!(summary("/api/app/runs/1").await.starts_with("read from the API."));
        assert!(!summary("/api/app/runs/2").await.contains("API"));
    }

    #[tokio::test]
    async fn an_admin_reads_repositories_runs_jobs_and_masked_logs() {
        let app = app(true, true).await;
        let admin = token("owner@example.com");
        let read = |path: &'static str| {
            let (app, admin) = (app.clone(), admin.clone());
            async move {
                let (status, _, body) = get(&app, path, Some(&admin)).await;
                assert!(!body.contains("hunter2") && !body.contains("an-internal") && !body.contains("cents"), "{body}");
                (status, serde_json::from_str::<Value>(&body).expect("json"))
            }
        };
        let (_, repositories) = read("/api/app/repositories").await;
        let repositories: wire::Repositories = serde_json::from_value(repositories).expect("repositories");
        let names: Vec<&str> = repositories.repositories.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["o/other", "o/r"], "the one that ran last first");

        let (_, first) = read("/api/app/runs?repo=o%2Fr&limit=2").await;
        let first: wire::Runs = serde_json::from_value(first).expect("runs");
        assert_eq!(first.runs.iter().map(|r| r.id).collect::<Vec<_>>(), [3, 2]);
        assert_eq!((first.next, first.runs[0].conclusion.as_str(), first.runs[0].what.as_str()), (Some(2), "running", "gh-7"));
        let (_, last) = read("/api/app/runs?repo=o/r&limit=2&before=2").await;
        let last: wire::Runs = serde_json::from_value(last).expect("runs");
        assert_eq!((last.runs.iter().map(|r| r.id).collect::<Vec<_>>(), last.next), (vec![1], None));

        let (_, running) = read("/api/app/runs/3").await;
        let running: wire::RunDetail = serde_json::from_value(running).expect("a run");
        assert_eq!((running.jobs[0].conclusion.as_str(), running.jobs[0].name.as_str()), ("running", "test"));
        let (_, log) = read("/api/app/runs/3/jobs/3/log").await;
        assert_eq!(log["text"], Value::Null, "nothing to say while it runs");

        let (_, log) = read("/api/app/runs/1/jobs/1/log").await;
        let log: wire::Log = serde_json::from_value(log).expect("a log");
        let text = log.text.expect("an ended job's text");
        assert!(text.contains("error: it broke") && text.contains("API_TOKEN=[masked]"), "{text}");
        assert_eq!((log.job.conclusion.as_str(), log.job.title.as_str()), ("failure", "Failed with exit code 1"));

        for path in ["/api/app/runs/99", "/api/app/runs/x", "/api/app/runs/1/jobs/2/log", "/api/app/runs/1/jobs/x/log"] {
            assert_eq!(read(path).await.0, StatusCode::NOT_FOUND, "{path}");
        }
        for path in ["/api/app/runs?limit=0", "/api/app/runs?before=x", "/api/app/runs?repo=a/b/c"] {
            assert_eq!(read(path).await.0, StatusCode::BAD_REQUEST, "{path}");
        }
    }

    #[test]
    fn a_page_is_bounded() {
        assert_eq!(asked(None).map(|a| a.limit), Ok(wire::PAGE));
        assert_eq!(asked(Some("limit=1000000&x=1")).map(|a| a.limit), Ok(MAX_RECENT));
        for bad in ["limit=-1", "limit=", "before=1.5", "repo=", "repo=a%20b/c"] {
            assert!(asked(Some(bad)).is_err(), "{bad}");
        }
    }
}
