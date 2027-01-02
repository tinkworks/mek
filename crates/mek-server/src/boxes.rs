//! Box runs (#277, #278, #279): `POST /api/v1/box/runs` starts a developer's command on their repository's box over
//! their working tree, and `GET /api/v1/box/runs/{id}/log` follows its log to its end.
//!
//! Who (#284): the daemon's bearer token (`MEK_DAEMON_TOKEN`, the operator's), or a developer's own box token. `mek
//! box login` gets one: GitHub's device flow for the App (`GET /api/v1/box/login` names its client id), then `POST
//! /api/v1/box/token` with the App's user token, which mek uses once to ask GitHub whose it is and keeps nowhere. The
//! box token names the GitHub login, GitHub's id for it, which says who it is, and its expiry, signed with an HMAC under `MEK_MACHINE_SECRET` with its own
//! prefix, so it is never a job's or a machine's. At every run mek asks GitHub the login's role in the repository now
//! and the repository's `boxes` setting (`off`, the default, `maintain` or `write`): a person who loses write access,
//! or whose tenant turns boxes off, can't start another run. A developer follows only their own runs.
//!
//! A run's request carries the daemon's change manifest: its blobs are uploaded first through the daemon's routes,
//! which scan them with erk, and the manifest is scanned and recorded here as `POST /daemon/changes` does, so its
//! blobs are kept while the run reads them. The machine fetches each blob it writes from
//! `GET /machine/jobs/{id}/blobs/{hash}` with its job's token (`machine_jobs`).
//!
//! What is followed is in memory: a run's log on the [`Board`] while its machine runs, then its end, kept for
//! [`KEEP`] after it. With a database ([`runs`]) an ended run can then still be read again for a while, and a run outlives
//! its mek (#387): the mek that stops hands the log over ([`BoxApi::hand_over`]), and the next one goes on with the
//! machine, the log and the follower ([`BoxApi::resume`]).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use bytes::Bytes;
use mek_core::clock::{SharedClock, lock};
use mek_core::retry::{Executor, Policy, Verdict};
use mek_github::boxes::{Boxes, Refused, Request};
use mek_github::logs::Logs;
use mek_github::{Masking, masked_text, may_hold_secret};
use mek_machines::Size;
use mek_machines::board::Board;
use mek_machines::job::{OverlayFile, Report};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::daemon::{Daemon, authorize, content_length, malformed, rate_limited, too_large};
use crate::error::ApiError;
use crate::state::AppState;
use crate::unpushed::{Action, MAX_FILES};
use mek_core::ratelimit::Bucket;
use mek_settings::store::{Scope, Store};
use mek_settings::{Change, Key, Settings};

#[cfg(feature = "postgres")]
mod pg;
pub mod runs;
#[cfg(feature = "postgres")]
pub use pg::PgBoxRuns;
use runs::{BoxRuns, Developer, Kept, Left, NewRun};

/// The largest run request: the manifest's 1 MiB and the command's 64 KiB.
const MAX_REQUEST: usize = 1 << 21;

/// The most of a log one answer carries.
const MAX_ANSWER: usize = 256 << 10;

/// The longest a log request waits for more, under the server's request timeout (10 s by default).
const MAX_WAIT: Duration = Duration::from_secs(8);

/// How long a run's end is kept for its follower after it.
pub const KEEP: Duration = Duration::from_hours(1);

/// The most runs kept at once; past it, the oldest that has ended is forgotten.
const MAX_RUNS: usize = 64;

/// How long after a run was asked for the next mek may still start its machine, when the mek before hadn't: a wait for
/// the slot and a handover. Past it its developer has most likely gone.
const FRESH: Duration = Duration::from_mins(10);

/// How many ended runs that were read again from the store are in memory, each with up to a whole log, and for how long.
const READ_AGAIN: usize = 4;
const READ_FOR: Duration = Duration::from_mins(10);

/// How long keeping a report may hold up the machine that sends it: under `mek job`'s and the server's own timeouts.
const KEEP_REPORT: Duration = Duration::from_secs(3);

/// How long the logs are masked that hold something up, a machine with its report or mek's own stop: what isn't looked
/// through by then is hidden whole. It leaves the store its part of [`KEEP_REPORT`] and of `mek serve`'s limit.
const MASK_FOR: Duration = Duration::from_millis(1_500);

/// How long those logs then take to object storage: what isn't there by then goes to the store, in the rest of the time.
const UPLOAD_FOR: Duration = Duration::from_millis(750);

/// How long a log takes to or from object storage when nothing waits for it but its reader.
const LOG_FOR: Duration = Duration::from_secs(5);

/// How long the log of a run that has its report is read for its follower, before they are left to ask for it again.
const REPORTED_LOG_FOR: Duration = Duration::from_mins(1);

/// What a run is given to do in place of a command that isn't kept, as it may hold a secret.
const NOT_KEPT: &str =
    "echo 'mek restarted before this run began, and does not keep a command that may hold a secret: run it again' >&2; exit 125";

/// How long a developer's box token lasts: then `mek box login` again.
pub const TOKEN_LIFETIME: Duration = Duration::from_hours(30 * 24);

/// The largest `POST /api/v1/box/token` body.
const MAX_TOKEN_REQUEST: usize = 4 << 10;

/// The box runs of this mek: what starts them, the board their logs are on, and the runs being followed.
pub struct BoxApi {
    boxes: Arc<Boxes>,
    board: Arc<Board>,
    runs: Mutex<HashMap<String, Arc<Run>>>,
    /// Developers' sign-in: what signs their tokens, and the App's client id for GitHub's device flow.
    sign_in: Option<SignIn>,
    /// Where the `boxes` setting is read; without it, the server's default, `off`.
    settings: Option<Arc<dyn Store>>,
    /// Whether this mek may start machines yet; `None`: always (`mek_runs::handover`).
    may_start: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Where runs are kept for the next mek, and the clock their ends are dated by.
    kept: Option<(Arc<dyn BoxRuns>, SharedClock)>,
    /// Object storage for their logs; without it the store keeps them.
    logs: Option<Arc<Logs>>,
    /// Ended runs that were read again, the last first, with when.
    read_again: Mutex<VecDeque<(Duration, Arc<Run>)>>,
    /// The runs of the mek before may still come ([`BoxApi::resume`]): a run not known here isn't unknown yet.
    taking_over: AtomicBool,
    /// This mek stops ([`BoxApi::hand_over`]): nothing starts to mask a log any more.
    stopping: Arc<AtomicBool>,
}

