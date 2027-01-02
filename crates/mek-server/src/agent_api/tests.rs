use super::*;
use crate::state::Config;
use axum::body::Body;
use mek_agents::{MemStore, NewClaim, Page};
use mek_core::cache::BoxFut;
use mek_core::clock::Fake;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tower::ServiceExt;

const FIXER: &str = "agents-fixer-token-11111111111111111111111111";
const SCOUT: &str = "agents-scout-token-22222222222222222222222222";
const SETTINGS: &str = "agents-settings-token-33333333333333333333333";
const WES: &str = "agents-wes-token-4444444444444444444444444444";
const MAYA: &str = "agents-maya-token-555555555555555555555555555";
const RITA: &str = "agents-rita-token-666666666666666666666666666";
const EVE: &str = "agents-eve-token-7777777777777777777777777777";

const AT: &str = "/api/repos/acme/widgets/agents";

/// [`MemStore`], counting what reaches it.
#[derive(Default)]
struct Counted {
    store: MemStore,
    asked: AtomicUsize,
}

impl Counted {
    fn inner(&self) -> &MemStore {
        self.asked.fetch_add(1, Ordering::SeqCst);
        &self.store
    }
}

impl Store for Counted {
    fn take<'a>(&'a self, claim: &'a NewClaim) -> BoxFut<'a, Result<Claim, StoreError>> {
        self.inner().take(claim)
    }
    fn renew<'a>(
        &'a self,
        scope: &'a Scope,
        subject: &'a Subject,
        id: u64,
        by: &'a By,
        now_ms: u64,
        until_ms: u64,
    ) -> BoxFut<'a, Result<Claim, StoreError>> {
        self.inner().renew(scope, subject, id, by, now_ms, until_ms)
    }
    fn release<'a>(
        &'a self,
        scope: &'a Scope,
        subject: &'a Subject,
        id: u64,
        by: &'a By,
        any: bool,
        now_ms: u64,
    ) -> BoxFut<'a, Result<Claim, StoreError>> {
        self.inner().release(scope, subject, id, by, any, now_ms)
    }
    fn claims<'a>(&'a self, scope: &'a Scope, now_ms: u64) -> BoxFut<'a, Result<Vec<Claim>, StoreError>> {
        self.inner().claims(scope, now_ms)
    }
    fn record<'a>(&'a self, event: &'a NewEvent) -> BoxFut<'a, Result<Event, StoreError>> {
        self.inner().record(event)
    }
    fn events<'a>(&'a self, scope: &'a Scope, ask: &'a Ask) -> BoxFut<'a, Result<Page, StoreError>> {
        self.inner().events(scope, ask)
    }
}

struct App {
    router: Router,
    clock: Fake,
    store: Arc<Counted>,
}

fn app() -> App {
    let tokens = ApiTokens::parse(&format!(
        "agent:fixer@wes acme agents:write {FIXER}\nagent:scout@wes acme agents:read {SCOUT}\n\
         agent:tuner@wes acme settings:write+checks:read {SETTINGS}\nuser:wes acme write {WES}\nuser:maya acme maintain {MAYA}\n\
         user:rita acme read {RITA}\nuser:eve other admin {EVE}"
    ))
    .expect("tokens");
    let clock = Fake::at_unix(1_000);
    let store = Arc::new(Counted::default());
    let api = AgentsApi::new(tokens, store.clone(), Arc::new(clock.clone())).for_repositories(["Acme/Widgets", "other/widgets"]);
    let state = AppState::new(Config { agents: Some(api), clock: Arc::new(clock.clone()), ..Config::default() });
    App { router: crate::router(state), clock, store }
}

impl App {
    async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, JsonValue) {
        let mut request = axum::http::Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let answer = self.router.clone().oneshot(request.body(Body::from(body.to_owned())).expect("request")).await.expect("response");
        let status = answer.status().as_u16();
        let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX).await.expect("body");
        (status, serde_json::from_slice(&bytes).unwrap_or(JsonValue::Null))
    }

    async fn call(&self, method: &str, path: &str, token: &str, body: &str) -> (u16, JsonValue) {
        self.send(method, &format!("{AT}/{path}"), &[("authorization", &format!("Bearer {token}"))], body).await
    }

    fn asked(&self) -> usize {
        self.store.asked.load(Ordering::SeqCst)
    }
}

