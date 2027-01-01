//! The GitHub App end to end: the built `mek serve`, deliveries over HTTP, and a fake GitHub that it
//! reaches over HTTP too. The App's key is made for each test.

use super::{Server, client, logged_url, repo_file, serve_command, serve_with};
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use http::{HeaderName, HeaderValue, Method, StatusCode};
use mek_client::ClientOptions;
use mek_core::clock::System;
use mek_core::wait::{Budget, until};
use mek_github::fake::{FakeGithub, SECRET, Trouble, delivery, rerun_delivery, sha, sign};
use mek_server::{AppState, Config};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

/// Serves `github` on this machine and returns its address.
async fn listen(github: Arc<FakeGithub>) -> String {
    let answer = move |request: Request| {
        let github = github.clone();
        async move {
            let (head, body) = request.into_parts();
            let body = axum::body::to_bytes(body, 1 << 20).await.expect("a body");
            let path = head.uri.path_and_query().expect("a path").as_str();
            let (status, headers, body) = github.answer(&head.method, path, &head.headers, &body).expect("the fake always answers here");
            (status, headers, Body::from(body))
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("an address"));
    tokio::spawn(mek_server::serve(
        listener,
        axum::Router::new().fallback(answer),
        mek_server::ServeOptions::default(),
        std::future::pending(),
    ));
    url
}

/// With every log mek can write turned on, from a failed call to a posted check, nothing that could be
/// used to act as the App is in the log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signed_delivery_becomes_a_check_and_no_credential_is_logged() {
    let pem = mek_testkit::rsa_key();
    let github = Arc::new(FakeGithub::new(&pem, Arc::new(System)));
    for (at, version) in [(1, "1.0.0"), (2, "1.0.1")] {
        let text = format!("version = 4\n[[package]]\nname = \"a\"\nversion = \"{version}\"\nsource = \"registry+x\"\n");
        github.lock_at(&sha(at), &text);
    }
    github.pull(5, &sha(2), &sha(1), &sha(1));
    // The first token arrives in a form mek doesn't expect: an error message must not quote it.
    github.trouble(Trouble::TokenAsText);
    let api = listen(github.clone()).await;

    let files = mek_testkit::Scratch::new("github-log");
    let log = files.join("log");
    let read_log = || std::fs::read_to_string(&log).unwrap_or_default();
    let mut command = serve_command();
    command.env("RUST_LOG", "trace").envs(FakeGithub::env(&pem, &api)).stderr(std::fs::File::create(&log).expect("a log"));
    let _mek = mek_testkit::spawn_group(&mut command).expect("spawn mek serve");
    let wait = |what: &'static str, text: &'static str| {
        until(&System, &mek_client::TokioSleeper, what, Budget::TEST, move || read_log().contains(text).then_some(()))
    };
    wait("mek to listen", "listening on ").await.expect("mek serve listens");
    let url = logged_url(&read_log(), "listening on ").expect("an address") + "/github/webhook";
    // At start mek reads the App's deliveries once, for the ones it missed while down.
    wait("mek's start", "asked GitHub again for the deliveries mek missed").await.expect("a line in the log");
    let at_start = github.credentials().len();

    let http = client(ClientOptions::default());
    let post = async |signature: Option<String>, event: &'static str, body: Vec<u8>| {
        let mut headers = vec![
            (HeaderName::from_static("content-type"), HeaderValue::from_static("application/json")),
            (HeaderName::from_static("x-github-delivery"), HeaderValue::from_static("72d3162e-cc78-11e3-81ab-4c9367dc0958")),
            (HeaderName::from_static("x-github-event"), HeaderValue::from_static(event)),
        ];
        headers.extend(signature.map(|s| (HeaderName::from_static("x-hub-signature-256"), s.parse().expect("a header"))));
        let answer = http.send(Method::POST, &url, &headers, Some(body.into())).await.expect("an answer");
        (answer.status, answer.json::<Value>().expect("JSON"))
    };
    let body = delivery("opened", 5);
    let wrong = Some(sign(b"another body"));
    for (signature, body) in [(None, body.clone()), (wrong, body.clone()), (Some("sha256=x".to_owned()), b"{".to_vec())] {
        let (status, answer) = post(signature, "pull_request", body).await;
        assert_eq!((status, &answer["error"]["code"]), (StatusCode::UNAUTHORIZED, &json!("unsigned")));
    }
    let long = vec![b' '; mek_github::MAX_DELIVERY + 1];
    assert_eq!(post(Some(sign(&long)), "pull_request", long).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(post(Some(sign(b"{}")), "pull_request", b"{}".to_vec()).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(post(Some(sign(b"{}")), "ping", b"{}".to_vec()).await, (StatusCode::OK, json!({"status": "ignored"})));
    assert_eq!(http.get(&url).await.expect("an answer").status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(github.credentials().len(), at_start, "none of these made mek ask GitHub anything");

    assert_eq!(post(Some(sign(&body)), "pull_request", body.clone()).await, (StatusCode::ACCEPTED, json!({"status": "queued"})));
    wait("the first attempt to fail", "gave up on a pull request").await.expect("an error in the log");
    assert_eq!(post(Some(sign(&body)), "pull_request", body).await.0, StatusCode::ACCEPTED);
    wait("the check", "looked at a pull request").await.expect("a line in the log");
    let checks = github.checks();
    let conclusions: Vec<&Value> = checks.iter().map(|c| &c["conclusion"]).collect();
    assert_eq!(conclusions, ["failure", "success"], "it said that it gave up, then judged: {checks:?}");
    let summary = checks[1]["output"]["summary"].as_str().expect("a summary");
    assert!(summary.contains("~ a 1.0.0 -> 1.0.1"), "lock-rules' own words: {summary}");

    let log = read_log();
    let key = FakeGithub::env(&pem, &api).into_iter().find(|(name, _)| *name == "MEK_GITHUB_APP_KEY").expect("the key").1;
    let mut secrets = github.credentials();
    assert!(secrets.len() > 8 && log.contains("hyper"), "{} credentials, and the HTTP library logs too", secrets.len());
    secrets.extend([SECRET.to_owned(), key[..40].to_owned()]);
    secrets.extend(pem.lines().filter(|l| !l.starts_with('-')).map(str::to_owned));
    for secret in secrets {
        assert!(!log.contains(&secret), "the log has {}…", &secret[..10.min(secret.len())]);
    }
}

/// "Re-run" on mek's check, over HTTP to the built `mek serve`: an event that isn't signed does nothing, the signed one
/// gets a round of its own, and the same one again none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rerun_of_meks_check_is_judged_again_once() {
    let pem = mek_testkit::rsa_key();
    let github = Arc::new(FakeGithub::new(&pem, Arc::new(System)));
    let lock = |checksum: &str| {
        format!("version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = \"registry+x\"\nchecksum = \"{checksum}\"\n")
    };
    github.lock_at(&sha(3), &lock("one"));
    github.lock_at(&sha(9), &lock("two"));
    github.file_at(&sha(9), "mek/pull-request.js", "await lockRules();");
    github.pull(5, &sha(2), &sha(3), &sha(1));
    github.merge(5, &sha(9));
    let api = listen(github.clone()).await;
    let files = mek_testkit::Scratch::new("github-rerun");
    let log = files.join("log");
    let read_log = || std::fs::read_to_string(&log).unwrap_or_default();
    let mut command = serve_command();
    command.env("RUST_LOG", "info").envs(FakeGithub::env(&pem, &api)).stderr(std::fs::File::create(&log).expect("a log"));
    let _mek = mek_testkit::spawn_group(&mut command).expect("spawn mek serve");
    let wait = |what: &'static str, text: &'static str| {
        until(&System, &mek_client::TokioSleeper, what, Budget::TEST, move || read_log().contains(text).then_some(()))
    };
    wait("mek to listen", "listening on ").await.expect("mek serve listens");
    let url = logged_url(&read_log(), "listening on ").expect("an address") + "/github/webhook";
    let http = client(ClientOptions::default());
    let post = async |signed: &[u8], event: &'static str, body: &[u8]| {
        let headers = [
            (HeaderName::from_static("content-type"), HeaderValue::from_static("application/json")),
            (HeaderName::from_static("x-github-delivery"), HeaderValue::from_static("72d3162e-cc78-11e3-81ab-4c9367dc0958")),
            (HeaderName::from_static("x-github-event"), HeaderValue::from_static(event)),
            (HeaderName::from_static("x-hub-signature-256"), sign(signed).parse().expect("a header")),
        ];
        http.send(Method::POST, &url, &headers, Some(body.to_vec().into())).await.expect("an answer").status
    };
    let verdicts = || {
        let checks = github.checks();
        let done = checks.iter().filter(|c| c["name"] == "mek" && c["status"] == "completed");
        done.map(|c| (c["conclusion"].clone(), c["external_id"].as_str().unwrap_or_default().to_owned())).collect::<Vec<_>>()
    };
    let posted = |n: usize| {
        let verdicts = &verdicts;
        until(&System, &mek_client::TokioSleeper, "the verdict", Budget::TEST, move || (verdicts().len() >= n).then_some(()))
    };

    let opened = delivery("opened", 5);
    assert_eq!(post(&opened, "pull_request", &opened).await, StatusCode::ACCEPTED);
    posted(1).await.expect("the first verdict");
    let rerun = rerun_delivery(&sha(2), 1, "mek");
    assert_eq!(post(b"another body", "check_run", &rerun).await, StatusCode::UNAUTHORIZED);
    assert_eq!(post(&rerun, "check_run", &rerun).await, StatusCode::ACCEPTED);
    posted(2).await.expect("the second verdict");
    assert_eq!(post(&rerun, "check_run", &rerun).await, StatusCode::ACCEPTED);
    wait("the copy to be ignored", "Covered").await.expect("a line in the log");
    let verdicts = verdicts();
    assert_eq!(verdicts.len(), 2, "{verdicts:?}");
    assert!(verdicts.iter().all(|(conclusion, _)| conclusion == "failure"), "the files are as they were: {verdicts:?}");
    assert_eq!(verdicts[1].1, format!("{} round 2", verdicts[0].1));
}