struct SignIn {
    secret: Vec<u8>,
    client_id: String,
    /// Every `POST /api/v1/box/token` asks GitHub once: this keeps strangers from making mek ask it often.
    limiter: Bucket,
}

impl BoxApi {
    #[must_use]
    pub fn new(boxes: Boxes, board: Arc<Board>) -> Self {
        BoxApi {
            boxes: Arc::new(boxes),
            board,
            runs: Mutex::default(),
            sign_in: None,
            settings: None,
            may_start: None,
            kept: None,
            logs: None,
            read_again: Mutex::default(),
            taking_over: AtomicBool::new(false),
            stopping: Arc::default(),
        }
    }

    /// Developers sign in with GitHub's device flow for the App whose client id is `client_id` (public), and their
    /// tokens are signed under `secret` (at least 32 bytes; `MEK_MACHINE_SECRET`).
    #[must_use]
    pub fn with_sign_in(mut self, secret: Vec<u8>, client_id: String, clock: mek_core::clock::SharedClock) -> Self {
        self.sign_in = Some(SignIn { secret, client_id, limiter: Bucket::new(1.0, 10, clock) });
        self
    }

    /// Reads each repository's `boxes` setting from `store`.
    #[must_use]
    pub fn with_settings(mut self, store: Arc<dyn Store>) -> Self {
        self.settings = Some(store);
        self
    }

    /// Starts no run while `may_start` says no: a mek that takes over from another starts no machine before the other
    /// has stopped. A run then gets a 503. Until [`BoxApi::resume`] has read the earlier runs so does any start, and
    /// a follower of a run not known here.
    #[must_use]
    pub fn held_until(mut self, may_start: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.may_start = Some(may_start);
        self.taking_over = AtomicBool::new(true);
        self
    }

    /// Keeps runs in `store`, so that the next mek goes on with them.
    #[must_use]
    pub fn with_runs(mut self, store: Arc<dyn BoxRuns>, clock: SharedClock) -> Self {
        self.kept = Some((store, clock));
        self
    }

    /// Keeps the runs' logs in `logs`, and only their keys in the store of [`BoxApi::with_runs`].
    #[must_use]
    pub fn with_logs(mut self, logs: Arc<Logs>) -> Self {
        self.logs = Some(logs);
        self
    }

    /// `log` of run `run`, masked already, as the store is to keep it: in object storage, or whole when that isn't there
    /// or doesn't take it `within` this time.
    async fn stored(&self, run: &str, log: Vec<u8>, within: Duration) -> Kept {
        let Some(logs) = self.logs.as_ref().filter(|_| !log.is_empty()) else { return Kept::Here(log) };
        let log = Bytes::from(log);
        match logs.put(&format!("box/{run}"), log.clone(), within).await {
            Ok(key) => Kept::At(key),
            Err(error) => {
                tracing::warn!(run, error, "a box run's log isn't in object storage: the store keeps it");
                Kept::Here(log.into())
            }
        }
    }

    /// The bytes of `log`; `None` when they are gone. It tries `within` this time.
    async fn read(&self, log: Kept, within: Duration) -> Result<Option<Vec<u8>>, String> {
        match (log, &self.logs) {
            (Kept::Here(log), _) => Ok(Some(log)),
            (Kept::At(key), Some(logs)) => Ok(logs.get(&key, within).await?.map(Vec::from)),
            (Kept::At(_), None) => Err("no object storage is configured".to_owned()),
        }
    }

    /// The ended run `id`, from the store, if `who` may follow it; whose it is is known before its log is read.
    async fn ended_before(&self, id: &str, who: &Who) -> Result<Option<Arc<Run>>, String> {
        let Some((store, clock)) = &self.kept else { return Ok(None) };
        let now = clock.unix();
        {
            let mut read = lock(&self.read_again);
            read.retain(|(at, _)| now.saturating_sub(*at) < READ_FOR);
            if let Some((_, run)) = read.iter().find(|(_, run)| run.id == id) {
                return Ok(Some(run.clone()).filter(|run| who.may_follow(run, now)));
            }
        }
        let Some(left) = store.find(id, ms(now)).await.map_err(|error| error.to_string())? else { return Ok(None) };
        let Left { new, without_id_until_ms, lost, log, ended, .. } = left;
        let (ended_as, _) = watch::channel(None);
        let started = Duration::from_millis(new.started_ms);
        let run = Run {
            id: new.run,
            job: new.job,
            who: new.who,
            without_id_until_ms,
            ended: ended_as,
            started,
            lost,
            masking: Masking::default(),
        };
        if !who.may_follow(&run, now) {
            return Ok(None);
        }
        let Some(log) = self.read(log, LOG_FOR).await? else { return Ok(None) };
        let ended: Ended = serde_json::from_str(&ended.unwrap_or_default()).map_err(|error| format!("its end doesn't read: {error}"))?;
        run.ended.send_replace(Some(Arc::new(Ended { log, ..ended })));
        let run = Arc::new(run);
        let mut read = lock(&self.read_again);
        read.truncate(READ_AGAIN.saturating_sub(1));
        read.push_front((now, run.clone()));
        Ok(Some(run))
    }

    /// Takes over the runs the mek before left, once this one may act: each goes on where it was, and its follower with
    /// it. Returns once they are known here; their ends come later.
    pub async fn resume(self: &Arc<Self>) {
        if let Some((store, clock)) = &self.kept {
            let now = clock.unix();
            let taken = patiently().run(|_| store.take(ms(now)), |_: &runs::StoreError| Verdict::Retry).await;
            match taken {
                Ok(left) => {
                    let read = left.into_iter().map(|left| self.with_its_log(&**store, left));
                    for (left, log) in futures_util::future::join_all(read).await {
                        self.take_over(left, log, now);
                    }
                }
                Err(error) => tracing::error!(%error, "the box runs of the mek before can't be read: they are lost"),
            }
        }
        self.taking_over.store(false, Ordering::Release);
    }

    /// `left` and its log's bytes, when it goes on: what its machine sends next comes after them. A log that can't be read
    /// is lost then, as after a crash. That of a run with a report is whole, and stays where it is.
    async fn with_its_log(&self, store: &dyn BoxRuns, mut left: Left) -> (Left, Vec<u8>) {
        if left.report.is_some() {
            return (left, Vec::new());
        }
        let why = match self.read(std::mem::replace(&mut left.log, Kept::Here(Vec::new())), LOG_FOR).await {
            Ok(Some(log)) => return (left, log),
            Ok(None) => "it is gone".to_owned(),
            Err(error) => error,
        };
        tracing::warn!(run = left.new.run, why, "a box run's log so far can't be read: it is lost");
        if let Err(error) = store.lose(&left.new.run).await {
            tracing::warn!(run = left.new.run, %error, "the loss of a box run's log isn't counted");
        }
        (left.lost, left.masking) = (left.lost.saturating_add(1), None);
        (left, Vec::new())
    }

