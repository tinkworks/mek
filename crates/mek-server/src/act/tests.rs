use super::*;
use crate::access::tests::{NOW, access, claims, sign, token};
use crate::{AppState, Config, router};
use axum::Router;
use axum::body::Body;
use axum::http::Request;
use mek_core::clock::Fake;
use mek_github::fake::{CLIENT_ID, CLIENT_SECRET, FakeGithub, USER};
use serde_json::{Value, json};
use tower::ServiceExt;

pub(super) const ORIGIN: &str = "https://mek.example";

pub(super) struct Served {
    pub(super) app: Router,
    pub(super) github: Arc<FakeGithub>,
    pub(super) clock: Arc<Fake>,
}

pub(super) struct Answer {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: Value,
}

impl Answer {
    /// The `name=value` of the cookie set, and the whole `Set-Cookie`.
    pub(super) fn cookie(&self, name: &str) -> Option<(String, String)> {
        self.headers.get_all(header::SET_COOKIE).iter().filter_map(|v| v.to_str().ok()).find_map(|whole| {
            let pair = whole.split(';').next()?;
            (pair.split_once('=')?.0 == name).then(|| (pair.to_owned(), whole.to_owned()))
        })
    }
}

pub(super) fn config(github: &Arc<FakeGithub>, clock: &Arc<Fake>) -> Config {
    let person = Person::new(github.clone(), mek_github::person::API, CLIENT_ID.to_owned(), CLIENT_SECRET.to_owned());
    let act = ActApi::new(person, CLIENT_SECRET, ORIGIN, clock.clone()).expect("an https address");
    Config {
        access: Some(Arc::new(access(Fake::at_unix(NOW)).0)),
        act: Some(Arc::new(act)),
        request_timeout: Duration::from_secs(600),
        ..Config::default()
    }
}

fn served_with(change: impl FnOnce(&mut Config)) -> Served {
    let clock = Arc::new(Fake::at_unix(NOW));
    let github = Arc::new(FakeGithub::new(&mek_testkit::rsa_key(), clock.clone()));
    let mut config = config(&github, &clock);
    change(&mut config);
    Served { app: router(AppState::new(config)), github, clock }
}

fn served() -> Served {
    served_with(|_| {})
}

/// Sends a request with `access`'s token and the headers given.
pub(super) async fn send(app: &Router, method: &str, path: &str, access: Option<&str>, headers: &[(&str, &str)], body: &str) -> Answer {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(access) = access {
        req = req.header(crate::access::HEADER, access);
    }
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let response = app.clone().oneshot(req.body(Body::from(body.to_owned())).expect("request")).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    // The routes' own answers: the fallback's 404 has no header.
    if !matches!(status, StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED) {
        assert_eq!(headers.get(header::CACHE_CONTROL).map(HeaderValue::as_bytes), Some(&b"no-store"[..]), "{method} {path}");
    }
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
    Answer { status, headers, body: serde_json::from_slice(&body).unwrap_or(Value::Null) }
}

/// The value of `name` in a URL's query.
fn of<'a>(url: &'a str, name: &str) -> &'a str {
    url.split(['?', '&']).find_map(|p| p.strip_prefix(name)?.strip_prefix('=')).expect("in the query")
}

/// Starts a sign-in: the flow cookie, the `state`, and the code GitHub would send back.
pub(super) async fn started(served: &Served, access: &str) -> (String, String, String) {
    let answer = send(&served.app, "GET", wire::GITHUB_SIGN_IN, Some(access), &[], "").await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    let to = answer.headers[header::LOCATION].to_str().expect("a URL").to_owned();
    assert!(to.starts_with("https://github.com/login/oauth/authorize?"), "{to}");
    assert_eq!(of(&to, "client_id"), CLIENT_ID);
    assert_eq!(of(&to, "redirect_uri"), "https%3A//mek.example/auth/github/callback");
    assert_eq!(of(&to, "code_challenge_method"), "S256");
    assert!(!to.contains(CLIENT_SECRET));
    let (flow, whole) = answer.cookie(FLOW).expect("a flow cookie");
    for attribute in ["HttpOnly", "Secure", "SameSite=Lax", "Path=/", "Max-Age=600"] {
        assert!(whole.contains(attribute), "{whole}");
    }
    let code = served.github.authorize(of(&to, "code_challenge"));
    (flow, of(&to, "state").to_owned(), code)
}

async fn finish(served: &Served, access: Option<&str>, flow: &str, query: &str) -> Answer {
    let path = format!("/auth/github/callback?{query}");
    send(&served.app, "GET", &path, access, &[("cookie", flow)], "").await
}

/// Signs `access`'s admin in to GitHub: the session cookie.
pub(super) async fn signed_in(served: &Served, access: &str) -> String {
    let (flow, state, code) = started(served, access).await;
    let answer = finish(served, Some(access), &flow, &format!("code={code}&state={state}")).await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    answer.cookie(SESSION).expect("a session").0
}

