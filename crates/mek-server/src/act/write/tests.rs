use super::super::tests::{Answer, Served, config, own_page, send, signed_in};
use super::*;
use crate::access::tests::{NOW, claims, sign, token};
use crate::{AppState, router};
use axum::http::StatusCode;
use mek_core::clock::Fake;
use mek_github::fake::{FakeGithub, REPOSITORY, Trouble, USER, sha};
use mek_settings::action::Store as _;
use serde_json::{Value, json};

struct Writes {
    served: Served,
    actions: Arc<mek_settings::action::MemStore>,
    admin: String,
    session: String,
}

/// Pull request 1, open on the commit `sha(1)`, and an admin signed in to GitHub.
async fn writes() -> Writes {
    let clock = Arc::new(Fake::at_unix(NOW));
    let pem = mek_testkit::rsa_key();
    let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
    github.pull(1, &sha(1), &sha(100), &sha(99));
    let settings = FakeGithub::settings(&pem, "https://api.github.com");
    let (receiver, _) = mek_github::start(settings, github.clone(), clock.clone(), mek_client::TokioSleeper);
    let actions = Arc::new(mek_settings::action::MemStore::new(clock.clone()));
    let mut config = config(&github, &clock);
    config.github = Some(receiver);
    let act = Arc::into_inner(config.act.take().expect("acting")).expect("one holder");
    config.act = Some(Arc::new(act.with_actions(actions.clone())));
    let served = Served { app: router(AppState::new(config)), github, clock };
    let admin = token("owner@example.com");
    let session = signed_in(&served, &admin).await;
    Writes { served, actions, admin, session }
}

impl Writes {
    async fn post(&self, path: &str, body: &Value) -> Answer {
        send(&self.served.app, "POST", path, Some(&self.admin), &own_page(&self.session), &body.to_string()).await
    }
}

fn head() -> String {
    sha(1)
}

/// Every write route with a request it takes.
fn every() -> Vec<(String, Value)> {
    vec![
        (wire::pull_comments(REPOSITORY, 1), json!({"body": "hello"})),
        (wire::pull_reviews(REPOSITORY, 1), json!({"head": head(), "event": "approve", "body": ""})),
        (wire::thread_replies(REPOSITORY, 1, 5), json!({"body": "yes"})),
        (wire::pull_line_comments(REPOSITORY, 1), json!({"head": head(), "path": "a.rs", "line": 2, "side": "right", "body": "why"})),
        (wire::pull_merge(REPOSITORY, 1), json!({"head": head()})),
        (wire::pull_state(REPOSITORY, 1), json!({"open": false})),
    ]
}

#[tokio::test]
async fn each_write_is_done_once_with_the_persons_own_token() {
    let w = writes().await;
    w.served.github.commented_on_diff(1, json!({"id": 5, "path": "a.rs", "line": 2, "body": "?"}));
    let token = w.served.github.user_tokens()[0].clone();
    for (path, body) in every() {
        let answer = w.post(&path, &body).await;
        assert_eq!(answer.status, StatusCode::OK, "{path}: {}", answer.body);
    }
    let done = w.served.github.writes();
    let shape: Vec<&str> = done
        .iter()
        .map(|(to, by, _)| {
            assert_eq!(*by, token, "{to}");
            to.as_str()
        })
        .collect();
    assert_eq!(
        shape,
        [
            "POST /issues/1/comments",
            "POST /pulls/1/reviews",
            "POST /pulls/1/comments/5/replies",
            "POST /pulls/1/comments",
            "PUT /pulls/1/merge",
            "PATCH /pulls/1",
        ]
    );
    assert_eq!(done[1].2, json!({"commit_id": head(), "event": "APPROVE", "body": ""}));
    assert_eq!(done[3].2, json!({"commit_id": head(), "path": "a.rs", "line": 2, "side": "RIGHT", "body": "why"}));
    assert_eq!(done[4].2, json!({"sha": head(), "merge_method": "squash"}), "squash unless asked otherwise");
    assert_eq!(done[5].2, json!({"state": "closed"}));
    assert_eq!(w.served.github.tokens_issued(), 0, "no installation token is made for a write");
    let log = w.actions.log(&format!("{REPOSITORY}#1"), 10).await.expect("the log");
    let logged: Vec<_> = log.iter().map(|e| (e.action.what.as_str(), e.action.principal.user().as_str())).collect();
    assert_eq!(logged, [("pull.close", USER), ("pull.merge", USER)]);
}