    fn take_over(self: &Arc<Self>, left: Left, log: Vec<u8>, now: Duration) {
        let Left { new: NewRun { run: id, job, who, request, started_ms }, without_id_until_ms, lost, log: whole, masking, report, .. } =
            left;
        if lock(&self.runs).contains_key(&id) {
            return tracing::warn!(run = id, "a box run is this mek's own already: not taken over");
        }
        let started = Duration::from_millis(started_ms);
        let (tell, _) = watch::channel(None);
        let masking = if report.is_some() {
            Masking::after(if let Kept::Here(log) = &whole { log.len() } else { 0 })
        } else {
            // Without it the log was lost, or can't be gone on with for sure: what comes next may begin within a secret.
            masking.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_else(|| Masking::amid(log.len()))
        };
        let run = Arc::new(Run { id: id.clone(), job: job.clone(), who, without_id_until_ms, ended: tell, started, lost, masking });
        tracing::info!(run = id, job, reported = report.is_some(), lost, "going on with a box run of the mek before");
        let api = self.clone();
        if let Some(report) = report {
            keep(self, &id, run.clone(), now);
            tokio::spawn(async move { api.end_reported(&run, &report, whole).await });
            return;
        }
        // Before the run is known here, and so before this mek can stop and hand its log over.
        self.board.keep_log(&job, log);
        keep(self, &id, run.clone(), now);
        let fresh = now.saturating_sub(started) < FRESH;
        tokio::spawn(async move {
            let Some((request, whole)) = Asked::read(&request, &run.id) else {
                let log = api.board.take_kept(&run.job).unwrap_or_default();
                let cents = api.settled(&run).await;
                return api.end(&run, Ended::broken(log, "what it was asked to run doesn't read".to_owned(), cents)).await;
            };
            let resumed = patiently()
                .run(
                    |_| api.boxes.resume(&request, run.job.clone(), fresh && whole),
                    |why| match why {
                        Refused::Github(..) | Refused::Settings(_) => Verdict::Retry,
                        Refused::NoBox(_) | Refused::Invalid(_) => Verdict::Stop,
                    },
                )
                .await;
            match resumed {
                Ok(running) => api.follow(run, running).await,
                Err(why) => {
                    tracing::warn!(run = run.id, error = %why, "couldn't go on with a box run");
                    let log = api.board.take_kept(&run.job).unwrap_or_default();
                    let cents = api.settled(&run).await;
                    api.end(&run, Ended::broken(log, format!("mek restarted and couldn't go on with it: {why}"), cents)).await;
                }
            }
        });
    }

    /// Ends `run`, which a mek before took `report` of, and its whole `log`. The store goes on with the same log, whatever
    /// reading it here comes to.
    async fn end_reported(&self, run: &Run, report: &str, log: Kept) {
        let cents = self.settled(run).await;
        let mut ended = match serde_json::from_str::<Report>(report) {
            Ok(report) => Ended::of(Some(&report), Vec::new(), cents, Value::Null),
            Err(_) => Ended::broken(Vec::new(), "its report doesn't read".to_owned(), cents),
        };
        match self.read(log.clone(), REPORTED_LOG_FOR).await {
            Ok(Some(bytes)) => ended.log = bytes,
            Ok(None) => ended.summary.push_str("\nmek no longer has its output"),
            Err(error) => {
                tracing::warn!(run = run.id, error, "an ended box run's log can't be read now");
                // Its follower asks again, and then gets the end from the store, with the log once that can be read.
                if self.keep_end(run, &ended, Some(log)).await {
                    lock(&self.runs).remove(&run.id);
                    return;
                }
                ended.summary.push_str("\nmek can't read its output now");
                run.ended.send_replace(Some(Arc::new(ended)));
                return;
            }
        }
        let ended = Arc::new(ended);
        run.ended.send_replace(Some(ended.clone()));
        let kept = matches!(log, Kept::At(_)).then_some(log);
        self.keep_end(run, &ended, kept).await;
    }

    /// Ends what is left of `run`'s job, and gives what it cost: 0 when that isn't known, as the sweep then ends it.
    async fn settled(&self, run: &Run) -> u64 {
        match self.boxes.settle(run.job.clone()).await {
            Ok(cents) => cents,
            Err(error) => {
                tracing::warn!(run = run.id, error, "couldn't end a box run's machine; the sweep does");
                0
            }
        }
    }

    /// Keeps the logs of the runs that go on for the next mek, masked. Once nothing more reaches this one's routes, and
    /// before it lets the next one act. What can't be masked within 1.5 s is handed over hidden. The runs go side by side,
    /// so each has 1.5 s for that, then 0.75 s to object storage, and what is left of `mek serve`'s 3 s for the store.
    pub async fn hand_over(&self) {
        self.stopping.store(true, Ordering::Release);
        let Some((store, clock)) = &self.kept else { return };
        let open: Vec<Arc<Run>> = lock(&self.runs).values().filter(|run| run.ended.borrow().is_none()).cloned().collect();
        let late = late(clock);
        let handed = open.into_iter().map(|run| {
            let (mut log, mut masking) = (self.board.log_so_far(&run.job).unwrap_or_default(), run.masking.clone());
            let late = late.clone();
            let task = tokio::task::spawn_blocking(move || {
                let judged = masking.mask(&mut log, true, &late);
                (log, masking, judged)
            });
            async move {
                let Ok((log, masking, judged)) = task.await else {
                    return tracing::error!(run = run.id, "masking a box run's log failed: it isn't handed over");
                };
                let Ok(masking) = serde_json::to_string(&masking) else { return };
                let bytes = log.len();
                let log = self.stored(&run.id, log, UPLOAD_FOR).await;
                match store.hand_over(&run.id, &log, &masking).await {
                    Ok(()) => tracing::info!(run = run.id, bytes, judged, "handed a box run over"),
                    Err(error) => tracing::warn!(run = run.id, %error, "couldn't hand a box run's log over"),
                }
            }
        });
        futures_util::future::join_all(handed).await;
    }

    /// Keeps `run`, which starts `now`, for the next mek. A store that fails costs that, not the run.
    async fn add(&self, run: &NewRun, now: Duration) {
        let Some((store, _)) = &self.kept else { return };
        if let Err(error) = store.add(run, ms(now)).await {
            tracing::warn!(run = run.run, %error, "a box run isn't kept: a restart while it goes on would lose it");
        }
    }