/// Strangers and GitHub can share a connection, for a proxy reuses its own: a delivery sent right after a
/// refused request, whose body mek doesn't read, arrives all the same. HTTP/2 needs one connection for all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_request_never_costs_the_next_one_its_connection() {
    let pem = mek_testkit::rsa_key();
    let github = Arc::new(FakeGithub::new(&pem, Arc::new(System)));
    let settings = FakeGithub::settings(&pem, "https://api.github.com");
    let (receiver, _worker) = mek_github::start(settings, github, Arc::new(System), mek_core::retry::Instant::default());
    let state = AppState::new(Config { github: Some(receiver), ..Config::default() });
    let peers = Arc::new(Mutex::new(BTreeSet::new()));
    let seen = peers.clone();
    let app = mek_server::router(state.clone()).layer(axum::middleware::map_request(move |request: Request| {
        let peer = request.extensions().get::<ConnectInfo<SocketAddr>>().expect("a peer").0;
        seen.lock().expect("not poisoned").insert(peer);
        std::future::ready(request)
    }));
    let srv = Server::start_app(app, state, None).await;
    let url = srv.url("http", "/github/webhook");
    let headers = |signature: String| {
        let pairs = [
            ("content-type", "application/json".to_owned()),
            ("x-github-delivery", "72d3162e-cc78-11e3-81ab-4c9367dc0958".to_owned()),
            ("x-github-event", "ping".to_owned()),
            ("x-hub-signature-256", signature),
        ];
        pairs.map(|(name, value)| (HeaderName::from_static(name), value.parse::<HeaderValue>().expect("a header")))
    };
    for h2c in [false, true] {
        let http = client(ClientOptions { h2c, ..ClientOptions::default() });
        peers.lock().expect("not poisoned").clear();
        // Several senders at once keep the machine busy, so that a connection's end is often seen too late.
        let mut senders = tokio::task::JoinSet::new();
        for sender in 0..16_usize {
            let (http, url, made_up, signed) = (http.clone(), url.clone(), headers("made up".to_owned()), headers(sign(b"{}")));
            senders.spawn(async move {
                let mut lost = Vec::new();
                for round in 0..100_usize {
                    let body = vec![b' '; ((sender + round) % 20) * 8 * 1024 + 1];
                    for (headers, body, status) in [(&made_up, body, StatusCode::UNAUTHORIZED), (&signed, b"{}".to_vec(), StatusCode::OK)] {
                        match http.send(Method::POST, &url, headers, Some(body.into())).await {
                            Ok(answer) => assert_eq!(answer.status, status),
                            Err(error) => lost.push(format!("wanted {status}: {error:?}")),
                        }
                    }
                }
                lost
            });
        }
        let lost = senders.join_all().await.concat();
        assert!(lost.is_empty(), "h2c {h2c}: {} of 3200 answers lost: {:#?}", lost.len(), BTreeSet::from_iter(&lost));
        let connections = peers.lock().expect("not poisoned").len();
        assert!(!h2c || connections == 1, "{connections} connections");
    }
    srv.shutdown().await;
}

