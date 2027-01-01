//! Executes jobs from a [`Store`](crate::Store), and asks it nothing while there is nothing to do.

use crate::{JobArgs, JobMetrics, NewJob, RawJob, Store};
use mek_core::cache::BoxFut;
use mek_core::clock::SharedClock;
use mek_core::retry::Policy;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// What a worker tells the runner.
pub enum Outcome {
    Complete,
    /// Try again after this long without consuming an attempt.
    Snooze(Duration),
}

type Handler = Arc<dyn Fn(RawJob) -> BoxFut<'static, Result<Outcome, String>> + Send + Sync>;

/// A registered worker for one job kind.
#[derive(Clone)]
pub struct Worker {
    handler: Handler,
    timeout: Duration,
}

impl Worker {
    /// Wraps a typed async function: `Worker::new(|args: PingArgs| async move { ...; Ok(()) })`.
    pub fn new<A, F, Fut>(f: F) -> (&'static str, Worker)
    where
        A: JobArgs,
        F: Fn(A) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        let f = Arc::new(f);
        let handler: Handler = Arc::new(move |job: RawJob| {
            let f = f.clone();
            Box::pin(async move {
                let args: A = serde_json::from_value(job.args).map_err(|e| format!("decoding args: {e}"))?;
                f(args).await.map(|()| Outcome::Complete)
            })
        });
        (A::KIND, Worker { handler, timeout: A::timeout() })
    }

    /// Like [`Worker::new`], but the function decides the [`Outcome`] (e.g. snooze).
    pub fn with_outcome<A, F, Fut>(f: F) -> (&'static str, Worker)
    where
        A: JobArgs,
        F: Fn(A, RawJob) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Outcome, String>> + Send + 'static,
    {
        let f = Arc::new(f);
        let handler: Handler = Arc::new(move |job: RawJob| {
            let f = f.clone();
            Box::pin(async move {
                let args: A = serde_json::from_value(job.args.clone()).map_err(|e| format!("decoding args: {e}"))?;
                f(args, job).await
            })
        });
        (A::KIND, Worker { handler, timeout: A::timeout() })
    }
}

/// A job enqueued on a fixed interval (once per interval across all nodes).
#[derive(Clone)]
pub struct Periodic {
    pub name: &'static str,
    pub every: Duration,
    pub make: Arc<dyn Fn(SystemTime) -> Result<NewJob, crate::JobError> + Send + Sync>,
}

impl Periodic {
    pub fn new<A: JobArgs>(name: &'static str, every: Duration, args: impl Fn() -> A + Send + Sync + 'static) -> Periodic {
        Periodic { name, every, make: Arc::new(move |now| NewJob::from_args(&args(), now)) }
    }
}

#[derive(Clone)]
pub struct RunnerConfig {
    /// `(queue, max concurrent jobs)`.
    pub queues: Vec<(&'static str, usize)>,
    pub retry: Policy,
    /// While jobs run, look for more (and rescue, clean and count) at least this often; also the
    /// retry interval when the store fails. An idle runner has no timer at all: it waits for a
    /// job to be added in this process, or for the next scheduled job or periodic tick.
    pub poll_interval: Duration,
    /// Jobs running longer than this are assumed dead and made runnable again, or discarded on their
    /// last attempt. Set it above the longest handler: there is no heartbeat, so a slower job is
    /// treated as dead (run twice, or discarded while it still runs).
    pub rescue_after: Duration,
    /// Finished jobs are deleted after this long.
    pub retain_finished: Duration,
    /// How long running jobs get to finish on shutdown. Then the ones left are cancelled and put
    /// back, which gets [`RELEASE_TIMEOUT`] more: keep the two under the platform's kill timeout
    /// (Fly's `kill_timeout` is 30 s, so the default grace is 20 s).
    pub shutdown_grace: Duration,
    pub worker_id: String,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        RunnerConfig {
            queues: vec![("default", 10)],
            // River's default: 25 attempts, backoff growing to an hour.
            retry: Policy {
                max_attempts: 25,
                initial: Duration::from_secs(1),
                max_delay: Duration::from_secs(3600),
                multiplier: 4.0,
                jitter: 0.1,
            },
            poll_interval: Duration::from_secs(1),
            rescue_after: Duration::from_secs(3600),
            retain_finished: Duration::from_hours(24),
            shutdown_grace: Duration::from_secs(20),
            worker_id: format!("{}-{}", std::process::id(), mek_core::idgen::IdGen::next_id(&mek_core::idgen::Random::default())),
        }
    }
}

/// How long, after the grace period, putting the cancelled jobs back may take: the queues' put-back
/// in parallel, then the last `release_worker`, share it. Shutdown ends within `shutdown_grace`
/// plus this, however the database answers.
pub const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs `f` unless shutdown comes first; `None` then, and `f` is dropped where it stands.
async fn unless_stopped<T>(stop: &mut tokio::sync::watch::Receiver<bool>, f: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        _ = stop.wait_for(|s| *s) => None,
        v = f => Some(v),
    }
}

/// How many queues have jobs running, and how many times that went from none to some.
#[derive(Clone, Copy, Debug, Default)]
struct Activity {
    busy: usize,
    episodes: u64,
}

/// Runs jobs, and asks the store nothing while there is nothing to do.
///
/// - **Idle** (no job running or due, nothing scheduled): each queue waits only for
///   [`Store::wakeups`] and shutdown. No timer, no query, no connection held.
/// - **Busy** (jobs running): the store [listens](Store::listen) for other processes' jobs; queues
///   look again when a job finishes, when woken, and every `poll_interval`; rescue, clean and
///   the depth gauge run every `poll_interval`. When the last job finishes, the listener is closed
///   and they run once more.
/// - **Scheduled** (a retry, snooze or `scheduled_at` in the future): a queue sleeps until the
///   earliest is due, then claims once. A periodic job sleeps until its next tick.
///
/// At start it rescues, cleans and looks once, for what an earlier process left.
pub struct Runner {
    store: Arc<dyn Store>,
    clock: SharedClock,
    cfg: RunnerConfig,
    workers: HashMap<&'static str, Worker>,
    periodic: Vec<Periodic>,
    metrics: Option<JobMetrics>,
    activity: tokio::sync::watch::Sender<Activity>,
}

impl Runner {
    pub fn new(store: Arc<dyn Store>, clock: SharedClock, cfg: RunnerConfig) -> Self {
        Runner {
            store,
            clock,
            cfg,
            workers: HashMap::new(),
            periodic: Vec::new(),
            metrics: None,
            activity: tokio::sync::watch::channel(Activity::default()).0,
        }
    }

    /// Records outcomes, run time, queue depth and whether it is busy in `metrics`.
    #[must_use]
    pub fn metrics(mut self, metrics: JobMetrics) -> Self {
        self.metrics = Some(metrics);
        self
    }