    /// Keeps the report of job `job` and its log, masked, when it is a box run's, before its machine is told that mek has
    /// it: a mek that stops right after loses nothing.
    pub(crate) async fn reported(&self, job: &str, report: &Report) {
        let Some((store, clock)) = &self.kept else { return };
        let Some(run) = lock(&self.runs).values().find(|run| run.job == job).cloned() else { return };
        let (mut log, mut masking) = (self.board.log_so_far(job).unwrap_or_default(), run.masking.clone());
        // Of the rest nothing is read again.
        let mut report = Report { parts: None, output_base: None, ..report.clone() };
        let late = late(clock);
        let keep = async {
            let masked = tokio::task::spawn_blocking(move || {
                masking.mask(&mut log, false, &late);
                report.summary = masked_text(&report.summary);
                (serde_json::to_string(&report).unwrap_or_default(), log)
            });
            let (text, log) = masked.await.map_err(|error| runs::StoreError(error.to_string()))?;
            let log = self.stored(&run.id, log, UPLOAD_FOR).await;
            store.reported(job, &text, &log).await
        };
        match tokio::time::timeout(KEEP_REPORT, keep).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(job, %error, "a box run's report isn't kept: a restart now would lose it"),
            Err(_) => tracing::warn!(job, "keeping a box run's report took too long: a restart now would lose it"),
        }
    }

    /// Waits for `running` to end and tells `run`'s follower.
    async fn follow(&self, run: Arc<Run>, running: mek_github::Running) {
        let ended = match running.await {
            Ok(done) => {
                let phases = done.report.as_ref().map_or(Value::Null, |r| serde_json::to_value(r.phases).unwrap_or_default());
                let timing = json!({
                    "start_ms": done.timing.start_ms,
                    "start_steps": done.timing.start_steps,
                    "report_ms": done.timing.report_ms,
                    "settle_ms": done.timing.settle_ms,
                    "taken_over": done.timing.taken_over,
                    "phases": phases,
                });
                Ended::of(done.report.as_ref(), done.log, done.cost.0, timing)
            }
            Err(why) => {
                let log = self.board.take_kept(&run.job).unwrap_or_default();
                Ended::broken(log, format!("no machine: {why}"), 0)
            }
        };
        self.end(&run, ended).await;
    }

    /// Tells `run`'s follower how it ended, and keeps that.
    async fn end(&self, run: &Run, ended: Ended) {
        let ended = Arc::new(ended);
        run.ended.send_replace(Some(ended.clone()));
        self.keep_end(run, &ended, None).await;
    }

    /// Keeps how `run` ended, masked, for the next mek, and its log: where it is already (`log`), or else `ended`'s. Unless
    /// this mek stops meanwhile: the next has the report then. Whether it is kept.
    async fn keep_end(&self, run: &Run, ended: &Ended, log: Option<Kept>) -> bool {
        let Some((store, clock)) = &self.kept else { return false };
        let (mut masking, stopping) = (run.masking.clone(), self.stopping.clone());
        let mut kept = ended.clone();
        if log.is_some() {
            kept.log.clear();
        }
        let masked = tokio::task::spawn_blocking(move || {
            kept.summary = masked_text(&kept.summary);
            masking.mask(&mut kept.log, false, &|| stopping.load(Ordering::Acquire));
            (serde_json::to_string(&kept).unwrap_or_default(), kept.log)
        });
        let Ok((text, masked)) = masked.await else {
            tracing::error!(run = run.id, "masking a box run's end failed: it isn't kept");
            return false;
        };
        let log = match log {
            Some(log) => log,
            None => self.stored(&run.id, masked, LOG_FOR).await,
        };
        if self.stopping.load(Ordering::Acquire) {
            return false;
        }
        if let Err(error) = store.ended(&run.id, &text, &log, ms(clock.unix())).await {
            tracing::warn!(run = run.id, %error, "a box run's end isn't kept: after a restart nobody can read it");
            return false;
        }
        true
    }

    /// The `boxes` setting of `repository` (`owner/name`): `off` when it can't be read.
    async fn setting(&self, repository: &str) -> &'static str {
        boxes_setting(self.settings.as_deref(), repository).await
    }
}

/// The `boxes` setting of `repository` (`owner/name`) in `store`: the repository's, else its tenant's, else `off`,
/// which is also the answer when it can't be read.
async fn boxes_setting(store: Option<&dyn Store>, repository: &str) -> &'static str {
    let off = Key::Boxes.choices()[0];
    let Some(store) = store else { return off };
    let Some((owner, name)) = repository.split_once('/') else { return off };
    let Ok(scope) = Scope::repository(owner, name) else { return off };
    let stored = match store.stored(&scope).await {
        Ok(stored) => stored,
        Err(error) => {
            tracing::warn!(%error, repository, "reading the boxes setting failed: off");
            return off;
        }
    };
    match Settings::read(Settings::builtin_server(), stored, Change { message: "", fork: false }) {
        Ok(settings) => {
            let value = settings.get(Key::Boxes).value;
            Key::Boxes.choices().iter().copied().find(|c| *c == value.as_str()).unwrap_or(off)
        }
        Err(_) => off,
    }
}

/// A box token for the developer with GitHub's `login` and `id`, good until `expires` (seconds since the epoch):
/// `mekbox_<login>_<id>_<expires>_<hmac>`. A login has no `_`, so the parts can't run into each other.
#[must_use]
pub fn developer_token(secret: &[u8], login: &str, id: u64, expires: u64) -> String {
    let tag = mek_machines::job::token(secret, &format!("box-developer:{login}:{id}:{expires}"));
    format!("mekbox_{login}_{id}_{expires}_{tag}")
}

/// Who `presented` signs in, if it is a box token under `secret` that hasn't expired at `now`. One from before tokens
/// had the id, `mekbox_<login>_<expires>_<hmac>`, does too, without an id: [`Who::may_follow`] says what it still opens.
fn verify_developer(secret: &[u8], presented: &str, now: Duration) -> Option<Developer> {
    let parts: Vec<&str> = presented.strip_prefix("mekbox_")?.split('_').collect();
    let (login, id, expires, tag) = match parts[..] {
        [login, id, expires, tag] => (login, Some(id.parse::<u64>().ok()?), expires, tag),
        [login, expires, tag] => (login, None, expires, tag),
        _ => return None,
    };
    if !mek_github::is_login(login) {
        return None;
    }
    let expires: u64 = expires.parse().ok()?;
    let fresh = now.as_secs() < expires;
    let text = match id {
        Some(id) => format!("box-developer:{login}:{id}:{expires}"),
        None => format!("box-developer:{login}:{expires}"),
    };
    (mek_machines::job::verify(secret, &text, tag) && fresh).then(|| Developer { login: login.to_owned(), id })
}