#[tokio::test]
async fn a_write_without_access_a_sign_in_or_from_another_page_does_nothing() {
    let w = writes().await;
    let asked = w.served.github.requests();
    let stranger = token("stranger@example.com");
    let mut old = claims("owner@example.com");
    old["exp"] = json!(NOW - 3600);
    let old = sign(&json!({"alg": "RS256", "kid": "k1"}), &old);
    let mut altered = w.session.clone();
    altered.insert(w.session.len() - 10, 'A');
    let good = own_page(&w.session);
    let without = |name: &str| good.iter().copied().filter(|(n, _)| *n != name).collect::<Vec<_>>();
    for (path, body) in every() {
        let body = body.to_string();
        let post = async |access: Option<&str>, headers: &[(&str, &str)]| {
            let answer = send(&w.served.app, "POST", &path, access, headers, &body).await;
            (answer.status, answer.body["error"]["code"].as_str().unwrap_or_default().to_owned())
        };
        for access in [None, Some(stranger.as_str()), Some(old.as_str())] {
            assert_eq!(post(access, &good).await.0, StatusCode::FORBIDDEN, "{path}");
        }
        for name in ["origin", "content-type", wire::ACTION_HEADER] {
            assert_eq!(post(Some(&w.admin), &without(name)).await.1, "cross_site", "{path} without {name}");
        }
        let elsewhere = [without("origin"), vec![("origin", "https://evil.example")]].concat();
        assert_eq!(post(Some(&w.admin), &elsewhere).await.1, "cross_site", "{path}");
        for cookie in ["other=1", altered.as_str(), "__Host-mek-github=junk"] {
            let (status, code) = post(Some(&w.admin), &own_page(cookie)).await;
            assert_eq!((status, code.as_str()), (StatusCode::UNAUTHORIZED, wire::GITHUB_SIGNED_OUT), "{path} {cookie}");
        }
        let get = send(&w.served.app, "GET", &path, Some(&w.admin), &good, "").await;
        assert_eq!(get.status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
    }
    w.served.clock.advance(Duration::from_secs(28_800));
    for (path, body) in every() {
        assert_eq!(w.post(&path, &body).await.status, StatusCode::UNAUTHORIZED, "expired: {path}");
    }
    assert_eq!(w.served.github.requests(), asked, "GitHub is asked nothing");
}

#[tokio::test]
async fn only_a_configured_repository_and_a_request_that_reads_reach_github() {
    let w = writes().await;
    let asked = w.served.github.requests();
    for repository in ["octo/other", "OCTO/repo", "octo/repo%2F..", "..%2F../repo"] {
        for (path, body) in every() {
            let path = path.replace(REPOSITORY, repository);
            assert_eq!(w.post(&path, &body).await.status, StatusCode::NOT_FOUND, "{path}");
        }
    }
    for (path, body) in every() {
        for number in ["0", "-1", "x", "1%3Fa=b"] {
            let path = path.replace("/pulls/1/", &format!("/pulls/{number}/"));
            assert_eq!(w.post(&path, &body).await.status, StatusCode::NOT_FOUND, "{path}");
        }
        let mut more = body.clone();
        more["extra"] = json!(1);
        for body in [json!("text"), json!({}), more] {
            assert_eq!(w.post(&path, &body).await.status, StatusCode::BAD_REQUEST, "{path} {body}");
        }
    }
    let long = "x".repeat(wire::MAX_COMMENT + 1);
    let comments = wire::pull_comments(REPOSITORY, 1);
    assert_eq!(w.post(&comments, &json!({"body": long})).await.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(w.post(&comments, &json!({"body": "x".repeat(MAX_REQUEST)})).await.status, StatusCode::PAYLOAD_TOO_LARGE);
    let reviews = wire::pull_reviews(REPOSITORY, 1);
    for (path, body) in [
        (comments, json!({"body": " \n"})),
        (reviews.clone(), json!({"head": head(), "event": "comment", "body": ""})),
        (reviews.clone(), json!({"head": head(), "event": "request_changes", "body": ""})),
        (reviews, json!({"head": head(), "event": "dismiss", "body": "x"})),
        (wire::pull_line_comments(REPOSITORY, 1), json!({"head": head(), "path": "a", "line": 0, "side": "right", "body": "x"})),
        (wire::pull_line_comments(REPOSITORY, 1), json!({"head": head(), "path": "", "line": 1, "side": "right", "body": "x"})),
        (wire::pull_merge(REPOSITORY, 1), json!({"head": head(), "method": "force"})),
    ] {
        assert_eq!(w.post(&path, &body).await.status, StatusCode::BAD_REQUEST, "{path} {body}");
    }
    assert_eq!(w.served.github.requests(), asked);
}

#[tokio::test]
async fn a_moved_head_refuses_a_review_a_line_comment_and_a_merge() {
    let w = writes().await;
    w.served.github.pull(1, &sha(2), &sha(100), &sha(99));
    for (path, body) in every().into_iter().filter(|(_, body)| body.get("head").is_some()) {
        let answer = w.post(&path, &body).await;
        assert_eq!((answer.status, &answer.body["error"]["code"]), (StatusCode::CONFLICT, &json!(wire::HEAD_MOVED)), "{path}");
        let mut odd = body.clone();
        odd["head"] = json!("main");
        assert_eq!(w.post(&path, &odd).await.status, StatusCode::BAD_REQUEST, "{path}");
    }
    assert_eq!(w.served.github.writes().len(), 0);
}

#[tokio::test]
async fn githubs_refusal_is_shown_and_nothing_is_sent_twice_or_logged() {
    let w = writes().await;
    let merge = wire::pull_merge(REPOSITORY, 1);
    w.served.github.allowed_merges(false, true, false);
    let answer = w.post(&merge, &json!({"head": head(), "method": "rebase"})).await;
    assert_eq!(answer.body["error"]["code"], wire::MERGE_METHOD_REFUSED);
    assert_eq!(w.served.github.writes().len(), 0);

    w.served.github.refuse_merge(405, "Required status check \"ci\" is expected.");
    let answer = w.post(&merge, &json!({"head": head()})).await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    assert_eq!(answer.body["error"]["code"], wire::GITHUB_REFUSED);
    assert_eq!(answer.body["error"]["message"], "Required status check \"ci\" is expected.");

    // No answer: it may have happened. It is sent once.
    w.served.github.trouble(Trouble::LostAfter("POST /repos/octo/repo/issues/1/comments"));
    let answer = w.post(&wire::pull_comments(REPOSITORY, 1), &json!({"body": "once"})).await;
    assert_eq!((answer.status, &answer.body["error"]["code"]), (StatusCode::BAD_GATEWAY, &json!(wire::OUTCOME_UNKNOWN)));
    assert_eq!(w.served.github.writes().iter().filter(|(to, ..)| to.ends_with("/comments")).count(), 1);
    assert_eq!(w.actions.log(&format!("{REPOSITORY}#1"), 10).await.expect("the log").len(), 0);
}

#[tokio::test]
async fn a_token_github_ended_takes_the_cookie_away() {
    let w = writes().await;
    w.served.github.end_user_tokens();
    let answer = w.post(&wire::pull_comments(REPOSITORY, 1), &json!({"body": "x"})).await;
    assert_eq!((answer.status, &answer.body["error"]["code"]), (StatusCode::UNAUTHORIZED, &json!(wire::GITHUB_SIGNED_OUT)));
    assert!(answer.cookie("__Host-mek-github").is_some_and(|(_, whole)| whole.contains("Max-Age=0")));
}

#[tokio::test]
async fn a_write_drops_what_was_kept_of_the_repository() {
    let w = writes().await;
    let path = wire::pull_conversation(REPOSITORY, 1);
    let read = async || send(&w.served.app, "GET", &path, Some(&w.admin), &[], "").await.body;
    assert_eq!(read().await["comments"], json!([]));
    assert_eq!(w.post(&wire::pull_comments(REPOSITORY, 1), &json!({"body": "new"})).await.status, StatusCode::OK);
    assert_eq!(read().await["comments"][0]["body"], "new");
}

#[tokio::test]
async fn without_the_app_that_names_the_repositories_there_are_no_write_routes() {
    let clock = Arc::new(Fake::at_unix(NOW));
    let github = Arc::new(FakeGithub::new(&mek_testkit::rsa_key(), clock.clone()));
    let served = Served { app: router(AppState::new(config(&github, &clock))), github, clock };
    let admin = token("owner@example.com");
    let session = signed_in(&served, &admin).await;
    for (path, body) in every() {
        let answer = send(&served.app, "POST", &path, Some(&admin), &own_page(&session), &body.to_string()).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
    }
}