/// A missing or malformed setting of the App costs the checks, not the server: it starts and is healthy, the
/// webhook is off, and the log names the setting without its value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_github_setting_turns_the_webhook_off_and_nothing_else() {
    let pem = mek_testkit::rsa_key();
    let env = FakeGithub::env(&pem, "https://api.github.com");
    let http = client(ClientOptions::default());
    for name in ["MEK_GITHUB_APP_ID", "MEK_GITHUB_APP_KEY", "MEK_GITHUB_WEBHOOK_SECRET", "MEK_GITHUB_REPOSITORIES"] {
        for bad in [None, Some("bad-value")] {
            let mut settings: Vec<(&str, &str)> = env.iter().filter(|(n, _)| *n != name).map(|(n, v)| (*n, v.as_str())).collect();
            settings.extend(bad.map(|value| (name, value)));
            let (_mek, log) = serve_with(&settings);
            let url = logged_url(&log, "listening on ").unwrap_or_else(|| panic!("mek serve never listened:\n{log}"));
            assert!(log.contains("the GitHub App is off") && log.contains(&format!("{name} is not ")), "{log}");
            assert!(!log.contains("bad-value") && !log.contains(SECRET), "{log}");
            assert_eq!(http.get(&format!("{url}/healthz")).await.expect("healthz").status, StatusCode::OK);
            let webhook = http.send(Method::POST, &format!("{url}/github/webhook"), &[], None).await.expect("an answer");
            assert_eq!(webhook.status, StatusCode::NOT_FOUND);
        }
    }
}

