//! `GET /api/app/repositories/{owner}/{repo}/pulls...`: a repository's pull requests, one of them, its checks, its
//! diff and its conversation, as JSON for the app (`mek_ux::wire`), read from GitHub as they are asked
//! (`mek_github::pulls`), from mek's runs and, for the diff, from mek's git mirror (`diff`).
//! Behind the same gate as `read_api`: the routes exist only with Cloudflare Access and the GitHub App, and each
//! handler asks for the admin.
//!
//! Only the repositories mek is configured for are read. A few requests at a time, each with a deadline; nothing is
//! written to a database and nothing runs on a timer.
#![deny(clippy::arithmetic_side_effects)]

mod diff;

pub(crate) use diff::{conversation, files, patch};

use crate::error::ApiError;
use crate::read_api::{SignedIn, no_store, run_detail};
use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use mek_github::pulls::{MAX_PAGE, Posted, PullReads, Refused};
use mek_runs::{Commit, Scope};
use mek_ux::wire;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;

/// How many requests read at once.
pub(crate) const AT_ONCE: usize = 4;
/// How long a request waits for its turn.
const TURN: Duration = Duration::from_secs(2);
/// How long a request's reads may take, all together.
const LIMIT: Duration = Duration::from_secs(8);

pub(crate) fn refuse(status: StatusCode, code: &'static str, message: &str) -> Response {
    no_store(ApiError::new(status, code, message))
}

pub(crate) fn bad(message: &str) -> Response {
    refuse(StatusCode::BAD_REQUEST, "bad_request", message)
}

fn unavailable(what: &str) -> Response {
    refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable", what)
}

pub(crate) fn why(refused: &Refused) -> Response {
    match refused {
        Refused::Repository => refuse(StatusCode::NOT_FOUND, "not_found", "mek doesn't serve this repository"),
        Refused::Missing => refuse(StatusCode::NOT_FOUND, "not_found", "no such pull request"),
        Refused::NoFile => refuse(StatusCode::NOT_FOUND, "not_found", "the pull request doesn't change that file"),
        Refused::TooLarge => refuse(StatusCode::UNPROCESSABLE_ENTITY, "too_large", "too large to read"),
        Refused::Held(wait) => {
            let mut response = refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                wire::GITHUB_BUDGET_LOW,
                "GitHub's hourly budget is kept for checks: ask again later",
            );
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(wait.as_secs().max(1)));
            response
        }
        Refused::Github(error) => {
            tracing::warn!(%error, "could not read GitHub for the app");
            unavailable("GitHub can't be read now")
        }
    }
}

/// Runs `work` when its turn comes, and no longer than [`LIMIT`].
pub(crate) async fn read<T: Serialize>(state: &AppState, work: impl Future<Output = Result<T, Response>>) -> Response {
    let Ok(Ok(_turn)) = tokio::time::timeout(TURN, state.0.pull_turns.acquire()).await else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "busy", "too many reads at once: ask again");
    };
    match tokio::time::timeout(LIMIT, work).await {
        Ok(Ok(body)) => no_store(Json(body)),
        Ok(Err(response)) => response,
        Err(_) => refuse(StatusCode::SERVICE_UNAVAILABLE, "timeout", "the read took too long"),
    }
}

pub(crate) fn reads(state: &AppState) -> Result<Arc<PullReads>, Response> {
    state.0.github.as_ref().map(mek_github::Receiver::pulls).ok_or_else(|| why(&Refused::Repository))
}

/// `state=open|closed` and `after=<page>`: whether the open ones, and which page. Unknown names are ignored; a value
/// that doesn't read is refused, never taken for no value.
pub(crate) fn asked(query: Option<&str>) -> Result<(bool, u32), &'static str> {
    let (mut open, mut page) = (true, 1);
    for pair in query.unwrap_or_default().split('&') {
        match pair.split_once('=') {
            Some(("state", "open")) => open = true,
            Some(("state", "closed")) => open = false,
            Some(("state", _)) => return Err("`state` is `open` or `closed`"),
            Some(("after", value)) => {
                page = number(value).and_then(|n| u32::try_from(n).ok()).filter(|n| *n <= MAX_PAGE).ok_or("`after` is what `next` said")?;
            }
            _ => {}
        }
    }
    Ok((open, page))
}

