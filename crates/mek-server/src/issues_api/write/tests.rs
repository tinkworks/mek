use crate::access::tests::token;
use crate::act::tests::{ORIGIN, Served, config, own_page, send, signed_in};
use crate::issues_api::IssuesApi;
use crate::{AppState, router};
use axum::http::StatusCode;
use mek_core::clock::Fake;
use mek_github::fake::{FakeGithub, REPOSITORY, USER};
use mek_issues::{Cursor, Issue, MemStore, Own, Page, Scope, Store};
use mek_settings::action::{self, Principal, Store as _};
use mek_ux::wire;
use serde_json::{Value, json};
use std::sync::Arc;

struct Writes {
    served: Served,
    store: Arc<MemStore>,
    actions: Arc<action::MemStore>,
    admin: String,
    cookie: String,
}

async fn writes() -> Writes {
    let clock = Arc::new(Fake::at_unix(crate::access::tests::NOW));
    let pem = mek_testkit::rsa_key();
    let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
    let settings = FakeGithub::settings(&pem, "https://api.github.com");
    let (receiver, _) = mek_github::start(settings, github.clone(), clock.clone(), mek_client::TokioSleeper);
    let actions = Arc::new(action::MemStore::new(clock.clone()));
    let store = Arc::new(MemStore::new(actions.clone()));
    let issue = Issue { number: 1, state: "open".into(), title: "one".into(), ..Issue::default() };
    let long = Issue { number: 2, body: Some("x".repeat(70_000)), ..issue.clone() };
    let page = Page { issues: vec![(issue, 5), (long, 5)], next: Cursor::since(5), complete: true };
    let scope = Scope::parse(REPOSITORY).expect("a repository");
    assert_eq!(store.import(&scope, Cursor::default(), &page).await, Ok(true));
    let mut config = config(&github, &clock);
    config.github = Some(receiver);
    config.issues = Some(Arc::new(IssuesApi::new(store.clone())));
    let served = Served { app: router(AppState::new(config)), github, clock };
    let admin = token("owner@example.com");
    let cookie = signed_in(&served, &admin).await;
    Writes { served, store, actions, admin, cookie }
}

fn path(repository: &str, rest: &str) -> String {
    format!("/api/app/repositories/{repository}/issues/{rest}")
}

impl Writes {
    async fn post(&self, rest: &str, body: &Value) -> (StatusCode, Value) {
        let path = path(REPOSITORY, rest);
        let answer = send(&self.served.app, "POST", &path, Some(&self.admin), &own_page(&self.cookie), &body.to_string()).await;
        (answer.status, answer.body)
    }

    async fn own(&self) -> (Own, u64) {
        let scope = Scope::parse(REPOSITORY).expect("a repository");
        let entry = self.store.one(&scope, 1).await.expect("read").expect("kept");
        (entry.own, entry.revision)
    }
}

fn asked(revision: u64, route: &str) -> Value {
    let decisions = json!([{"question": " Which\u{1b}[31m one? ", "answer": null}]);
    json!({"revision": revision, "own": {"blocked_by": ["#2"], "route": route, "decisions": decisions}})
}