/// The developer a request's bearer token signs in, if it is a box token this mek signed and it hasn't expired.
pub(crate) fn developer(state: &AppState, headers: &HeaderMap) -> Option<Developer> {
    let sign_in = api(state)?.sign_in.as_ref()?;
    let presented = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")?;
    verify_developer(&sign_in.secret, presented, state.0.clock.unix())
}

/// Who asks: the operator, with the daemon's token, or a developer, with their box token.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Who {
    Operator,
    Developer(Developer),
}

impl Who {
    /// A developer follows only their own runs, by id. A token without an id opens nothing but this: a run its login
    /// started without one and that went on as a mek took it over, for a day from then ([`runs::WITHOUT_ID_MS`]). A
    /// `mek box run` keeps the token it began with, so it gets its result over the deploy that began to want an id.
    fn may_follow(&self, run: &Run, now: Duration) -> bool {
        match self {
            Who::Operator => true,
            Who::Developer(Developer { id: Some(id), .. }) => run.who.as_ref().is_some_and(|who| who.id == Some(*id)),
            Who::Developer(without) => run.who.as_ref() == Some(without) && run.without_id_until_ms.is_some_and(|until| ms(now) < until),
        }
    }
}

/// The answer for a box token without an id where it opens nothing.
pub(crate) fn sign_in_again() -> Response {
    let why = "this box token is from before tokens had GitHub's id: run `mek box login` again";
    ApiError::new(StatusCode::UNAUTHORIZED, "sign_in_again", why).into_response()
}

fn who<'a>(state: &'a AppState, headers: &HeaderMap) -> Result<(&'a Daemon, Who), Response> {
    match authorize(state, headers) {
        Ok(daemon) => Ok((daemon, Who::Operator)),
        Err(refused) => match (&state.0.daemon, developer(state, headers)) {
            (Some(daemon), Some(developer)) => Ok((daemon, Who::Developer(developer))),
            _ => Err(refused),
        },
    }
}

/// `GET /api/v1/box/login`: the App's client id, for `mek box login`'s device flow with GitHub. Public: GitHub shows
/// it to anyone who signs in. A 404 when developers can't sign in here.
pub(crate) async fn login(State(state): State<AppState>) -> Response {
    match api(&state).and_then(|api| api.sign_in.as_ref()) {
        Some(sign_in) => Json(json!({"client_id": sign_in.client_id, "github": "https://github.com"})).into_response(),
        None => ApiError::not_found().into_response(),
    }
}

/// The body of `POST /api/v1/box/token`.
#[derive(Deserialize)]
struct TokenRequest {
    /// The App's user token from GitHub's device flow: used once, to ask GitHub whose it is.
    github_token: String,
}

/// `POST /api/v1/box/token`: a box token for the GitHub user the App's user token belongs to.
pub(crate) async fn token(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let Some(api) = api(&state) else { return ApiError::not_found().into_response() };
    let Some(sign_in) = &api.sign_in else { return ApiError::not_found().into_response() };
    if !sign_in.limiter.allow() {
        return rate_limited();
    }
    if content_length(&headers).is_some_and(|length| length > MAX_TOKEN_REQUEST) {
        return too_large("the token request");
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_TOKEN_REQUEST).await else { return too_large("the token request") };
    let Ok(request) = serde_json::from_slice::<TokenRequest>(&bytes) else {
        return malformed("the body isn't {\"github_token\": \"...\"}");
    };
    let fits = !request.github_token.is_empty() && request.github_token.bytes().all(|b| b.is_ascii_graphic());
    if !fits {
        return malformed("the GitHub token isn't one");
    }
    let Ok((login, id)) = api.boxes.who(&request.github_token).await else {
        return ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "GitHub didn't take the token").into_response();
    };
    let expires = state.0.clock.unix().saturating_add(TOKEN_LIFETIME).as_secs();
    let token = developer_token(&sign_in.secret, &login, id, expires);
    tracing::info!(login, id, "a developer signed in for boxes");
    Json(json!({"token": token, "login": login, "expires": expires})).into_response()
}

/// Tries again for about half a minute what a takeover needs: the database waking, GitHub. The machines wait 3 minutes.
fn patiently() -> Executor<mek_client::TokioSleeper> {
    let policy = Policy { max_attempts: 8, initial: Duration::from_millis(500), ..Policy::default() };
    Executor::new(policy, mek_client::TokioSleeper)
}

/// Says so once [`MASK_FOR`] has passed from now.
fn late(clock: &SharedClock) -> impl Fn() -> bool + Clone + Send + 'static {
    let (clock, began) = (clock.clone(), clock.now());
    move || clock.now().saturating_duration_since(began) >= MASK_FOR
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// What a run was asked for, as [`NewRun::request`] keeps it. argv can hold anything a developer typed, so it is never
/// logged, and not kept if it may hold a secret: a masked command could only run as another one.
#[derive(Serialize, Deserialize)]
struct Asked {
    repository: String,
    base: String,
    overlay: Vec<OverlayFile>,
    argv: Option<Vec<String>>,
    /// The size's and the tier's names, as the request had them.
    size: String,
    network: String,
    limit_secs: u64,
}

impl Asked {
    /// `request` as [`Asked::read`] reads it, with its size's and its tier's names. Empty when looking through it failed:
    /// the next mek then ends the run.
    async fn text(request: Request, size: String, network: String) -> String {
        let look = move || {
            let Request { repository, base, overlay, argv, limit_secs, .. } = request;
            let argv = (!may_hold_secret(&argv.join(" "))).then_some(argv);
            serde_json::to_string(&Asked { repository, base, overlay, argv, size, network, limit_secs }).unwrap_or_default()
        };
        tokio::task::spawn_blocking(look).await.unwrap_or_default()
    }

    /// What `text` asked for run `run`, and whether its command is in it: without, the request has one that only says so,
    /// for a machine that is up and hasn't asked for its job yet. `None` when it doesn't read.
    fn read(text: &str, run: &str) -> Option<(Request, bool)> {
        let Asked { repository, base, overlay, argv, size, network, limit_secs } = serde_json::from_str(text).ok()?;
        let (size, tier) = (Size::of_box(&size)?, mek_machines::net::Tier::named(&network)?);
        let whole = argv.is_some();
        let argv = argv.unwrap_or_else(|| ["sh", "-c", NOT_KEPT].map(str::to_owned).to_vec());
        Some((Request { repository, base, overlay, argv, size, limit_secs, run: run.to_owned(), tier }, whole))
    }
}

