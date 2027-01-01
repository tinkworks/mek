//! The client against a server on localhost, over real HTTP. No test reads a real token or asks GitHub.

use super::*;
use crate::fake::{FakeServer, Reply, Request};
use mek_core::clock::Fake;
use serde_json::{Value, json};
use std::sync::Arc;

const TOKEN: &str = "ghp_not_a_real_token";
/// The fake clock's time.
const NOW: u64 = 1_700_000_000;

fn repo() -> Repository {
    Repository::parse("o/r").expect("a repository")
}

/// An Enterprise Server at `server`.
fn enterprise(server: &FakeServer) -> GitHub {
    let host = Host::parse(&server.address).expect("an address");
    GitHub::new(&host, Token(TOKEN.into()), mek_tls::Trust::WebPki, Arc::new(Fake::at_unix(NOW))).expect("a client")
}

/// github.com, whose API has a host of its own, at `server`.
fn dotcom(server: &FakeServer) -> GitHub {
    let api = format!("http://{}", server.address);
    GitHub::at("github.com", api, Token(TOKEN.into()), mek_tls::Trust::WebPki, Arc::new(Fake::at_unix(NOW))).expect("a client")
}

fn run(id: u64) -> Value {
    json!({
        "id": id, "name": "CI", "display_title": "Fix \u{1b}[2Jit", "event": "push", "status": "completed", "conclusion": "timed_out",
        "head_branch": "main", "head_sha": "a".repeat(40), "run_attempt": 2, "created_at": "2026-12-13T14:00:00Z",
        "updated_at": "2026-12-13T14:05:00Z", "html_url": "https://github.com/o/r/actions/runs/1", "something_new": [1],
    })
}

fn query(request: &Request, name: &str) -> Option<String> {
    let (_, query) = request.path.split_once('?')?;
    query.split('&').find_map(|pair| pair.strip_prefix(name)?.strip_prefix('=')).map(str::to_owned)
}

fn path(request: &Request) -> &str {
    request.path.split('?').next().unwrap_or_default()
}

/// Three pages of 100 runs. A page names the next one's URL on another host, which must not matter.
fn pages(request: &Request, _: &str) -> Reply {
    let page: u64 = query(request, "page").and_then(|p| p.parse().ok()).expect("a page");
    let size: u64 = query(request, "per_page").and_then(|p| p.parse().ok()).expect("a size");
    let runs: Vec<Value> = (0..size).map(|n| run(page * 1000 + n)).collect();
    let reply = Reply::json(&json!({"total_count": 300, "workflow_runs": runs}));
    if page < 3 {
        reply.with("link", "<http://evil.example/?page=2>; rel=\"next\", <http://evil.example/?page=3>; rel=\"last\"")
    } else {
        reply
    }
}

#[tokio::test]
async fn runs_come_in_pages_up_to_the_limit() {
    let server = FakeServer::start(pages).await;
    let github = enterprise(&server);
    let filter = Filter { branch: Some("a b&c=é".into()), commit: Some("f".repeat(40)), limit: 150 };
    let found = github.runs(&repo(), &filter).await.expect("runs");
    assert_eq!((found.runs.len(), found.more, found.runs[100].id), (150, true, 2000));
    let common = format!("/api/v3/repos/o/r/actions/runs?branch=a%20b%26c%3D%C3%A9&head_sha={}&per_page=100&page=", "f".repeat(40));
    assert_eq!(server.paths(), [format!("{common}1"), format!("{common}2")]);

    let all = github.runs(&repo(), &Filter { limit: 300, ..Default::default() }).await.expect("runs");
    assert_eq!((all.runs.len(), all.more), (300, false));
    let few = github.runs(&repo(), &Filter { limit: 5, ..Default::default() }).await.expect("runs");
    assert_eq!((few.runs.len(), few.more), (5, true));
    assert_eq!(server.paths().last().map(String::as_str), Some("/api/v3/repos/o/r/actions/runs?per_page=5&page=1"));
}

#[tokio::test]
async fn a_run_is_told_in_meks_words_and_names_are_made_safe() {
    let server = FakeServer::start(|_, _| Reply::json(&run(7))).await;
    let found = enterprise(&server).run(&repo(), 7).await.expect("a run");
    assert_eq!((found.id, found.state, found.attempt), (7, State::Failed, 2));
    assert_eq!(found.detail, Some(Text::line("timed_out")));
    assert_eq!(found.title.as_str(), "Fix it");
    let asked = &server.requests()[0];
    assert_eq!(asked.path, "/api/v3/repos/o/r/actions/runs/7");
    assert_eq!(asked.header("authorization"), Some(format!("Bearer {TOKEN}").as_str()));
    assert!(asked.header("user-agent").is_some(), "GitHub refuses a request without one");
}