#[tokio::test]
async fn a_signed_in_admin_writes_and_undoes_under_their_login() {
    let writes = writes().await;
    let (status, written) = writes.post("1/own", &asked(0, "a\nperson")).await;
    assert_eq!(status, StatusCode::OK, "{written}");
    let written: wire::IssueWritten = serde_json::from_value(written).expect("the wire type");
    let (own, revision) = writes.own().await;
    assert_eq!((own.route.as_deref(), own.decisions[0].question.as_str(), revision), (Some("a person"), "Which one?", 1));
    let log = writes.actions.get_now(written.entry).expect("logged");
    assert!(matches!(&log.action.principal, Principal::Person { user } if user.as_str() == USER.to_ascii_lowercase()));
    assert_eq!(writes.actions.log(&log.action.target, 10).await.expect("log").len(), 1);

    assert_eq!(writes.post("1/own", &asked(0, "late")).await.0, StatusCode::CONFLICT);
    let (status, undone) = writes.post(&format!("gh-1/own/{}/undo", written.entry), &json!({})).await;
    assert_eq!((status, &undone["revision"]), (StatusCode::OK, &json!(2)), "{undone}");
    assert_eq!(writes.own().await, (Own::default(), 2));
    assert_eq!(writes.post(&format!("1/own/{}/undo", written.entry), &json!({})).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn what_may_not_write_changes_and_logs_nothing() {
    let writes = writes().await;
    let (admin, cookie) = (writes.admin.clone(), writes.cookie.clone());
    let write = path(REPOSITORY, "1/own");
    let body = asked(0, "a person").to_string();
    let mut agent = own_page(&cookie).to_vec();
    agent.push(("x-mek-acting-as", "agent"));
    let mut elsewhere = own_page(&cookie);
    elsewhere[2] = ("origin", "https://evil.example");
    assert_ne!(elsewhere[2].1, ORIGIN);
    let stranger = token("stranger@example.com");
    let signed_out = own_page("other=1");
    for (access, headers, expected) in [
        (None, own_page(&cookie).to_vec(), StatusCode::FORBIDDEN),
        (Some(stranger.as_str()), own_page(&cookie).to_vec(), StatusCode::FORBIDDEN),
        (Some(admin.as_str()), agent, StatusCode::FORBIDDEN),
        (Some(admin.as_str()), elsewhere.to_vec(), StatusCode::FORBIDDEN),
        (Some(admin.as_str()), signed_out.to_vec(), StatusCode::UNAUTHORIZED),
    ] {
        let answer = send(&writes.served.app, "POST", &write, access, &headers, &body).await;
        assert_eq!(answer.status, expected, "{}", answer.body);
    }
    let secret = format!("ghp_{}", &"aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dF3hJ5kL7"[..36]);
    for (rest, body, expected) in [
        ("9/own", asked(0, "x"), StatusCode::NOT_FOUND),
        ("x/own", asked(0, "x"), StatusCode::NOT_FOUND),
        ("1/own", json!({"revision": 0}), StatusCode::BAD_REQUEST),
        // A misspelled name is refused, not taken for a field left out.
        ("1/own", json!({"revision": 0, "own": {"blockedBy": ["#2"]}}), StatusCode::BAD_REQUEST),
        ("1/own", json!({"revision": 0, "own": {"decisions": [{"question": "Which?", "reply": "this"}]}}), StatusCode::BAD_REQUEST),
        ("1/own", asked(0, " "), StatusCode::BAD_REQUEST),
        ("1/own", asked(0, &secret), StatusCode::UNPROCESSABLE_ENTITY),
        ("1/own/7/undo", json!({}), StatusCode::NOT_FOUND),
    ] {
        let (status, answer) = writes.post(rest, &body).await;
        assert_eq!(status, expected, "{rest} {body}: {answer}");
    }
    let other = path("octo/other", "1/own");
    let answer = send(&writes.served.app, "POST", &other, Some(&admin), &own_page(&cookie), &body).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(writes.own().await, (Own::default(), 0));
    assert!(writes.actions.get_now(1).is_none());
}

/// Accepting says which words agents may read: a person's alone, of exactly the text that was shown, and undone.
#[tokio::test]
async fn an_admin_accepts_the_text_they_saw_and_takes_that_back() {
    let writes = writes().await;
    let digest = mek_issues::digest("one", None);
    let outside = async || {
        let scope = Scope::parse(REPOSITORY).expect("a repository");
        writes.store.one(&scope, 1).await.expect("read").expect("kept").outside()
    };
    for (rest, body, expected) in [
        ("1/accept", json!({}), StatusCode::BAD_REQUEST),
        ("1/accept", json!({"digest": digest, "force": true}), StatusCode::BAD_REQUEST),
        ("1/accept", json!({"digest": mek_issues::digest("another", None)}), StatusCode::CONFLICT),
        ("1/accept", json!({"digest": ""}), StatusCode::CONFLICT),
        ("9/accept", json!({"digest": digest}), StatusCode::NOT_FOUND),
        // It is over what is shown, so nobody saw all of it.
        ("2/accept", json!({"digest": mek_issues::digest("one", Some(&"x".repeat(70_000)))}), StatusCode::BAD_REQUEST),
        ("1/accept/1/undo", json!({}), StatusCode::NOT_FOUND),
    ] {
        let (status, answer) = writes.post(rest, &body).await;
        assert_eq!(status, expected, "{rest}: {answer}");
    }
    let accept = path(REPOSITORY, "1/accept");
    let body = json!({"digest": digest}).to_string();
    let mut agent = own_page(&writes.cookie).to_vec();
    agent.push(("x-mek-acting-as", "agent"));
    let mut elsewhere = own_page(&writes.cookie).to_vec();
    elsewhere[2] = ("origin", "https://evil.example");
    for (headers, expected) in
        [(agent, StatusCode::FORBIDDEN), (elsewhere, StatusCode::FORBIDDEN), (own_page("other=1").to_vec(), StatusCode::UNAUTHORIZED)]
    {
        let answer = send(&writes.served.app, "POST", &accept, Some(&writes.admin), &headers, &body).await;
        assert_eq!(answer.status, expected, "{}", answer.body);
    }
    assert!(outside().await && writes.actions.get_now(1).is_none(), "nothing was accepted or logged");

    let (status, answer) = writes.post("gh-1/accept", &json!({"digest": digest})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let accepted: wire::IssueAccepted = serde_json::from_value(answer).expect("the wire type");
    assert!(!outside().await);
    let log = writes.actions.get_now(accepted.entry).expect("logged");
    assert!(matches!(&log.action.principal, Principal::Person { user } if user.as_str() == USER.to_ascii_lowercase()));
    assert_eq!(writes.post("1/accept", &json!({"digest": digest})).await.0, StatusCode::BAD_REQUEST, "agents read it already");
    let undo = format!("1/accept/{}/undo", accepted.entry);
    assert_eq!(writes.post(&undo, &json!({})).await.0, StatusCode::OK);
    assert!(outside().await);
    assert_eq!(writes.post(&undo, &json!({})).await.0, StatusCode::CONFLICT);
}