/// One run: its job on the board, and its end once it has come.
struct Run {
    id: String,
    job: String,
    /// The developer who started it; `None` for the operator, who may follow every run.
    who: Option<Developer>,
    /// [`Left::without_id_until_ms`].
    without_id_until_ms: Option<u64>,
    ended: watch::Sender<Option<Arc<Ended>>>,
    started: Duration,
    /// How many times a restart lost its log so far: a follower that knows of fewer reads from the start again.
    lost: u32,
    /// How much of its log came masked from the mek before, and how masking goes on after that.
    masking: Masking,
}

/// How a run ended, as its follower is told.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Ended {
    /// Kept beside the rest ([`runs::Left::log`]).
    #[serde(skip)]
    log: Vec<u8>,
    /// `passed`, `failed`, `timed_out`, `broken`, or `none` when the machine sent no report.
    ending: String,
    exit: Option<i32>,
    summary: String,
    cents: u64,
    /// Where the time went, in milliseconds: mek's start and settle, and the machine's phases.
    timing: Value,
}

impl Ended {
    fn of(report: Option<&Report>, log: Vec<u8>, cents: u64, timing: Value) -> Ended {
        let (ending, exit, summary) = if let Some(r) = report {
            (snake(&format!("{:?}", r.ending)), r.exit, r.summary.clone())
        } else {
            let why = "the machine sent no report before its limit, or ended while mek restarted";
            ("none".to_owned(), None, why.to_owned())
        };
        Ended { log, ending, exit, summary, cents, timing }
    }

    /// A run that came to nothing, and why.
    fn broken(log: Vec<u8>, summary: String, cents: u64) -> Ended {
        Ended { log, ending: "broken".to_owned(), exit: None, summary, cents, timing: Value::Null }
    }
}

/// The body of `POST /api/v1/box/runs`.
#[derive(Deserialize)]
struct Start {
    /// The daemon's change manifest, as `POST /daemon/changes` takes it.
    manifest: Value,
    argv: Vec<String>,
    /// A box size's name ([`Size::BOXES`]); `16x` when left out.
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    limit_secs: Option<u64>,
    /// A network tier's name ([`mek_machines::net::Tier::ALL`]); `full` when left out.
    #[serde(default)]
    network: Option<String>,
}

fn api(state: &AppState) -> Option<&Arc<BoxApi>> {
    state.0.boxes.as_ref()
}

/// The answer for a run that [`Boxes::start`] refused.
fn refused(why: Refused) -> Response {
    match why {
        Refused::NoBox(repository) => {
            ApiError::new(StatusCode::NOT_FOUND, "no_box", format!("{repository} has no box on this mek")).into_response()
        }
        Refused::Invalid(why) => malformed(why),
        e @ Refused::Settings(_) => {
            ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable", format!("{e}; try again")).into_response()
        }
        e @ Refused::Github(..) => {
            tracing::warn!(error = %e, "a box run got no token from GitHub");
            ApiError::new(StatusCode::BAD_GATEWAY, "github", e.to_string()).into_response()
        }
    }
}

/// `POST /api/v1/box/runs`: starts a run and answers its id, `202`.
pub(crate) async fn start(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let Some(api) = api(&state) else { return ApiError::not_found().into_response() };
    let (daemon, who) = match who(&state, &headers) {
        Ok(found) => found,
        Err(response) => return response,
    };
    if matches!(&who, Who::Developer(developer) if developer.id.is_none()) {
        return sign_in_again();
    }
    if !daemon.limiter.allow() {
        return rate_limited();
    }
    // Until the runs of the mek before are read, one started here would be among them, and be taken over from itself.
    if api.taking_over.load(Ordering::Acquire) || api.may_start.as_ref().is_some_and(|may| !may()) {
        let why = "mek is taking over from the instance before; try again in a moment";
        return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "handover", why).into_response();
    }
    if content_length(&headers).is_some_and(|length| length > MAX_REQUEST) {
        return too_large("the run request");
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_REQUEST).await else { return too_large("the run request") };
    let Ok(start) = serde_json::from_slice::<Start>(&bytes) else {
        return malformed("the body isn't {\"manifest\": {...}, \"argv\": [...], \"size\"?, \"limit_secs\"?}");
    };
    let size_name = start.size.as_deref().unwrap_or("16x");
    let size = match box_size(size_name) {
        Ok(size) => size,
        Err(response) => return response,
    };
    let name = start.network.as_deref().unwrap_or("full");
    let Some(tier) = mek_machines::net::Tier::named(name) else {
        let names: Vec<&str> = mek_machines::net::Tier::ALL.iter().map(|(n, _)| *n).collect();
        return malformed(format!("no network tier {name:?}: one of {}", names.join(", ")));
    };
    let Ok(manifest_bytes) = serde_json::to_vec(&start.manifest) else { return malformed("the manifest isn't JSON") };
    // Before the store is asked anything: a repository with no box records nothing.
    let repository = start.manifest.get("repository").and_then(Value::as_str).unwrap_or_default().to_owned();
    if !api.boxes.has(&repository) {
        return ApiError::new(StatusCode::NOT_FOUND, "no_box", format!("{repository} has no box on this mek")).into_response();
    }
    if let Who::Developer(developer) = &who
        && let Err(response) = may(api, &repository, developer).await
    {
        return response;
    }
    let (manifest, _change) = match crate::daemon::record(&state, daemon, &manifest_bytes).await {
        Ok(recorded) => recorded,
        Err(response) => return response,
    };
    if manifest.files.len() > MAX_FILES {
        return malformed(format!("at most {MAX_FILES} files"));
    }
    let overlay = manifest
        .files
        .iter()
        .map(|f| match f.action {
            Action::Upsert => OverlayFile { path: f.path.clone(), sha256: f.sha256.clone(), mode: f.mode.map(str::to_owned) },
            Action::Delete => OverlayFile { path: f.path.clone(), sha256: None, mode: None },
        })
        .collect();
    let run = state.0.ids.next_id();
    let request = Request {
        repository: manifest.repository.clone(),
        base: manifest.base.clone(),
        overlay,
        argv: start.argv,
        size,
        limit_secs: start.limit_secs.unwrap_or(mek_github::boxes::DEFAULT_LIMIT_SECS),
        run: run.clone(),
        tier,
    };
    let kept = Asked::text(request.clone(), size_name.to_owned(), name.to_owned()).await;
    let started = match api.boxes.start(request).await {
        Ok(started) => started,
        Err(why) => return refused(why),
    };
    let (ended, _) = watch::channel(None);
    let developer = match who {
        Who::Operator => None,
        Who::Developer(developer) => Some(developer),
    };
    let (job, now) = (started.job, state.0.clock.unix());
    // Before its machine starts, so that no machine runs for a run the next mek doesn't know.
    let new = NewRun { run: run.clone(), job: job.clone(), who: developer.clone(), request: kept, started_ms: ms(now) };
    api.add(&new, now).await;
    let entry = Arc::new(Run {
        id: run.clone(),
        job: job.clone(),
        who: developer.clone(),
        without_id_until_ms: None,
        ended,
        started: now,
        lost: 0,
        masking: Masking::default(),
    });
    keep(api, &run, entry.clone(), now);
    tracing::info!(run, job, repository = manifest.repository, developer = developer.map(|d| d.login), "box run started");
    let following = api.clone();
    tokio::spawn(async move { following.follow(entry, started.running).await });
    (StatusCode::ACCEPTED, Json(json!({"run": run, "job": job}))).into_response()
}

