//! A box run over a deploy (#387): two meks on one database, one provider and one GitHub, with the handover between them.

use super::*;
use crate::state::Config;
use crate::{Daemon as Intake, DaemonToken};
use axum::Router;
use axum::http::{Request as HttpRequest, header};
use mek_core::cache::BoxFut;
use mek_core::clock::Fake;
use mek_github::fake::{FakeGithub, REPOSITORY};
use mek_machines::board::Board;
use mek_machines::dispatch::Dispatcher;
use mek_machines::job::{Ending, Phases, token as job_token};
use mek_machines::ledger::Budget;
use mek_machines::{Bookings as _, Cents, FakeProvider, List as _, MemBookings};
use runs::MemBoxRuns;
use std::collections::BTreeMap;
use tower::ServiceExt as _;

const SECRET: &[u8] = b"a secret of thirty-two characters";
const OPERATOR: &str = "the-operators-daemon-token-for-tests";

/// What outlives a mek.
struct World {
    clock: Arc<Fake>,
    github: Arc<FakeGithub>,
    pem: String,
    provider: Arc<FakeProvider>,
    bookings: Arc<MemBookings>,
    kept: Arc<MemBoxRuns>,
}

/// One mek.
struct Mek {
    app: Router,
    api: Arc<BoxApi>,
    board: Arc<Board>,
    /// What ends its work on machines before it lets the next mek act.
    stop: watch::Sender<bool>,
}

impl World {
    async fn new() -> World {
        let clock = Arc::new(Fake::at_unix(1_766_000_000));
        let pem = mek_testkit::rsa_key();
        let bookings = Arc::new(MemBookings::new());
        let budget = Budget { limit: Cents(10_000), server: Cents::ZERO, warns: false };
        bookings.set_budget("box:octo", budget).await.expect("budget");
        World {
            github: Arc::new(FakeGithub::new(&pem, clock.clone())),
            provider: Arc::new(FakeProvider::new(clock.clone())),
            kept: Arc::default(),
            clock,
            pem,
            bookings,
        }
    }

    fn mek(&self) -> Mek {
        self.mek_on(self.kept.clone())
    }

    /// A mek that keeps its runs in `kept`.
    fn mek_on(&self, kept: Arc<dyn BoxRuns>) -> Mek {
        let board = Arc::new(Board::new(SECRET.to_vec()));
        let ids: Arc<dyn mek_core::idgen::IdGen> = Arc::new(mek_core::idgen::Random::default());
        let (provider, bookings) = (self.provider.clone(), self.bookings.clone());
        let dispatcher = Dispatcher::new(provider, bookings, board.clone(), self.clock.clone(), ids, "https://mek.example");
        let (stop, stopping) = watch::channel(false);
        let machines = Arc::new(mek_github::Stoppable::new(Arc::new(Arc::new(dispatcher)), stopping));
        let settings = FakeGithub::settings(&self.pem, "https://api.github.com");
        let (_, worker) = mek_github::start(settings, self.github.clone(), self.clock.clone(), mek_client::TokioSleeper);
        let boxes = worker.with_machines(machines).boxes(BTreeMap::from([(REPOSITORY.to_owned(), 100)])).expect("machines");
        let api = BoxApi::new(boxes, board.clone()).held_until(Arc::new(|| true)).with_runs(kept, self.clock.clone());
        let api = Arc::new(api);
        let store = Arc::new(crate::unpushed::MemUnpushed::new());
        let app = crate::router(crate::AppState::new(Config {
            clock: self.clock.clone(),
            daemon: Some(Intake::new(DaemonToken::new(OPERATOR.to_owned()), store, self.clock.clone())),
            machine_jobs: Some(board.clone()),
            boxes: Some(api.clone()),
            ..Config::default()
        }));
        Mek { app, api, board, stop }
    }