#[tokio::test]
async fn the_second_look_at_a_run_is_free_if_nothing_changed() {
    let server = FakeServer::start(|request, _| match request.header("if-none-match") {
        Some("\"one\"") => Reply::status(304),
        _ => Reply::json(&run(7)).with("etag", "\"one\"").with("x-ratelimit-remaining", "41").with("x-ratelimit-reset", "99"),
    })
    .await;
    let github = enterprise(&server);
    assert_eq!(github.quota(), None);
    let first = github.run(&repo(), 7).await.expect("a run");
    assert_eq!(github.run(&repo(), 7).await.expect("the same"), first);
    assert_eq!(github.quota(), Some(Quota { remaining: 41, limit: None, resets: 99 }));
    github.run(&repo(), 8).await.expect("another run");
    let tags: Vec<_> = server.requests().iter().map(|r| r.header("if-none-match").map(str::to_owned)).collect();
    assert_eq!(tags, [None, Some("\"one\"".to_owned()), None], "an ETag is for one URL");
}

/// GitHub sends mek to a storage host for a log. That host must not learn the token.
#[tokio::test]
async fn a_log_is_read_from_another_host_without_the_token() {
    let log = "\u{feff}2026-12-13T14:05:09.1234567Z ##[group]Run tests\r\n2026-12-13T14:05:09.1234567Z \x1b[31mred\x1b[0m\x1b]0;title\x07\n\
               not stamped: 2026\n2026-12-13T14:05:09Z kept\n";
    let storage = FakeServer::start(move |_, _| Reply::text(log)).await;
    let signed = format!("http://{}/logs/9.txt?sig=secret", storage.address);
    for at in [enterprise, dotcom] {
        let to = signed.clone();
        let server = FakeServer::start(move |_, _| Reply::redirect(to.clone())).await;
        let text = at(&server).log(&repo(), 9).await.expect("a log");
        assert_eq!(text.as_str(), "##[group]Run tests\nred\nnot stamped: 2026\n2026-12-13T14:05:09Z kept\n");
        assert!(server.requests()[0].header("authorization").is_some());
        assert!(server.paths()[0].ends_with("/repos/o/r/actions/jobs/9/logs"));
    }
    let asked = storage.requests();
    assert_eq!(asked.len(), 2);
    for request in asked {
        assert_eq!(request.path, "/logs/9.txt?sig=secret");
        assert!(request.header("authorization").is_none() && !format!("{request:?}").contains(TOKEN), "{request:?}");
    }
}

#[tokio::test]
async fn a_storage_host_that_fails_says_nothing_about_the_token_or_the_signed_url() {
    let storage = FakeServer::start(|_, _| Reply::status(403).with("x-ratelimit-remaining", "0").with("x-ratelimit-reset", "5")).await;
    let to = format!("http://{}/x?sig=secret", storage.address);
    let server = FakeServer::start(move |_, _| Reply::redirect(to.clone())).await;
    let github = dotcom(&server);
    let error = github.log(&repo(), 9).await.expect_err("refused");
    assert_eq!(error.to_string(), "reading the job's log: github.com answered 403", "its headers don't speak for GitHub");
    assert_eq!(github.quota(), None);

    let gone = format!("http://{}/x?sig=secret", FakeServer::start(|_, _| Reply::status(200)).await.address);
    let server = FakeServer::start(move |_, _| Reply::redirect(gone.clone())).await;
    let error = dotcom(&server).log(&repo(), 9).await.expect_err("nobody there").to_string();
    assert!(error.starts_with("reading the job's log: github.com didn't answer") && !error.contains("sig"), "{error}");
}

#[tokio::test]
async fn a_renamed_repository_is_followed_with_the_token() {
    let server = FakeServer::start(|request, own| match path(request) {
        "/repos/o/r/actions/runs/7" => Reply::redirect(format!("http://{own}/repositories/1/actions/runs/7")),
        "/repositories/1/actions/runs/7" => Reply::redirect("/moved/again"),
        _ => Reply::json(&run(7)),
    })
    .await;
    dotcom(&server).run(&repo(), 7).await.expect("a run");
    let asked = server.requests();
    assert_eq!(asked.len(), 3);
    assert!(asked.iter().all(|r| r.header("authorization").is_some()), "the same origin");

    let circle = FakeServer::start(|_, _| Reply::redirect("/circle")).await;
    assert!(matches!(dotcom(&circle).run(&repo(), 7).await, Err(Error::Answer { .. })));
    assert_eq!(circle.requests().len(), 4);
}

