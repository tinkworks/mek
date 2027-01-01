//! The [`Store`] contract as a suite any store runs: in-module against [`MemStore`](crate::MemStore),
//! and in the e2e integration job against `PgStore` (feature `conformance`).
//!
//! Time moves through [`Harness::advance`]: the fake clock for `MemStore`, shifting every stored
//! timestamp back for Postgres. No check sleeps; the only wait is the LISTEN wakeup, bounded by a
//! deadline.

use crate::{InsertOpts, JobArgs, JobId, NewJob, PingArgs, RawJob, Store, Unique};
use mek_core::cache::BoxFut;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// A store under test.
pub trait Harness: Send + Sync {
    /// The store, emptied of jobs and periodic state.
    fn fresh(&self) -> BoxFut<'_, Arc<dyn Store>>;
    /// The store's notion of now (for unique windows and periodic deadlines).
    fn now(&self) -> SystemTime;
    /// Moves the store's time forward by `d`.
    fn advance(&self, d: Duration) -> BoxFut<'_, ()>;
}

/// How far the host's clock and the store's may disagree and a check still hold: a database in a
/// VM, or on another machine, runs a few milliseconds off the host, and NTP steps it by more.
pub const CLOCK_SLACK: Duration = Duration::from_secs(1);

/// A harness whose host clock runs `by` ahead of or behind the store's, to show a check doesn't
/// depend on the two agreeing. Only [`Harness::now`] moves; the store keeps its own time.
pub struct Skewed<'a, H> {
    inner: &'a H,
    by: Duration,
    ahead: bool,
}

impl<'a, H> Skewed<'a, H> {
    pub fn new(inner: &'a H, by: Duration, ahead: bool) -> Self {
        Skewed { inner, by, ahead }
    }
}

impl<H: Harness> Harness for Skewed<'_, H> {
    fn fresh(&self) -> BoxFut<'_, Arc<dyn Store>> {
        self.inner.fresh()
    }
    fn now(&self) -> SystemTime {
        let now = self.inner.now();
        if self.ahead { now + self.by } else { now - self.by }
    }
    fn advance(&self, d: Duration) -> BoxFut<'_, ()> {
        self.inner.advance(d)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Plain(u32);

impl JobArgs for Plain {
    const KIND: &'static str = "conformance_plain";
    fn opts() -> InsertOpts {
        InsertOpts { max_attempts: 2, ..InsertOpts::default() }
    }
}

const Q: &str = "default";

async fn insert(s: &Arc<dyn Store>, job: NewJob) -> Option<JobId> {
    s.insert(job).await.expect("insert")
}

async fn plain(h: &impl Harness, s: &Arc<dyn Store>, n: u32, opts: InsertOpts) -> Option<JobId> {
    insert(s, NewJob::with_opts(&Plain(n), opts, h.now()).expect("job")).await
}

async fn fetch(s: &Arc<dyn Store>, limit: u32) -> Vec<RawJob> {
    s.fetch(Q, limit, "conformance").await.expect("fetch")
}

/// Runs every check, each on a fresh store.
/// A retry or snooze of `Duration::MAX` (a handler that means "never") schedules the job far out
/// instead of failing or panicking: clamped to [`crate::NEVER`] by every store.
pub async fn a_huge_delay_schedules_the_job_far_out(h: &impl Harness) {
    let s = h.fresh().await;
    plain(h, &s, 1, InsertOpts { max_attempts: 2, ..InsertOpts::default() }).await;
    plain(h, &s, 2, InsertOpts::default()).await;
    let got = fetch(&s, 2).await;
    assert_eq!(got.len(), 2);
    s.fail(&got[0], "boom", Duration::MAX).await.expect("fail with Duration::MAX");
    s.snooze(&got[1], Duration::MAX).await.expect("snooze with Duration::MAX");
    h.advance(Duration::from_hours(24 * 365)).await;
    assert_eq!(fetch(&s, 2).await.len(), 0, "not due for centuries");
    let c = s.counts().await.expect("counts");
    assert_eq!((c.available, c.running), (2, 0));
}