pub(super) fn own_page(cookie: &str) -> [(&str, &str); 4] {
    [("cookie", cookie), ("content-type", "application/json"), ("origin", ORIGIN), (wire::ACTION_HEADER, wire::ACTION_HEADER_VALUE)]
}

async fn who(served: &Served, access: &str, cookie: &str) -> Value {
    let answer = send(&served.app, "GET", wire::GITHUB_SESSION, Some(access), &[("cookie", cookie)], "").await;
    assert_eq!(answer.status, StatusCode::OK);
    answer.body
}

#[tokio::test]
async fn an_admin_signs_in_and_the_token_is_only_in_their_sealed_cookie() {
    let served = served();
    let admin = token("owner@example.com");
    assert_eq!(who(&served, &admin, "other=1").await, json!({"signed_in": false, "login": null, "expires_ms": null}));
    let (flow, state, code) = started(&served, &admin).await;
    let answer = finish(&served, Some(&admin), &flow, &format!("code={code}&state={state}&return_to=https://evil.example")).await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    // Where a person lands is fixed: no parameter sends them elsewhere.
    assert_eq!(answer.headers[header::LOCATION], "/app/");
    let (session, whole) = answer.cookie(SESSION).expect("a session");
    for attribute in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/", "Max-Age=28800"] {
        assert!(whole.contains(attribute), "{whole}");
    }
    assert!(answer.cookie(FLOW).expect("the flow is over").1.contains("Max-Age=0"));
    let held = served.github.user_tokens();
    assert!(!whole.contains(&held[0]) && !whole.contains("ghr_"), "{whole}");
    let body = who(&served, &admin, &session).await;
    assert_eq!(body, json!({"signed_in": true, "login": USER, "expires_ms": (NOW + 28_800) * 1000}));
    served.clock.advance(Duration::from_secs(28_800));
    assert_eq!(who(&served, &admin, &session).await["signed_in"], false, "expired");
}

#[tokio::test]
async fn without_an_admins_access_token_no_route_answers_and_github_is_asked_nothing() {
    let served = served();
    let stranger = token("stranger@example.com");
    let mut old = claims("owner@example.com");
    old["exp"] = json!(NOW - 3600);
    let old = sign(&json!({"alg": "RS256", "kid": "k1"}), &old);
    for (method, path) in [
        ("GET", wire::GITHUB_SIGN_IN),
        ("GET", "/auth/github/callback?code=a&state=b"),
        ("GET", wire::GITHUB_SESSION),
        ("POST", wire::GITHUB_SIGN_OUT),
    ] {
        for refused in [None, Some("not a token"), Some(stranger.as_str()), Some(old.as_str())] {
            let answer = send(&served.app, method, path, refused, &own_page("x=1"), "{}").await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{path} {refused:?}");
            assert!(answer.headers.get(header::SET_COOKIE).is_none(), "{path}");
        }
    }
    assert_eq!(served.github.requests(), 0);
}

#[tokio::test]
async fn without_the_second_app_or_access_there_are_no_routes() {
    let admin = token("owner@example.com");
    for served in [served_with(|c| c.act = None), served_with(|c| c.access = None)] {
        for (method, path) in [
            ("GET", wire::GITHUB_SIGN_IN),
            ("GET", "/auth/github/callback?code=a&state=b"),
            ("GET", wire::GITHUB_SESSION),
            ("POST", wire::GITHUB_SIGN_OUT),
        ] {
            let answer = send(&served.app, method, path, Some(&admin), &own_page("x=1"), "{}").await;
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
        }
        assert_eq!(served.github.requests(), 0);
    }
}

#[tokio::test]
async fn a_callback_that_did_not_start_here_is_refused_before_github() {
    let served = served();
    let admin = token("owner@example.com");
    let (flow, state, code) = started(&served, &admin).await;
    let (other_flow, other_state, _) = started(&served, &admin).await;
    let good = format!("code={code}&state={state}");
    let asked = served.github.requests();
    let mut altered = flow.clone();
    altered.insert(flow.len() - 10, 'A');
    let refused = [
        (String::new(), good.clone()),
        (altered, good.clone()),
        (other_flow, good.clone()),
        (flow.clone(), format!("code={code}&state={other_state}")),
        (flow.clone(), format!("code={code}")),
        (flow.clone(), format!("state={state}")),
        (flow.clone(), format!("error=access_denied&state={state}")),
        (flow.clone(), format!("code={}&state={state}", "a".repeat(MAX_PARAMETER + 1))),
    ];
    for (cookie, query) in &refused {
        let answer = finish(&served, Some(&admin), cookie, query).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{query}");
        assert!(answer.cookie(SESSION).is_none(), "{query}");
    }
    served.clock.advance(FLOW_LASTS);
    assert_eq!(finish(&served, Some(&admin), &flow, &good).await.status, StatusCode::BAD_REQUEST, "too late");
    assert_eq!(served.github.requests(), asked);
}