#[test]
fn only_a_safe_redirect_is_followed() {
    let to = |from: &str, location: &str| {
        let headers = HeaderMap::from_iter([(header::LOCATION, HeaderValue::from_str(location).expect("a header"))]);
        next(from, &headers)
    };
    let api = "https://api.github.com/repos/o/r";
    assert_eq!(to(api, "https://x.blob.example/a?sig=1").as_deref(), Some("https://x.blob.example/a?sig=1"));
    assert_eq!(to(api, "/a?b").as_deref(), Some("https://api.github.com/a?b"));
    for bad in ["http://api.github.com/a", "https://api.github.com@evil.example/", "//evil.example/a", "ftp://x/a", "a", ""] {
        assert_eq!(to(api, bad), None, "{bad}");
    }
    assert_eq!(next(api, &HeaderMap::new()), None);

    assert_eq!(origin("https://API.github.com:443/x"), origin(api));
    for other in ["http://api.github.com", "https://api.github.com:444", "https://api.github.com.evil.example", "https://github.com"] {
        assert_ne!(origin(other), origin(api), "{other}");
    }
}

#[tokio::test]
async fn a_spent_limit_says_when_it_resets() {
    let fails = async |reply: Reply| {
        let server = FakeServer::start(move |_, _| reply.clone()).await;
        dotcom(&server).run(&repo(), 7).await.expect_err("an error")
    };
    let spent = |status| Reply::status(status).with("x-ratelimit-remaining", "0").with("x-ratelimit-reset", (NOW + 1_380).to_string());
    for status in [403, 429] {
        let error = fails(spent(status)).await;
        assert_eq!(error.to_string(), "github.com allows no more requests for now; ask again at 22:36 UTC, in 23m");
        assert_eq!((error.exit(), error.code()), (6, "rate_limited"));
    }
    let pause = fails(Reply::status(403).with("retry-after", "60").with("x-ratelimit-remaining", "7").with("x-ratelimit-reset", "9")).await;
    assert_eq!(pause, Error::RateLimited { host: "github.com".into(), resets: Some((NOW + 60, NOW)) });
    let second = r#"{"message":"You have exceeded a secondary rate limit. Please wait"}"#;
    assert_eq!(fails(Reply::text(second).code(403)).await, Error::RateLimited { host: "github.com".into(), resets: None });
    let unsaid = fails(Reply::status(429)).await;
    assert_eq!(unsaid.to_string(), "github.com allows no more requests for now; it doesn't say for how long");
}

#[tokio::test]
async fn each_refusal_has_its_own_error_and_none_quotes_the_host() {
    for (reply, exit, text) in [
        (Reply::status(401), 4, "github.com refuses the token: it is wrong, expired or revoked"),
        (Reply::status(403), 4, "github.com doesn't let this token do that"),
        (
            Reply::status(403).with("x-accepted-github-permissions", "actions=read"),
            4,
            "github.com doesn't let this token do that: it needs the permission actions=read",
        ),
        (
            Reply::status(403).with("x-github-sso", "required; url=https://github.com/orgs/o/sso?x=1"),
            4,
            "github.com doesn't let this token do that: it needs to be authorized for the organization's single sign-on",
        ),
        (Reply::status(404), 5, "reading the run: not found on github.com, or this token may not see it"),
        (Reply::status(500), 3, "reading the run: github.com answered 500"),
        (Reply::text("<html>"), 3, "reading the run: github.com's answer isn't what GitHub documents"),
        (Reply::json(&json!({"id": "a string"})), 3, "reading the run: github.com's answer isn't what GitHub documents"),
        (Reply::status(302), 3, "reading the run: github.com's answer isn't what GitHub documents"),
    ] {
        let server = FakeServer::start(move |_, _| reply.clone()).await;
        let error = dotcom(&server).run(&repo(), 7).await.expect_err(text);
        assert_eq!((error.to_string().as_str(), error.exit()), (text, exit));
    }
}

