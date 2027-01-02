use super::super::tests::{Answer, ORIGIN, Served, config, own_page, send, signed_in};
use super::*;
use crate::access::tests::{NOW, claims, sign, token};
use crate::{AppState, router};
use axum::http::StatusCode;
use mek_core::clock::Fake;
use mek_github::fake::{CLIENT_ID, CLIENT_SECRET, FakeGithub, REPOSITORY, Trouble, USER, sha};
use mek_github::person::Person;
use mek_settings::action::Store as _;
use serde_json::{Value, json};
use tower::ServiceExt;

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
        (wire::pull_merge(REPOSITORY, 1), json!({"head": head(), "base": "trunk"})),
        (wire::pull_land(REPOSITORY, 1), json!({"into": "trunk", "layers": [{"number": 1, "head": head()}]})),
        (wire::pull_state(REPOSITORY, 1), json!({"open": false})),
    ]
}

#[tokio::test]
async fn each_write_is_done_once_with_the_persons_own_token() {
    let w = writes().await;
    w.served.github.commented_on_diff(1, json!({"id": 5, "path": "a.rs", "line": 2, "body": "?"}));
    let token = w.served.github.user_tokens()[0].clone();
    // A landing has tests of its own, below.
    for (path, body) in every().into_iter().filter(|(path, _)| !path.ends_with("/land")) {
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
        for number in ["0", "gh-0", "-1", "x", "gh-x", "1%3Fa=b"] {
            let path = path.replace("/pulls/gh-1/", &format!("/pulls/{number}/"));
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
        (wire::pull_merge(REPOSITORY, 1), json!({"head": head(), "base": "trunk", "method": "force"})),
        (wire::pull_merge(REPOSITORY, 1), json!({"head": head()})),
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
    let answer = w.post(&merge, &json!({"head": head(), "base": "trunk", "method": "rebase"})).await;
    assert_eq!(answer.body["error"]["code"], wire::MERGE_METHOD_REFUSED);
    assert_eq!(w.served.github.writes().len(), 0);

    w.served.github.refuse_merge(405, "Required status check \"ci\" is expected.");
    let answer = w.post(&merge, &json!({"head": head(), "base": "trunk"})).await;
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

#[tokio::test]
async fn a_pull_request_retargeted_since_the_person_looked_is_not_merged() {
    let w = writes().await;
    // Seen as into `release`; retargeted to the default branch before the click.
    let merge = wire::pull_merge(REPOSITORY, 1);
    let answer = w.post(&merge, &json!({"head": head(), "base": "release"})).await;
    assert_eq!((answer.status, &answer.body["error"]["code"]), (StatusCode::CONFLICT, &json!(wire::BASE_MOVED)));
    w.served.github.pull_into("release", 1, &sha(1), &sha(100), &sha(99));
    let answer = w.post(&merge, &json!({"head": head(), "base": "trunk"})).await;
    assert_eq!(answer.body["error"]["code"], wire::BASE_MOVED);
    assert_eq!(w.served.github.writes().len(), 0);
    assert_eq!(w.post(&merge, &json!({"head": head(), "base": "release"})).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_merge_or_close_without_an_answer_is_logged_as_unknown() {
    let w = writes().await;
    for (request, path, body) in [
        ("PUT /repos/octo/repo/pulls/1/merge", wire::pull_merge(REPOSITORY, 1), json!({"head": head(), "base": "trunk"})),
        ("PATCH /repos/octo/repo/pulls/1", wire::pull_state(REPOSITORY, 1), json!({"open": false})),
    ] {
        w.served.github.trouble(Trouble::LostAfter(request));
        let answer = w.post(&path, &body).await;
        assert_eq!(answer.body["error"]["code"], wire::OUTCOME_UNKNOWN, "{path}");
    }
    let log = w.actions.log(&format!("{REPOSITORY}#1"), 10).await.expect("the log");
    let logged: Vec<_> = log.iter().map(|e| e.action.what.as_str()).collect();
    assert_eq!(logged, ["pull.close.unknown", "pull.merge.unknown"]);
}

/// GitHub that takes a merge and never answers it.
struct Silent(Arc<FakeGithub>);

impl mek_github::Http for Silent {
    fn send<'a>(
        &'a self,
        method: http::Method,
        url: &'a str,
        headers: &'a [(http::HeaderName, http::HeaderValue)],
        body: Option<bytes::Bytes>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<mek_client::Response, mek_client::Error>> + Send + 'a>> {
        let merge = method == http::Method::PUT;
        let answer = self.0.send(method, url, headers, body);
        Box::pin(async move {
            let answer = answer.await;
            if merge {
                std::future::pending::<()>().await;
            }
            answer
        })
    }
}

/// The server's own deadline answers a bare 408. A sent write must say the outcome is unknown before it, however
/// much of that time went on the request itself.
#[tokio::test(start_paused = true)]
async fn a_slow_write_answers_outcome_unknown_within_the_requests_deadline() {
    let clock = Arc::new(Fake::at_unix(NOW));
    let pem = mek_testkit::rsa_key();
    let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
    github.pull(1, &sha(1), &sha(100), &sha(99));
    let settings = FakeGithub::settings(&pem, "https://api.github.com");
    let (receiver, _) = mek_github::start(settings, github.clone(), clock.clone(), mek_client::TokioSleeper);
    let mut config = config(&github, &clock);
    config.github = Some(receiver);
    config.request_timeout = Duration::from_secs(10);
    let person = Person::new(Arc::new(Silent(github.clone())), mek_github::person::API, CLIENT_ID.to_owned(), CLIENT_SECRET.to_owned());
    config.act = ActApi::new(person, CLIENT_SECRET, ORIGIN, clock.clone()).map(Arc::new);
    let served = Served { app: router(AppState::new(config)), github, clock };
    let admin = token("owner@example.com");
    let session = signed_in(&served, &admin).await;

    for slow in [0, 5, 7] {
        // The body itself takes `slow` seconds to arrive.
        let text = json!({"head": head(), "base": "trunk"}).to_string();
        let body = axum::body::Body::from_stream(futures_util::stream::once(async move {
            tokio::time::sleep(Duration::from_secs(slow)).await;
            Ok::<_, std::io::Error>(text)
        }));
        let mut request = axum::http::Request::post(wire::pull_merge(REPOSITORY, 1)).header(crate::access::HEADER, &admin);
        for (name, value) in own_page(&session) {
            request = request.header(name, value);
        }
        let response = served.app.clone().oneshot(request.body(body).expect("a request")).await.expect("a response");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{slow}");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("a body");
        assert!(String::from_utf8_lossy(&body).contains(wire::OUTCOME_UNKNOWN), "{slow}");
        // Still open for the next: the fake takes each merge and only the answer is missing.
        served.github.pull(1, &sha(1), &sha(100), &sha(99));
    }
}

/// #1, #2 on it and #3 on that one, each with a passed check.
async fn stacked() -> Writes {
    let w = writes().await;
    let github = &w.served.github;
    github.pull_into("pr-1", 2, &sha(2), &sha(90), &sha(90));
    github.pull_into("pr-2", 3, &sha(3), &sha(91), &sha(91));
    github.parents_of(&sha(2), &[sha(1)]);
    github.parents_of(&sha(3), &[sha(2)]);
    github.about(1, json!({"body": "Why it changes.\n"}));
    for n in 1..=3 {
        github.other_check(json!({"head_sha": sha(n), "name": "ci", "status": "completed", "conclusion": "success"}));
    }
    w
}

/// The stack up to `top`, as the app shows it and sends it back.
async fn seen(w: &Writes, top: u64) -> Value {
    let stack = send(&w.served.app, "GET", &wire::pull_stack(REPOSITORY, top), Some(&w.admin), &[], "").await.body;
    let stack: wire::PullStack = serde_json::from_value(stack).expect("a stack");
    let end = stack.layers.iter().position(|l| l.number == top).expect("in it");
    let layers = stack.layers[..=end].iter().map(|l| wire::SeenLayer { number: l.number, head: l.head.clone() });
    json!(wire::LandStack { into: stack.into.clone(), layers: layers.collect() })
}

fn landed(answer: &Answer) -> (Vec<u64>, Option<String>, bool) {
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let landed: wire::Landed = serde_json::from_value(answer.body.clone()).expect("landed");
    (landed.layers.iter().map(|l| l.number).collect(), landed.stopped, landed.going)
}

fn done(w: &Writes) -> Vec<(String, Value)> {
    w.served.github.writes().into_iter().map(|(to, _, body)| (to, body)).collect()
}

#[tokio::test]
async fn a_stack_lands_bottom_first_and_only_up_to_the_one_asked_for() {
    let w = stacked().await;
    let asked = seen(&w, 2).await;
    let answer = w.post(&wire::pull_land(REPOSITORY, 2), &asked).await;
    assert_eq!(landed(&answer), (vec![1, 2], None, false));
    let message = "Why it changes.\n\nMek-Lands-Next: #2\nskip-checks: true";
    let merge = "merge_method";
    assert_eq!(
        done(&w),
        [
            ("PUT /pulls/1/merge".to_owned(), json!({"sha": sha(1), merge: "squash", "commit_message": message})),
            ("PATCH /pulls/2".to_owned(), json!({"base": "trunk"})),
            ("PUT /pulls/2/merge".to_owned(), json!({"sha": sha(2), merge: "squash"})),
        ]
    );
    let token = w.served.github.user_tokens()[0].clone();
    assert!(w.served.github.writes().iter().all(|(_, by, _)| *by == token), "each as the person");
    let log = w.actions.log(&format!("{REPOSITORY}#2"), 10).await.expect("the log");
    assert_eq!(log.iter().map(|e| e.action.what.as_str()).collect::<Vec<_>>(), ["pull.merge", "pull.retarget"]);
    // Asked again, nothing is left to land.
    let again = w.post(&wire::pull_land(REPOSITORY, 2), &asked).await;
    assert_eq!((again.status, &again.body["error"]["code"]), (StatusCode::CONFLICT, &json!(wire::STACK_HELD)));
    assert_eq!(done(&w).len(), 3);
}

#[tokio::test]
async fn a_stack_that_moved_or_is_held_lands_nothing() {
    let w = stacked().await;
    let land = wire::pull_land(REPOSITORY, 3);
    let asked = seen(&w, 3).await;
    let code = async |body: &Value| w.post(&land, body).await.body["error"]["code"].clone();
    let mut short = asked.clone();
    short["layers"].as_array_mut().expect("layers").remove(0);
    let mut elsewhere = asked.clone();
    elsewhere["into"] = json!("release");
    for other in [&short, &elsewhere, &seen(&w, 2).await] {
        assert_eq!(code(other).await, wire::STACK_MOVED);
    }
    // A push to the middle layer that the top one has.
    w.served.github.pull_into("pr-1", 2, &sha(4), &sha(90), &sha(90));
    assert_eq!(code(&asked).await, wire::STACK_MOVED);
    w.served.github.pull_into("pr-1", 2, &sha(2), &sha(90), &sha(90));

    w.served.github.allowed_merges(true, false, true);
    assert_eq!(code(&asked).await, wire::MERGE_METHOD_REFUSED);
    w.served.github.allowed_merges(true, true, true);
    w.served.github.other_check(json!({"head_sha": sha(2), "name": "lint", "status": "completed", "conclusion": "failure"}));
    let answer = w.post(&land, &asked).await;
    assert_eq!((answer.status, &answer.body["error"]["code"]), (StatusCode::CONFLICT, &json!(wire::STACK_HELD)));
    assert_eq!(answer.body["error"]["message"], "gh-2: a check is red");
    assert_eq!(done(&w).len(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_layer_just_moved_is_asked_again_until_github_has_looked_at_it() {
    let w = stacked().await;
    w.served.github.settles_after(2);
    let asked = seen(&w, 2).await;
    let answer = w.post(&wire::pull_land(REPOSITORY, 2), &asked).await;
    assert_eq!(landed(&answer), (vec![1, 2], None, false));
    assert_eq!(done(&w).iter().filter(|(to, _)| to == "PUT /pulls/2/merge").count(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_landing_past_the_deadline_goes_on_and_keeps_others_out() {
    let w = stacked().await;
    // Four pauses of three seconds: the caller is answered after eight.
    w.served.github.settles_after(4);
    let asked = seen(&w, 2).await;
    let land = wire::pull_land(REPOSITORY, 2);
    assert_eq!(landed(&w.post(&land, &asked).await), (vec![], None, true));
    assert_eq!(w.post(&land, &asked).await.body["error"]["code"], wire::STACK_LANDING);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(done(&w).last().map(|(to, _)| to.as_str()), Some("PUT /pulls/2/merge"));
    assert_eq!(w.post(&land, &asked).await.body["error"]["code"], wire::STACK_HELD, "over: #2 is merged");
    let log = w.actions.log(&format!("{REPOSITORY}#2"), 10).await.expect("the log");
    assert_eq!(log.iter().map(|e| e.action.what.as_str()).collect::<Vec<_>>(), ["pull.merge", "pull.retarget"]);
}

#[tokio::test(start_paused = true)]
async fn a_landing_that_stops_says_what_landed() {
    let w = stacked().await;
    w.served.github.settles_after(9);
    let asked = seen(&w, 3).await;
    // The deadline comes first; the log has how it ended.
    assert!(landed(&w.post(&wire::pull_land(REPOSITORY, 3), &asked).await).2);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(done(&w).iter().filter(|(to, _)| to == "PUT /pulls/2/merge").count(), 5);
    assert!(!done(&w).iter().any(|(to, _)| to.contains("/pulls/3")), "the layer above is as it was");

    // Refused at once: the answer says it.
    let w = stacked().await;
    w.served.github.refuse_moves(422, "Base can't be changed.");
    let asked = seen(&w, 3).await;
    let (layers, stopped, going) = landed(&w.post(&wire::pull_land(REPOSITORY, 3), &asked).await);
    assert_eq!((layers, going), (vec![1], false));
    let stopped = stopped.expect("it stopped");
    assert!(stopped.starts_with("gh-2 didn't land: GitHub refused: Base can't be changed."), "{stopped}");

    // Nothing landed: a refusal, or nobody knows.
    let w = stacked().await;
    w.served.github.refuse_merge(405, "Required review missing.");
    let asked = seen(&w, 3).await;
    let answer = w.post(&wire::pull_land(REPOSITORY, 3), &asked).await;
    assert_eq!((answer.status, &answer.body["error"]["code"]), (StatusCode::CONFLICT, &json!(wire::GITHUB_REFUSED)));
    assert_eq!(done(&w).len(), 1, "asked once: it wasn't moved");
    let w = stacked().await;
    let asked = seen(&w, 3).await;
    w.served.github.trouble(Trouble::LostAfter("PUT /repos/octo/repo/pulls/1/merge"));
    let answer = w.post(&wire::pull_land(REPOSITORY, 3), &asked).await;
    assert_eq!(answer.body["error"]["code"], wire::OUTCOME_UNKNOWN);
    let log = w.actions.log(&format!("{REPOSITORY}#1"), 10).await.expect("the log");
    assert_eq!(log[0].action.what, "pull.merge.unknown");
}

#[tokio::test(start_paused = true)]
async fn a_layer_main_blocks_or_github_is_unsure_of_is_never_merged() {
    // A review main requires is seen before anything lands.
    let w = stacked().await;
    w.served.github.require_approvals(1);
    let land = wire::pull_land(REPOSITORY, 2);
    let answer = w.post(&land, &seen(&w, 2).await).await;
    assert_eq!(answer.body["error"]["code"], wire::STACK_HELD, "{}", answer.body);
    assert_eq!(done(&w).len(), 0);

    // Another rule is seen only once the layer is there. The fake, as GitHub for who may bypass it, would merge.
    let w = stacked().await;
    w.served.github.blocked(2);
    let (layers, stopped, _) = landed(&w.post(&land, &seen(&w, 2).await).await);
    assert!(layers == [1] && stopped.is_some_and(|why| why.contains("a rule of the branch it lands on blocks it")));
    assert!(!done(&w).iter().any(|(to, _)| to == "PUT /pulls/2/merge"));

    let w = stacked().await;
    w.served.github.about(1, json!({"mergeable_state": "unknown"}));
    assert!(landed(&w.post(&land, &seen(&w, 2).await).await).2);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(done(&w).len(), 0);
}

#[tokio::test]
async fn unreadable_statuses_land_nothing_and_a_lost_move_is_logged() {
    let w = stacked().await;
    let asked = seen(&w, 2).await;
    let land = wire::pull_land(REPOSITORY, 2);
    let path = format!("/repos/{REPOSITORY}/commits/{}/status", sha(2));
    w.served.github.trouble(Trouble::Forbidden(Box::leak(path.into_boxed_str())));
    assert_eq!(w.post(&land, &asked).await.body["error"]["code"], wire::STACK_HELD);
    assert_eq!(done(&w).len(), 0);
    w.served.github.unbreak();
    w.served.github.trouble(Trouble::LostAfter("PATCH /repos/octo/repo/pulls/2"));
    let (layers, stopped, _) = landed(&w.post(&land, &asked).await);
    assert!(layers == [1] && stopped.is_some_and(|why| why.contains("which wasn't asked for")));
    let log = w.actions.log(&format!("{REPOSITORY}#2"), 10).await.expect("the log");
    assert_eq!(log[0].action.what, "pull.retarget.unknown");
}