/// A number from 1, in digits alone.
pub(crate) fn number(text: &str) -> Option<u64> {
    Some(text).filter(|t| t.bytes().all(|b| b.is_ascii_digit()))?.parse().ok().filter(|n| *n > 0)
}

pub(crate) async fn pulls(
    _: SignedIn,
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let (open, page) = match asked(query.as_deref()) {
        Ok(asked) => asked,
        Err(why) => return bad(why),
    };
    read(&state, async {
        let reads = reads(&state)?;
        let page = reads.list(&format!("{owner}/{repo}"), open, page).await.map_err(|refused| why(&refused))?;
        Ok(wire::Pulls::clone(&page))
    })
    .await
}

/// The pull request's number that the path names.
fn pull_number(text: &str) -> Result<u64, Response> {
    wire::github_number(text).ok_or_else(|| why(&Refused::Missing))
}

pub(crate) async fn pull(
    _: SignedIn,
    State(state): State<AppState>,
    Path((owner, repo, pull)): Path<(String, String, String)>,
) -> Response {
    read(&state, async {
        let pull = pull_number(&pull)?;
        let reads = reads(&state)?;
        let pull = reads.one(&format!("{owner}/{repo}"), pull).await.map_err(|refused| why(&refused))?;
        Ok(wire::PullDetail::clone(&pull))
    })
    .await
}

pub(crate) async fn checks(
    _: SignedIn,
    State(state): State<AppState>,
    Path((owner, repo, pull)): Path<(String, String, String)>,
) -> Response {
    read(&state, async {
        let pull = pull_number(&pull)?;
        let repository = format!("{owner}/{repo}");
        let posted = reads(&state)?.checks(&repository, pull).await.map_err(|refused| why(&refused))?;
        let mut runs = Vec::new();
        if let (Some(store), Some(head)) = (&state.0.runs, Commit::new(&posted.head)) {
            let listed = store.at_head(&repository, &head).await.map_err(|error| {
                tracing::warn!(%error, "could not read the runs for the app");
                unavailable("the runs can't be read now")
            })?;
            // A commit can be another pull request's head too, or main's.
            let own = |scope| matches!(scope, Scope::Pull(n) | Scope::Group(n) if n == pull);
            runs = listed.iter().filter(|listed| own(listed.run.about.scope)).map(run_detail).collect();
        }
        // mek's runs say more than the checks it posted of them; without a run, those are all there is. Its verdict
        // check stays when it says other than the newest run: mek posts one without a run for a merge conflict, a
        // pipeline it can't read or a look it gave up.
        let newest = runs.first().map(|detail| detail.run.conclusion.as_str());
        let shown = |p: &&Posted| !p.own || newest.is_none_or(|newest| p.check.name == mek_github::VERDICT && p.check.conclusion != newest);
        let checks = posted.checks.iter().filter(shown).map(|p| p.check.clone()).collect();
        Ok(wire::PullChecks { head: posted.head.clone(), runs, checks, truncated: posted.truncated })
    })
    .await
}