/// Whether `developer` may start a run on `repository`'s box now: its `boxes` setting, then its role on GitHub.
async fn may(api: &BoxApi, repository: &str, developer: &Developer) -> Result<(), Response> {
    let setting = api.setting(repository).await;
    if setting == "off" {
        let why = format!("boxes are off for {repository}: its tenant turns them on with `mek settings set boxes write`");
        return Err(ApiError::new(StatusCode::FORBIDDEN, "boxes_off", why).into_response());
    }
    let Some(id) = developer.id else { return Err(sign_in_again()) };
    let role = match api.boxes.role(repository, &developer.login, id).await {
        Ok(role) => role,
        Err(e) => {
            tracing::warn!(error = %e, "a box run couldn't read a developer's role");
            return Err(ApiError::new(StatusCode::BAD_GATEWAY, "github", e.to_string()).into_response());
        }
    };
    if mek_github::boxes::allows(setting, &role) {
        Ok(())
    } else {
        let login = &developer.login;
        let mut why = format!("{login} may not use {repository}'s box: its setting lets {setting} and up, GitHub says {role}");
        if role == "none" {
            why.push_str("; after a change of login, run `mek box login` again");
        }
        Err(ApiError::new(StatusCode::FORBIDDEN, "not_allowed", why).into_response())
    }
}

/// The box size `name` names, or the answer for one there isn't.
fn box_size(name: &str) -> Result<Size, Response> {
    Size::of_box(name).ok_or_else(|| {
        let names: Vec<&str> = Size::BOXES.iter().map(|(n, _)| *n).collect();
        malformed(format!("no box size {name:?}: one of {}", names.join(", ")))
    })
}

/// `Passed` as `passed`, `TimedOut` as `timed_out`: the report's own names.
fn snake(debug: &str) -> String {
    let mut out = String::new();
    for (i, c) in debug.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// Keeps `run`, forgetting runs that ended more than [`KEEP`] ago, and the oldest ended one past [`MAX_RUNS`].
fn keep(api: &BoxApi, id: &str, run: Arc<Run>, now: Duration) {
    let mut runs = lock(&api.runs);
    runs.retain(|_, r| r.ended.borrow().is_none() || now.saturating_sub(r.started) < KEEP);
    if runs.len() >= MAX_RUNS
        && let Some(oldest) = runs.iter().filter(|(_, r)| r.ended.borrow().is_some()).min_by_key(|(_, r)| r.started).map(|(k, _)| k.clone())
    {
        runs.remove(&oldest);
    }
    runs.insert(id.to_owned(), run);
}

/// `from=N` and `lost=K` of `GET /api/v1/box/runs/{id}/log`'s query: the byte the answer starts at, the last answer's
/// `next`; 0 without one; and the last answer's `lost`, if the client sends it. `None` for one that isn't a number.
fn from_query(query: Option<&str>) -> Option<(usize, Option<u32>)> {
    let find = |name| query.unwrap_or_default().split('&').find_map(|pair| pair.strip_prefix(name));
    let from = find("from=").map_or(Some(0), |n| n.parse().ok())?;
    let lost = find("lost=").map(str::parse).transpose().ok()?;
    Some((from, lost))
}

/// `GET /api/v1/box/runs/{id}/log?from=N&lost=K`: the log from byte `N`, as soon as there is any, or empty after
/// [`MAX_WAIT`]. `done` with the run's end once every byte has been read. An answer's `lost` counts the restarts that
/// lost the log so far; a client that has another count gets the log from its start, as its offset is of the lost one.
/// A 503 while this mek takes over from another: the run may be one it is about to go on with.
pub(crate) async fn log(State(state): State<AppState>, Path(id): Path<String>, RawQuery(query): RawQuery, headers: HeaderMap) -> Response {
    let Some(api) = api(&state) else { return ApiError::not_found().into_response() };
    let who = match who(&state, &headers) {
        Ok((_, who)) => who,
        Err(response) => return response,
    };
    let Some((from, lost)) = from_query(query.as_deref()) else { return malformed("from isn't a byte offset, or lost a count") };
    // Read before the look: a run taken over in between is found.
    let taking_over = api.taking_over.load(Ordering::Acquire);
    let found = lock(&api.runs).get(&id).cloned();
    // Another developer's run is answered as one that doesn't exist.
    let found = match found.filter(|run| who.may_follow(run, state.0.clock.unix())) {
        Some(run) => Some(run),
        None if taking_over => {
            let why = "mek is taking over from the instance before; ask again in a moment";
            return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "handover", why).into_response();
        }
        None => match api.ended_before(&id, &who).await {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(run = id, error, "an ended box run can't be read");
                return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "the run can't be read now; try again")
                    .into_response();
            }
        },
    };
    let Some(run) = found else {
        if matches!(&who, Who::Developer(developer) if developer.id.is_none()) {
            return sign_in_again();
        }
        return ApiError::new(StatusCode::NOT_FOUND, "no_run", "no such run, or it ended too long ago: mek keeps logs for 7 days")
            .into_response();
    };
    let from = if lost.is_some_and(|lost| lost != run.lost) { 0 } else { from };
    let mut ended = run.ended.subscribe();
    let deadline = tokio::time::Instant::now() + MAX_WAIT;
    loop {
        // Made before the look: a piece or an end between the look and the wait still wakes it.
        let changed = api.board.changes().notified();
        if let Some(end) = ended.borrow_and_update().clone() {
            return answer_ended(&end, from, run.lost);
        }
        if let Some((piece, _)) = api.board.log_from(&run.job, from, MAX_ANSWER)
            && !piece.is_empty()
        {
            return answer(&piece, from, None, run.lost);
        }
        tokio::select! {
            () = changed => {}
            _ = ended.changed() => {}
            () = tokio::time::sleep_until(deadline) => return answer(&[], from, None, run.lost),
        }
    }
}