    #[must_use]
    pub fn worker(mut self, (kind, worker): (&'static str, Worker)) -> Self {
        self.workers.insert(kind, worker);
        self
    }

    #[must_use]
    pub fn periodic(mut self, p: Periodic) -> Self {
        self.periodic.push(p);
        self
    }

    /// Runs until `shutdown` resolves, then stops fetching and drains in-flight jobs for up to
    /// `shutdown_grace`. Jobs still running after that are cancelled and put back as `available`
    /// with the attempt they were on refunded, so another worker picks them up straight away.
    ///
    /// Every store call the runner makes itself is raced with shutdown, so an unreachable database
    /// can't hold it: it ends within `shutdown_grace` plus [`RELEASE_TIMEOUT`] (docs/hosting.md).
    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        let this = Arc::new(self);
        if let Some(m) = &this.metrics {
            m.set_busy(false);
        }
        let mut shutdown = std::pin::pin!(shutdown);
        // Once at start: what an earlier process left. Told to stop before it ends, it gives up.
        tokio::select! {
            () = &mut shutdown => {
                tracing::info!("jobs: shut down before the first look");
                return;
            }
            () = this.housekeep() => {}
        }
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let mut tasks = JoinSet::new();
        for (queue, limit) in this.cfg.queues.clone() {
            tasks.spawn(this.clone().queue_loop(queue, limit, stop_rx.clone()));
        }
        for p in this.periodic.clone() {
            tasks.spawn(this.clone().periodic_loop(p, stop_rx.clone()));
        }
        tasks.spawn(this.clone().maintenance_loop(stop_rx.clone()));
        shutdown.await;
        tracing::info!("jobs: shutting down");
        // The whole of shutdown after this point ends by then: the grace period, and the 5 s that
        // putting jobs back gets, shared by the queues' put-back and the last step below.
        let deadline = tokio::time::Instant::now() + this.cfg.shutdown_grace + RELEASE_TIMEOUT;
        let _ = stop_tx.send(true);
        while tasks.join_next().await.is_some() {}
        this.release_worker(deadline).await;
    }

    /// The last step of shutdown, once every queue has joined: puts back whatever this worker still
    /// holds as `running`, with the attempt refunded. That is a claim that shutdown cut off while its
    /// statement was in flight, or a job whose put-back timed out; left alone, `rescue` would later
    /// discard one on its last attempt without it having run. It is bounded by `deadline` and by
    /// [`RELEASE_TIMEOUT`] from now, so it adds nothing to the total.
    async fn release_worker(&self, deadline: tokio::time::Instant) {
        let until = deadline.min(tokio::time::Instant::now() + RELEASE_TIMEOUT);
        match tokio::time::timeout_at(until, self.store.release_worker(&self.cfg.worker_id)).await {
            Ok(Ok(0)) => {}
            Ok(Ok(n)) => tracing::info!(count = n, "jobs: put back what this worker still held at shutdown"),
            Ok(Err(e)) => tracing::warn!(error = %e, "jobs: putting back this worker's jobs failed (rescue will retry them)"),
            Err(_) => tracing::warn!("jobs: putting back this worker's jobs timed out (rescue will retry them)"),
        }
    }

    fn now(&self) -> SystemTime {
        UNIX_EPOCH + self.clock.unix()
    }

    fn set_busy(&self, on: bool) {
        self.activity.send_modify(|a| {
            if on {
                if a.busy == 0 {
                    a.episodes = a.episodes.wrapping_add(1);
                }
                a.busy += 1;
            } else {
                a.busy = a.busy.saturating_sub(1);
            }
        });
    }

    async fn queue_loop(self: Arc<Self>, queue: &'static str, limit: usize, mut stop: tokio::sync::watch::Receiver<bool>) {
        let permits = Arc::new(Semaphore::new(limit.max(1)));
        let mut wake = self.store.wakeups();
        let mut running = JoinSet::new();
        // In-flight jobs by task, so the ones cancelled at shutdown can be put back.
        let mut inflight: HashMap<tokio::task::Id, RawJob> = HashMap::new();
        let mut busy = false;
        // Look once at start, then only when something says there may be work.
        let mut look = true;
        let mut timer = None;
        loop {
            if *stop.borrow() {
                break;
            }
            if look {
                look = false;
                timer = self.look(queue, &permits, &mut running, &mut inflight, &mut stop).await;
                // A look cut off by shutdown has taken the signal: `changed` below wouldn't see it.
                if *stop.borrow() {
                    break;
                }
            }
            let has_work = !running.is_empty();
            if busy != has_work {
                busy = has_work;
                self.set_busy(busy);
            }
            tokio::select! {
                _ = stop.changed() => {}
                _ = wake.changed() => look = true,
                Some(done) = running.join_next_with_id(), if !running.is_empty() => {
                    inflight.remove(&task_id(&done));
                    look = true;
                }
                () = sleep_for(timer) => look = true,
            }
        }
        let drained = tokio::time::timeout(self.cfg.shutdown_grace, async {
            while let Some(done) = running.join_next_with_id().await {
                inflight.remove(&task_id(&done));
            }
        })
        .await;
        if drained.is_err() {
            tracing::warn!(queue, remaining = running.len(), "jobs: grace period over; cancelling in-flight jobs and putting them back");
            running.abort_all();
            let mut cancelled = Vec::new();
            while let Some(done) = running.join_next_with_id().await {
                let Some(job) = inflight.remove(&task_id(&done)) else { continue };
                if done.is_err() {
                    cancelled.push(job);
                }
            }
            // One bound for all of them: a database that doesn't answer costs this much once.
            let put_back = tokio::time::timeout(RELEASE_TIMEOUT, async {
                for job in &cancelled {
                    self.release(job).await;
                }
            })
            .await;
            if put_back.is_err() {
                tracing::warn!(queue, "jobs: putting cancelled jobs back timed out (rescue will retry them)");
            }
        }
        if busy {
            self.set_busy(false);
        }
    }