fn commit() -> String {
    "a1".repeat(20)
}

fn verdict_body() -> String {
    json!({ "commit": commit(), "name": "repro", "conclusion": "fail", "summary": "still red" }).to_string()
}

fn review_body() -> String {
    let finding = json!({ "path": "src/lib.rs", "line": 3, "blocking": true, "text": "off by one" });
    json!({ "pull": 12, "commit": commit(), "decision": "block", "summary": "no", "findings": [finding] }).to_string()
}

fn routes() -> [(&'static str, &'static str, String, bool); 6] {
    [
        ("GET", "events", String::new(), false),
        ("GET", "claims", String::new(), false),
        ("PUT", "claims/red-main", "{}".into(), true),
        ("DELETE", "claims/red-main?claim=1", String::new(), true),
        ("POST", "verdicts", verdict_body(), true),
        ("POST", "reviews", review_body(), true),
    ]
}

#[tokio::test]
async fn no_route_answers_without_a_token_that_may() {
    let app = app();
    for (method, path, body, posts) in routes() {
        let path = &format!("{AT}/{path}");
        for headers in [vec![], vec![("authorization", "Bearer wrong")], vec![("authorization", FIXER)]] {
            assert_eq!(app.send(method, path, &headers, &body).await.0, 401, "{method} {path}");
        }
        for (token, reads) in [(SETTINGS, false), (EVE, false), (SCOUT, true), (RITA, true)] {
            let refused = posts || !reads;
            let bearer = format!("Bearer {token}");
            let (status, answer) = app.send(method, path, &[("authorization", &bearer)], &body).await;
            assert_eq!(status == 403, refused, "{method} {path}: {answer}");
        }
        // A repository of the tenant that mek doesn't serve, and one of another tenant that it does.
        for other in ["/api/repos/acme/gadgets/agents", "/api/repos/other/widgets/agents"] {
            let bearer = format!("Bearer {MAYA}");
            assert_eq!(app.send(method, &path.replace(AT, other), &[("authorization", &bearer)], &body).await.0, 403, "{method} {other}");
        }
    }
    assert_eq!(app.asked(), 4, "what was refused never reached the store");

    let off = crate::router(AppState::new(Config::default()));
    for (method, path, body, _) in routes() {
        let request =
            axum::http::Request::builder().method(method).uri(format!("{AT}/{path}")).header("authorization", format!("Bearer {FIXER}"));
        let answer = off.clone().oneshot(request.body(Body::from(body)).expect("request")).await.expect("response");
        assert_eq!(answer.status(), StatusCode::NOT_FOUND, "{method} {path} without MEK_API_TOKENS");
    }
}