#[tokio::test]
async fn a_log_that_isnt_there_says_why() {
    let fails = async |status: &'static str, log: u16| {
        let server = FakeServer::start(move |request, _| {
            let job = json!({"id": 9, "name": "j", "status": status, "conclusion": "success", "html_url": null});
            if path(request).ends_with("/logs") { Reply::status(log) } else { Reply::json(&job) }
        })
        .await;
        dotcom(&server).log(&repo(), 9).await.expect_err("no log")
    };
    let running = fails("in_progress", 404).await;
    assert_eq!((running.to_string().as_str(), running.exit()), ("the job isn't finished: github.com has its log when it is", 8));
    let gone = fails("completed", 404).await;
    assert_eq!((gone.to_string().as_str(), gone.exit()), ("reading the job's log: gone from github.com", 5));
    assert_eq!(fails("completed", 410).await, gone);

    let nothing = FakeServer::start(|_, _| Reply::status(404)).await;
    assert!(matches!(dotcom(&nothing).log(&repo(), 9).await, Err(Error::NotFound { what: "reading the job", .. })));
}

#[tokio::test]
async fn a_change_is_one_post_with_the_token() {
    let server = FakeServer::start(|_, _| Reply::status(202).with("x-ratelimit-remaining", "41").with("x-ratelimit-reset", "99")).await;
    let github = enterprise(&server);
    github.rerun(&repo(), 7, false).await.expect("rerun");
    github.rerun(&repo(), 7, true).await.expect("rerun");
    github.cancel(&repo(), 7).await.expect("cancel");
    let asked = server.requests();
    for (request, end) in asked.iter().zip(["rerun", "rerun-failed-jobs", "cancel"]) {
        assert_eq!((request.method.as_str(), &request.path), ("POST", &format!("/api/v3/repos/o/r/actions/runs/7/{end}")));
        assert_eq!(request.header("authorization"), Some(format!("Bearer {TOKEN}").as_str()));
        assert_eq!(request.header("content-length"), Some("0"));
    }
    assert_eq!((asked.len(), github.quota()), (3, Some(Quota { remaining: 41, limit: None, resets: 99 })));
}

/// Nothing is sent twice: not after a failure that leaves open what happened, and not to where a
/// redirect leads.
#[tokio::test]
async fn a_change_that_fails_says_whether_it_can_have_happened() {
    let elsewhere = FakeServer::start(|_, _| Reply::status(201)).await;
    let there = format!("http://{}/x", elsewhere.address);
    for (reply, exit, text) in [
        (
            Reply::status(502),
            3,
            "cancelling the run: github.com didn't confirm it. It may have happened: look at the run before you ask again",
        ),
        (Reply::redirect(there), 2, "the repository has another name now: use that one"),
        (Reply::redirect("/moved"), 2, "the repository has another name now: use that one"),
        (Reply::status(409), 9, "only a run as mek saw it a moment ago can do that; this one: has changed since"),
        (Reply::status(404), 5, "cancelling the run: not found on github.com, or this token may not see it"),
        (Reply::status(401), 4, "github.com refuses the token: it is wrong, expired or revoked"),
        (Reply::status(403).with("retry-after", "60"), 6, "github.com allows no more requests for now; ask again at 22:14 UTC, in 60s"),
    ] {
        let server = FakeServer::start(move |_, _| reply.clone()).await;
        let error = dotcom(&server).cancel(&repo(), 7).await.expect_err(text);
        assert_eq!((error.to_string().as_str(), error.exit(), server.requests().len()), (text, exit, 1));
    }
    assert_eq!(elsewhere.requests(), [] as [Request; 0]);

    let gone = format!("http://{}", FakeServer::start(|_, _| Reply::status(200)).await.address);
    let nobody =
        GitHub::at("github.com", gone, Token(TOKEN.into()), mek_tls::Trust::WebPki, Arc::new(Fake::at_unix(NOW))).expect("a client");
    assert!(matches!(nobody.cancel(&repo(), 7).await, Err(Error::Unsure { .. })));

    let server = FakeServer::start(|_, _| Reply::status(403).with("x-accepted-github-permissions", "actions=write")).await;
    let error = dotcom(&server).rerun(&repo(), 7, false).await.expect_err("forbidden").to_string();
    let says = "it needs the permission actions=write, or a run of the last 30 days whose workflow isn't disabled";
    assert_eq!(error, format!("github.com doesn't let this token do that: {says}"));
}

#[tokio::test]
async fn jobs_name_the_step_that_failed() {
    let server = FakeServer::start(|_, _| {
        Reply::json(&json!({"total_count": 1, "jobs": [{
            "id": 9, "name": "check", "status": "completed", "conclusion": "failure", "started_at": "2026-12-13T14:00:00Z",
            "completed_at": null, "html_url": "https://github.com/x",
            "steps": [{"name": "Build", "conclusion": "success"}, {"name": "Tests", "conclusion": "failure"}, {"name": "Post", "conclusion": null}],
        }]}))
    })
    .await;
    let jobs = enterprise(&server).jobs(&repo(), 7).await.expect("jobs");
    assert_eq!((jobs[0].state, jobs[0].failed_step.clone()), (State::Failed, Some(Text::line("Tests"))));
    assert_eq!(server.paths(), ["/api/v3/repos/o/r/actions/runs/7/jobs?per_page=100&page=1"]);
}

