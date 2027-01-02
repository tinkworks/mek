//! The git mirrors' health end to end (#542): a fake GitHub that serves the repository to git, a push delivered over
//! HTTP, the worker's fetch, and what `mek repo view` then says.
#![cfg(unix)]

use super::{Server, client, git, mek_bin};
use axum::extract::Request;
use axum::middleware::{Next, from_fn};
use axum::response::IntoResponse;
use http::{HeaderName, HeaderValue, StatusCode, header};
use mek_client::ClientOptions;
use mek_core::clock::System;
use mek_core::wait::{Budget, until};
use mek_git::status::{ALERT_AFTER, Status};
use mek_git::{Name, Store};
use mek_github::fake::{FakeGithub, REPOSITORY, push_delivery, sign};
use mek_server::code_api::CodeApi;
use mek_server::git_http::GitHttp;
use mek_server::settings::ApiTokens;
use mek_server::{AppState, Config};
use mek_testkit::Scratch;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const UPSTREAM: &str = "e2e-mirrors-upstream-token-aaaaaaaaaaaaaaa";
const PERSON: &str = "e2e-mirrors-person-token-bbbbbbbbbbbbbbbbb";

fn commit(source: &Path, message: &str) -> String {
    git(source, &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "--quiet", "--allow-empty", "-m", message]);
    git(source, &["rev-parse", "HEAD"])
}

fn tokens(token: &str) -> Arc<ApiTokens> {
    Arc::new(ApiTokens::parse(&format!("user:ada octo read {token}")).expect("tokens"))
}

