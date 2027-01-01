//! Background jobs, the River-shaped subset golang-build used, on our own small queue.
//!
//! - [`JobArgs`] types declare a `KIND` and insert options (queue, priority, attempts, uniqueness).
//! - [`Store`] is the persistence seam: [`MemStore`] (tests, single process, driven by a
//!   [`Clock`](mek_core::clock::Clock)) and `PgStore` (feature `postgres`: `FOR UPDATE SKIP LOCKED`
//!   claims, `LISTEN/NOTIFY` while busy, transactional enqueue).
//! - [`Runner`] fetches per queue under a concurrency limit, retries failures with
//!   [`mek_core::retry::Policy`] backoff, runs periodic jobs, rescues jobs whose worker died, cleans
//!   finished rows, and drains on shutdown. Idle, it asks the store nothing: a job added in this
//!   process wakes it in memory, so Neon can suspend (docs/hosting.md).
//!
//! Delivery is at-least-once: workers must be idempotent.

#[cfg(any(test, feature = "conformance"))]
pub mod conformance;
mod mem;
mod metrics;
#[cfg(feature = "postgres")]
mod pg;
mod runner;

pub use mem::MemStore;
pub use metrics::{JobMetrics, KindLabels, StateLabels};
#[cfg(feature = "postgres")]
pub use pg::{LISTEN_CONNECT_TIMEOUT, PgStore};
pub use runner::{Outcome, Periodic, RELEASE_TIMEOUT, Runner, RunnerConfig, Worker};

use mek_core::cache::BoxFut;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type JobId = i64;

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum JobError {
    #[error("job store: {0}")]
    Store(String),
    #[error("job args: {0}")]
    Args(String),
}

/// Dedup policy, after River's `UniqueOpts{ByArgs, ByPeriod}`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Unique {
    #[default]
    None,
    /// At most one pending/running job with these args.
    ByArgs,
    /// At most one job with these args per time window (kept after completion).
    ByArgsPeriod(Duration),
}

#[derive(Clone, Debug)]
pub struct InsertOpts {
    pub queue: &'static str,
    /// Lower runs first.
    pub priority: i16,
    pub max_attempts: i32,
    pub unique: Unique,
    /// Run no earlier than this.
    pub scheduled_at: Option<SystemTime>,
}

impl Default for InsertOpts {
    fn default() -> Self {
        InsertOpts { queue: "default", priority: 1, max_attempts: 25, unique: Unique::None, scheduled_at: None }
    }
}

/// A job's arguments, stored as JSON.
pub trait JobArgs: Serialize + DeserializeOwned + Send + Sync + 'static {
    const KIND: &'static str;
    fn opts() -> InsertOpts {
        InsertOpts::default()
    }
    /// Per-attempt time limit.
    fn timeout() -> Duration {
        Duration::from_secs(120)
    }
}

/// A row to insert.
#[derive(Clone, Debug, PartialEq)]
pub struct NewJob {
    pub kind: String,
    pub queue: String,
    pub args: serde_json::Value,
    pub priority: i16,
    pub max_attempts: i32,
    pub scheduled_at: Option<SystemTime>,
    pub unique_key: Option<Vec<u8>>,
    /// Keep `unique_key` after the job finishes (period uniqueness).
    pub keep_unique: bool,
}

impl NewJob {
    pub fn from_args<A: JobArgs>(args: &A, now: SystemTime) -> Result<NewJob, JobError> {
        Self::with_opts(args, A::opts(), now)
    }

    pub fn with_opts<A: JobArgs>(args: &A, opts: InsertOpts, now: SystemTime) -> Result<NewJob, JobError> {
        let args = serde_json::to_value(args).map_err(|e| JobError::Args(e.to_string()))?;
        let at = opts.scheduled_at.unwrap_or(now);
        let (unique_key, keep_unique) = match opts.unique {
            Unique::None => (None, false),
            Unique::ByArgs => (Some(unique_key(A::KIND, opts.queue, &args, None)), false),
            Unique::ByArgsPeriod(p) => (Some(unique_key(A::KIND, opts.queue, &args, Some(window(at, p)))), true),
        };
        Ok(NewJob {
            kind: A::KIND.to_string(),
            queue: opts.queue.to_string(),
            args,
            priority: opts.priority,
            max_attempts: opts.max_attempts.max(1),
            scheduled_at: opts.scheduled_at,
            unique_key,
            keep_unique,
        })
    }
}

fn window(at: SystemTime, period: Duration) -> u64 {
    let secs = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    secs / period.as_secs().max(1)
}