#[tokio::test]
async fn checks_are_those_of_the_newest_commit_with_the_old_kind_too() {
    let server = FakeServer::start(|request, _| {
        let at = format!("/repos/o/r/commits/{}", "c".repeat(40));
        match path(request) {
            "/repos/o/r/pulls/3" => Reply::json(&json!({"title": "T", "head": {"sha": "c".repeat(40)}, "base": {"ref": "release/1"}})),
            "/repos/o/r/actions/runs" => Reply::json(&json!({"workflow_runs": []})),
            "/repos/o/r/rules/branches/release%2F1" => Reply::json(&json!([{"type": "deletion"}])),
            "/repos/o/r/branches/release%2F1" => Reply::json(&json!({"protected": false})),
            p if p == format!("{at}/check-runs") => Reply::json(&json!({"check_runs": [
                {"name": "ci", "status": "completed", "conclusion": "success", "app": {"name": "GitHub Actions"},
                 "output": {"title": null}, "html_url": "https://x"},
                {"name": "slow", "status": "waiting", "conclusion": null, "app": null, "output": null, "html_url": null},
            ]})),
            p if p == format!("{at}/status") => {
                Reply::json(&json!({"state": "failure", "statuses": [{"context": "old", "state": "error", "description": "broke", "target_url": null}]}))
            }
            _ => Reply::status(500),
        }
    })
    .await;
    let found = dotcom(&server).checks(&repo(), 3).await.expect("checks");
    let seen: Vec<_> = found.checks.iter().map(|c| (c.name.as_str(), c.state)).collect();
    assert_eq!(seen, [("ci", State::Passed), ("slow", State::Blocked), ("old", State::Failed)]);
    assert_eq!(found.checks[2].title, Some(Text::line("broke")));
    assert_eq!(found.commit.as_str(), "c".repeat(40));
    assert_eq!((found.unfinished, found.missing, found.unknown), (vec![], vec![], vec![]));
    let paths = server.paths();
    let at = |part: &str| paths.iter().position(|p| p.contains(part)).expect(part);
    assert!(at(&format!("/actions/runs?head_sha={}&", "c".repeat(40))) < at("/check-runs"), "a run that ends in between has posted all");
}