#[tokio::test]
async fn one_fixer_at_a_time() {
    let app = app();
    let (status, taken) = app.call("PUT", "claims/red-main", FIXER, r#"{"minutes":10,"note":"bisecting"}"#).await;
    let by = json!({ "agent": "fixer", "user": "wes", "grant": "agents:write" });
    let claim = json!({ "id": 1, "subject": "red-main", "note": "bisecting", "by": by, "at_ms": 1_000_000, "until_ms": 1_600_000 });
    assert_eq!((status, &taken), (201, &claim));
    for token in [FIXER, WES] {
        let (status, held) = app.call("PUT", "claims/red-main", token, "{}").await;
        assert_eq!((status, &held["error"]["code"], &held["claim"]), (409, &json!("held"), &claim));
    }

    app.clock.advance(Duration::from_mins(9));
    assert_eq!(app.call("PUT", "claims/red-main", WES, r#"{"minutes":10,"claim":1}"#).await.0, 403, "only the holder renews");
    let (status, renewed) = app.call("PUT", "claims/red-main", FIXER, r#"{"minutes":10,"claim":1}"#).await;
    assert_eq!((status, renewed["until_ms"].as_u64()), (200, Some(2_140_000)));
    app.clock.advance(Duration::from_mins(9));
    assert_eq!(app.call("GET", "claims", SCOUT, "").await.1["claims"], json!([renewed]));
    app.clock.advance(Duration::from_mins(1));
    assert_eq!(app.call("GET", "claims", SCOUT, "").await.1["claims"], json!([]), "it lapsed by itself");
    let (status, over) = app.call("PUT", "claims/red-main", FIXER, r#"{"claim":1}"#).await;
    assert_eq!((status, &over["error"]["code"]), (409, &json!("over")));

    // The person ends their agent's claim, a maintainer anyone's, an agent only its own.
    assert_eq!(app.call("PUT", "claims/red-main", FIXER, "{}").await.1["id"], 2);
    assert_eq!(app.call("DELETE", "claims/red-main?claim=1", WES, "").await.0, 409, "not the one held");
    assert_eq!(app.call("DELETE", "claims/red-main?claim=2", WES, "").await.0, 204);
    assert_eq!(app.call("PUT", "claims/red-main", WES, "{}").await.1["id"], 4);
    assert_eq!(app.call("DELETE", "claims/red-main?claim=4", FIXER, "").await.0, 403);
    assert_eq!(app.call("DELETE", "claims/red-main?claim=4", MAYA, "").await.0, 204);
}

/// GitHub's issue is one claim by either name, and is read as `gh-N`.
#[tokio::test]
async fn githubs_issue_has_one_holder_by_either_name() {
    let app = app();
    let (status, taken) = app.call("PUT", "claims/issue-42", FIXER, "{}").await;
    assert_eq!((status, taken["subject"].as_str()), (201, Some("gh-42")));
    let (status, held) = app.call("PUT", "claims/gh-42", WES, "{}").await;
    assert_eq!((status, held["claim"]["subject"].as_str()), (409, Some("gh-42")));
    assert!(held["error"]["message"].as_str().is_some_and(|said| said.contains("`gh-42`")), "{held}");
    for about in ["gh-42", "issue-42"] {
        let (_, log) = app.call("GET", &format!("events?about={about}"), SCOUT, "").await;
        assert_eq!(log["events"][0]["about"], "gh-42", "{about}: {log}");
    }
    assert_eq!(app.call("DELETE", "claims/gh-42?claim=1", FIXER, "").await.0, 204);
}

/// Who acted is the token's holder; an agent with its person's token is their agent, and may no more than they do.
#[tokio::test]
async fn what_is_posted_is_read_back_with_who_said_it() {
    let app = app();
    assert_eq!(app.call("POST", "verdicts", FIXER, &verdict_body()).await.0, 201);
    let acting = |token: &str| [("authorization", format!("Bearer {token}")), (ACTING_AS, "agent".to_owned())];
    for (token, status) in [(WES, 201), (RITA, 403)] {
        let headers = acting(token);
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        assert_eq!(app.send("POST", &format!("{AT}/reviews"), &headers, &review_body()).await.0, status);
    }
    // A maintainer's agent ends nobody else's claim.
    assert_eq!(app.call("PUT", "claims/issue-1", FIXER, "{}").await.1["id"], 3);
    let headers = acting(MAYA);
    let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
    assert_eq!(app.send("DELETE", &format!("{AT}/claims/issue-1?claim=3"), &headers, "").await.0, 403);

    let (status, log) = app.call("GET", "events?limit=2", SCOUT, "").await;
    assert_eq!((status, log["next"].as_u64()), (200, Some(2)));
    assert_eq!(
        log["events"][0],
        json!({
            "id": 1, "at_ms": 1_000_000, "kind": "verdict", "about": commit(),
            "by": { "agent": "fixer", "user": "wes", "grant": "agents:write" },
            "detail": { "name": "repro", "conclusion": "fail", "summary": "still red" },
        })
    );
    assert_eq!(log["events"][1]["by"], json!({ "agent": "mek", "user": "wes", "grant": "write" }));
    let (_, rest) = app.call("GET", "events?after=2", SCOUT, "").await;
    assert_eq!((rest["events"][0]["kind"].as_str(), rest["next"].as_u64()), (Some("claim.taken"), Some(3)));
    let (_, reviews) = app.call("GET", "events?kind=review&about=pull-12", SCOUT, "").await;
    assert_eq!(reviews["events"][0]["detail"]["findings"][0]["text"], "off by one");
}

/// An agent that asks again and again keeps no database awake, and is told of what is posted at once.
#[tokio::test]
async fn asking_again_with_nothing_new_reaches_no_store() {
    let app = app();
    app.call("POST", "verdicts", FIXER, &verdict_body()).await;
    let news = async || app.call("GET", "events?after=1", SCOUT, "").await.1;
    for _ in 0..3 {
        assert_eq!(news().await["events"], json!([]));
    }
    assert_eq!(app.asked(), 4, "just started: another mek may still be writing");
    app.clock.advance(heads::SETTLE);
    for _ in 0..3 {
        assert_eq!((news().await["events"].clone(), news().await["next"].as_u64()), (json!([]), Some(1)));
    }
    assert_eq!(app.asked(), 5);
    app.call("POST", "verdicts", FIXER, &verdict_body()).await;
    assert_eq!(news().await["events"][0]["id"], 2);
}

#[tokio::test]
async fn bad_input_is_refused_and_nothing_kept() {
    let app = app();
    let large = " ".repeat(MAX_BODY.saturating_add(1));
    // In pieces, so that no one place in this file reads as a key.
    let secret =
        ["-----BEGIN RSA ", "PRIVATE KEY-----\n", &"MIIEpAIBAAKCAQEA7bq9".repeat(8), "\n-----END RSA ", "PRIVATE KEY-----"].concat();
    let token = ["do", "p_v1_", &"3f9a1c7e5b2d8046".repeat(4)].concat();
    let verdict = |name: &str, conclusion: &str, summary: &str| {
        json!({ "commit": commit(), "name": name, "conclusion": conclusion, "summary": summary }).to_string()
    };
    let ship = json!({ "pull": 1, "commit": commit(), "decision": "ship", "findings": [{ "path": "a", "blocking": true, "text": "b" }] });
    for (method, path, body, expected) in [
        ("PUT", "claims/Red", "{}".to_owned(), 400),
        ("PUT", "claims/a", r#"{"minutes":0}"#.into(), 400),
        ("PUT", "claims/a", r#"{"minutes":241}"#.into(), 400),
        ("PUT", "claims/a", r#"{"by":"someone"}"#.into(), 400),
        ("PUT", "claims/a", r#"{"claim":1,"note":"x"}"#.into(), 400),
        ("PUT", "claims/a", json!({ "note": secret }).to_string(), 422),
        ("PUT", &format!("claims/{token}"), "{}".into(), 422),
        ("DELETE", "claims/a", String::new(), 400),
        ("DELETE", "claims/a?claim=x", String::new(), 400),
        ("POST", "verdicts", large, 413),
        ("POST", "verdicts", "{}".into(), 400),
        ("POST", "verdicts", verdict("x", "green", ""), 400),
        ("POST", "verdicts", verdict(" ", "pass", ""), 400),
        ("POST", "verdicts", verdict("x", "pass", &secret), 422),
        ("POST", "reviews", ship.to_string(), 400),
        ("GET", "events?after=-1", String::new(), 400),
        ("GET", "events?after=9223372036854775808", String::new(), 400),
        ("GET", "events?limit=101", String::new(), 400),
        ("GET", "events?kind=push", String::new(), 400),
        ("GET", "events?after=1&after=2", String::new(), 400),
        ("GET", "events?wait=1", String::new(), 400),
    ] {
        let (status, answer) = app.call(method, path, FIXER, &body).await;
        assert_eq!(status, expected, "{method} {path}: {answer}");
        assert!(!answer.to_string().contains("MIIEpAIBAAKCAQEA") && !answer.to_string().contains(&token), "{path} repeats a secret");
    }
    assert_eq!(app.asked(), 0);
}
