//! A box run over a deploy (#387): two meks on one database, one provider and one GitHub, with the handover between them.

use super::*;
use crate::state::Config;
use crate::{Daemon as Intake, DaemonToken};
use axum::Router;
use axum::http::{Request as HttpRequest, header};
use mek_core::cache::BoxFut;
use mek_core::clock::{Clock as _, Fake};
use mek_git::fake::{FakeS3, Fault};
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
    s3: Arc<FakeS3>,
    settings: Arc<mek_settings::store::MemStore>,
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
            s3: Arc::new(FakeS3::new(clock.clone())),
            settings: Arc::new(mek_settings::store::MemStore::new()),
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
        let api = api.with_logs(Arc::new(Logs::new(self.s3.bucket(), self.s3.clone(), self.clock.clone())));
        let api = api.with_sign_in(SECRET.to_vec(), "Iv1.client".to_owned(), self.clock.clone());
        let api = Arc::new(api.with_settings(self.settings.clone()));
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
        self.ask_to_run_command(&["cargo", "test"]).await
    }

    async fn ask_to_run_command(&self, argv: &[&str]) -> (StatusCode, Value) {
        self.ask_to_run_as(OPERATOR, argv).await
    }

    async fn ask_to_run_as(&self, token: &str, argv: &[&str]) -> (StatusCode, Value) {
        let manifest = json!({
            "version": 1, "repository": REPOSITORY, "base": "a".repeat(40), "ref": "work", "worktree": "b".repeat(64),
            "files": [], "skipped": [],
        });
        let body = json!({"manifest": manifest, "argv": argv, "size": "8x"}).to_string();
        self.ask("POST", "/api/v1/box/runs", token, body).await
    }

    async fn machine_says(&self, job: &str, text: &str) -> StatusCode {
        self.ask("POST", &format!("/machine/jobs/{job}/log"), &job_token(SECRET, job), text.to_owned()).await.0
    }

    async fn machine_reports(&self, job: &str) -> StatusCode {
        self.machine_reports_that(job, "7 is what it said").await
    }

    async fn machine_reports_that(&self, job: &str, summary: &str) -> StatusCode {
        let report = Report {
            ending: Ending::Failed,
            exit: Some(7),
            summary: summary.to_owned(),
            phases: Phases::default(),
            parts: None,
            output_base: None,
            compared: true,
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
    fn add<'a>(&'a self, run: &'a NewRun, now_ms: u64) -> BoxFut<'a, Result<(), runs::StoreError>> {
        self.store.add(run, now_ms)
    }

    fn reported<'a>(&'a self, job: &'a str, report: &'a str, log: &'a Kept) -> BoxFut<'a, Result<(), runs::StoreError>> {
        self.store.reported(job, report, log)
    }

    fn ended<'a>(&'a self, run: &'a str, ended: &'a str, log: &'a Kept, at_ms: u64) -> BoxFut<'a, Result<(), runs::StoreError>> {
        self.store.ended(run, ended, log, at_ms)
    }

    fn hand_over<'a>(&'a self, run: &'a str, log: &'a Kept, masking: &'a str) -> BoxFut<'a, Result<(), runs::StoreError>> {
        self.store.hand_over(run, log, masking)
    }

    fn lose<'a>(&'a self, run: &'a str) -> BoxFut<'a, Result<(), runs::StoreError>> {
        self.store.lose(run)
    }

    fn take(&self, now_ms: u64) -> BoxFut<'_, Result<Vec<Left>, runs::StoreError>> {
        if self.failed.swap(true, Ordering::AcqRel) {
            return self.store.take(now_ms);
        }
        Box::pin(std::future::ready(Err(runs::StoreError("the database wakes".to_owned()))))
    }

    fn find<'a>(&'a self, run: &'a str, now_ms: u64) -> BoxFut<'a, Result<Option<Left>, runs::StoreError>> {
        self.store.find(run, now_ms)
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

impl World {
    /// What the store holds of the one run, and its log, which is in the bucket and not in the store.
    fn stored(&self) -> (Left, Vec<u8>) {
        let left = self.kept.all().remove(0);
        let log = match &left.log {
            Kept::At(key) => self.s3.get(key).expect("the log").to_vec(),
            Kept::Here(log) => {
                assert!(log.is_empty(), "a log in the store: {left:?}");
                Vec::new()
            }
        };
        (left, log)
    }
}

/// A token GitHub's would look like, made here so that no scanner flags this file.
fn secret() -> String {
    format!("ghp_{}", "a1B2c3D4".repeat(5))
}

#[tokio::test(start_paused = true)]
async fn no_secret_in_the_output_is_stored_and_the_follower_misses_no_byte() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    let secret = secret();
    // The deploy cuts the second one in two.
    let (first, second) = (format!("with {secret} in\nand {}", &secret[..9]), format!("{} too\nthe end\n", &secret[9..]));
    assert_eq!(old.machine_says(&job, &first).await, StatusCode::NO_CONTENT);
    let (_, piece) = old.log(&run, 0, 0).await;
    assert_eq!(text(&piece), first, "its developer sees their own output");
    old.stops().await;
    let handed = world.stored().1;
    let masked = format!("with {} in\nand {}", "*".repeat(44), "*".repeat(9));
    assert_eq!(String::from_utf8(handed).expect("text"), masked);

    let new = world.mek();
    new.api.resume().await;
    new.goes_on_with(&job).await;
    assert_eq!(new.machine_says(&job, &second).await, StatusCode::NO_CONTENT);
    assert_eq!(new.machine_reports_that(&job, &format!("failed with {secret}")).await, StatusCode::NO_CONTENT);
    let (said, end) = to_the_end(&new, &run, u64::try_from(first.len()).expect("small"), 0).await;
    assert_eq!((said, end["exit"].as_i64()), (second, Some(7)), "from the byte it was at");
    while world.stored().0.ended.is_none() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let (ended, log) = world.stored();
    let rest = format!("{}\nthe end\n", "*".repeat(39));
    assert_eq!(String::from_utf8(log).expect("text"), format!("{masked}{rest}"));
    let all = format!("{ended:?}");
    assert!(!all.contains(&secret[9..]) && !all.contains("a1B2"), "{all}");
    assert!(all.contains("failed with [masked]"), "{all}");
}

#[tokio::test(start_paused = true)]
async fn a_report_is_stored_masked_too() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (_, job) = old.run().await;
    world.started(&job).await;
    old.stop.send_replace(true);
    assert_eq!(old.machine_says(&job, &format!("with {}\n", secret())).await, StatusCode::NO_CONTENT);
    assert_eq!(old.machine_reports_that(&job, &format!("failed with {}", secret())).await, StatusCode::NO_CONTENT);
    let (kept, log) = world.stored();
    assert!(kept.report.as_ref().is_some_and(|report| report.contains("failed with [masked]")), "{kept:?}");
    assert_eq!(log, format!("with {}\n", "*".repeat(44)).into_bytes());
}