/// As GitHub answers while rust-build's `ci`, which needs every other job, has no check yet.
#[tokio::test]
async fn what_is_required_or_still_runs_is_known_before_it_has_a_check() {
    let missing = async |checks: Value, rules: Reply, branch: Reply, runs: Reply| {
        let server = FakeServer::start(move |request, _| match path(request) {
            "/repos/o/r/pulls/3" => Reply::json(&json!({"title": "T", "head": {"sha": "c".repeat(40)}, "base": {"ref": "main"}})),
            "/repos/o/r/actions/runs" => runs.clone(),
            "/repos/o/r/rules/branches/main" => rules.clone(),
            "/repos/o/r/branches/main" => branch.clone(),
            p if p.ends_with("/check-runs") => Reply::json(&json!({"check_runs": checks})),
            p if p.ends_with("/status") => Reply::json(&json!({"statuses": [{"context": "old", "state": "success"}]})),
            _ => Reply::status(500),
        })
        .await;
        dotcom(&server).checks(&repo(), 3).await
    };
    let check =
        |name: &str, conclusion: &str, app: u64| json!({"name": name, "status": "completed", "conclusion": conclusion, "app": {"id": app}});
    let rules = || {
        let checks = json!([{"context": "ci", "integration_id": 15368}, {"context": "lint"}, {"context": "old", "integration_id": 1}]);
        Reply::json(&json!([{"type": "deletion"}, {"type": "required_status_checks", "parameters": {"required_status_checks": checks}}]))
    };
    let branch = |contexts: Value| {
        Reply::json(&json!({"protected": true, "protection": {"enabled": true, "required_status_checks": {"contexts": contexts}}}))
    };
    let runs = |states: &[(&str, &str, Value)]| {
        let runs = states.iter().map(|(name, status, conclusion)| {
            let mut run = run(1);
            (run["name"], run["status"], run["conclusion"]) = (json!(name), json!(status), conclusion.clone());
            run
        });
        Reply::json(&json!({"workflow_runs": runs.collect::<Vec<_>>()}))
    };
    let done = || runs(&[("CI", "completed", json!("success"))]);
    let names = |names: &[&str]| names.iter().map(|name| Text::line(name)).collect::<Vec<_>>();

    let going = runs(&[
        ("CI", "in_progress", Value::Null),
        ("Docs", "completed", json!("success")),
        ("Deploy", "waiting", Value::Null),
        ("Fork", "completed", json!("action_required")),
    ]);
    let found = missing(json!([check("lint", "success", 2)]), rules(), branch(json!(["classic", "lint"])), going).await.expect("checks");
    assert_eq!((found.unfinished, found.blocked, found.held), (names(&["CI"]), names(&["Fork"]), names(&["Deploy"])));
    assert_eq!((found.missing, found.skipped, found.unknown), (names(&["ci", "classic"]), names(&[]), vec![]));

    let all = json!([check("ci", "success", 15368), check("lint", "failure", 2)]);
    let found = missing(all, rules(), branch(json!([])), done()).await.expect("checks");
    assert_eq!((found.unfinished, found.missing), (names(&[]), names(&[])));
    let with = |ci: Value| missing(json!([ci, check("lint", "success", 2)]), rules(), branch(json!([])), done());
    let found = with(check("ci", "success", 666)).await.expect("checks");
    assert_eq!((found.missing, found.skipped), (names(&["ci"]), names(&[])), "another app's check isn't it");
    let found = with(check("ci", "skipped", 15368)).await.expect("checks");
    assert_eq!((found.missing, found.skipped), (names(&[]), names(&["ci"])));

    // An older Enterprise Server has no rulesets, and a token can lack a permission. What the other half
    // requires is required all the same.
    let lint = || json!([check("lint", "success", 2)]);
    for (rules, branch, left, what, why) in [
        (rules(), Reply::status(403), "ci", "which checks the branch's protection requires", "github.com doesn't let this token do that"),
        (
            rules(),
            Reply::json(&json!({"protected": true})),
            "ci",
            "which checks the branch's protection requires",
            "reading the branch's protection: github.com's answer isn't what GitHub documents",
        ),
        (
            Reply::status(404),
            branch(json!(["ci"])),
            "ci",
            "which checks the branch's rulesets require",
            "reading the branch's rulesets: not found on github.com, or this token may not see it",
        ),
    ] {
        let found = missing(lint(), rules, branch, done()).await.expect("checks");
        assert_eq!(found.missing, names(&[left]), "{what}");
        assert_eq!(found.unknown, [format!("{what}: {why}")]);
    }
    let found = missing(lint(), Reply::status(404), Reply::status(403), Reply::status(403)).await.expect("checks");
    assert!(found.unknown.len() == 3 && found.unknown[0].starts_with("whether a run has yet to post a check: "), "{:?}", found.unknown);

    // A rule about what has to pass that isn't a list of checks is named, not passed over.
    let workflows = json!({"type": "workflows", "parameters": {"workflows": [{"path": ".github/workflows/ci.yml", "repository_id": 1}]}});
    let rules = Reply::json(&json!([{"type": "deletion"}, workflows.clone(), workflows]));
    let found = missing(lint(), rules, branch(json!([])), done()).await.expect("checks");
    assert_eq!(found.unknown, ["whether the branch's rule `workflows` is met: it doesn't judge rules of that kind"]);
    assert!(
        missing(json!([]), Reply::status(502), branch(json!([])), done()).await.is_err(),
        "a failure that goes away is one of the question"
    );
}

/// A commit id goes into a URL, so it has to be one. And a list that mek can't read whole is an error:
/// the check it would leave out could be the red one.
#[tokio::test]
async fn an_odd_commit_or_an_endless_list_is_an_error() {
    let odd = FakeServer::start(|_, _| Reply::json(&json!({"head": {"sha": "../../x"}}))).await;
    assert!(matches!(dotcom(&odd).checks(&repo(), 3).await, Err(Error::Answer { .. })));
    assert_eq!(odd.requests().len(), 1);

    let endless = FakeServer::start(|_, _| Reply::json(&json!({"jobs": []})).with("link", "<x>; rel=\"next\"")).await;
    let error = dotcom(&endless).jobs(&repo(), 7).await.expect_err("endless");
    assert_eq!(error.to_string(), "listing the run's jobs: more than 1000, which mek doesn't read; open it in a browser");
    assert_eq!(endless.requests().len(), MAX_PAGES);
}