pub async fn run_all(h: &impl Harness) {
    retries_with_backoff_then_discards(h).await;
    a_claim_says_how_long_the_job_was_due(h).await;
    priority_scheduling_and_snooze(h).await;
    rescue_makes_stuck_jobs_runnable(h).await;
    rescue_discards_a_job_on_its_last_attempt(h).await;
    release_worker_puts_back_only_its_own_running_jobs(h).await;
    a_huge_delay_schedules_the_job_far_out(h).await;
    uniqueness_by_args_and_period(h).await;
    claims_under_contention_are_exclusive(h).await;
    periodic_tick_runs_exactly_once(h).await;
    clean_deletes_only_old_finished_jobs(h).await;
    insert_wakes_workers(h).await;
    wake_wakes_workers(h).await;
    next_due_says_when_the_earliest_job_is(h).await;
    // The host's clock half the slack off the store's, either way: the other half is left for
    // the real drift of a database in a VM, which a skew of the whole slack would fail on.
    next_due_says_when_the_earliest_job_is(&Skewed::new(h, CLOCK_SLACK / 2, true)).await;
    next_due_says_when_the_earliest_job_is(&Skewed::new(h, CLOCK_SLACK / 2, false)).await;
    periodic_due_says_when_the_next_tick_is(h).await;
    listening_starts_and_stops_again(h).await;
}

pub async fn retries_with_backoff_then_discards(h: &impl Harness) {
    let s = h.fresh().await;
    let opts = Plain::opts();
    let id = plain(h, &s, 1, opts).await.expect("id");
    let job = fetch(&s, 10).await.remove(0);
    assert_eq!((job.id, job.attempt, job.max_attempts), (id, 1, 2));
    s.fail(&job, "boom", Duration::from_secs(10)).await.expect("fail");
    assert!(fetch(&s, 10).await.is_empty(), "not before the backoff");
    assert_eq!(s.counts().await.expect("counts").available, 1, "retrying is available");
    h.advance(Duration::from_secs(11)).await;
    let job = fetch(&s, 10).await.remove(0);
    assert_eq!(job.attempt, 2);
    s.fail(&job, "boom again", Duration::from_secs(10)).await.expect("fail");
    let c = s.counts().await.expect("counts");
    assert_eq!((c.available, c.running, c.discarded), (0, 0, 1), "attempts used up");
    // Outcomes only apply to running jobs.
    s.complete(&job).await.expect("complete is a no-op");
    assert_eq!(s.counts().await.expect("counts").discarded, 1);
}

/// The wait is counted from the enqueue, and after a failure from when the retry is due.
pub async fn a_claim_says_how_long_the_job_was_due(h: &impl Harness) {
    let s = h.fresh().await;
    plain(h, &s, 1, InsertOpts::default()).await;
    h.advance(Duration::from_secs(100)).await;
    let job = fetch(&s, 1).await.remove(0);
    let about = |waited: Duration, secs: u64| waited >= Duration::from_secs(secs) && waited < Duration::from_secs(secs + 90);
    assert!(about(job.waited, 100), "{:?}", job.waited);
    s.fail(&job, "boom", Duration::from_secs(1_000)).await.expect("fail");
    h.advance(Duration::from_secs(1_200)).await;
    let job = fetch(&s, 1).await.remove(0);
    assert!(about(job.waited, 200), "{:?}", job.waited);
}

pub async fn priority_scheduling_and_snooze(h: &impl Harness) {
    let s = h.fresh().await;
    let later = InsertOpts { scheduled_at: Some(h.now() + Duration::from_secs(60)), ..InsertOpts::default() };
    plain(h, &s, 1, later).await;
    plain(h, &s, 2, InsertOpts::default()).await;
    plain(h, &s, 3, InsertOpts { priority: 0, ..InsertOpts::default() }).await;
    let got: Vec<_> = fetch(&s, 10).await.into_iter().map(|j| j.args).collect();
    assert_eq!(got, vec![serde_json::json!(3), serde_json::json!(2)], "priority first; scheduled job not yet");
    assert!(s.fetch("other", 10, "conformance").await.expect("fetch").is_empty(), "queues are separate");
    h.advance(Duration::from_secs(61)).await;
    let job = fetch(&s, 10).await.remove(0);
    assert_eq!(job.args, serde_json::json!(1), "scheduled job runs once due");

    s.snooze(&job, Duration::from_secs(5)).await.expect("snooze");
    assert!(fetch(&s, 1).await.is_empty(), "snoozed");
    h.advance(Duration::from_secs(6)).await;
    let job = fetch(&s, 1).await.remove(0);
    assert_eq!(job.attempt, 1, "snooze doesn't consume an attempt");
}