/// GitHub on this machine: `api` answers its API, and git reads `store`'s copy of the repository with an installation's
/// token. git gets a 500 while `down`.
async fn hub(api: Arc<FakeGithub>, store: &Store, served: &[String], down: Arc<AtomicBool>) -> Server {
    let serves = GitHttp::new(store.clone(), served, tokens(UPSTREAM), Arc::new(System));
    let state = AppState::new(Config { git: Some(Arc::new(serves)), ..Config::default() });
    let answer = move |mut request: Request, next: Next| {
        let (api, down) = (api.clone(), down.clone());
        async move {
            if !request.uri().path().contains(".git/") {
                let (head, body) = request.into_parts();
                let body = axum::body::to_bytes(body, 1 << 20).await.expect("a body");
                let path = head.uri.path_and_query().expect("a path").as_str();
                return api.answer(&head.method, path, &head.headers, &body).expect("the fake always answers here").into_response();
            }
            if down.load(Ordering::SeqCst) {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            // The fake's tokens are shorter than mek's may be.
            if request.headers().get(header::AUTHORIZATION).is_some_and(|v| v.as_bytes().starts_with(b"Basic ")) {
                let token = HeaderValue::try_from(format!("Bearer {UPSTREAM}")).expect("a header");
                request.headers_mut().insert(header::AUTHORIZATION, token);
            }
            next.run(request).await
        }
    };
    Server::start_app(mek_server::router(state.clone()).layer(from_fn(answer)), state, None).await
}

/// A repository nobody pushed to gets its mirror at start. A push makes it current again, fetches that fail leave it
/// behind and the third in a row makes it failing, and the next push repairs it: `mek repo view` says each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mek_repo_view_says_whether_the_mirror_is_current() {
    let scratch = Scratch::new("e2e-mirrors");
    let source = scratch.join("source");
    std::fs::create_dir(&source).expect("dir");
    git(&source, &["init", "--quiet", "--initial-branch=trunk"]);
    commit(&source, "first");
    let (name, served) = (Name::parse(REPOSITORY).expect("a name"), [REPOSITORY.to_owned()]);
    let on_github = Store::new(scratch.join("github"));
    let pushed = || on_github.fetch(&System, &name, source.to_str().expect("UTF-8"), None).expect("GitHub has it");
    pushed();
    let down = Arc::new(AtomicBool::new(false));
    let pem = mek_testkit::rsa_key();
    let hub = hub(Arc::new(FakeGithub::new(&pem, Arc::new(System))), &on_github, &served, down.clone()).await;

    let settings = FakeGithub::settings(&pem, &hub.url("http", ""));
    let store = Store::new(scratch.join("mirrors"));
    let reached = Arc::new(client(ClientOptions::default()));
    let (receiver, worker) = mek_github::start(settings, reached, Arc::new(System), mek_core::retry::Instant::default());
    let (receiver, worker) = (receiver.with_mirrors(store.watch().clone()), worker.with_mirror(store.clone()));
    let state = AppState::new(Config {
        github: Some(receiver),
        code: Some(Arc::new(CodeApi::new(store.clone(), &served, Arc::new(System)))),
        git: Some(Arc::new(GitHttp::new(store.clone(), &served, tokens(PERSON), Arc::new(System)))),
        ..Config::default()
    });
    let srv = Server::start_app(mek_server::router(state.clone()), state, None).await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let working = tokio::spawn(worker.run(async move {
        let _ = stopped.await;
    }));

    let server = srv.url("http", "");
    let view = async || {
        let around = mek_cli::fake::Around::default().var("MEK_URL", &server).var("MEK_TOKEN", PERSON).at_a_terminal();
        let asked = mek_cli::Asked { host: Some("mek".to_owned()), repo: Some(REPOSITORY.to_owned()) };
        let ctx = mek_cli::connect(&asked, &around, mek_cli::Limits::TERMINAL, None, |_| ()).expect("a context");
        let operation = mek_cli::OPERATIONS.iter().find(|o| o.command == ("repo", "view")).expect("the operation");
        operation.call(&ctx, serde_json::Map::new()).await.expect("an answer").text(0)
    };
    let http = client(ClientOptions::default());
    let push = async |after: &str| {
        let body = push_delivery("refs/heads/trunk", after);
        let headers = [
            ("content-type", "application/json".to_owned()),
            ("x-github-delivery", "72d3162e-cc78-11e3-81ab-4c9367dc0958".to_owned()),
            ("x-github-event", "push".to_owned()),
            ("x-hub-signature-256", sign(&body)),
        ]
        .map(|(name, value)| (HeaderName::from_static(name), HeaderValue::try_from(value).expect("a header")));
        let answer = http.send(http::Method::POST, &format!("{server}/github/webhook"), &headers, Some(body.into())).await;
        assert_eq!(answer.expect("an answer").status, StatusCode::ACCEPTED);
    };
    let status = async |what: &'static str, is: &(dyn Fn(&Status) -> bool + Sync)| {
        let (watch, name) = (store.watch(), &name);
        let seen =
            until(&System, &mek_client::TokioSleeper, what, Budget::TEST, move || Some(()).filter(|()| is(&watch.status(name)))).await;
        seen.unwrap_or_else(|e| panic!("{e}: {:?}", watch.status(name)));
    };

    status("the fetch at start", &|s| s.current == Some(true)).await;
    let said = view().await;
    assert!(said.starts_with("octo/repo\n  git mirror: current, ") && !said.contains("last push"), "{said}");

    let second = commit(&source, "second");
    pushed();
    push(&second).await;
    status("the push's fetch", &|s| s.delivered.is_some() && s.current == Some(true)).await;
    assert!(store.has(&name, &[&second]).expect("has"), "the mirror has what was pushed");
    let said = view().await;
    assert!(said.contains("git mirror: current, ") && said.contains(&format!("refs/heads/trunk {}\n", &second[..7])), "{said}");

    down.store(true, Ordering::SeqCst);
    for failures in 1..=ALERT_AFTER {
        push(&commit(&source, "not fetched")).await;
        status("the fetch to fail", &|s| s.failed_in_a_row == failures).await;
        let said = view().await;
        assert!(said.contains("git mirror: behind, ") && said.contains("the fetch failed; mek's log says why"), "{said}");
        assert_eq!(said.contains("failing: 3 fetches in a row"), failures == ALERT_AFTER, "{said}");
    }

    // The next delivery brings what the ones before it couldn't.
    down.store(false, Ordering::SeqCst);
    let missed = git(&source, &["rev-parse", "HEAD"]);
    let last = commit(&source, "last");
    pushed();
    push(&last).await;
    status("the repair", &|s| s.current == Some(true)).await;
    assert!(store.has(&name, &[&missed, &last]).expect("has"), "both are there");
    let said = view().await;
    assert!(said.contains("git mirror: current, ") && !said.contains("fail"), "{said}");

    // A program without a terminal asks as an agent, which doesn't read a repository.
    let agent = tokio::process::Command::new(mek_bin())
        .args(["repo", "view", "-R", REPOSITORY])
        .env("MEK_TOKEN", PERSON)
        .env("MEK_URL", &server)
        .env("HOME", scratch.path())
        .env_remove("DATABASE_URL")
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .expect("run mek");
    let said = String::from_utf8_lossy(&agent.stderr);
    assert!(!agent.status.success() && said.contains("(403)") && said.contains("only a person"), "{agent:?}");

    let _ = stop.send(());
    working.await.expect("the worker stops");
    srv.shutdown().await;
    hub.shutdown().await;
}