    /// Claims what is due on `queue` and starts it. Returns when to look again by the clock:
    /// when the next scheduled job is due, every `poll_interval` while jobs run, or `None` to wait
    /// only for a wakeup or a finished job.
    async fn look(
        self: &Arc<Self>,
        queue: &'static str,
        permits: &Arc<Semaphore>,
        running: &mut JoinSet<()>,
        inflight: &mut HashMap<tokio::task::Id, RawJob>,
        stop: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Option<Duration> {
        loop {
            let free = permits.available_permits();
            if free == 0 {
                // Every permit is out: a finished job is what frees one.
                return None;
            }
            // Stopped: the loop sees it and ends (docs/hosting.md says what a cut-off claim leaves).
            let claimed =
                unless_stopped(stop, self.store.fetch(queue, u32::try_from(free).unwrap_or(u32::MAX), &self.cfg.worker_id)).await?;
            let fetched = match claimed {
                Ok(jobs) => {
                    let fetched = jobs.len();
                    for job in jobs {
                        let Ok(permit) = permits.clone().try_acquire_owned() else { break };
                        let this = self.clone();
                        let handle = running.spawn({
                            let job = job.clone();
                            async move {
                                this.execute(job).await;
                                drop(permit);
                            }
                        });
                        inflight.insert(handle.id(), job);
                    }
                    fetched
                }
                Err(e) => {
                    tracing::warn!(queue, error = %e, "jobs: fetch failed");
                    return Some(self.cfg.poll_interval);
                }
            };
            if fetched == free {
                // Likely more waiting: go again without sleeping.
                continue;
            }
            let due = unless_stopped(stop, self.store.next_due(queue)).await?;
            let due = match due {
                // Due now, yet not claimed: another process holds it. Don't spin on it.
                Ok(Some(d)) if d.is_zero() && fetched == 0 => Some(self.cfg.poll_interval),
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(queue, error = %e, "jobs: asking for the next scheduled job failed");
                    Some(self.cfg.poll_interval)
                }
            };
            let poll = (!running.is_empty()).then_some(self.cfg.poll_interval);
            return match (due, poll) {
                (Some(d), Some(p)) => Some(d.min(p)),
                (d, p) => d.or(p),
            };
        }
    }

    /// Puts a cancelled job back: `available` now, with `attempt - 1` (a zero snooze). A job
    /// that already finished is left alone, since every store update checks `state = 'running'`.
    async fn release(&self, job: &RawJob) {
        match self.store.snooze(job, Duration::ZERO).await {
            Ok(()) => tracing::info!(id = job.id, kind = %job.kind, "jobs: cancelled at shutdown; made available again"),
            Err(e) => tracing::warn!(id = job.id, error = %e, "jobs: putting a cancelled job back failed (rescue will retry it)"),
        }
    }

    async fn execute(&self, job: RawJob) {
        let span = tracing::info_span!("job", kind = %job.kind, queue = %job.queue, id = job.id, attempt = job.attempt, waited_ms = job.waited.as_millis());
        let entered = span.enter();
        let last_attempt = job.attempt >= job.max_attempts;
        let Some(worker) = self.workers.get(job.kind.as_str()).cloned() else {
            let _ = self.store.fail(&job, &format!("no worker registered for kind {:?}", job.kind), self.backoff(job.attempt)).await;
            if let Some(m) = &self.metrics {
                m.failed("unregistered", last_attempt);
            }
            return;
        };
        drop(entered);
        if let Some(m) = &self.metrics {
            m.claimed(&job.kind, job.waited);
        }
        let started = self.clock.now();
        let result = tokio::time::timeout(worker.timeout, (worker.handler)(job.clone())).await;
        if let Some(m) = &self.metrics {
            m.ran(&job.kind, self.clock.now().saturating_duration_since(started));
            match &result {
                Ok(Ok(Outcome::Complete)) => m.completed(&job.kind),
                Ok(Ok(Outcome::Snooze(_))) => {}
                Ok(Err(_)) | Err(_) => m.failed(&job.kind, last_attempt),
            }
        }
        let outcome = match result {
            Ok(Ok(Outcome::Complete)) => self.store.complete(&job).await,
            Ok(Ok(Outcome::Snooze(d))) => self.store.snooze(&job, d).await,
            Ok(Err(e)) => {
                tracing::warn!(parent: &span, error = %e, "job failed");
                self.store.fail(&job, &e, self.backoff(job.attempt)).await
            }
            Err(_) => {
                tracing::warn!(parent: &span, timeout = ?worker.timeout, "job timed out");
                self.store.fail(&job, &format!("timed out after {:?}", worker.timeout), self.backoff(job.attempt)).await
            }
        };
        if let Err(e) = outcome {
            tracing::warn!(parent: &span, error = %e, "jobs: recording outcome failed");
        }
    }

    fn backoff(&self, attempt: i32) -> Duration {
        self.cfg.retry.base_delay(u32::try_from(attempt.max(1) - 1).unwrap_or(0))
    }