#[tokio::test(start_paused = true)]
async fn after_a_crash_the_rest_of_a_line_is_not_stored_as_it_may_end_a_secret() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    assert_eq!(old.machine_says(&job, "API_KEY=hun").await, StatusCode::NO_CONTENT);
    old.stop.send_replace(true);
    let new = world.mek();
    new.api.resume().await;
    new.goes_on_with(&job).await;
    assert_eq!(new.machine_says(&job, "ter2\nplain words\n").await, StatusCode::NO_CONTENT);
    assert_eq!(text(&new.log(&run, 0, 1).await.1), "ter2\nplain words\n");
    new.stops().await;
    assert_eq!(world.stored().1, b"****\nplain words\n");
}

#[tokio::test(start_paused = true)]
async fn a_command_that_may_hold_a_secret_is_not_stored_and_its_run_goes_on() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (status, answer) = old.ask_to_run_command(&["deploy", "--token", "hunter2"]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    let (run, job) = (answer["run"].as_str().expect("run"), answer["job"].as_str().expect("job"));
    world.started(job).await;
    assert_eq!(old.board.spec(job).expect("posted").argv, ["deploy", "--token", "hunter2"]);
    let kept = world.stored().0;
    assert!(!kept.new.request.contains("hunter2") && kept.new.request.contains(REPOSITORY), "{kept:?}");
    old.stops().await;

    let new = world.mek();
    new.api.resume().await;
    new.goes_on_with(job).await;
    // For a machine that hasn't asked for its job before: it says so, and runs nothing else.
    assert_eq!(new.board.spec(job).expect("posted").argv, ["sh", "-c", NOT_KEPT]);
    assert_eq!(new.machine_reports(job).await, StatusCode::NO_CONTENT);
    assert_eq!(to_the_end(&new, run, 0, 0).await.1["exit"].as_i64(), Some(7));
}