/// ci/github-app.html is the App-creation template: it asks for what mek uses in this step and no
/// more, and carries no install-specific name (scripts/github-app.sh substitutes them).
#[test]
fn the_app_form_asks_for_what_mek_uses() {
    let page = repo_file("ci/github-app.html");
    let manifest = page.split("name=\"manifest\" value='").nth(1).and_then(|r| r.split('\'').next()).expect("a manifest");
    let manifest: Value = serde_json::from_str(manifest).expect("the manifest is JSON");
    let permissions: serde_json::Map<String, Value> =
        mek_github::PERMISSIONS.iter().map(|(name, level)| ((*name).to_owned(), json!(level))).collect();
    assert_eq!(manifest["default_permissions"], Value::Object(permissions.clone()));
    assert_eq!(manifest["default_events"], json!(mek_github::EVENTS));
    assert_eq!(manifest["public"], json!(false), "only its owner can install it");
    // Every name is a placeholder the script substitutes, so a second hoster changes settings, not
    // this file.
    assert_eq!(manifest["hook_attributes"]["url"].as_str(), Some("{{URL}}/github/webhook"));
    for name in ["tinkworks", "mek.fly.dev"] {
        assert!(!page.contains(name), "ci/github-app.html hardcodes {name}");
    }
    assert!(repo_file("crates/mek-server/src/api.rs").contains(".route(\"/github/webhook\""));

    let hosting = repo_file("docs/hosting.md");
    let script = repo_file("scripts/github-app.sh");
    assert!(hosting.contains("\n   scripts/github-app.sh\n"), "docs/hosting.md says how to run it");
    for name in ["MEK_GITHUB_APP_ID", "MEK_GITHUB_APP_KEY", "MEK_GITHUB_WEBHOOK_SECRET"] {
        assert!(script.contains(&format!("\"{name}=\\(")), "scripts/github-app.sh doesn't set {name}");
        assert!(!repo_file("fly.toml").contains(&format!("{name} =")), "{name} is a Fly secret");
    }
    // The defaults exist and the script substitutes every placeholder, so another install sets
    // environment variables and edits no file.
    for default in ["FLY_APP:-mek", "MEK_GITHUB_ORGANIZATION:-tinkworks", "MEK_GITHUB_REPOSITORY:-tinkworks/mek"] {
        assert!(script.contains(default), "scripts/github-app.sh lost its default {default}");
    }
    for name in ["{{APP_NAME}}", "{{ORGANIZATION}}", "{{REPOSITORY}}", "{{URL}}"] {
        assert!(page.contains(name), "ci/github-app.html has no {name} placeholder");
        assert!(script.contains(&format!("s|{name}|")), "scripts/github-app.sh doesn't substitute {name}");
    }
    assert!(hosting.contains("gh variable set FLY_APP"), "docs/hosting.md doesn't set FLY_APP");
    assert!(hosting.contains("gh variable set MEK_URL"), "docs/hosting.md doesn't set MEK_URL");
    assert!(hosting.contains("gh variable set MEK_GITHUB_REPOSITORIES"), "docs/hosting.md doesn't set MEK_GITHUB_REPOSITORIES");
    for name in permissions.keys() {
        let shown = name.replace('_', " ");
        assert!(hosting.to_lowercase().contains(&format!("| {shown} |")), "docs/hosting.md doesn't explain {shown}");
    }
}

