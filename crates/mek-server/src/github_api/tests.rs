use super::*;
use crate::checks::ChecksApi;
use crate::settings::ApiTokens;
use crate::{Config, router};
use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::response::IntoResponse;
use mek_core::clock::Fake;
use mek_github::fake::{FakeGithub, sha};
use mek_runs::MemStore;
use serde_json::json;
use std::sync::Arc;
use tower::ServiceExt;

const NOW: u64 = 1_800_000_000;
const READER: &str = "reader-reader-reader-reader-reader-1";
const AGENT: &str = "agent-agent-agent-agent-agent-agent-1";
const STRANGER: &str = "other-other-other-other-other-other-1";
const BASE: &str = "/repos/octo/repo";

struct Served {
    app: Router,
    github: Arc<FakeGithub>,
}

/// Pull request 1, and a server with a token of each kind.
fn served(with_tokens: bool, with_app: bool) -> Served {
    let clock = Arc::new(Fake::at_unix(NOW));
    let pem = mek_testkit::rsa_key();
    let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
    github.pull(1, &sha(1), &sha(100), &sha(99));
    github.about(1, json!({"title": "A title", "auto_merge": {"merge_method": "squash", "commit_message": "hidden"}}));
    let (receiver, _) =
        mek_github::start(FakeGithub::settings(&pem, "https://api.github.com"), github.clone(), clock.clone(), mek_client::TokioSleeper);
    let tokens = format!(
        "user:bob octo read {READER}\nagent:scout@bob octo settings:write+checks:read+agents:write {AGENT}\nuser:eve other admin {STRANGER}"
    );
    let tokens = ApiTokens::parse(&tokens).expect("tokens");
    let checks = with_tokens.then(|| ChecksApi::new(tokens, Arc::new(MemStore::with_clock(clock))));
    let config = Config { checks, github: with_app.then_some(receiver), request_timeout: Duration::from_secs(600), ..Config::default() };
    Served { app: router(AppState::new(config)), github }
}

struct Got {
    status: u16,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl Got {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or_default()
    }
}

impl Served {
    async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Got {
        let mut request = Request::builder().method(method).uri(path).header("host", "mek.example");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = self.app.clone().oneshot(request.body(Body::empty()).expect("request")).await.expect("response");
        let (status, headers) = (response.status().as_u16(), response.headers().clone());
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body").to_vec();
        Got { status, headers, bytes }
    }

    async fn get(&self, path: &str, token: &str) -> Got {
        self.send("GET", path, &[("authorization", &format!("token {token}"))]).await
    }

    async fn read(&self, path: &str) -> Value {
        let got = self.get(path, READER).await;
        assert_eq!(got.status, 200, "{path}: {}", String::from_utf8_lossy(&got.bytes));
        assert_eq!(got.headers.get("cache-control").map(HeaderValue::as_bytes), Some(&b"no-store"[..]), "{path}");
        got.json()
    }
}

fn paths() -> Vec<String> {
    let tails = [
        "",
        "/pulls",
        "/pulls/1",
        "/pulls/1/files",
        "/pulls/1/commits",
        "/pulls/1/reviews",
        "/pulls/1/comments",
        "/commits/main",
        "/commits/main/pulls",
        "/branches/main",
        "/branches/work/a",
        "/compare/main...work",
        "/git/trees/main?recursive=1",
        "/contents",
        "/contents/",
        "/contents/src/lib.rs",
    ];
    tails.iter().map(|tail| format!("{BASE}{tail}")).collect()
}

#[tokio::test]
async fn only_a_person_of_the_tenant_reads_and_a_refusal_costs_github_nothing() {
    let served = served(true, true);
    let bearer = |token: &str| format!("Bearer {token}");
    for path in paths() {
        // The same repository, and one mek doesn't have: a refusal is the same for both.
        let absent = path.replace("octo/repo", "octo/absent");
        for path in [&path, &absent] {
            let none = served.send("GET", path, &[]).await;
            let wrong = served.get(path, "wrong").await;
            assert_eq!((none.status, wrong.status), (401, 401), "{path}");
            let agent = served.get(path, AGENT).await;
            assert_eq!((agent.status, agent.json()["message"].as_str()), (403, Some("Resource not accessible by this token")), "{path}");
            // A person's token in an agent's hands is an agent's.
            let acting = served.send("GET", path, &[("authorization", &bearer(READER)), (crate::settings::ACTING_AS, "agent")]).await;
            assert_eq!((acting.status, &acting.bytes), (403, &agent.bytes), "{path}");
            let stranger = served.get(path, STRANGER).await;
            assert_eq!((stranger.status, stranger.json()["message"].as_str()), (404, Some("Not Found")), "{path}");
        }
        let missing = served.get(&absent, READER).await;
        assert_eq!((missing.status, missing.json()["message"].as_str()), (404, Some("Not Found")), "{absent}");
    }
    assert_eq!(served.github.requests(), 0);
}