#[tokio::test(start_paused = true)]
async fn an_ended_run_is_read_again_by_its_developer_for_7_days_and_by_nobody_else() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    assert_eq!(old.machine_says(&job, "all of it\n").await, StatusCode::NO_CONTENT);
    assert_eq!(old.machine_reports(&job).await, StatusCode::NO_CONTENT);
    while world.stored().0.ended.is_none() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let olive = |login: &str| Who::Developer(Developer { login: login.to_owned(), id: Some(2) });
    world.clock.advance(Duration::from_hours(24));
    let new = world.mek();
    new.api.resume().await;
    // The run is the operator's: a developer learns nothing of it, and its log isn't even fetched for them.
    let fetched = world.s3.requests().len();
    assert!(new.api.ended_before(&run, &olive("olive")).await.expect("read").is_none());
    assert_eq!(world.s3.requests().len(), fetched);
    let (said, end) = to_the_end(&new, &run, 0, 0).await;
    assert_eq!((said.as_str(), end["exit"].as_i64()), ("all of it\n", Some(7)));
    assert!(new.api.ended_before(&run, &olive("olive")).await.expect("read").is_none(), "nor once it is in memory");

    // The bucket fails: that isn't "no such run".
    let next = world.mek();
    next.api.resume().await;
    world.s3.fail("GET", Fault::Status(500), 12);
    assert_eq!(next.log(&run, 0, 0).await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(next.log(&run, 0, 0).await.0, StatusCode::OK);

    world.clock.advance(Duration::from_hours(6 * 24));
    assert_eq!(next.log(&run, 0, 0).await.0, StatusCode::NOT_FOUND);
    assert_eq!(world.s3.get(&world.s3.keys()[0]).as_deref(), Some(&b"all of it\n"[..]), "the bucket's rule deletes it, not mek");
}

#[tokio::test(start_paused = true)]
async fn a_log_handed_over_that_cannot_be_read_is_lost_as_after_a_crash() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    assert_eq!(old.machine_says(&job, "API_KEY=hun").await, StatusCode::NO_CONTENT);
    old.stops().await;
    world.s3.set(&world.s3.keys()[0], None);
    let new = world.mek();
    new.api.resume().await;
    new.goes_on_with(&job).await;
    assert_eq!(new.machine_says(&job, "ter2\nplain words\n").await, StatusCode::NO_CONTENT);
    let (_, piece) = new.log(&run, 11, 0).await;
    assert_eq!((text(&piece).as_str(), piece["lost"].as_u64()), ("ter2\nplain words\n", Some(1)));
    new.stops().await;
    let (left, log) = world.stored();
    assert_eq!((left.lost, log.as_slice()), (1, &b"****\nplain words\n"[..]), "counted, and masked as what may end a secret");
}

#[tokio::test(start_paused = true)]
async fn a_bucket_that_does_not_answer_costs_the_handover_no_log() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    assert_eq!(old.machine_says(&job, "one\n").await, StatusCode::NO_CONTENT);
    world.s3.fail("PUT", Fault::Cut, 100);
    let began = tokio::time::Instant::now();
    old.stops().await;
    assert!(began.elapsed() <= UPLOAD_FOR, "{:?}", began.elapsed());
    assert_eq!(world.kept.all()[0].log, Kept::Here(b"one\n".to_vec()));
    let new = world.mek();
    new.api.resume().await;
    new.goes_on_with(&job).await;
    assert_eq!(text(&new.log(&run, 0, 0).await.1), "one\n");
}

#[tokio::test(start_paused = true)]
async fn a_bucket_that_fails_for_a_moment_during_a_deploy_costs_no_log() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    assert_eq!(old.machine_says(&job, "one\n").await, StatusCode::NO_CONTENT);
    old.stops().await;
    world.s3.fail("GET", Fault::Status(503), 6);
    let new = world.mek();
    new.api.resume().await;
    new.goes_on_with(&job).await;
    let (_, piece) = new.log(&run, 0, 0).await;
    assert_eq!((text(&piece).as_str(), piece["lost"].as_u64()), ("one\n", Some(0)));
}