/// The stack the pull request is in, each layer with what mek's newest run on its head reused.
pub(crate) async fn stack(
    _: SignedIn,
    State(state): State<AppState>,
    Path((owner, repo, pull)): Path<(String, String, String)>,
) -> Response {
    read(&state, async {
        let pull = pull_number(&pull)?;
        let repository = format!("{owner}/{repo}");
        let mut stack = reads(&state)?.stack(&repository, pull).await.map_err(|refused| why(&refused))?.shown.clone();
        let Some(store) = &state.0.runs else { return Ok(stack) };
        for layer in &mut stack.layers {
            let Some(head) = Commit::new(&layer.head) else { continue };
            let listed = store.at_head(&repository, &head).await.map_err(|error| {
                tracing::warn!(%error, "could not read the runs for the app");
                unavailable("the runs can't be read now")
            })?;
            let Some(newest) = listed.iter().find(|listed| listed.run.about.scope == Scope::Pull(layer.number)) else { continue };
            let jobs = run_detail(newest).jobs;
            let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
            layer.jobs = count(jobs.len());
            layer.reused = count(jobs.iter().filter(|job| job.source == "reused").count());
        }
        Ok(stack)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::tests::{NOW, access, claims, sign, token};
    use crate::{AppState, Config, router};
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use mek_core::clock::Fake;
    use mek_github::fake::{FakeGithub, sha};
    use mek_runs::{Answer, Call, Ending, MemStore, NewRun, Opened, Outcome, Repository, Store};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    const BASE: &str = "/api/app/repositories/octo/repo/pulls";

    pub(super) struct Served {
        pub(super) app: Router,
        pub(super) github: Arc<FakeGithub>,
    }

    /// Pull requests 1 to 25 open and 30 closed; a run of pull request 1 on its head, and one of another pull
    /// request on the same commit.
    async fn served(with_access: bool, with_app: bool) -> Served {
        let clock = Arc::new(Fake::at_unix(NOW));
        let pem = mek_testkit::rsa_key();
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        for number in 1..=25 {
            github.pull(number, &sha(u8::try_from(number).expect("small")), &sha(100), &sha(99));
        }
        github.pull(30, &sha(30), &sha(100), &sha(99));
        github.about(30, json!({"state": "closed", "merged_at": "2026-12-03T00:00:00Z"}));
        github.close(30);
        github.about(1, json!({"title": "A <b>title</b>", "body": "Do **this**.\n<script>x</script>", "user": {"login": "dependabot[bot]", "type": "Bot"}, "draft": true}));
        github.other_check(json!({"head_sha": sha(1), "name": "lint", "app": {"id": 5, "name": "GitHub Actions"}, "status": "completed", "conclusion": "timed_out", "html_url": "javascript:alert(1)", "started_at": "2026-12-01T00:00:00Z"}));
        github.other_check(json!({"head_sha": sha(1), "name": "build", "app": {"id": 5, "name": "GitHub Actions"}, "status": "queued", "conclusion": null, "html_url": "https://github.com/octo/repo/runs/2"}));
        github.other_check(
            json!({"head_sha": sha(1), "name": "mek", "app": {"id": 4242, "name": "mek"}, "status": "completed", "conclusion": "success"}),
        );
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (receiver, _) = mek_github::start(settings, github.clone(), clock.clone(), mek_client::TokioSleeper);

        let store = Arc::new(MemStore::with_clock(clock));
        let boot = store.boot().await.expect("boot");
        for (number, files) in [(1, 200), (2, 201)] {
            let about = NewRun {
                repository: Repository { id: 9001, name: "octo/repo".to_owned() },
                scope: Scope::Pull(number),
                files: Commit::new(&sha(files)).expect("a commit"),
                head: Commit::new(&sha(1)),
                round: 1,
            };
            let Opened::New(held) = store.open(boot, &about).await.expect("open") else { panic!("a new run") };
            let call = Call::new("test", json!([]), true, None).expect("a call");
            let job = store.call(held, &call).await.expect("call");
            let answer = Answer::new(Outcome::Passed, json!({"title": "ok", "cents": 7}), "fine").expect("an answer");
            store.finish(held, job.id, 1, &answer).await.expect("finish");
            store.end(held, Ending::Done, "").await.expect("end");
        }
        let gate = with_access.then(|| Arc::new(access(Fake::at_unix(NOW)).0));
        let github_app = with_app.then_some(receiver);
        let config =
            Config { access: gate, github: github_app, runs: Some(store), request_timeout: Duration::from_secs(600), ..Config::default() };
        Served { app: router(AppState::new(config)), github }
    }

    pub(super) async fn get(app: &Router, path: &str, token: Option<&str>) -> (StatusCode, Option<String>, Value) {
        let mut req = Request::builder().uri(path);
        if let Some(token) = token {
            req = req.header(crate::access::HEADER, token);
        }
        let response = app.clone().oneshot(req.body(Body::empty()).expect("request")).await.expect("response");
        let status = response.status();
        // The routes' own answers: the fallback's 404 has no header.
        if status != StatusCode::NOT_FOUND {
            assert_eq!(response.headers().get("cache-control").map(HeaderValue::as_bytes), Some(&b"no-store"[..]), "{path}");
        }
        let retry = response.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_owned);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
        (status, retry, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    fn paths() -> [String; 4] {
        [BASE.to_owned(), format!("{BASE}/1"), format!("{BASE}/1/checks"), format!("{BASE}/1/stack")]
    }

    #[tokio::test]
    async fn only_an_admins_token_reads_and_a_refusal_costs_github_nothing() {
        let served = served(true, true).await;
        let stranger = token("stranger@example.com");
        let mut expired = claims("owner@example.com");
        expired["exp"] = json!(NOW - 3600);
        let expired = sign(&json!({"alg": "RS256", "kid": "k1"}), &expired);
        let odd = format!("{BASE}?state=nonsense");
        for path in paths().iter().chain([&odd]) {
            for refused in [None, Some("not a token"), Some(stranger.as_str()), Some(expired.as_str())] {
                let (status, _, body) = get(&served.app, path, refused).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{path} {refused:?}");
                assert!(!body.to_string().contains("title"), "{body}");
            }
        }
        assert_eq!(served.github.requests(), 0);
    }

    #[tokio::test]
    async fn without_access_or_the_app_there_are_no_routes() {
        let admin = token("owner@example.com");
        for served in [served(false, true).await, served(true, false).await] {
            for path in paths() {
                assert_eq!(get(&served.app, &path, Some(&admin)).await.0, StatusCode::NOT_FOUND, "{path}");
            }
            assert_eq!(served.github.requests(), 0);
        }
    }

    #[tokio::test]
    async fn an_unconfigured_repository_and_hostile_parameters_are_refused_before_github() {
        let served = served(true, true).await;
        let admin = token("owner@example.com");
        for repository in ["octo/other", "OCTO/repo", "octo/repo%2F..%2F..", "..%2F../repo", "octo%3Fx/repo", "o/r"] {
            for tail in ["pulls", "pulls/1", "pulls/1/checks", "pulls/1/stack"] {
                let path = format!("/api/app/repositories/{repository}/{tail}");
                assert_eq!(get(&served.app, &path, Some(&admin)).await.0, StatusCode::NOT_FOUND, "{path}");
            }
        }
        for number in ["0", "-1", "+1", "1.5", "x", "1%3Fstate=all", "99999999999999999999"] {
            for tail in ["", "/checks", "/stack"] {
                let path = format!("{BASE}/{number}{tail}");
                assert_eq!(get(&served.app, &path, Some(&admin)).await.0, StatusCode::NOT_FOUND, "{path}");
            }
        }
        for query in ["state=all", "state=", "after=0", "after=-1", "after=501", "after=x", "after=1%26per_page=100"] {
            let path = format!("{BASE}?{query}");
            assert_eq!(get(&served.app, &path, Some(&admin)).await.0, StatusCode::BAD_REQUEST, "{path}");
        }
        assert_eq!(served.github.requests(), 0);
        assert_eq!(get(&served.app, &format!("{BASE}/77"), Some(&admin)).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn an_admin_reads_pages_of_pull_requests_and_one_of_them() {
        let served = served(true, true).await;
        let admin = token("owner@example.com");
        let read = async |path: String| {
            let (status, _, body) = get(&served.app, &path, Some(&admin)).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            body
        };
        let first: wire::Pulls = serde_json::from_value(read(wire::pulls("octo/repo", None, None)).await).expect("pulls");
        assert_eq!(first.pulls.iter().map(|p| p.number).collect::<Vec<_>>(), (6..=25).rev().collect::<Vec<_>>());
        assert_eq!(first.next.as_deref(), Some("2"));
        let rest: wire::Pulls = serde_json::from_value(read(wire::pulls("octo/repo", None, first.next.as_deref())).await).expect("pulls");
        assert_eq!((rest.pulls.iter().map(|p| p.number).collect::<Vec<_>>(), rest.next), (vec![5, 4, 3, 2, 1], None));
        let closed: wire::Pulls = serde_json::from_value(read(wire::pulls("octo/repo", Some("closed"), None)).await).expect("pulls");
        assert_eq!((closed.pulls.len(), closed.pulls[0].number, closed.pulls[0].state.as_str()), (1, 30, "merged"));

        let one: wire::PullDetail = serde_json::from_value(read(wire::pull("octo/repo", 1)).await).expect("a pull");
        assert_eq!((one.pull.title.as_str(), one.body.as_str()), ("A <b>title</b>", "Do **this**.\n<script>x</script>"));
        assert_eq!((one.pull.author.login.as_str(), one.pull.author.bot, one.pull.draft), ("dependabot[bot]", true, true));
        assert_eq!((one.mergeable, one.changed_files, one.additions, one.deletions, one.body_truncated), (None, 2, 3, 4, false));
        assert_eq!((one.pull.head.commit, one.pull.base.branch), (sha(1), "trunk".to_owned()));
        // A list is handed out again without asking GitHub.
        let before = served.github.requests();
        read(wire::pulls("octo/repo", None, None)).await;
        assert_eq!(served.github.requests(), before);
    }

    #[tokio::test]
    async fn the_checks_are_meks_own_runs_and_the_other_apps_check_runs() {
        let served = served(true, true).await;
        let admin = token("owner@example.com");
        let (status, _, body) = get(&served.app, &wire::pull_checks("octo/repo", 1), Some(&admin)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.to_string().contains("cents") && !body.to_string().contains("javascript:"), "{body}");
        let checks: wire::PullChecks = serde_json::from_value(body).expect("checks");
        assert_eq!((checks.head, checks.truncated), (sha(1), false));
        assert_eq!(checks.runs.iter().map(|r| (r.run.what.as_str(), r.jobs.len())).collect::<Vec<_>>(), [("gh-1", 1)]);
        let other: Vec<_> = checks.checks.iter().map(|c| (c.name.as_str(), c.conclusion.as_str(), c.url.is_some())).collect();
        assert_eq!(other, [("lint", "timed_out", false), ("build", "running", true)]);
    }

    #[tokio::test]
    async fn a_stacks_layers_say_what_their_run_did() {
        let served = served(true, true).await;
        let admin = token("owner@example.com");
        // #31 is on #2's branch.
        served.github.pull_into("pr-2", 31, &sha(31), &sha(90), &sha(90));
        served.github.parents_of(&sha(31), &[sha(2)]);
        let (status, _, body) = get(&served.app, &wire::pull_stack("octo/repo", 31), Some(&admin)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let stack: wire::PullStack = serde_json::from_value(body).expect("a stack");
        let layers: Vec<_> = stack.layers.iter().map(|l| (l.number, l.base.as_str(), l.verdict.as_str(), l.jobs, l.reused)).collect();
        // The run of #2 in `served` is on #1's head, and isn't of this one.
        assert_eq!(layers, [(2, "trunk", "none", 0, 0), (31, "pr-2", "none", 0, 0)]);
        let (_, _, body) = get(&served.app, &wire::pull_stack("octo/repo", 1), Some(&admin)).await;
        let stack: wire::PullStack = serde_json::from_value(body).expect("a stack");
        assert_eq!((stack.layers.len(), stack.layers[0].jobs, stack.layers[0].verdict.as_str()), (1, 1, "red"));
    }

    /// The `mek` check of a merge conflict has no run: the earlier run on the head passed, and must not hide it.
    #[tokio::test]
    async fn meks_own_verdict_stays_when_it_says_other_than_the_newest_run() {
        let served = served(true, true).await;
        let admin = token("owner@example.com");
        served.github.other_check(
            json!({"head_sha": sha(1), "name": "mek", "app": {"id": 4242, "name": "mek"}, "status": "completed", "conclusion": "failure"}),
        );
        served.github.other_check(json!({"head_sha": sha(1), "name": "mek / test", "app": {"id": 4242, "name": "mek"}, "status": "completed", "conclusion": "failure"}));
        let (status, _, body) = get(&served.app, &wire::pull_checks("octo/repo", 1), Some(&admin)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let checks: wire::PullChecks = serde_json::from_value(body).expect("checks");
        assert_eq!(checks.runs[0].run.conclusion, "success");
        let own: Vec<_> = checks.checks.iter().filter(|c| c.app == "mek").map(|c| (c.name.as_str(), c.conclusion.as_str())).collect();
        assert_eq!(own, [("mek", "failure")]);
    }

    #[tokio::test]
    async fn a_low_budget_refuses_the_apps_reads_and_says_when_to_come_back() {
        let served = served(true, true).await;
        let admin = token("owner@example.com");
        served.github.remaining(10, NOW + 600);
        // The first read learns of it: the token's request is the App's own and doesn't count.
        let first = get(&served.app, BASE, Some(&admin)).await;
        assert_eq!(first.0, StatusCode::OK, "{}", first.2);
        let before = served.github.requests();
        let (status, retry, body) = get(&served.app, &format!("{BASE}/2"), Some(&admin)).await;
        assert_eq!((status, retry.as_deref()), (StatusCode::SERVICE_UNAVAILABLE, Some("600")), "{body}");
        assert_eq!(body["error"]["code"], wire::GITHUB_BUDGET_LOW);
        // What is kept costs nothing and is still answered.
        assert_eq!(get(&served.app, BASE, Some(&admin)).await.0, StatusCode::OK);
        assert_eq!(served.github.requests(), before);
    }
}