#[tokio::test]
async fn a_flow_of_another_admin_and_a_code_of_another_flow_do_not_sign_in() {
    let served = served_with(|c| {
        let mut settings = crate::access::tests::settings();
        settings.admins.push("second@example.com".to_owned());
        let keys = crate::access::tests::TestKeys { fetches: Arc::default(), kid: "k1" };
        c.access = Some(Arc::new(crate::access::Access::new(settings, Box::new(keys), Arc::new(Fake::at_unix(NOW)))));
    });
    let (admin, second) = (token("owner@example.com"), token("second@example.com"));
    let (flow, state, code) = started(&served, &admin).await;
    let answer = finish(&served, Some(&second), &flow, &format!("code={code}&state={state}")).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "another admin's flow");
    // PKCE: a code asked with another challenge is worth nothing here.
    let (_, _, other_code) = started(&served, &admin).await;
    let answer = finish(&served, Some(&admin), &flow, &format!("code={other_code}&state={state}")).await;
    assert_eq!(answer.status, StatusCode::BAD_GATEWAY);
    assert!(answer.cookie(SESSION).is_none());
    assert_eq!(served.github.user_tokens(), Vec::<String>::new());
    // The session one admin made opens for nobody else.
    let session = signed_in(&served, &admin).await;
    assert_eq!(who(&served, &admin, &session).await["signed_in"], true);
    assert_eq!(who(&served, &second, &session).await["signed_in"], false);
    let mut altered = session.clone();
    altered.insert(session.len() - 10, 'A');
    assert_eq!(who(&served, &admin, &altered).await["signed_in"], false);
}

#[tokio::test]
async fn a_token_that_does_not_expire_is_not_taken() {
    let served = served();
    served.github.lasting_user_tokens(true);
    let admin = token("owner@example.com");
    let (flow, state, code) = started(&served, &admin).await;
    let answer = finish(&served, Some(&admin), &flow, &format!("code={code}&state={state}")).await;
    assert_eq!((answer.status, &answer.body["error"]["code"]), (StatusCode::BAD_GATEWAY, &json!("github_no_expiry")));
    assert!(answer.cookie(SESSION).is_none());
}

#[tokio::test]
async fn signing_out_takes_only_the_dashboards_own_post_and_ends_the_token() {
    let served = served();
    let admin = token("owner@example.com");
    let session = signed_in(&served, &admin).await;
    let asked = served.github.requests();
    let good = own_page(&session);
    let without = |name: &str| good.iter().copied().filter(|(n, _)| *n != name).collect::<Vec<_>>();
    let with = |name: &'static str, value: &'static str| [without(name), vec![(name, value)]].concat();
    let refused = [
        without("origin"),
        without("content-type"),
        without(wire::ACTION_HEADER),
        with("origin", "https://evil.example"),
        with("origin", "null"),
        with("origin", "http://mek.example"),
        with("origin", "https://mek.example.evil.example"),
        with("content-type", "text/plain"),
        with("content-type", "application/x-www-form-urlencoded"),
        with(wire::ACTION_HEADER, "0"),
        [good.to_vec(), vec![("origin", "https://evil.example")]].concat(),
    ];
    for headers in &refused {
        let answer = send(&served.app, "POST", wire::GITHUB_SIGN_OUT, Some(&admin), headers, "{}").await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{headers:?}");
        assert_eq!(answer.body["error"]["code"], "cross_site");
    }
    let get = send(&served.app, "GET", wire::GITHUB_SIGN_OUT, Some(&admin), &good, "").await;
    assert_eq!(get.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(served.github.requests(), asked);

    let answer = send(&served.app, "POST", wire::GITHUB_SIGN_OUT, Some(&admin), &good, "{}").await;
    assert_eq!((answer.status, answer.body), (StatusCode::OK, json!({"ended_at_github": true})));
    assert!(send_cleared(&served, &admin).await);
    assert_eq!((served.github.user_tokens().len(), served.github.revoked().len()), (0, 1));
}

async fn send_cleared(served: &Served, admin: &str) -> bool {
    let cookie = own_page("__Host-mek-github=junk");
    let answer = send(&served.app, "POST", wire::GITHUB_SIGN_OUT, Some(admin), &cookie, "{}").await;
    answer.cookie(SESSION).is_some_and(|(_, whole)| whole.contains("Max-Age=0")) && answer.body["ended_at_github"] == false
}

#[test]
fn only_an_https_address_signs_people_in() {
    let clock: SharedClock = Arc::new(Fake::at_unix(NOW));
    let github = Arc::new(FakeGithub::new(&mek_testkit::rsa_key(), clock.clone()));
    let new = |public: &str, id: &str| {
        let person = Person::new(github.clone(), mek_github::person::API, id.to_owned(), "s".to_owned());
        ActApi::new(person, "s", public, clock.clone()).map(|a| a.callback())
    };
    assert_eq!(new("https://mekkee.com/", "Iv1.abc").as_deref(), Some("https://mekkee.com/auth/github/callback"));
    for bad in ["http://mekkee.com", "mekkee.com", "https://", "https://mekkee.com/base", "https://a@b", "https://a?b"] {
        assert_eq!(new(bad, "Iv1.abc"), None, "{bad}");
    }
    assert_eq!(new("https://mekkee.com", "a&scope=repo"), None);
}