/// Every answer has a limit: GitHub's API can send a file as long as a pull request makes it.
#[tokio::test]
async fn the_http_client_stops_at_its_limit() {
    let github = Arc::new(FakeGithub::new(&mek_testkit::rsa_key(), Arc::new(System)));
    let url = listen(github).await;
    let with = |max_body| client(ClientOptions { max_body, ..ClientOptions::default() });
    let length = with(None).get(&url).await.expect("no limit").body.len();
    assert_eq!(with(Some(length)).get(&url).await.expect("just fits").body.len(), length);
    let error = with(Some(length - 1)).get(&url).await.expect_err("one byte too many");
    assert!(matches!(error, mek_client::Error::TooLarge(_)), "{error}");
}

/// `mek trust-ids backfill`, the built command over HTTP and on the test database (mek#540): the dry run writes
/// nothing, the real one binds the owner GitHub confirms and lists the rest, and again it changes nothing. No
/// credential is printed.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trust_ids_backfill_on_test_backend() {
    use mek_settings::trust::conformance::VersionBefore as _;
    use mek_settings::trust::{AccountStore as _, Level, Store as _};
    let Some((db, _pool, trust, _)) = super::trust_on_test_backend().await else { return };
    let name = |text: &str| mek_settings::action::Name::new(text).expect("a name");
    let account = |login: &str, id| mek_settings::trust::conformance::account_with(&name(login), id);
    for tenant in ["acme", "elsewhere"] {
        trust.found_before(&name(tenant), &name("olive")).await.expect("found by the version before");
    }
    let pem = mek_testkit::rsa_key();
    let github = Arc::new(FakeGithub::new(&pem, Arc::new(System)));
    github.account("acme", 1, "Organization");
    github.account("olive", 2, "User");
    github.installed("acme");
    github.member("acme", "olive", "admin", "active");
    let api = listen(github.clone()).await;
    let run = async |args: &[&str]| {
        let mut command = std::process::Command::new(super::mek_bin());
        command.args(["trust-ids", "backfill"]).args(args).env("DATABASE_URL", db.url()).envs(FakeGithub::env(&pem, &api));
        let out = tokio::task::spawn_blocking(move || command.output()).await.expect("join").expect("mek runs");
        let (said, log) = (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
        assert!(out.status.success(), "{said}{log}");
        assert!(github.credentials().iter().all(|c| !said.contains(c) && !log.contains(c)), "no credential");
        said
    };
    let (acme, olive) = (account("acme", 1), account("olive", 2));

    let dry = run(&["--dry-run"]).await;
    assert!(
        dry.contains("would bind: acme (1), owner olive (2)") && dry.contains("no id: elsewhere, owner olive: the App is not"),
        "{dry}"
    );
    assert!(trust.ladders().await.expect("ladders").iter().all(|l| l.tenant_ids.is_empty()), "nothing written");
    let done = run(&[]).await;
    assert!(done.contains("bound 1, already bound 0, left without an id 1"), "{done}");
    assert_eq!(trust.level_of_account(&acme, &olive).await, Ok(Level::Owner));
    assert!(trust.level_of_account(&acme, &account("olive", 7)).await.is_err(), "a reused login");
    let again = run(&[]).await;
    assert!(again.contains("bound 0, already bound 1, left without an id 1"), "{again}");
}