/// The report came with the whole log, so a bucket that can't be read delays that log and never replaces it.
#[tokio::test(start_paused = true)]
async fn a_reported_runs_log_outlives_a_bucket_that_cannot_be_read() {
    let world = World::new().await;
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    assert_eq!(old.machine_says(&job, "all of it\n").await, StatusCode::NO_CONTENT);
    // It stops before it can keep the end: the next has the report.
    old.api.stopping.store(true, Ordering::Release);
    assert_eq!(old.machine_reports(&job).await, StatusCode::NO_CONTENT);
    old.stops().await;
    let reported = world.stored().0;
    assert!(reported.report.is_some() && reported.ended.is_none(), "{reported:?}");

    // For longer than it is tried for.
    world.s3.fail("GET", Fault::Status(503), 90);
    let new = world.mek();
    new.api.resume().await;
    while world.stored().0.ended.is_none() {
        let (status, piece) = new.log(&run, 0, 0).await;
        assert!(status == StatusCode::OK && piece["done"] == false, "it isn't said to have ended without its output: {piece}");
    }
    assert_eq!((world.stored().0.log, world.stored().0.lost), (reported.log, 0), "the same log");
    while new.log(&run, 0, 0).await.0 == StatusCode::SERVICE_UNAVAILABLE {}
    let (said, end) = to_the_end(&new, &run, 0, 0).await;
    assert_eq!((said.as_str(), end["exit"].as_i64()), ("all of it\n", Some(7)));
}

/// What a developer's `mek box run` gets for the log of `run`.
async fn log_as(mek: &Mek, token: &str, run: &str) -> StatusCode {
    mek.ask("GET", &format!("/api/v1/box/runs/{run}/log?from=0"), token, Body::empty()).await.0
}

/// Lets writers of the fake's repository use its box.
async fn writers_may(world: &World) {
    use mek_settings::store::{Actor, Write};
    let (owner, name) = REPOSITORY.split_once('/').expect("a repository");
    let scope = Scope::repository(owner, name).expect("a scope");
    let write = Write::set(scope, Key::Boxes, "write", Actor::new("owner").expect("an actor"), 1).expect("a write");
    world.settings.write(&write).await.expect("stored");
}