pub async fn rescue_makes_stuck_jobs_runnable(h: &impl Harness) {
    let s = h.fresh().await;
    plain(h, &s, 1, InsertOpts::default()).await;
    let job = fetch(&s, 1).await.remove(0);
    assert_eq!(s.rescue(Duration::from_secs(300)).await, Ok(0), "not stuck yet");
    h.advance(Duration::from_secs(301)).await;
    assert_eq!(s.rescue(Duration::from_secs(300)).await, Ok(1));
    let again = fetch(&s, 1).await.remove(0);
    assert_eq!((again.id, again.attempt), (job.id, 2), "a rescued run counts as an attempt");
}

/// A job whose worker died on its last attempt is discarded, not run again: a job that kills its
/// worker every time (a poison pill) would otherwise be rescued and retried forever.
pub async fn rescue_discards_a_job_on_its_last_attempt(h: &impl Harness) {
    let s = h.fresh().await;
    plain(h, &s, 1, InsertOpts { max_attempts: 1, ..InsertOpts::default() }).await;
    let job = fetch(&s, 1).await.remove(0);
    assert_eq!((job.attempt, job.max_attempts), (1, 1));
    h.advance(Duration::from_secs(301)).await;
    assert_eq!(s.rescue(Duration::from_secs(300)).await, Ok(1));
    let c = s.counts().await.expect("counts");
    assert_eq!((c.available, c.running, c.discarded), (0, 0, 1), "no attempts left");
    assert_eq!(fetch(&s, 1).await.len(), 0, "nothing to run");
}

/// What the runner does last at shutdown: a job this worker claimed and never ran (its claim was cut
/// off, or its put-back timed out) goes back with the attempt refunded, so `rescue` can't discard it
/// on its last attempt. Other workers' jobs, and finished ones, stay as they are.
pub async fn release_worker_puts_back_only_its_own_running_jobs(h: &impl Harness) {
    let s = h.fresh().await;
    let one = InsertOpts { max_attempts: 1, ..InsertOpts::default() };
    for n in 0..4 {
        plain(h, &s, n, one.clone()).await;
    }
    let mine = s.fetch(Q, 2, "this-worker").await.expect("fetch");
    let theirs = s.fetch(Q, 1, "another-worker").await.expect("fetch");
    assert_eq!((mine.len(), theirs.len()), (2, 1));
    s.complete(&mine[1]).await.expect("complete");
    assert_eq!(s.release_worker("this-worker").await, Ok(1), "only the one still running");
    let c = s.counts().await.expect("counts");
    assert_eq!((c.available, c.running, c.completed), (2, 1, 1), "the other worker's job is still running");
    assert_eq!(s.release_worker("this-worker").await, Ok(0), "nothing more to put back");
    assert_eq!(s.release_worker("nobody").await, Ok(0), "an unknown worker holds nothing");

    // The put-back job is runnable at once, on the attempt it never had.
    let again = s.fetch(Q, 10, "next-worker").await.expect("fetch");
    let again = again.iter().find(|j| j.id == mine[0].id).expect("put back");
    assert_eq!((again.attempt, again.max_attempts), (1, 1), "the cut-off claim didn't use the attempt");
    // Put back once more, it is not what a later `rescue` discards: only the other worker's job is.
    h.advance(Duration::from_secs(301)).await;
    s.release_worker("next-worker").await.expect("release");
    assert_eq!(s.rescue(Duration::from_secs(300)).await, Ok(1), "the other worker's stale job, as before");
    let c = s.counts().await.expect("counts");
    assert_eq!((c.discarded, c.available), (1, 2), "only that one is discarded; the put-back jobs wait");
}