/// A run's trace on the fake GitHub and the run stores: each request and each query is there, and in Postgres the wait for a
/// connection apart from the query it is for (mek#191).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_runs_trace_has_its_requests_and_queries_on_test_backend() {
    a_runs_trace(None).await;
    if let Some(db) = super::test_database().await {
        a_runs_trace(Some(&db)).await;
    }
}

async fn a_runs_trace(db: Option<&super::TestDb>) {
    let (store, posted): (Arc<dyn mek_runs::Store>, Arc<dyn mek_runs::Posted>) = match db {
        None => (Arc::new(mek_runs::MemStore::default()), Arc::new(mek_runs::MemPosted::default())),
        #[cfg(feature = "postgres")]
        Some(db) => {
            super::test_migrator(Some(db)).up_all().await.expect("migrate");
            let pool = mek_db::pg::pool(db.url(), 4).expect("pool");
            (Arc::new(mek_runs::PgStore::new(pool.clone())), Arc::new(mek_runs::PgPosted::new(pool)))
        }
        #[cfg(not(feature = "postgres"))]
        Some(db) => match *db {},
    };
    let pem = mek_testkit::rsa_key();
    let github = Arc::new(FakeGithub::new(&pem, Arc::new(System)));
    for at in [3, 9] {
        github.lock_at(&sha(at), "version = 4\n");
        github.file_at(&sha(at), "mek/pull-request.js", "await lockRules();");
    }
    github.pull(5, &sha(2), &sha(3), &sha(1));
    github.merge(5, &sha(9));
    let settings = FakeGithub::settings(&pem, "https://api.github.com");
    let (receiver, worker) = mek_github::start(settings, github, Arc::new(System), mek_client::TokioSleeper);
    let worker = worker.with_runs(store.clone()).with_posted(posted);
    let body = delivery("opened", 5);
    let signature = mek_github::Signature::parse(sign(&body).as_bytes()).expect("a signature");
    let answer = receiver.deliver(&signature, Some(b"pull_request"), None, &body).await;
    assert_eq!(answer, mek_github::Answer::Queued);
    // It works until the queue is empty.
    worker.run(std::future::ready(())).await;

    let run = store.recent(None).await.expect("the runs").remove(0).run;
    assert!(run.outcome.is_some(), "{run:?}");
    let trace = store.traces(run.id).await.expect("its traces").remove(0);
    let names = |of: &str| trace.spans().map(|(_, s)| s.name.as_str()).filter(|name| name.starts_with(of)).collect::<Vec<_>>();
    assert_eq!(names("runs."), ["runs.end_others", "runs.open", "runs.call", "runs.finish", "runs.end", "runs.look"], "{trace}");
    assert!(names("posted.").ends_with(&["posted.begin", "posted.end"]), "{trace}");
    assert_eq!(names("github ").last(), Some(&"github POST /repos/{owner}/{repo}/check-runs"), "{trace}");
    for (id, query) in trace.spans().filter(|(_, s)| s.name.starts_with("runs.") || s.name.starts_with("posted.")) {
        let waits = trace.children(id).filter(|(_, wait)| wait.name == "postgres.connection").count();
        assert_eq!(waits, usize::from(db.is_some()), "{}: {trace}", query.name);
        assert!(query.attributes.contains_key("rows"), "{query:?}");
        assert_eq!(trace.unattributed(id), Some(0), "the rest is the query: {trace}");
    }
}