#[tokio::test(start_paused = true)]
async fn a_box_token_is_for_the_account_with_its_id() {
    let world = World::new().await;
    writers_may(&world).await;
    let mek = world.mek();
    mek.api.resume().await;
    let expires = world.clock.unix().as_secs() + 60;
    let (two, three) = (developer_token(SECRET, "olive", 2, expires), developer_token(SECRET, "olive", 3, expires));
    world.github.account("olive", 2, "User");
    world.github.role("olive", "write");
    let (status, started) = mek.ask_to_run_as(&two, &["true"]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let first = started["run"].as_str().expect("a run").to_owned();
    world.started(started["job"].as_str().expect("a job")).await;
    assert_eq!(mek.machine_says(started["job"].as_str().expect("a job"), "one\n").await, StatusCode::NO_CONTENT);
    assert_eq!(mek.ask_to_run_as(&three, &["true"]).await.0, StatusCode::FORBIDDEN);

    world.github.account("olive", 3, "User");
    let (status, refused) = mek.ask_to_run_as(&two, &["true"]).await;
    assert_eq!((status, refused["error"]["code"].as_str()), (StatusCode::FORBIDDEN, Some("not_allowed")));
    assert!(refused["error"]["message"].as_str().is_some_and(|m| m.contains("mek box login")), "{refused}");
    assert_eq!(mek.ask_to_run_as(&three, &["true"]).await.0, StatusCode::ACCEPTED);
    assert_eq!(log_as(&mek, &two, &first).await, StatusCode::OK, "a run stays its account's");
    assert_eq!(log_as(&mek, &three, &first).await, StatusCode::NOT_FOUND);
}

/// A box token as the version before gave them.
fn token_without_id(world: &World, login: &str) -> String {
    let expires = (world.clock.unix() + TOKEN_LIFETIME).as_secs();
    format!("mekbox_{login}_{expires}_{}", job_token(SECRET, &format!("box-developer:{login}:{expires}")))
}

#[tokio::test(start_paused = true)]
async fn a_token_without_an_id_follows_a_run_from_before_the_deploy_for_24_hours() {
    let world = World::new().await;
    let token = token_without_id(&world, "olive");
    let old = world.mek();
    old.api.resume().await;
    let (run, job) = old.run().await;
    world.started(&job).await;
    world.kept.without_id(&run, "olive");
    assert_eq!(old.machine_says(&job, "one\n").await, StatusCode::NO_CONTENT);
    old.stops().await;

    let new = world.mek();
    new.api.resume().await;
    new.goes_on_with(&job).await;
    assert_eq!(log_as(&new, &token, &run).await, StatusCode::OK);
    assert_eq!(log_as(&new, &token_without_id(&world, "oscar"), &run).await, StatusCode::UNAUTHORIZED);
    let with_id = developer_token(SECRET, "olive", 2, world.clock.unix().as_secs() + 60);
    assert_eq!(log_as(&new, &with_id, &run).await, StatusCode::NOT_FOUND);
    assert_eq!(new.machine_reports(&job).await, StatusCode::NO_CONTENT);
    while world.kept.all()[0].ended.is_none() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    // A later deploy moves the end no further, and the run is read from the store then.
    world.clock.advance(Duration::from_hours(24) - Duration::from_secs(1));
    let next = world.mek();
    next.api.resume().await;
    assert_eq!(log_as(&new, &token, &run).await, StatusCode::OK);
    assert_eq!(log_as(&next, &token, &run).await, StatusCode::OK);
    world.clock.advance(Duration::from_secs(1));
    assert_eq!(log_as(&new, &token, &run).await, StatusCode::UNAUTHORIZED);
    assert_eq!(log_as(&next, &token, &run).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test(start_paused = true)]
async fn a_token_without_an_id_opens_nothing_else() {
    let world = World::new().await;
    writers_may(&world).await;
    world.github.account("olive", 2, "User");
    world.github.role("olive", "write");
    let token = token_without_id(&world, "olive");
    let old = world.mek();
    old.api.resume().await;
    // One that ended before the deploy, and one of the operator's that goes on over it.
    let (ended, job) = old.run().await;
    world.started(&job).await;
    world.kept.without_id(&ended, "olive");
    assert_eq!(old.machine_reports(&job).await, StatusCode::NO_CONTENT);
    while world.kept.all()[0].ended.is_none() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let (others, job) = old.run().await;
    world.started(&job).await;
    old.stops().await;
    let new = world.mek();
    new.api.resume().await;
    new.goes_on_with(&job).await;
    for run in [ended.as_str(), others.as_str(), "nobody's"] {
        assert_eq!(log_as(&new, &token, run).await, StatusCode::UNAUTHORIZED, "{run}");
    }
    let hash = "0".repeat(64);
    let missing = new.ask("POST", "/daemon/blobs/missing", &token, r#"{"hashes": []}"#).await;
    let upload = new.ask("POST", &format!("/daemon/blobs/{hash}?repository={REPOSITORY}"), &token, "x").await;
    for (status, refused) in [new.ask_to_run_as(&token, &["true"]).await, missing, upload] {
        assert_eq!((status, refused["error"]["code"].as_str()), (StatusCode::UNAUTHORIZED, Some("sign_in_again")), "{refused}");
        assert!(refused["error"]["message"].as_str().is_some_and(|m| m.contains("mek box login")), "{refused}");
    }
    let with_id = developer_token(SECRET, "olive", 2, world.clock.unix().as_secs() + 60);
    assert_eq!(new.ask("POST", "/daemon/blobs/missing", &with_id, r#"{"hashes": []}"#).await.0, StatusCode::OK);
}

#[tokio::test(start_paused = true)]
async fn a_sign_in_gives_a_token_with_githubs_id() {
    use mek_github::fake::{USER, USER_ID};
    let world = World::new().await;
    world.github.user_token("ghu_one");
    let mek = world.mek();
    let (status, answer) = mek.ask("POST", "/api/v1/box/token", "", json!({"github_token": "ghu_one"}).to_string()).await;
    assert_eq!((status, answer["login"].as_str()), (StatusCode::OK, Some(USER)), "{answer}");
    let signed_in = verify_developer(SECRET, answer["token"].as_str().expect("a token"), world.clock.unix());
    assert_eq!(signed_in, Some(Developer { login: USER.to_owned(), id: Some(USER_ID) }));
}