/// sha256(kind ‖ queue ‖ canonical JSON args ‖ window). `serde_json::Value` objects are sorted
/// maps, so equal args always serialize identically.
fn unique_key(kind: &str, queue: &str, args: &serde_json::Value, window: Option<u64>) -> Vec<u8> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in [kind.as_bytes(), b"\0", queue.as_bytes(), b"\0", args.to_string().as_bytes(), b"\0"] {
        ctx.update(part);
    }
    if let Some(w) = window {
        ctx.update(&w.to_be_bytes());
    }
    ctx.finish().as_ref().to_vec()
}

/// A claimed job, handed to a worker.
#[derive(Clone, Debug, PartialEq)]
pub struct RawJob {
    pub id: JobId,
    pub kind: String,
    pub queue: String,
    pub args: serde_json::Value,
    /// 1-based attempt number of this run.
    pub attempt: i32,
    pub max_attempts: i32,
    pub keep_unique: bool,
    /// From when this attempt was due (the enqueue, for a job that isn't scheduled) to this claim, by the store's clock.
    pub waited: Duration,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub available: u64,
    pub running: u64,
    pub completed: u64,
    pub discarded: u64,
    pub cancelled: u64,
}

/// The longest retry or snooze delay a store schedules, about 272 years: a longer one (a handler
/// that snoozes for `Duration::MAX`) is clamped to it. It fits every platform's `SystemTime`
/// (Windows counts 100 ns ticks in an `i64`) and a Postgres interval.
pub const NEVER: Duration = Duration::from_secs(1 << 33);

/// Persistence for jobs. All methods are idempotent with respect to state checks (e.g. completing
/// a job that is no longer running does nothing).
pub trait Store: Send + Sync + 'static {
    /// Inserts a job; `None` when a unique job already exists.
    fn insert(&self, job: NewJob) -> BoxFut<'_, Result<Option<JobId>, JobError>>;
    /// Claims up to `limit` runnable jobs on `queue` for `worker`.
    fn fetch<'a>(&'a self, queue: &'a str, limit: u32, worker: &'a str) -> BoxFut<'a, Result<Vec<RawJob>, JobError>>;
    fn complete(&self, job: &RawJob) -> BoxFut<'_, Result<(), JobError>>;
    /// Records `error`; retries after `retry_in` (at most [`NEVER`]), or discards when attempts are
    /// used up.
    fn fail<'a>(&'a self, job: &'a RawJob, error: &'a str, retry_in: Duration) -> BoxFut<'a, Result<(), JobError>>;
    /// Reschedules after `delay` (at most [`NEVER`]) without consuming an attempt.
    fn snooze(&self, job: &RawJob, delay: Duration) -> BoxFut<'_, Result<(), JobError>>;
    /// Makes jobs running longer than `older_than` runnable again, or discards those that were on
    /// their last attempt; returns how many it changed. There is no heartbeat: a job still running
    /// past `older_than` looks the same as one whose worker died.
    fn rescue(&self, older_than: Duration) -> BoxFut<'_, Result<u64, JobError>>;
    /// Puts back every job claimed by `worker` that is still running: `available` now, with the
    /// attempt refunded as for a zero [`Store::snooze`]. For the end of a shutdown, when nothing of
    /// this worker's runs any more: a claim cut off while its statement was in flight, or a put-back
    /// that timed out, leaves a job `running` that [`Store::rescue`] would later discard on its last
    /// attempt without it ever having run. One statement; returns how many. Jobs held by other
    /// workers are untouched. A job whose handler ran but whose `complete`/`fail` then failed is
    /// still `running` too, and is put back and runs again: handlers must be idempotent.
    fn release_worker<'a>(&'a self, worker: &'a str) -> BoxFut<'a, Result<u64, JobError>>;
    /// Claims periodic job `name`'s tick if due (or never run), setting the next run `every` from
    /// now. Both are by the store's clock, like [`Store::next_due`], so a runner whose own clock is
    /// ahead or behind still costs one query a tick.
    fn tick_periodic<'a>(&'a self, name: &'a str, every: Duration) -> BoxFut<'a, Result<bool, JobError>>;
    /// Deletes finished jobs older than `older_than`; returns how many.
    fn clean(&self, older_than: Duration) -> BoxFut<'_, Result<u64, JobError>>;
    fn counts(&self) -> BoxFut<'_, Result<Counts, JobError>>;
    /// How long until the earliest `available` job on `queue` is due: zero when one is due now,
    /// `None` when the queue has none. Measured by the store's clock, so a runner sleeps exactly
    /// that long whatever its own clock says.
    fn next_due<'a>(&'a self, queue: &'a str) -> BoxFut<'a, Result<Option<Duration>, JobError>>;
    /// How long until periodic job `name`'s next tick is due: zero when it is due now, `None` when
    /// it has never run.
    fn periodic_due<'a>(&'a self, name: &'a str) -> BoxFut<'a, Result<Option<Duration>, JobError>>;
    /// Bumps whenever new work may be available (inserts, notifications).
    fn wakeups(&self) -> tokio::sync::watch::Receiver<u64>;
    /// Wakes this process's runner. [`Store::insert`] does it itself; call it after committing a
    /// transaction that enqueued with `PgStore::insert_in`, which can't (its job doesn't exist
    /// until the commit).
    fn wake(&self);
    /// Starts hearing about jobs that other processes add (Postgres `LISTEN`). The runner calls it
    /// when it gets work and [`Store::unlisten`] when the work is done, so an idle process holds no
    /// connection. Does nothing for a store that is in one process only, or that already listens.
    /// It may fail or take a while on a dead database (Postgres gives up after
    /// `LISTEN_CONNECT_TIMEOUT` with the `postgres` feature); the runner races it with shutdown.
    fn listen(&self) -> BoxFut<'_, Result<(), JobError>> {
        Box::pin(std::future::ready(Ok(())))
    }
    /// Stops what [`Store::listen`] started and closes its connection.
    fn unlisten(&self) {}
}