#[test]
fn every_word_github_has_is_a_state_and_a_new_one_isnt_green() {
    for (status, conclusion, expected, detail) in [
        ("queued", None, State::Queued, None),
        ("in_progress", None, State::Running, None),
        ("waiting", None, State::Blocked, Some("waiting")),
        ("pending", None, State::Queued, Some("pending")),
        ("completed", Some("success"), State::Passed, None),
        ("completed", Some("neutral"), State::Neutral, None),
        ("completed", Some("skipped"), State::Skipped, None),
        ("completed", Some("cancelled"), State::Cancelled, None),
        ("completed", Some("startup_failure"), State::Failed, Some("startup_failure")),
        ("completed", Some("action_required"), State::Blocked, Some("action_required")),
        ("completed", Some("stale"), State::Cancelled, Some("stale")),
        ("completed", Some("invented"), State::Unknown, Some("invented")),
        ("completed", None, State::Unknown, Some("completed")),
        ("in_progress", Some("success"), State::Running, None),
    ] {
        assert_eq!(state(status, conclusion), (expected, detail.map(Text::line)), "{status} {conclusion:?}");
    }
}

fn stack_pull(number: u64, head: &str, base: &str, owner: &str) -> Value {
    json!({
        "number": number, "title": format!("layer {number}"), "state": "open",
        "head": {"sha": format!("{number}").repeat(40), "ref": head, "repo": {"full_name": format!("{owner}/r")}},
        "base": {"ref": base, "repo": {"full_name": "o/r", "default_branch": "main"}},
    })
}

/// #3 on #2's branch, on #1's, on main; a fork's pull request on the same branch name is no layer.
fn stacked(request: &Request, _: &str) -> Reply {
    let found = match (path(request), query(request, "head").as_deref(), query(request, "base").as_deref()) {
        ("/api/v3/repos/o/r/pulls/1", ..) => stack_pull(1, "one", "main", "o"),
        ("/api/v3/repos/o/r/pulls/2", ..) => stack_pull(2, "two", "one", "o"),
        ("/api/v3/repos/o/r/pulls/3", ..) => {
            let mut three = stack_pull(3, "three", "two", "o");
            three["mergeable_state"] = json!("dirty");
            three
        }
        ("/api/v3/repos/o/r/pulls", Some("o%3Aone"), _) => json!([stack_pull(1, "one", "main", "o"), stack_pull(9, "one", "main", "fork")]),
        ("/api/v3/repos/o/r/pulls", _, Some("two")) => json!([stack_pull(3, "three", "two", "o")]),
        ("/api/v3/repos/o/r/pulls", _, Some("three")) => json!([]),
        (p, ..) if p.starts_with("/api/v3/repos/o/r/compare/") => json!({"status": if p.contains("333") { "diverged" } else { "ahead" }}),
        _ => return Reply::status(404),
    };
    Reply::json(&found)
}

#[tokio::test]
async fn a_stack_is_found_down_to_the_default_branch_and_up_while_one_is_on_top() {
    let server = FakeServer::start(stacked).await;
    let stack = enterprise(&server).stack(&repo(), 2).await.expect("a stack");
    let layers: Vec<(u64, &str, bool, bool)> =
        stack.layers.iter().map(|l| (l.number, l.base.as_str(), l.on_below, l.stuck.is_some())).collect();
    assert_eq!(layers, [(1, "main", true, false), (2, "one", true, false), (3, "two", false, true)]);
    assert_eq!((stack.into.as_str(), stack.forks_above), ("main", false));
    let compared = format!("/api/v3/repos/o/r/compare/{}...{}", "2".repeat(40), "3".repeat(40));
    assert!(server.paths().contains(&compared), "{:?}", server.paths());
}

/// main asks for a review, which GitHub doesn't say of a layer on another branch.
#[tokio::test]
async fn an_upper_layer_without_the_review_main_requires_is_held() {
    for (state, held) in [("APPROVED", false), ("COMMENTED", true)] {
        let server = FakeServer::start(move |request, body| match path(request) {
            "/api/v3/repos/o/r/rules/branches/main" => {
                Reply::json(&json!([{"type": "pull_request", "parameters": {"required_approving_review_count": 1}}]))
            }
            "/api/v3/repos/o/r/pulls/2/reviews" => {
                Reply::json(&json!([{"user": {"login": "ana"}, "author_association": "MEMBER", "state": state}]))
            }
            p if p.ends_with("/reviews") => Reply::json(&json!([])),
            _ => stacked(request, body),
        })
        .await;
        let stack = enterprise(&server).stack(&repo(), 2).await.expect("a stack");
        assert_eq!(stack.layers[1].stuck.is_some(), held, "{state}");
        assert!(stack.layers[0].stuck.is_none(), "GitHub says it of the bottom one itself");
    }
}