pub async fn uniqueness_by_args_and_period(h: &impl Harness) {
    let s = h.fresh().await;
    let ping = PingArgs { message: "conformance".into() };
    let job = || NewJob::from_args(&ping, h.now()).expect("job");
    assert!(insert(&s, job()).await.is_some());
    assert_eq!(insert(&s, job()).await, None, "deduped while pending");
    let running = fetch(&s, 1).await.remove(0);
    s.complete(&running).await.expect("complete");
    assert_eq!(insert(&s, job()).await, None, "period key kept after completion");

    let by_args = InsertOpts { unique: Unique::ByArgs, ..InsertOpts::default() };
    assert!(plain(h, &s, 5, by_args.clone()).await.is_some());
    assert_eq!(plain(h, &s, 5, by_args.clone()).await, None, "deduped while pending");
    assert!(plain(h, &s, 6, by_args.clone()).await.is_some(), "other args are another job");
    let mut both = fetch(&s, 2).await;
    s.complete(&both.remove(0)).await.expect("complete");
    assert!(plain(h, &s, 5, by_args.clone()).await.is_some(), "args-only key released on completion");
    s.fail(&both.remove(0), "x", Duration::ZERO).await.expect("fail");
    assert_eq!(plain(h, &s, 6, by_args).await, None, "a retrying job still holds its key");
}

pub async fn claims_under_contention_are_exclusive(h: &impl Harness) {
    const JOBS: u32 = 60;
    const FETCHERS: usize = 8;
    let s = h.fresh().await;
    for n in 0..JOBS {
        plain(h, &s, n, InsertOpts::default()).await;
    }
    let mut set = tokio::task::JoinSet::new();
    for w in 0..FETCHERS {
        let s = s.clone();
        set.spawn(async move {
            let name = format!("conformance-{w}");
            let mut mine = Vec::new();
            loop {
                let got = s.fetch(Q, 3, &name).await.expect("fetch");
                if got.is_empty() {
                    return mine;
                }
                mine.extend(got.into_iter().map(|j| j.id));
            }
        });
    }
    let mut seen = HashSet::new();
    let mut total = 0;
    while let Some(ids) = set.join_next().await {
        for id in ids.expect("fetcher") {
            total += 1;
            assert!(seen.insert(id), "job {id} claimed twice");
        }
    }
    assert_eq!(total, JOBS as usize, "every job claimed once");
    assert_eq!(s.counts().await.expect("counts").running, u64::from(JOBS));
}

pub async fn periodic_tick_runs_exactly_once(h: &impl Harness) {
    const NODES: usize = 8;
    let s = h.fresh().await;
    let every = Duration::from_secs(60);
    let tick = async || -> usize {
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..NODES {
            let s = s.clone();
            set.spawn(async move { s.tick_periodic("conformance", every).await.expect("tick") });
        }
        let mut won = 0;
        while let Some(w) = set.join_next().await {
            won += usize::from(w.expect("node"));
        }
        won
    };
    assert_eq!(tick().await, 1, "the first tick runs on exactly one node");
    assert_eq!(tick().await, 0, "not due again yet");
    h.advance(Duration::from_secs(61)).await;
    assert_eq!(tick().await, 1, "the next tick, once");
    assert_eq!(s.tick_periodic("conformance-other", every).await, Ok(true), "names are separate");
}

pub async fn clean_deletes_only_old_finished_jobs(h: &impl Harness) {
    let s = h.fresh().await;
    for n in 0..3 {
        plain(h, &s, n, InsertOpts { max_attempts: 1, ..InsertOpts::default() }).await;
    }
    let mut jobs = fetch(&s, 2).await;
    s.complete(&jobs.remove(0)).await.expect("complete");
    s.fail(&jobs.remove(0), "x", Duration::ZERO).await.expect("discard");
    assert_eq!(s.clean(Duration::from_secs(600)).await, Ok(0), "finished too recently");
    h.advance(Duration::from_secs(601)).await;
    assert_eq!(s.clean(Duration::from_secs(600)).await, Ok(2), "completed and discarded go");
    let c = s.counts().await.expect("counts");
    assert_eq!((c.available, c.completed, c.discarded), (1, 0, 0), "pending jobs stay");
}