#[tokio::test]
async fn without_tokens_or_the_app_the_shapes_stay_unserved() {
    for served in [served(false, true), served(true, false)] {
        for path in paths() {
            let got = served.get(&path, READER).await;
            assert_eq!((got.status, got.json()["error"]["code"].as_str()), (501, Some("not_implemented")), "{path}");
        }
        assert_eq!(served.github.requests(), 0);
    }
}

#[tokio::test]
async fn what_isnt_served_is_a_501_and_what_cant_be_a_404() {
    let served = served(true, true);
    let token = format!("token {READER}");
    let unserved = [
        ("POST", "/pulls"),
        ("PATCH", "/pulls/1"),
        ("PUT", "/pulls/1/merge"),
        ("GET", "/pulls/1/requested_reviewers"),
        ("GET", "/pulls/1/ccr/review_threads"),
        ("GET", "/pulls/comments"),
        ("GET", "/pulls/comments/5"),
        ("PUT", "/contents/a"),
        ("DELETE", "/contents/a"),
        ("DELETE", ""),
        ("GET", "/branches/main/protection"),
        ("GET", "/branches/main/protection/required_status_checks"),
        ("GET", "/commits"),
        ("GET", "/commits/main/statuses"),
        ("GET", "/issues/1"),
        ("GET", "/rules/branches/main"),
    ];
    for (method, tail) in unserved {
        let got = served.send(method, &format!("{BASE}{tail}"), &[("authorization", &token)]).await;
        assert_eq!((got.status, got.json()["error"]["code"].as_str()), (501, Some("not_implemented")), "{method} {tail}");
    }
    for accept in ["application/vnd.github.diff", "application/vnd.github.v3.patch", "application/vnd.github.raw+json"] {
        let got = served.send("GET", &format!("{BASE}/pulls/1"), &[("authorization", &token), ("accept", accept)]).await;
        assert_eq!(got.status, 501, "{accept}");
    }
    let odd = [
        "/pulls/0",
        "/pulls/+1",
        "/pulls/x/files",
        "/contents/../../other/contents/a",
        "/contents/%2E%2E/%2E%2E/other",
        "/contents/a%2F..%2F..%2Fb",
        "/commits/%2E%2E%2Fpulls",
        "/commits/other:main",
        "/branches/..%2F..%2Fother",
        "/compare/main",
        "/compare/main...other:main",
        "/git/trees/--all",
    ];
    for tail in odd {
        assert_eq!(served.get(&format!("{BASE}{tail}"), READER).await.status, 404, "{tail}");
    }
    assert_eq!(served.get(&format!("{BASE}/pulls?head=a%0Ab"), READER).await.status, 422);
    assert_eq!(served.github.requests(), 0);
    assert_eq!(served.get(&format!("{BASE}/pulls/77"), READER).await.status, 404);
}

#[tokio::test]
async fn a_person_reads_githubs_shapes_without_what_mek_keeps_to_itself() {
    let served = served(true, true);
    let github = &served.github;
    github.says("", json!({"full_name": "octo/repo", "default_branch": "trunk", "temp_clone_token": "hidden"}));
    github.says("/commits/work%2Fa", json!({"sha": sha(7), "commit": {"message": "m", "author": {"name": "A", "email": "hidden"}}}));
    github.says("/commits/main/pulls", json!([{"number": 1, "state": "open"}]));
    github.says("/branches/work%2Fa", json!({"name": "work/a", "protected": true, "commit": {"sha": sha(7)}, "protection_url": "hidden"}));
    github.says("/compare/main...work%2Fa", json!({"status": "ahead", "ahead_by": 1, "commits": [{"sha": sha(7)}], "files": []}));
    github.says("/git/trees/main?recursive=1", json!({"sha": sha(8), "truncated": false, "tree": [{"path": "a", "url": "hidden"}]}));
    github.says("/contents/", json!([{"type": "file", "name": "a b", "download_url": "https://x/?token=hidden"}]));
    github.reviewed(1, json!({"id": 1, "state": "APPROVED", "commit_id": sha(1)}));
    github.reviewed(1, json!({"id": 2, "state": "PENDING", "body": "hidden"}));

    let pull = served.read(&format!("{BASE}/pulls/1")).await;
    assert_eq!((pull["number"].as_u64(), pull["title"].as_str(), pull["head"]["sha"].as_str()), (Some(1), Some("A title"), Some(&*sha(1))));
    assert_eq!(pull["auto_merge"], json!({"merge_method": "squash"}));
    let expected = [
        ("", "default_branch", json!("trunk")),
        ("/commits/work%2Fa", "sha", json!(sha(7))),
        ("/branches/work/a", "protected", json!(true)),
        ("/branches/work%2Fa", "name", json!("work/a")),
        ("/compare/main...work/a", "ahead_by", json!(1)),
        ("/git/trees/main?recursive=1", "tree", json!([{"path": "a"}])),
    ];
    for (tail, field, value) in expected {
        let body = served.read(&format!("{BASE}{tail}")).await;
        assert_eq!(body[field], value, "{tail}");
        assert!(!body.to_string().contains("hidden"), "{tail}: {body}");
    }
    assert_eq!(served.read(&format!("{BASE}/commits/main/pulls")).await, json!([{"number": 1, "state": "open"}]));
    assert_eq!(served.read(&format!("{BASE}/contents")).await, json!([{"type": "file", "name": "a b"}]));
    let reviews = served.read(&format!("{BASE}/pulls/1/reviews?per_page=100&page=1")).await;
    assert_eq!(reviews, json!([{"id": 1, "state": "APPROVED", "commit_id": sha(1)}]));
}