    /// Enqueues periodic job `p` at each tick, sleeping until the next one is due: one query a
    /// tick when this process wins it, two when another did.
    async fn periodic_loop(self: Arc<Self>, p: Periodic, mut stop: tokio::sync::watch::Receiver<bool>) {
        loop {
            // The store sets the next tick by its own clock, as `next_due` does: a runner whose
            // clock is ahead or behind still pays one query a tick. Told to stop in the middle of a tick, it
            // gives up the whole of it (docs/hosting.md).
            let Some(wait) = unless_stopped(&mut stop, self.tick(&p)).await else { return };
            tokio::select! {
                _ = stop.changed() => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// One periodic tick: wins it and enqueues, or finds when the winner's is due. Returns how
    /// long to sleep.
    async fn tick(&self, p: &Periodic) -> Duration {
        match self.store.tick_periodic(p.name, p.every).await {
            Ok(true) => {
                match (p.make)(self.now()) {
                    Ok(job) => {
                        let kind = job.kind.clone();
                        match self.store.insert(job).await {
                            Ok(Some(_)) => {
                                if let Some(m) = &self.metrics {
                                    m.enqueued(&kind);
                                }
                            }
                            Ok(None) => {}
                            Err(e) => tracing::warn!(name = p.name, error = %e, "jobs: periodic insert failed"),
                        }
                    }
                    Err(e) => tracing::warn!(name = p.name, error = %e, "jobs: periodic args failed"),
                }
                p.every
            }
            // Another process has the tick: sleep until the one it set.
            Ok(false) => match self.store.periodic_due(p.name).await {
                Ok(Some(d)) if !d.is_zero() => d,
                Ok(_) => self.cfg.poll_interval,
                Err(e) => {
                    tracing::warn!(name = p.name, error = %e, "jobs: asking for the next periodic tick failed");
                    self.cfg.poll_interval
                }
            },
            Err(e) => {
                tracing::warn!(name = p.name, error = %e, "jobs: periodic tick failed");
                self.cfg.poll_interval
            }
        }
    }

    /// Rescues stuck jobs, deletes old finished ones and counts them for the depth gauge.
    async fn housekeep(&self) {
        match self.store.rescue(self.cfg.rescue_after).await {
            Ok(n) if n > 0 => {
                tracing::info!(rescued = n, "jobs: rescued stuck jobs");
                self.store.wake();
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "jobs: rescue failed"),
        }
        if let Err(e) = self.store.clean(self.cfg.retain_finished).await {
            tracing::warn!(error = %e, "jobs: clean failed");
        }
        if let Some(m) = &self.metrics {
            match self.store.counts().await {
                Ok(c) => m.set_depth(&c),
                Err(e) => tracing::warn!(error = %e, "jobs: counting for metrics failed"),
            }
        }
    }

    /// While any queue is busy: listens for other processes' jobs and housekeeps every
    /// `poll_interval`. When the work is done: stops listening and housekeeps once more, so the
    /// depth gauge doesn't keep the last busy count. While idle: nothing.
    async fn maintenance_loop(self: Arc<Self>, mut stop: tokio::sync::watch::Receiver<bool>) {
        let mut activity = self.activity.subscribe();
        let mut seen = 0;
        loop {
            tokio::select! {
                _ = stop.changed() => return,
                closed = async { activity.wait_for(|a| a.busy > 0 || a.episodes != seen).await.is_err() } => if closed { return },
            }
            seen = activity.borrow().episodes;
            if activity.borrow().busy > 0 {
                if let Some(m) = &self.metrics {
                    m.set_busy(true);
                }
                // Shutdown doesn't wait for the connection. A failed or cut-off listen is tried
                // again at the next busy spell; the look every `poll_interval` covers this one.
                let cut_off = tokio::select! {
                    _ = stop.changed() => true,
                    listened = self.store.listen() => {
                        if let Err(e) = listened {
                            tracing::warn!(error = %e, "jobs: listening for other processes' jobs failed");
                        }
                        false
                    }
                };
                let stopped = if cut_off {
                    true
                } else {
                    loop {
                        tokio::select! {
                            _ = stop.changed() => break true,
                            closed = async { activity.wait_for(|a| a.busy == 0).await.is_err() } => break closed,
                            () = tokio::time::sleep(self.cfg.poll_interval) => {
                                if unless_stopped(&mut stop, self.housekeep()).await.is_none() {
                                    break true;
                                }
                            }
                        }
                    }
                };
                self.store.unlisten();
                if let Some(m) = &self.metrics {
                    m.set_busy(false);
                }
                if stopped {
                    return;
                }
                seen = activity.borrow().episodes;
            }
            if unless_stopped(&mut stop, self.housekeep()).await.is_none() {
                return;
            }
        }
    }
}

/// Sleeps for `d`, or forever when there is none.
async fn sleep_for(d: Option<Duration>) {
    match d {
        Some(d) => tokio::time::sleep(d).await,
        None => std::future::pending().await,
    }
}

fn task_id<T>(done: &Result<(tokio::task::Id, T), tokio::task::JoinError>) -> tokio::task::Id {
    match done {
        Ok((id, _)) => *id,
        Err(e) => e.id(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Client, InsertOpts, MemStore, PingArgs};
    use mek_core::clock::System;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Flaky {
        fail_times: u32,
    }
    impl JobArgs for Flaky {
        const KIND: &'static str = "flaky";
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runs_retries_and_periodic_then_drains() {
        let store: Arc<dyn Store> = Arc::new(MemStore::new(Arc::new(System)));
        let mut registry = prometheus_client::registry::Registry::with_prefix("mek");
        let metrics = JobMetrics::register(&mut registry);
        let client = Client::new(store.clone(), Arc::new(System)).with_metrics(metrics.clone());
        let pings = Arc::new(AtomicU32::new(0));
        let attempts = Arc::new(AtomicU32::new(0));
        let (p, a) = (pings.clone(), attempts.clone());
        let cfg = RunnerConfig {
            poll_interval: Duration::from_millis(20),
            retry: Policy {
                initial: Duration::from_millis(1),
                max_delay: Duration::from_millis(5),
                jitter: 0.0,
                ..RunnerConfig::default().retry
            },
            ..RunnerConfig::default()
        };
        let runner = Runner::new(store.clone(), Arc::new(System), cfg)
            .metrics(metrics)
            .worker(Worker::new(move |args: PingArgs| {
                let p = p.clone();
                async move {
                    assert!(args.message.starts_with('m'));
                    p.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }))
            .worker(Worker::new(move |args: Flaky| {
                let a = a.clone();
                async move {
                    let n = a.fetch_add(1, Ordering::SeqCst);
                    if n < args.fail_times { Err(format!("failure {n}")) } else { Ok(()) }
                }
            }))
            .periodic(Periodic::new("heartbeat", Duration::from_secs(3600), || PingArgs { message: "m-periodic".into() }));

        client.insert(&PingArgs { message: "m1".into() }).await.expect("insert");
        client.insert(&PingArgs { message: "m1".into() }).await.expect("insert (deduped)");
        client.insert(&PingArgs { message: "m2".into() }).await.expect("insert");
        client.insert(&Flaky { fail_times: 2 }).await.expect("insert");

        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let run = tokio::spawn(runner.run(async {
            let _ = stop_rx.await;
        }));
        let done = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let c = client.counts().await.expect("counts");
                if c.completed == 4 {
                    return c;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("all jobs complete");
        assert_eq!(done.discarded, 0);
        assert_eq!(pings.load(Ordering::SeqCst), 3, "m1 once (deduped), m2, and the periodic tick");
        assert_eq!(attempts.load(Ordering::SeqCst), 3, "two failures then success");
        let _ = stop_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), run).await.expect("drains").expect("joins");

        let mut out = String::new();
        prometheus_client::encoding::text::encode(&mut out, &registry).expect("encode");
        for want in [
            r#"mek_jobs_enqueued_total{kind="ping"} 3"#,
            r#"mek_jobs_enqueued_total{kind="flaky"} 1"#,
            r#"mek_jobs_completed_total{kind="ping"} 3"#,
            r#"mek_jobs_completed_total{kind="flaky"} 1"#,
            r#"mek_jobs_failed_total{kind="flaky"} 2"#,
            r#"mek_jobs_run_duration_seconds_count{kind="flaky"} 3"#,
            r#"mek_jobs_claim_wait_seconds_count{kind="flaky"} 3"#,
        ] {
            assert!(out.contains(want), "missing {want} in:\n{out}");
        }
        assert!(!out.contains("mek_jobs_discarded_total{"), "nothing discarded:\n{out}");
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Hang;
    impl JobArgs for Hang {
        const KIND: &'static str = "hang";
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_puts_cancelled_jobs_back_with_the_attempt_refunded() {
        let store: Arc<dyn Store> = Arc::new(MemStore::new(Arc::new(System)));
        let client = Client::new(store.clone(), Arc::new(System));
        let (started_tx, started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let cfg = RunnerConfig { shutdown_grace: Duration::from_millis(10), ..RunnerConfig::default() };
        let runner = Runner::new(store.clone(), Arc::new(System), cfg).worker(Worker::new(move |Hang| {
            let started = started_tx.clone();
            async move {
                let _ = started.send(());
                std::future::pending::<()>().await;
                Ok(())
            }
        }));
        let id = client.insert(&Hang).await.expect("insert").expect("id");
        let mut started_rx = started_rx;
        let run = tokio::spawn(runner.run(async move {
            let _ = started_rx.recv().await;
        }));
        tokio::time::timeout(Duration::from_secs(5), run).await.expect("stops after the grace period").expect("joins");

        let c = client.counts().await.expect("counts");
        assert_eq!((c.available, c.running), (1, 0), "the cancelled job is available again, not left running");
        let job = store.fetch("default", 1, "next").await.expect("fetch").remove(0);
        assert_eq!((job.id, job.attempt), (id, 1), "the cancelled attempt doesn't count");
    }

    /// A claim that shutdown cut off leaves a job `running` that nobody holds: `max_attempts: 1`, so
    /// `rescue` would discard it without it ever having run. The runner puts it back as the last
    /// step of shutdown, with the attempt refunded, and a runner that starts later runs it. A job
    /// another worker holds is left alone.
    #[tokio::test(start_paused = true)]
    async fn a_claim_cut_off_at_shutdown_runs_after_a_restart() {
        let clock: SharedClock = Arc::new(TokioClock(tokio::time::Instant::now()));
        let store: Arc<dyn Store> = Arc::new(MemStore::new(clock.clone()));
        let client = Client::new(store.clone(), clock.clone());
        let once = InsertOpts { max_attempts: 1, ..PingArgs::opts() };
        let cut_off = client.insert_with(&PingArgs { message: "cut off".into() }, once.clone()).await.expect("insert").expect("id");
        let theirs = client.insert_with(&PingArgs { message: "theirs".into() }, once).await.expect("insert").expect("id");
        let cfg = RunnerConfig { worker_id: "this-process".into(), ..RunnerConfig::default() };
        // The claim whose answer the runner never heard, and one that belongs to another process.
        let claimed = store.fetch("default", 1, "this-process").await.expect("fetch").remove(0);
        assert_eq!((claimed.id, claimed.attempt, claimed.max_attempts), (cut_off, 1, 1));
        store.fetch("default", 1, "another-process").await.expect("fetch");

        let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let run = tokio::spawn(Runner::new(store.clone(), clock.clone(), cfg.clone()).run(async {
            let _ = stop_rx.await;
        }));
        tokio::time::sleep(Duration::from_secs(5)).await;
        let _ = stop.send(());
        run.await.expect("joins");
        let c = client.counts().await.expect("counts");
        assert_eq!((c.available, c.running), (1, 1), "this worker's job is back; the other's is still running");

        // An hour later `rescue` finds only the other worker's job stuck.
        tokio::time::sleep(cfg.rescue_after + Duration::from_secs(1)).await;
        assert_eq!(store.rescue(cfg.rescue_after).await, Ok(1));
        let c = client.counts().await.expect("counts");
        assert_eq!((c.available, c.discarded), (1, 1), "the cut-off job wasn't discarded: {theirs} was");

        let ran = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = ran.clone();
        let runner = Runner::new(store.clone(), clock.clone(), cfg).worker(Worker::new(move |PingArgs { message }| {
            mek_core::clock::lock(&seen).push(message);
            std::future::ready(Ok::<(), String>(()))
        }));
        let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let run = tokio::spawn(runner.run(async {
            let _ = stop_rx.await;
        }));
        tokio::time::sleep(Duration::from_secs(5)).await;
        let _ = stop.send(());
        run.await.expect("joins");
        assert_eq!(*mek_core::clock::lock(&ran), vec!["cut off".to_string()], "it ran after the restart");
        assert_eq!(client.counts().await.expect("counts").completed, 1);
    }

    /// The last put-back is inside [`RELEASE_TIMEOUT`], not after it: a database that never answers
    /// it costs shutdown at most that.
    #[tokio::test(start_paused = true)]
    async fn a_hung_last_put_back_ends_shutdown_within_the_release_timeout() {
        let clock: SharedClock = Arc::new(TokioClock(tokio::time::Instant::now()));
        let store = Recorder::new(clock.clone(), &["release_worker"]);
        let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let run = tokio::spawn(Runner::new(store.clone(), clock, RunnerConfig::default()).run(async {
            let _ = stop_rx.await;
        }));
        tokio::time::sleep(Duration::from_secs(5)).await;
        let stopped = tokio::time::Instant::now();
        let _ = stop.send(());
        run.await.expect("joins");
        assert_eq!(store.count("release_worker"), 1, "the last step ran");
        assert_eq!(stopped.elapsed(), RELEASE_TIMEOUT, "and was cut off at its budget");
    }

    /// Time that moves with tokio's, so `tokio::time::pause` drives the store's clock too.
    struct TokioClock(tokio::time::Instant);

    impl mek_core::clock::Clock for TokioClock {
        fn now(&self) -> std::time::Instant {
            tokio::time::Instant::now().into_std()
        }
        fn unix(&self) -> Duration {
            Duration::from_hours(500_000) + self.0.elapsed()
        }
    }

    /// [`TokioClock`] set ahead of or behind the store's by `by`, as another machine's would be.
    struct Skewed {
        base: TokioClock,
        by: Duration,
        ahead: bool,
    }

    impl mek_core::clock::Clock for Skewed {
        fn now(&self) -> std::time::Instant {
            self.base.now()
        }
        fn unix(&self) -> Duration {
            if self.ahead { self.base.unix() + self.by } else { self.base.unix().saturating_sub(self.by) }
        }
    }

    /// A `MemStore` that writes down every call that would be a query on Postgres, and when.
    struct Recorder {
        inner: MemStore,
        calls: std::sync::Mutex<Vec<(&'static str, tokio::time::Instant)>>,
        claims: std::sync::Mutex<Vec<tokio::time::Instant>>,
        listening: std::sync::atomic::AtomicBool,
        /// Calls that never return, like a query to a host that doesn't answer.
        hung: std::sync::Mutex<Vec<&'static str>>,
    }

    impl Recorder {
        fn new(clock: SharedClock, hung: &[&'static str]) -> Arc<Recorder> {
            Arc::new(Recorder {
                hung: std::sync::Mutex::new(hung.to_vec()),
                inner: MemStore::new(clock),
                calls: std::sync::Mutex::default(),
                claims: std::sync::Mutex::default(),
                listening: std::sync::atomic::AtomicBool::new(false),
            })
        }
        fn log(&self, call: &'static str) {
            mek_core::clock::lock(&self.calls).push((call, tokio::time::Instant::now()));
        }
        /// From now on, `call` never returns.
        fn hang(&self, call: &'static str) {
            mek_core::clock::lock(&self.hung).push(call);
        }
        fn is_hung(&self, call: &'static str) -> bool {
            mek_core::clock::lock(&self.hung).contains(&call)
        }
        /// Calls made at or after `since`.
        fn since(&self, since: tokio::time::Instant) -> Vec<&'static str> {
            mek_core::clock::lock(&self.calls).iter().filter(|(_, at)| *at >= since).map(|(c, _)| *c).collect()
        }
        fn times(&self, call: &str) -> Vec<tokio::time::Instant> {
            mek_core::clock::lock(&self.calls).iter().filter(|(c, _)| *c == call).map(|(_, at)| *at).collect()
        }
        fn count(&self, call: &str) -> usize {
            self.times(call).len()
        }
        fn listening(&self) -> bool {
            self.listening.load(Ordering::SeqCst)
        }
    }

    impl Store for Recorder {
        fn insert(&self, job: NewJob) -> BoxFut<'_, Result<Option<crate::JobId>, crate::JobError>> {
            self.log("insert");
            self.inner.insert(job)
        }
        fn fetch<'a>(&'a self, queue: &'a str, limit: u32, worker: &'a str) -> BoxFut<'a, Result<Vec<RawJob>, crate::JobError>> {
            self.log("fetch");
            Box::pin(async move {
                if self.is_hung("fetch") {
                    return std::future::pending().await;
                }
                let got = self.inner.fetch(queue, limit, worker).await;
                if got.as_ref().is_ok_and(|g| !g.is_empty()) {
                    mek_core::clock::lock(&self.claims).push(tokio::time::Instant::now());
                }
                got
            })
        }
        fn complete(&self, job: &RawJob) -> BoxFut<'_, Result<(), crate::JobError>> {
            self.log("complete");
            if self.is_hung("complete") {
                return Box::pin(std::future::pending());
            }
            self.inner.complete(job)
        }
        fn fail<'a>(&'a self, job: &'a RawJob, error: &'a str, retry_in: Duration) -> BoxFut<'a, Result<(), crate::JobError>> {
            self.log("fail");
            if self.is_hung("fail") {
                return Box::pin(std::future::pending());
            }
            self.inner.fail(job, error, retry_in)
        }
        fn snooze(&self, job: &RawJob, delay: Duration) -> BoxFut<'_, Result<(), crate::JobError>> {
            self.log("snooze");
            if self.is_hung("snooze") {
                return Box::pin(std::future::pending());
            }
            self.inner.snooze(job, delay)
        }
        fn release_worker<'a>(&'a self, worker: &'a str) -> BoxFut<'a, Result<u64, crate::JobError>> {
            self.log("release_worker");
            if self.is_hung("release_worker") {
                return Box::pin(std::future::pending());
            }
            self.inner.release_worker(worker)
        }
        fn rescue(&self, older_than: Duration) -> BoxFut<'_, Result<u64, crate::JobError>> {
            self.log("rescue");
            if self.is_hung("rescue") {
                return Box::pin(std::future::pending());
            }
            self.inner.rescue(older_than)
        }
        fn tick_periodic<'a>(&'a self, name: &'a str, every: Duration) -> BoxFut<'a, Result<bool, crate::JobError>> {
            self.log("tick_periodic");
            if self.is_hung("tick_periodic") {
                return Box::pin(std::future::pending());
            }
            self.inner.tick_periodic(name, every)
        }
        fn clean(&self, older_than: Duration) -> BoxFut<'_, Result<u64, crate::JobError>> {
            self.log("clean");
            if self.is_hung("clean") {
                return Box::pin(std::future::pending());
            }
            self.inner.clean(older_than)
        }
        fn counts(&self) -> BoxFut<'_, Result<crate::Counts, crate::JobError>> {
            self.log("counts");
            if self.is_hung("counts") {
                return Box::pin(std::future::pending());
            }
            self.inner.counts()
        }
        fn next_due<'a>(&'a self, queue: &'a str) -> BoxFut<'a, Result<Option<Duration>, crate::JobError>> {
            self.log("next_due");
            if self.is_hung("next_due") {
                return Box::pin(std::future::pending());
            }
            self.inner.next_due(queue)
        }
        fn periodic_due<'a>(&'a self, name: &'a str) -> BoxFut<'a, Result<Option<Duration>, crate::JobError>> {
            self.log("periodic_due");
            if self.is_hung("periodic_due") {
                return Box::pin(std::future::pending());
            }
            self.inner.periodic_due(name)
        }
        fn wakeups(&self) -> tokio::sync::watch::Receiver<u64> {
            self.inner.wakeups()
        }
        fn wake(&self) {
            self.inner.wake();
        }
        fn listen(&self) -> BoxFut<'_, Result<(), crate::JobError>> {
            self.log("listen");
            if self.is_hung("listen") {
                return Box::pin(std::future::pending());
            }
            self.listening.store(true, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(())))
        }
        fn unlisten(&self) {
            self.log("unlisten");
            self.listening.store(false, Ordering::SeqCst);
        }
    }

    struct Running {
        store: Arc<Recorder>,
        client: Client,
        started: tokio::time::Instant,
        ran: tokio::sync::mpsc::UnboundedReceiver<(String, tokio::time::Instant)>,
        registry: prometheus_client::registry::Registry,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        run: tokio::task::JoinHandle<()>,
    }

    impl Running {
        /// A runner on a recording store, under paused time, with a `ping` worker that reports
        /// each message it runs, a periodic job when `every` is given, and a ping due `delayed`
        /// from now queued before it starts.
        async fn new(every: Option<Duration>, delayed: Option<Duration>) -> Running {
            Running::with(every, delayed, None, &[]).await
        }

        /// As [`Running::new`], with the runner's clock `skew` ahead (`true`) or behind of the
        /// store's, and the calls in `hung` never returning.
        async fn with(
            every: Option<Duration>,
            delayed: Option<Duration>,
            skew: Option<(Duration, bool)>,
            hung: &[&'static str],
        ) -> Running {
            let base = TokioClock(tokio::time::Instant::now());
            let clock: SharedClock = Arc::new(TokioClock(base.0));
            let runner_clock: SharedClock = match skew {
                Some((by, ahead)) => Arc::new(Skewed { base, by, ahead }),
                None => clock.clone(),
            };
            let store = Recorder::new(clock.clone(), hung);
            let mut registry = prometheus_client::registry::Registry::with_prefix("mek");
            let metrics = JobMetrics::register(&mut registry);
            let client = Client::new(store.clone(), clock.clone()).with_metrics(metrics.clone());
            if let Some(d) = delayed {
                let opts = crate::InsertOpts { scheduled_at: Some(UNIX_EPOCH + clock.unix() + d), ..PingArgs::opts() };
                client.insert_with(&PingArgs { message: "later".into() }, opts).await.expect("insert").expect("new job");
            }
            let started = tokio::time::Instant::now();
            let (tx, ran) = tokio::sync::mpsc::unbounded_channel();
            let mut runner = Runner::new(store.clone(), runner_clock, RunnerConfig::default()).metrics(metrics).worker(Worker::new(
                move |args: PingArgs| {
                    let _ = tx.send((args.message, tokio::time::Instant::now()));
                    async { Ok(()) }
                },
            ));
            if let Some(every) = every {
                runner = runner.periodic(Periodic::new("tick", every, || PingArgs { message: "tick".into() }));
            }
            let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
            let run = tokio::spawn(runner.run(async {
                let _ = stop_rx.await;
            }));
            Running { store, client, started, ran, registry, stop: Some(stop), run }
        }

        fn metric(&self, name: &str) -> String {
            let mut out = String::new();
            prometheus_client::encoding::text::encode(&mut out, &self.registry).expect("encode");
            out.lines().find(|l| l.starts_with(name)).unwrap_or_default().to_owned()
        }

        /// Stops the runner, which has to finish within a second.
        async fn stop(mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            tokio::time::timeout(Duration::from_secs(1), self.run).await.expect("stops within a second").expect("joins");
        }
    }

    /// Idle, the runner asks the store nothing, maintenance included, for hours; and stops
    /// straight away when told to.
    #[tokio::test(start_paused = true)]
    async fn an_idle_runner_asks_nothing_and_stops_at_once() {
        let r = Running::new(None, None).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let at_start = r.store.since(r.started);
        assert!(
            ["rescue", "clean", "counts", "fetch", "next_due"].iter().all(|c| at_start.contains(c)),
            "it looks once at start, for what an earlier process left: {at_start:?}"
        );
        let idle = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_hours(10)).await;
        assert_eq!(r.store.since(idle), Vec::<&str>::new(), "ten idle hours, not one call");
        assert_eq!(r.store.count("listen"), 0, "never listened: nothing was ever busy");
        assert_eq!(r.metric("mek_jobs_busy"), "mek_jobs_busy 0");
        r.stop().await;
    }

    /// A job added in this process wakes the idle runner in memory: it starts within a second,
    /// LISTEN is held only while it runs, and afterwards the runner is as quiet as before.
    #[tokio::test(start_paused = true)]
    async fn a_job_added_in_process_starts_within_a_second_and_the_runner_sleeps_again() {
        let mut r = Running::new(None, None).await;
        tokio::time::sleep(Duration::from_hours(5)).await;
        let sent = tokio::time::Instant::now();
        r.client.insert(&PingArgs { message: "wake".into() }).await.expect("insert").expect("new job");
        let (message, at) = tokio::time::timeout(Duration::from_secs(1), r.ran.recv()).await.expect("ran within a second").expect("ran");
        assert_eq!(message, "wake");
        assert!(at.duration_since(sent) < Duration::from_secs(1), "{:?}", at.duration_since(sent));

        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!((r.store.count("listen"), r.store.count("unlisten")), (1, 1), "listened while busy, released on drain");
        assert!(!r.store.listening(), "no connection held once drained");
        assert_eq!(r.metric("mek_jobs_busy"), "mek_jobs_busy 0");
        assert!(r.metric("mek_jobs_depth{state=\"completed\"}").ends_with(" 1"), "counted once drained: {}", r.metric("mek_jobs_depth"));
        let idle = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_hours(5)).await;
        assert_eq!(r.store.since(idle), Vec::<&str>::new(), "idle again: no calls");
        r.stop().await;
    }

    /// A job scheduled an hour out is claimed once, when it is due, with nothing asked in between.
    #[tokio::test(start_paused = true)]
    async fn a_delayed_job_is_claimed_once_at_its_due_time() {
        let hour = Duration::from_hours(1);
        let mut r = Running::new(None, Some(hour)).await;
        let start = r.started;
        let (message, at) = tokio::time::timeout(2 * hour, r.ran.recv()).await.expect("ran").expect("ran");
        assert_eq!((message.as_str(), at.duration_since(start)), ("later", hour), "run when due, not before or after");
        let claims = mek_core::clock::lock(&r.store.claims).clone();
        assert_eq!(claims.iter().map(|t| t.duration_since(start)).collect::<Vec<_>>(), vec![hour], "one claim");
        let fetches: Vec<_> = r.store.times("fetch").into_iter().map(|t| t.duration_since(start)).collect();
        assert!(fetches.iter().all(|t| t.is_zero() || *t >= hour), "nothing asked while it waited: {fetches:?}");
        assert_eq!(fetches.iter().filter(|t| t.is_zero()).count(), 1, "one look at start");
        r.stop().await;
    }

    /// A periodic job sleeps until each tick: one query a tick, none between.
    #[tokio::test(start_paused = true)]
    async fn periodic_ticks_sleep_until_due() {
        let hour = Duration::from_hours(1);
        let mut r = Running::new(Some(hour), None).await;
        let start = r.started;
        tokio::time::sleep(3 * hour + Duration::from_mins(30)).await;
        let ticks: Vec<_> = r.store.times("tick_periodic").into_iter().map(|t| t.duration_since(start)).collect();
        assert_eq!(ticks, vec![Duration::ZERO, hour, 2 * hour, 3 * hour], "one tick an hour, on the hour");
        assert_eq!(r.store.count("periodic_due"), 0, "this process won every tick");
        let calls = mek_core::clock::lock(&r.store.calls).clone();
        for (call, at) in calls {
            let since = at.duration_since(start);
            assert!(ticks.iter().any(|t| since >= *t && since < *t + Duration::from_secs(2)), "{call} at {since:?}, between ticks");
        }
        let mut ran = 0;
        while r.ran.try_recv().is_ok() {
            ran += 1;
        }
        assert_eq!(ran, 4, "each tick ran its job");
        r.stop().await;
    }

    /// A runner whose clock is hours off from the store's still costs one query a tick: the store
    /// sets the next tick by its own clock, so the tick is never found early (a second
    /// `periodic_due` query) or late (a stretched period).
    /// Only the "ahead" half tells this from the old code (the runner stored its own clock's
    /// time): a lone runner behind is never found early by itself, so that half passes either way.
    /// The harm of a lagging clock is another runner finding the tick due early:
    /// `a_lagging_runner_does_not_make_another_tick_early` covers it.
    #[tokio::test(start_paused = true)]
    async fn periodic_ticks_cost_one_query_under_clock_skew() {
        let hour = Duration::from_hours(1);
        for ahead in [true, false] {
            let skew = Some((Duration::from_hours(2) + Duration::from_secs(7), ahead));
            let mut r = Running::with(Some(hour), None, skew, &[]).await;
            let start = r.started;
            tokio::time::sleep(3 * hour + Duration::from_mins(30)).await;
            let ticks: Vec<_> = r.store.times("tick_periodic").into_iter().map(|t| t.duration_since(start)).collect();
            assert_eq!(ticks, vec![Duration::ZERO, hour, 2 * hour, 3 * hour], "runner clock ahead: {ahead}");
            assert_eq!(r.store.count("periodic_due"), 0, "no second query to find the tick (ahead: {ahead})");
            let mut ran = 0;
            while r.ran.try_recv().is_ok() {
                ran += 1;
            }
            assert_eq!(ran, 4, "each tick ran its job (ahead: {ahead})");
            r.stop().await;
        }
    }

    /// Shutdown doesn't wait for a `listen` that never returns (a dead database host).
    #[tokio::test(start_paused = true)]
    async fn shutdown_does_not_wait_for_a_stuck_listen() {
        let mut r = Running::with(None, None, None, &["listen"]).await;
        r.client.insert(&PingArgs { message: "work".into() }).await.expect("insert").expect("new job");
        let (message, _) = tokio::time::timeout(Duration::from_secs(1), r.ran.recv()).await.expect("ran").expect("ran");
        assert_eq!(message, "work", "jobs run while the listen is stuck");
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(r.store.count("listen"), 1, "it is stuck in the listen");
        let stopped = tokio::time::Instant::now();
        let store = r.store.clone();
        r.stop().await;
        assert!(stopped.elapsed() < Duration::from_secs(1), "stopped in {:?}", stopped.elapsed());
        assert_eq!(store.count("unlisten"), 1, "and let go of it");
    }

    /// Two runners on one store, one with a clock two hours behind: the store sets each tick by
    /// its own clock, so the lagging runner doesn't make the other find a tick due early and run
    /// the job twice. (Before the store set the tick, the lagging runner stored a time already
    /// past by the store's clock, and the other runner won it again straight away.)
    #[tokio::test(start_paused = true)]
    async fn a_lagging_runner_does_not_make_another_tick_early() {
        let hour = Duration::from_hours(1);
        let base = TokioClock(tokio::time::Instant::now());
        let clock: SharedClock = Arc::new(TokioClock(base.0));
        let store = Recorder::new(clock.clone(), &[]);
        let (tx, mut ran) = tokio::sync::mpsc::unbounded_channel::<String>();
        let mut stops = Vec::new();
        let mut runs = Vec::new();
        for (name, runner_clock) in
            [("on-time", clock.clone()), ("lagging", Arc::new(Skewed { base, by: Duration::from_hours(2), ahead: false }) as SharedClock)]
        {
            let tx = tx.clone();
            // A message of its own, so the job's dedup can't hide a second run.
            let runner = Runner::new(store.clone(), runner_clock, RunnerConfig::default())
                .worker(Worker::new(move |args: PingArgs| {
                    let _ = tx.send(args.message);
                    async { Ok(()) }
                }))
                .periodic(Periodic::new("tick", hour, move || PingArgs { message: name.into() }));
            let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
            runs.push(tokio::spawn(runner.run(async {
                let _ = stop_rx.await;
            })));
            stops.push(stop);
        }
        tokio::time::sleep(3 * hour + Duration::from_mins(30)).await;
        let mut ran_count = 0;
        while ran.try_recv().is_ok() {
            ran_count += 1;
        }
        assert_eq!(ran_count, 4, "one run an hour for 3.5 hours (at 0, 1, 2 and 3 h), whichever runner won");
        for stop in stops {
            let _ = stop.send(());
        }
        for run in runs {
            tokio::time::timeout(Duration::from_secs(1), run).await.expect("stops within a second").expect("joins");
        }
    }

    /// Shutdown ends within a second while the store hangs on `call`, whichever part of the runner
    /// is waiting on it: boot (`rescue`), the first look (`fetch`) and a periodic tick.
    #[tokio::test(start_paused = true)]
    async fn shutdown_does_not_wait_for_a_hung_store_call() {
        for (call, every) in [("rescue", None), ("fetch", None), ("tick_periodic", Some(Duration::from_hours(1)))] {
            let r = Running::with(every, None, None, &[call]).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(r.store.count(call), 1, "it is stuck in {call}");
            r.stop().await;
        }
    }

    /// A runner busy with a job whose `rescue` hangs: it is waiting in `housekeep` inside the busy
    /// spell, and shutdown ends within the grace period plus [`RELEASE_TIMEOUT`], even when
    /// putting the cancelled job back (`snooze`) hangs too.
    #[tokio::test(start_paused = true)]
    async fn shutdown_with_a_hung_housekeep_and_release_ends_within_its_deadline() {
        for release_hangs in [false, true] {
            let clock: SharedClock = Arc::new(TokioClock(tokio::time::Instant::now()));
            let store = Recorder::new(clock.clone(), &[]);
            let client = Client::new(store.clone(), clock.clone());
            let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
            let cfg = RunnerConfig { shutdown_grace: Duration::from_secs(20), ..RunnerConfig::default() };
            let runner = Runner::new(store.clone(), clock, cfg.clone()).worker(Worker::new(move |PingArgs { .. }| {
                let _ = started_tx.send(());
                std::future::pending::<Result<(), String>>()
            }));
            let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
            let run = tokio::spawn(runner.run(async {
                let _ = stop_rx.await;
            }));
            client.insert(&PingArgs { message: "slow".into() }).await.expect("insert").expect("new job");
            started_rx.recv().await.expect("the job starts");
            // Past the first busy-spell housekeep, then hung in the next.
            tokio::time::sleep(cfg.poll_interval + Duration::from_millis(500)).await;
            store.hang("rescue");
            if release_hangs {
                store.hang("snooze");
                store.hang("release_worker");
            }
            tokio::time::sleep(cfg.poll_interval * 2).await;
            let stopped = tokio::time::Instant::now();
            let _ = stop.send(());
            tokio::time::timeout(Duration::from_secs(1) + cfg.shutdown_grace + RELEASE_TIMEOUT, run)
                .await
                .expect("stops within grace plus release timeout")
                .expect("joins");
            let took = stopped.elapsed();
            assert!(took >= cfg.shutdown_grace, "the job got its grace: {took:?}");
            assert!(
                took <= cfg.shutdown_grace + RELEASE_TIMEOUT + Duration::from_millis(100),
                "release hung: {release_hangs}, took {took:?}"
            );
            assert_eq!(store.count("snooze"), 1, "it tried to put the job back");
            assert_eq!(client.counts().await.expect("counts").available, u64::from(!release_hangs), "put back unless the store hung");
        }
    }

    /// A job another worker holds is left alone at boot until it is `rescue_after` old, however
    /// recently it started: with nodes running side by side, `attempted_by` can't tell a crashed
    /// process from a live one (docs/hosting.md, "crash rescue").
    #[tokio::test(start_paused = true)]
    async fn boot_leaves_another_workers_recent_job_running() {
        let clock: SharedClock = Arc::new(TokioClock(tokio::time::Instant::now()));
        let store: Arc<dyn Store> = Arc::new(MemStore::new(clock.clone()));
        let client = Client::new(store.clone(), clock.clone());
        client.insert(&PingArgs { message: "held".into() }).await.expect("insert").expect("new job");
        let held = store.fetch("default", 1, "another-process").await.expect("fetch").remove(0);
        let cfg = RunnerConfig { worker_id: "this-process".into(), ..RunnerConfig::default() };
        let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let run = tokio::spawn(Runner::new(store.clone(), clock.clone(), cfg.clone()).run(async {
            let _ = stop_rx.await;
        }));
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(client.counts().await.expect("counts").running, 1, "a minute-old job is not rescued at boot");
        let _ = stop.send(());
        run.await.expect("joins");

        tokio::time::sleep(cfg.rescue_after).await;
        assert_eq!(store.rescue(cfg.rescue_after).await, Ok(1), "past rescue_after it is");
        assert_eq!(held.id, store.fetch("default", 1, "this-process").await.expect("fetch").remove(0).id);
    }
}