/// An insert through the store wakes this process's runner in memory, with nothing listening.
pub async fn insert_wakes_workers(h: &impl Harness) {
    let s = h.fresh().await;
    let mut rx = s.wakeups();
    rx.mark_unchanged();
    plain(h, &s, 1, InsertOpts::default()).await;
    tokio::time::timeout(Duration::from_secs(10), rx.changed()).await.expect("a wakeup within 10s").expect("store alive");
}

/// What `PgStore::insert_in`'s caller does after the commit.
pub async fn wake_wakes_workers(h: &impl Harness) {
    let s = h.fresh().await;
    let mut rx = s.wakeups();
    rx.mark_unchanged();
    s.wake();
    assert!(rx.has_changed().expect("store alive"), "woken at once");
}

/// A runner sleeps until the earliest scheduled job is due, by the store's clock.
pub async fn next_due_says_when_the_earliest_job_is(h: &impl Harness) {
    let s = h.fresh().await;
    assert_eq!(s.next_due(Q).await, Ok(None), "nothing queued");
    plain(h, &s, 1, InsertOpts { scheduled_at: Some(h.now() + Duration::from_secs(60)), ..InsertOpts::default() }).await;
    let d = s.next_due(Q).await.expect("next_due").expect("one scheduled");
    assert!(d > Duration::from_secs(50) && d <= Duration::from_secs(60) + CLOCK_SLACK, "{d:?}");
    plain(h, &s, 2, InsertOpts::default()).await;
    assert_eq!(s.next_due(Q).await, Ok(Some(Duration::ZERO)), "one due now");
    assert_eq!(fetch(&s, 10).await.len(), 1);
    let d = s.next_due(Q).await.expect("next_due").expect("the scheduled one");
    assert!(d > Duration::from_secs(50), "a running job isn't waiting: {d:?}");
    assert_eq!(s.next_due("other").await, Ok(None), "queues are separate");
    h.advance(Duration::from_secs(61)).await;
    assert_eq!(s.next_due(Q).await, Ok(Some(Duration::ZERO)), "past due is due now");
}

pub async fn periodic_due_says_when_the_next_tick_is(h: &impl Harness) {
    let s = h.fresh().await;
    assert_eq!(s.periodic_due("conformance").await, Ok(None), "never ticked");
    assert_eq!(s.tick_periodic("conformance", Duration::from_secs(60)).await, Ok(true));
    let d = s.periodic_due("conformance").await.expect("periodic_due").expect("ticked");
    assert!(d > Duration::from_secs(50) && d <= Duration::from_secs(60), "{d:?}");
    h.advance(Duration::from_secs(61)).await;
    assert_eq!(s.periodic_due("conformance").await, Ok(Some(Duration::ZERO)), "due");
}

/// A runner listens while busy and stops when idle, many times over.
pub async fn listening_starts_and_stops_again(h: &impl Harness) {
    let s = h.fresh().await;
    for _ in 0..2 {
        s.listen().await.expect("listen");
        s.listen().await.expect("listening twice is once");
        s.unlisten();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemStore;
    use mek_core::clock::{Clock, Fake};
    use std::time::UNIX_EPOCH;

    struct Mem(Fake);

    impl Harness for Mem {
        fn fresh(&self) -> BoxFut<'_, Arc<dyn Store>> {
            let s: Arc<dyn Store> = Arc::new(MemStore::new(Arc::new(self.0.clone())));
            Box::pin(std::future::ready(s))
        }
        fn now(&self) -> SystemTime {
            UNIX_EPOCH + self.0.unix()
        }
        fn advance(&self, d: Duration) -> BoxFut<'_, ()> {
            self.0.advance(d);
            Box::pin(std::future::ready(()))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mem_store_meets_the_contract() {
        run_all(&Mem(Fake::default())).await;
    }
}