#[tokio::test]
async fn a_layer_is_ready_only_as_judged_and_when_github_says_so() {
    for (state, into, head, expected) in [
        ("clean", "main", "1", Some(Ready::Yes)),
        ("unknown", "main", "1", Some(Ready::Wait)),
        ("blocked", "main", "1", None),
        ("clean", "release", "1", None),
        ("clean", "main", "2", None),
    ] {
        let mut pull = stack_pull(1, "one", "main", "o");
        pull["mergeable_state"] = json!(state);
        let server = FakeServer::start(move |_, _| Reply::json(&pull)).await;
        let ready = enterprise(&server).ready(&repo(), 1, &head.repeat(40), into).await.expect("an answer");
        assert!(expected.map_or(matches!(ready, Ready::No(_)), |e| e == ready), "{state} {into} {head}: {ready:?}");
    }
}

#[tokio::test]
async fn a_merge_github_says_it_didnt_make_is_an_error() {
    let server = FakeServer::start(|_, _| Reply::json(&json!({"merged": false, "sha": "c".repeat(40)}))).await;
    let error = enterprise(&server).land(&repo(), 2, &"a".repeat(40), None).await.expect_err("not merged");
    assert_eq!(error.code(), "bad_answer");
    let refused = FakeServer::start(|_, _| Reply::status(409)).await;
    let error = enterprise(&refused).land(&repo(), 2, &"a".repeat(40), None).await.expect_err("moved");
    assert!(matches!(error, Error::Status { status: 409, .. }), "{error:?}");
}

#[tokio::test]
async fn landing_is_a_squash_of_the_judged_head_and_a_move_is_a_patch() {
    let merged = json!({"merged": true, "sha": "c".repeat(40)});
    let server = FakeServer::start(move |r, _| if r.method == "PUT" { Reply::json(&merged) } else { Reply::json(&json!({})) }).await;
    let github = enterprise(&server);
    github.retarget(&repo(), 2, "main").await.expect("moved");
    assert_eq!(github.land(&repo(), 2, &"a".repeat(40), None).await.expect("landed").as_str(), "c".repeat(40));
    let asked: Vec<(String, String)> = server.requests().into_iter().map(|r| (r.method, r.path)).collect();
    let want = [("PATCH", "/api/v3/repos/o/r/pulls/2"), ("PUT", "/api/v3/repos/o/r/pulls/2/merge")];
    assert_eq!(asked, want.map(|(m, p)| (m.to_owned(), p.to_owned())));
    let sent: Value = serde_json::from_slice(&server.requests()[1].body).expect("json");
    assert_eq!(sent, json!({"merge_method": "squash", "sha": "a".repeat(40)}), "the top layer keeps GitHub's own message");
}

#[tokio::test]
async fn a_lower_layer_names_the_next_in_its_commit() {
    let merged = json!({"merged": true, "sha": "c".repeat(40)});
    let pull = json!({"number": 2, "body": "Why it changes.\n"});
    let server = FakeServer::start(move |r, _| if r.method == "PUT" { Reply::json(&merged) } else { Reply::json(&pull) }).await;
    enterprise(&server).land(&repo(), 2, &"a".repeat(40), Some(3)).await.expect("landed");
    let asked = server.requests();
    assert_eq!((asked[0].method.as_str(), asked[0].path.as_str()), ("GET", "/api/v3/repos/o/r/pulls/2"));
    let sent: Value = serde_json::from_slice(&asked[1].body).expect("json");
    assert_eq!(sent["commit_message"], "Why it changes.\n\nMek-Lands-Next: #3\nskip-checks: true");
    assert!(sent.get("commit_title").is_none(), "the title stays GitHub's");
    let empty = FakeServer::start(|r, _| {
        if r.method == "PUT" { Reply::json(&json!({"merged": true, "sha": "c".repeat(40)})) } else { Reply::json(&json!({"body": null})) }
    })
    .await;
    enterprise(&empty).land(&repo(), 2, &"a".repeat(40), Some(3)).await.expect("landed");
    let sent: Value = serde_json::from_slice(&empty.requests()[1].body).expect("json");
    assert_eq!(sent["commit_message"], "Mek-Lands-Next: #3\nskip-checks: true");
}