#[tokio::test]
async fn a_file_is_sent_raw_when_asked() {
    let served = served(true, true);
    served.github.says("/contents/a%20b?ref=main", json!({"type": "file", "encoding": "base64", "content": "PGI+\naGk=\n"}));
    served.github.says("/contents/big", json!({"type": "file", "encoding": "none", "content": ""}));
    let token = format!("token {READER}");
    let raw = [("authorization", token.as_str()), ("accept", "application/vnd.github.raw")];
    let got = served.send("GET", &format!("{BASE}/contents/a%20b?ref=main"), &raw).await;
    assert_eq!((got.status, got.bytes.as_slice()), (200, &b"<b>hi"[..]));
    assert_eq!(got.headers["content-type"], "application/vnd.github.raw; charset=utf-8");
    assert_eq!(got.headers["x-content-type-options"], "nosniff");
    assert_eq!(served.send("GET", &format!("{BASE}/contents/big"), &raw).await.status, 501);
    assert_eq!(served.read(&format!("{BASE}/contents/big")).await["encoding"], "none");
}

#[tokio::test]
async fn a_full_page_links_to_the_next() {
    let served = served(true, true);
    for number in 0..3 {
        served.github.commented_on_diff(1, json!({"id": number}));
    }
    let first = served.get(&format!("{BASE}/pulls/1/comments?per_page=2&page=1"), READER).await;
    assert_eq!(first.json(), json!([{"id": 0}, {"id": 1}]));
    let next = format!("https://mek.example{BASE}/pulls/1/comments?per_page=2&page=2");
    assert_eq!(first.headers["link"].to_str().ok(), Some(format!("<{next}>; rel=\"next\"").as_str()));
    let last = served.get(next.trim_start_matches("https://mek.example"), READER).await;
    assert_eq!((last.json(), last.headers.get("link")), (json!([{"id": 2}]), None));
}

#[tokio::test]
async fn a_low_budget_is_kept_for_runs() {
    let served = served(true, true);
    served.github.remaining(10, NOW + 600);
    assert_eq!(served.get(&format!("{BASE}/pulls/1"), READER).await.status, 200, "the answer that says so");
    let asked = served.github.requests();
    let held = served.get(&format!("{BASE}/pulls/1"), READER).await;
    assert_eq!((held.status, held.headers["retry-after"].to_str().ok()), (503, Some("600")));
    assert_eq!(served.github.requests(), asked);
}

#[test]
fn a_link_names_only_a_host_and_https_but_on_this_machine() {
    let link = |host: &str, uri: &str| {
        let headers = HeaderMap::from_iter([(header::HOST, HeaderValue::from_str(host).expect("a header"))]);
        let response = linked(StatusCode::OK.into_response(), &uri.parse().expect("a URI"), &headers, true);
        response.headers().get(header::LINK).map(|l| l.to_str().expect("text").to_owned())
    };
    assert_eq!(link("localhost:8080", "/a?page=4&b=c").as_deref(), Some("<http://localhost:8080/a?b=c&page=5>; rel=\"next\""));
    assert_eq!(link("[::1]", "/a").as_deref(), Some("<http://[::1]/a?page=2>; rel=\"next\""));
    assert_eq!(link("localhost.example", "/a").as_deref(), Some("<https://localhost.example/a?page=2>; rel=\"next\""));
    assert_eq!(link("x>; rel=\"next\"", "/a"), None);
}