fn answer_ended(end: &Ended, from: usize, lost: u32) -> Response {
    let to = end.log.len().min(from.saturating_add(MAX_ANSWER));
    let piece = end.log.get(from..to).unwrap_or_default();
    let done = to >= end.log.len();
    answer(piece, from, done.then_some(end), lost)
}

fn answer(piece: &[u8], from: usize, end: Option<&Ended>, lost: u32) -> Response {
    let mut body = json!({
        "data": base64::engine::general_purpose::STANDARD.encode(piece),
        "next": from.saturating_add(piece.len()),
        "done": end.is_some(),
        "lost": lost,
    });
    if let Some(end) = end {
        body["ending"] = json!(end.ending);
        body["exit"] = json!(end.exit);
        body["summary"] = json!(end.summary);
        body["cents"] = json!(end.cents);
        body["timing"] = end.timing.clone();
    }
    Json(body).into_response()
}

#[cfg(test)]
mod restart_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn boxes_are_off_until_the_tenant_or_the_repository_turns_them_on() {
        use mek_settings::store::{Actor, MemStore, Write};
        let store = MemStore::new();
        assert_eq!(boxes_setting(None, "acme/widgets").await, "off");
        assert_eq!(boxes_setting(Some(&store), "acme/widgets").await, "off");
        let write =
            |scope: Scope, value: &str| Write::set(scope, Key::Boxes, value, Actor::new("owner").expect("an actor"), 1).expect("a write");
        store.write(&write(Scope::tenant("acme").expect("a tenant"), "write")).await.expect("stored");
        assert_eq!(boxes_setting(Some(&store), "acme/widgets").await, "write");
        assert_eq!(boxes_setting(Some(&store), "other/widgets").await, "off", "another tenant's");
        store.write(&write(Scope::repository("acme", "widgets").expect("a repository"), "maintain")).await.expect("stored");
        assert_eq!(boxes_setting(Some(&store), "acme/widgets").await, "maintain");
        assert_eq!(boxes_setting(Some(&store), "acme/gadgets").await, "write");
        assert_eq!(boxes_setting(Some(&store), "not a repository").await, "off");
    }

    #[test]
    fn a_box_token_signs_in_its_login_until_it_expires_and_nothing_else() {
        let secret = b"a secret of at least thirty-two bytes!".to_vec();
        let now = Duration::from_secs(1_000);
        let token = developer_token(&secret, "kaeawc", 7, 2_000);
        assert_eq!(verify_developer(&secret, &token, now), Some(Developer { login: "kaeawc".to_owned(), id: Some(7) }));
        assert_eq!(verify_developer(&secret, &token, Duration::from_secs(2_000)), None, "expired");
        assert_eq!(verify_developer(b"another secret entirely, also long", &token, now), None);
        // A later expiry, another login or id, or none, with the same tag.
        let tag = token.rsplit('_').next().expect("a tag");
        assert_eq!(verify_developer(&secret, &format!("mekbox_kaeawc_7_3000_{tag}"), now), None);
        assert_eq!(verify_developer(&secret, &format!("mekbox_kaeawc_8_2000_{tag}"), now), None);
        assert_eq!(verify_developer(&secret, &format!("mekbox_kaeawc_2000_{tag}"), now), None);
        assert_eq!(verify_developer(&secret, &format!("mekbox_other_7_2000_{tag}"), now), None);
        // A job's token for the same text is not a box token.
        let job = mek_machines::job::token(&secret, "kaeawc:7:2000");
        assert_eq!(verify_developer(&secret, &format!("mekbox_kaeawc_7_2000_{job}"), now), None);
        // One from before tokens had the id.
        let before = format!("mekbox_kaeawc_2000_{}", mek_machines::job::token(&secret, "box-developer:kaeawc:2000"));
        assert_eq!(verify_developer(&secret, &before, now), Some(Developer { login: "kaeawc".to_owned(), id: None }));
        assert_eq!(verify_developer(&secret, &before, Duration::from_secs(2_000)), None, "expired");
        for bad in ["", "mekbox_", "mekbox_a_b_c", "mekbox_a_x_1_y", "mekbox_a_1_2_x_y", "Bearer x", "mekbox_-a_2000_00"] {
            assert_eq!(verify_developer(&secret, bad, now), None, "{bad}");
        }
    }

    #[test]
    fn the_offset_is_read_from_the_query() {
        assert_eq!(from_query(None), Some((0, None)));
        assert_eq!(from_query(Some("from=42")), Some((42, None)));
        assert_eq!(from_query(Some("x=1&lost=2&from=7")), Some((7, Some(2))));
        assert_eq!(from_query(Some("from=-1")), None);
        assert_eq!(from_query(Some("from=1&lost=x")), None);
    }

    #[test]
    fn an_ending_reads_as_the_reports_own_name() {
        assert_eq!(snake("Passed"), "passed");
        assert_eq!(snake("TimedOut"), "timed_out");
    }

    #[test]
    fn an_ended_run_is_answered_in_pieces_then_done() {
        let end = Ended {
            log: vec![b'x'; MAX_ANSWER + 10],
            ending: "passed".to_owned(),
            exit: Some(0),
            summary: "box passed".to_owned(),
            cents: 3,
            timing: Value::Null,
        };
        let first = answer_ended(&end, 0, 0);
        assert_eq!(first.status(), StatusCode::OK);
        let read = |r: Response| async move {
            let bytes = axum::body::to_bytes(r.into_body(), usize::MAX).await.expect("body");
            serde_json::from_slice::<Value>(&bytes).expect("JSON")
        };
        let rt = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
        let first = rt.block_on(read(first));
        assert_eq!((first["next"].as_u64(), first["done"].as_bool()), (Some(MAX_ANSWER as u64), Some(false)));
        let second = rt.block_on(read(answer_ended(&end, MAX_ANSWER, 0)));
        assert_eq!(
            (second["next"].as_u64(), second["done"].as_bool(), second["exit"].as_i64()),
            (Some(MAX_ANSWER as u64 + 10), Some(true), Some(0))
        );
    }
}