    /// The job's machine, once it runs.
    async fn started(&self, job: &str) {
        while self.bookings.get(job).await.expect("store").is_none_or(|b| b.machine.is_none()) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

impl Mek {
    async fn ask(&self, method: &str, path: &str, token: &str, body: impl Into<Body>) -> (StatusCode, Value) {
        let request = HttpRequest::builder().method(method).uri(path).header(header::AUTHORIZATION, format!("Bearer {token}"));
        let answer = self.app.clone().oneshot(request.body(body.into()).expect("request")).await.expect("answer");
        let status = answer.status();
        let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX).await.expect("body");
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// Starts a run: its id and its job's.
    async fn run(&self) -> (String, String) {
        let (status, answer) = self.ask_to_run().await;
        assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
        let text = |k: &str| answer[k].as_str().expect("text").to_owned();
        (text("run"), text("job"))
    }

    async fn ask_to_run(&self) -> (StatusCode, Value) {
        let manifest = json!({
            "version": 1, "repository": REPOSITORY, "base": "a".repeat(40), "ref": "work", "worktree": "b".repeat(64),
            "files": [], "skipped": [],
        });
        let body = json!({"manifest": manifest, "argv": ["cargo", "test"], "size": "8x"}).to_string();
        self.ask("POST", "/api/v1/box/runs", OPERATOR, body).await
    }

    async fn machine_says(&self, job: &str, text: &'static str) -> StatusCode {
        self.ask("POST", &format!("/machine/jobs/{job}/log"), &job_token(SECRET, job), text).await.0
    }

    async fn machine_reports(&self, job: &str) -> StatusCode {
        let report = Report {
            ending: Ending::Failed,
            exit: Some(7),
            summary: "7 is what it said".to_owned(),
            phases: Phases::default(),
            parts: None,
            output_base: None,
        };
        let body = serde_json::to_string(&report).expect("json");
        self.ask("POST", &format!("/machine/jobs/{job}/report"), &job_token(SECRET, job), body).await.0
    }

    /// The log from `from` on, for a follower that knows of `lost` losses.
    async fn log(&self, run: &str, from: u64, lost: u64) -> (StatusCode, Value) {
        self.ask("GET", &format!("/api/v1/box/runs/{run}/log?from={from}&lost={lost}"), OPERATOR, Body::empty()).await
    }

    /// As `mek serve` stops, once its listener is closed.
    async fn stops(&self) {
        self.api.hand_over().await;
        self.stop.send_replace(true);
    }

    /// Waits until the board has `job`: this mek goes on with it.
    async fn goes_on_with(&self, job: &str) {
        while !self.board.has(job) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

fn text(piece: &Value) -> String {
    let data = base64::engine::general_purpose::STANDARD.decode(piece["data"].as_str().expect("data")).expect("base64");
    String::from_utf8(data).expect("text")
}

/// Reads to the end as `mek box run` does: the output from `from` on, and the answer that ended it.
async fn to_the_end(mek: &Mek, run: &str, mut from: u64, lost: u64) -> (String, Value) {
    let mut said = String::new();
    loop {
        let (status, piece) = mek.log(run, from, lost).await;
        assert_eq!(status, StatusCode::OK, "{piece}");
        said.push_str(&text(&piece));
        from = piece["next"].as_u64().expect("next");
        if piece["done"] == true {
            return (said, piece);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_run_started_before_a_deploy_is_followed_to_its_result_after_it() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    assert_eq!(old.machine_says(&job, "one\ntwo\n").await, StatusCode::NO_CONTENT);
    let (_, piece) = old.log(&run, 0, 0).await;
    assert_eq!((text(&piece).as_str(), piece["next"].as_u64()), ("one\ntwo\n", Some(8)));
    // More comes that the follower hasn't read when the old mek stops.
    assert_eq!(old.machine_says(&job, "three\n").await, StatusCode::NO_CONTENT);

    // The new one serves already: it can't say yet, to the follower or the machine, and both ask again.
    let new = world.mek();
    assert_eq!(new.log(&run, 8, 0).await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(new.machine_says(&job, "four\n").await, StatusCode::NOT_FOUND);
    old.stops().await;
    new.api.resume().await;
    new.goes_on_with(&job).await;
    assert_eq!(new.machine_says(&job, "four\n").await, StatusCode::NO_CONTENT);
    assert_eq!(new.machine_reports(&job).await, StatusCode::NO_CONTENT);

    let (said, end) = to_the_end(&new, &run, 8, 0).await;
    assert_eq!(said, "three\nfour\n", "nothing twice and nothing missing");
    assert_eq!((end["ending"].as_str(), end["exit"].as_i64(), end["lost"].as_u64()), (Some("failed"), Some(7), Some(0)));
    assert_eq!(world.provider.running(), [], "its machine is stopped");
    assert_eq!(world.provider.list().await.expect("list").len(), 1, "and there was no other");
    assert!(world.bookings.get(&job).await.expect("store").expect("booked").closed);
    assert_eq!(new.log("nosuchrun", 0, 0).await.0, StatusCode::NOT_FOUND);

    // A third mek still tells how it ended, and runs nothing again.
    new.stops().await;
    let third = world.mek();
    third.api.resume().await;
    let (said, end) = to_the_end(&third, &run, 0, 0).await;
    assert_eq!((said.as_str(), end["exit"].as_i64()), ("one\ntwo\nthree\nfour\n", Some(7)));
    assert_eq!(world.provider.list().await.expect("list").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_report_the_old_mek_took_as_it_stopped_is_not_lost() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    assert_eq!(old.machine_says(&job, "all of it\n").await, StatusCode::NO_CONTENT);
    // It stops acting on machines before the report comes, so its own end of the run never does.
    old.stop.send_replace(true);
    assert_eq!(old.machine_reports(&job).await, StatusCode::NO_CONTENT);
    old.stops().await;

    let new = world.mek();
    new.api.resume().await;
    let (said, end) = to_the_end(&new, &run, 0, 0).await;
    assert_eq!((said.as_str(), end["ending"].as_str(), end["exit"].as_i64()), ("all of it\n", Some("failed"), Some(7)));
    assert_eq!(world.provider.running(), [], "the new one stopped the machine");
    assert!(world.bookings.get(&job).await.expect("store").expect("booked").closed, "and paid for it");
}

#[tokio::test(start_paused = true)]
async fn after_a_crash_the_follower_gets_the_rest_of_the_log_and_the_result() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    assert_eq!(old.machine_says(&job, "a long first part\n").await, StatusCode::NO_CONTENT);
    // No handover: the process is gone.
    old.stop.send_replace(true);

    let new = world.mek();
    new.api.resume().await;
    new.goes_on_with(&job).await;
    assert_eq!(new.machine_says(&job, "rest\n").await, StatusCode::NO_CONTENT);
    let (_, piece) = new.log(&run, 18, 0).await;
    assert_eq!((text(&piece).as_str(), piece["next"].as_u64(), piece["lost"].as_u64()), ("rest\n", Some(5), Some(1)));
    assert_eq!(new.machine_reports(&job).await, StatusCode::NO_CONTENT);
    let (said, end) = to_the_end(&new, &run, 5, 1).await;
    assert_eq!((said.as_str(), end["exit"].as_i64()), ("", Some(7)));
}

#[tokio::test(start_paused = true)]
async fn a_run_whose_machine_ended_meanwhile_ends_and_is_not_run_again() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    assert_eq!(old.machine_says(&job, "so far\n").await, StatusCode::NO_CONTENT);
    old.stops().await;
    let machine = world.provider.running().pop().expect("its machine");
    world.provider.exit(&machine, false);

    let new = world.mek();
    new.api.resume().await;
    let (said, end) = to_the_end(&new, &run, 0, 0).await;
    assert_eq!((said.as_str(), end["ending"].as_str(), end["exit"].as_i64()), ("so far\n", Some("none"), None));
    assert_eq!(world.provider.list().await.expect("list").len(), 1, "no second machine");
}

/// A store whose first `take` fails, as a database that wakes does.
struct FirstTakeFails {
    store: Arc<MemBoxRuns>,
    failed: AtomicBool,
}

impl BoxRuns for FirstTakeFails {
    fn add<'a>(&'a self, run: &'a NewRun, forget_ms: u64) -> BoxFut<'a, Result<(), runs::StoreError>> {
        self.store.add(run, forget_ms)
    }

    fn reported<'a>(&'a self, job: &'a str, report: &'a str, log: &'a [u8]) -> BoxFut<'a, Result<(), runs::StoreError>> {
        self.store.reported(job, report, log)
    }

    fn ended<'a>(&'a self, run: &'a str, ended: &'a str, log: &'a [u8], at_ms: u64) -> BoxFut<'a, Result<(), runs::StoreError>> {
        self.store.ended(run, ended, log, at_ms)
    }

    fn hand_over<'a>(&'a self, run: &'a str, log: &'a [u8]) -> BoxFut<'a, Result<(), runs::StoreError>> {
        self.store.hand_over(run, log)
    }

    fn take(&self, forget_ms: u64, ended_bytes: usize) -> BoxFut<'_, Result<Vec<Left>, runs::StoreError>> {
        if self.failed.swap(true, Ordering::AcqRel) {
            return self.store.take(forget_ms, ended_bytes);
        }
        Box::pin(std::future::ready(Err(runs::StoreError("the database wakes".to_owned()))))
    }
}

#[tokio::test(start_paused = true)]
async fn no_run_starts_while_the_earlier_ones_are_still_being_read() {
    let world = World::new().await;
    let store = Arc::new(FirstTakeFails { store: world.kept.clone(), failed: AtomicBool::new(false) });
    let mek = world.mek_on(store.clone());
    // The gate is open. The first read fails, and the next comes only after a pause.
    let resuming = tokio::spawn({
        let api = mek.api.clone();
        async move { api.resume().await }
    });
    while !store.failed.load(Ordering::Acquire) {
        tokio::task::yield_now().await;
    }
    assert!(!resuming.is_finished());
    let (status, answer) = mek.ask_to_run().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");
    resuming.await.expect("resumed");

    let (run, job) = mek.run().await;
    world.started(&job).await;
    assert_eq!(mek.machine_says(&job, "mine\n").await, StatusCode::NO_CONTENT);
    assert_eq!(mek.machine_reports(&job).await, StatusCode::NO_CONTENT);
    let (said, end) = to_the_end(&mek, &run, 0, 0).await;
    assert_eq!((said.as_str(), end["exit"].as_i64()), ("mine\n", Some(7)));
}

#[tokio::test(start_paused = true)]
async fn a_mek_never_takes_its_own_run_over() {
    let world = World::new().await;
    let mek = world.mek();
    mek.api.resume().await;
    let (run, job) = mek.run().await;
    world.started(&job).await;
    assert_eq!(mek.machine_says(&job, "one\n").await, StatusCode::NO_CONTENT);
    mek.api.resume().await;
    // What a second follow of the same job would do by now.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(world.provider.running().len(), 1, "its machine still works");
    assert_eq!(mek.machine_says(&job, "two\n").await, StatusCode::NO_CONTENT);
    assert_eq!(mek.machine_reports(&job).await, StatusCode::NO_CONTENT);
    let (said, end) = to_the_end(&mek, &run, 0, 0).await;
    assert_eq!((said.as_str(), end["exit"].as_i64()), ("one\ntwo\n", Some(7)));
}