/// Enqueues typed jobs.
#[derive(Clone)]
pub struct Client {
    store: std::sync::Arc<dyn Store>,
    clock: mek_core::clock::SharedClock,
    metrics: Option<JobMetrics>,
}

impl Client {
    pub fn new(store: std::sync::Arc<dyn Store>, clock: mek_core::clock::SharedClock) -> Self {
        Client { store, clock, metrics: None }
    }

    /// Counts inserts in `metrics` (`jobs_enqueued_total`).
    #[must_use]
    pub fn with_metrics(mut self, metrics: JobMetrics) -> Self {
        self.metrics = Some(metrics);
        self
    }

    async fn insert_job(&self, job: NewJob) -> Result<Option<JobId>, JobError> {
        let kind = job.kind.clone();
        let id = self.store.insert(job).await?;
        if let (Some(m), Some(_)) = (&self.metrics, id) {
            m.enqueued(&kind);
        }
        Ok(id)
    }

    fn now(&self) -> SystemTime {
        UNIX_EPOCH + self.clock.unix()
    }

    pub async fn insert<A: JobArgs>(&self, args: &A) -> Result<Option<JobId>, JobError> {
        self.insert_job(NewJob::from_args(args, self.now())?).await
    }

    pub async fn insert_with<A: JobArgs>(&self, args: &A, opts: InsertOpts) -> Result<Option<JobId>, JobError> {
        self.insert_job(NewJob::with_opts(args, opts, self.now())?).await
    }

    pub async fn counts(&self) -> Result<Counts, JobError> {
        self.store.counts().await
    }

    pub fn store(&self) -> &std::sync::Arc<dyn Store> {
        &self.store
    }
}

/// `ping`: the job golang-build's River setup ran. Deduped by message per minute.
#[derive(Clone, Debug, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct PingArgs {
    pub message: String,
}

impl JobArgs for PingArgs {
    const KIND: &'static str = "ping";
    fn opts() -> InsertOpts {
        InsertOpts { unique: Unique::ByArgsPeriod(Duration::from_secs(60)), ..InsertOpts::default() }
    }
    fn timeout() -> Duration {
        Duration::from_secs(30)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_keys_depend_on_args_and_window() {
        let t0 = UNIX_EPOCH + Duration::from_mins(28_333_333);
        let a = NewJob::from_args(&PingArgs { message: "hi".into() }, t0).expect("job");
        let b = NewJob::from_args(&PingArgs { message: "hi".into() }, t0 + Duration::from_secs(30)).expect("job");
        let c = NewJob::from_args(&PingArgs { message: "yo".into() }, t0).expect("job");
        let d = NewJob::from_args(&PingArgs { message: "hi".into() }, t0 + Duration::from_secs(60)).expect("job");
        assert_eq!(a.unique_key, b.unique_key, "same window");
        assert_ne!(a.unique_key, c.unique_key, "different args");
        assert_ne!(a.unique_key, d.unique_key, "next window");
        assert!(a.keep_unique);
        assert_eq!(a.kind, "ping");
    }
}
