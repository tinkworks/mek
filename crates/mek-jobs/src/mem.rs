//! In-memory [`Store`]: same state machine as Postgres, with time from a `Clock` so tests drive
//! retries, scheduling, uniqueness windows, periodic ticks and rescue without sleeping.

use crate::{Counts, JobError, JobId, NEVER, NewJob, RawJob, Store};
use mek_core::cache::BoxFut;
use mek_core::clock::{SharedClock, lock};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Available,
    Running,
    Completed,
    Discarded,
}

#[derive(Clone, Debug)]
struct Row {
    job: NewJob,
    state: State,
    attempt: i32,
    scheduled_at: SystemTime,
    attempted_at: Option<SystemTime>,
    attempted_by: Option<String>,
    finalized_at: Option<SystemTime>,
    errors: Vec<String>,
}

#[derive(Default)]
struct Inner {
    next_id: JobId,
    rows: BTreeMap<JobId, Row>,
    periodic: HashMap<String, SystemTime>,
}

/// `now + d`, with `d` clamped to [`NEVER`] so it can't overflow `SystemTime`.
fn after(now: SystemTime, d: Duration) -> SystemTime {
    let d = d.min(NEVER);
    // A clock within NEVER of SystemTime's end is not one a job store runs under.
    now.checked_add(d).unwrap_or(now)
}

pub struct MemStore {
    clock: SharedClock,
    inner: Mutex<Inner>,
    wake: tokio::sync::watch::Sender<u64>,
}

impl MemStore {
    pub fn new(clock: SharedClock) -> Self {
        MemStore { clock, inner: Mutex::default(), wake: tokio::sync::watch::channel(0).0 }
    }

    fn now(&self) -> SystemTime {
        UNIX_EPOCH + self.clock.unix()
    }

    /// Errors recorded for a job (for tests and inspection).
    pub fn errors(&self, id: JobId) -> Vec<String> {
        lock(&self.inner).rows.get(&id).map_or_default(|r| r.errors.clone())
    }

    fn ready<T: Send + 'static>(v: T) -> BoxFut<'static, T> {
        Box::pin(std::future::ready(v))
    }
}

impl Store for MemStore {
    fn insert(&self, job: NewJob) -> BoxFut<'_, Result<Option<JobId>, JobError>> {
        let now = self.now();
        let mut inner = lock(&self.inner);
        if let Some(key) = &job.unique_key
            && inner.rows.values().any(|r| r.job.unique_key.as_ref() == Some(key))
        {
            return Self::ready(Ok(None));
        }
        inner.next_id += 1;
        let id = inner.next_id;
        let scheduled_at = job.scheduled_at.unwrap_or(now);
        inner.rows.insert(
            id,
            Row {
                job,
                state: State::Available,
                attempt: 0,
                scheduled_at,
                attempted_at: None,
                attempted_by: None,
                finalized_at: None,
                errors: Vec::new(),
            },
        );
        drop(inner);
        self.wake.send_modify(|n| *n += 1);
        Self::ready(Ok(Some(id)))
    }

    fn fetch<'a>(&'a self, queue: &'a str, limit: u32, worker: &'a str) -> BoxFut<'a, Result<Vec<RawJob>, JobError>> {
        let now = self.now();
        let mut inner = lock(&self.inner);
        let mut ready: Vec<(i16, SystemTime, JobId)> = inner
            .rows
            .iter()
            .filter(|(_, r)| r.state == State::Available && r.job.queue == queue && r.scheduled_at <= now)
            .map(|(id, r)| (r.job.priority, r.scheduled_at, *id))
            .collect();
        ready.sort();
        let mut out = Vec::new();
        for (_, _, id) in ready.into_iter().take(limit as usize) {
            if let Some(r) = inner.rows.get_mut(&id) {
                r.state = State::Running;
                r.attempt += 1;
                r.attempted_at = Some(now);
                r.attempted_by = Some(worker.to_string());
                out.push(RawJob {
                    id,
                    kind: r.job.kind.clone(),
                    queue: r.job.queue.clone(),
                    args: r.job.args.clone(),
                    attempt: r.attempt,
                    max_attempts: r.job.max_attempts,
                    keep_unique: r.job.keep_unique,
                    waited: now.duration_since(r.scheduled_at).unwrap_or_default(),
                });
            }
        }
        Self::ready(Ok(out))
    }

    fn complete(&self, job: &RawJob) -> BoxFut<'_, Result<(), JobError>> {
        let now = self.now();
        if let Some(r) = lock(&self.inner).rows.get_mut(&job.id).filter(|r| r.state == State::Running) {
            r.state = State::Completed;
            r.finalized_at = Some(now);
            if !r.job.keep_unique {
                r.job.unique_key = None;
            }
        }
        Self::ready(Ok(()))
    }

    fn fail<'a>(&'a self, job: &'a RawJob, error: &'a str, retry_in: Duration) -> BoxFut<'a, Result<(), JobError>> {
        let now = self.now();
        if let Some(r) = lock(&self.inner).rows.get_mut(&job.id).filter(|r| r.state == State::Running) {
            r.errors.push(format!("attempt {}: {error}", r.attempt));
            if r.attempt >= r.job.max_attempts {
                r.state = State::Discarded;
                r.finalized_at = Some(now);
                if !r.job.keep_unique {
                    r.job.unique_key = None;
                }
            } else {
                r.state = State::Available;
                r.scheduled_at = after(now, retry_in);
            }
        }
        Self::ready(Ok(()))
    }

    fn snooze(&self, job: &RawJob, delay: Duration) -> BoxFut<'_, Result<(), JobError>> {
        let now = self.now();
        if let Some(r) = lock(&self.inner).rows.get_mut(&job.id).filter(|r| r.state == State::Running) {
            r.state = State::Available;
            r.attempt -= 1;
            r.scheduled_at = after(now, delay);
        }
        Self::ready(Ok(()))
    }

    fn release_worker<'a>(&'a self, worker: &'a str) -> BoxFut<'a, Result<u64, JobError>> {
        let now = self.now();
        let mut n = 0;
        for r in lock(&self.inner).rows.values_mut() {
            if r.state == State::Running && r.attempted_by.as_deref() == Some(worker) {
                r.state = State::Available;
                r.attempt = (r.attempt - 1).max(0);
                r.scheduled_at = now;
                n += 1;
            }
        }
        if n > 0 {
            self.wake.send_modify(|w| *w += 1);
        }
        Self::ready(Ok(n))
    }

    fn rescue(&self, older_than: Duration) -> BoxFut<'_, Result<u64, JobError>> {
        let now = self.now();
        let mut n = 0;
        for r in lock(&self.inner).rows.values_mut() {
            if r.state == State::Running && r.attempted_at.is_some_and(|t| t + older_than < now) {
                if r.attempt >= r.job.max_attempts {
                    // Its worker died on the last attempt: retrying would run a poison pill forever.
                    r.errors.push(format!("attempt {}: rescued: its worker stopped on the last attempt", r.attempt));
                    r.state = State::Discarded;
                    r.finalized_at = Some(now);
                    if !r.job.keep_unique {
                        r.job.unique_key = None;
                    }
                } else {
                    r.state = State::Available;
                    r.scheduled_at = now;
                }
                n += 1;
            }
        }
        if n > 0 {
            self.wake.send_modify(|w| *w += 1);
        }
        Self::ready(Ok(n))
    }

    fn tick_periodic<'a>(&'a self, name: &'a str, every: Duration) -> BoxFut<'a, Result<bool, JobError>> {
        let now = self.now();
        let next = after(now, every);
        let mut inner = lock(&self.inner);
        let due = inner.periodic.get(name).is_none_or(|at| *at <= now);
        if due {
            inner.periodic.insert(name.to_string(), next);
        }
        Self::ready(Ok(due))
    }

    fn clean(&self, older_than: Duration) -> BoxFut<'_, Result<u64, JobError>> {
        let now = self.now();
        let mut inner = lock(&self.inner);
        let before = inner.rows.len();
        inner.rows.retain(|_, r| r.finalized_at.is_none_or(|t| t + older_than >= now));
        Self::ready(Ok((before - inner.rows.len()) as u64))
    }

    fn counts(&self) -> BoxFut<'_, Result<Counts, JobError>> {
        let mut c = Counts::default();
        for r in lock(&self.inner).rows.values() {
            match r.state {
                State::Available => c.available += 1,
                State::Running => c.running += 1,
                State::Completed => c.completed += 1,
                State::Discarded => c.discarded += 1,
            }
        }
        Self::ready(Ok(c))
    }

    fn next_due<'a>(&'a self, queue: &'a str) -> BoxFut<'a, Result<Option<Duration>, JobError>> {
        let now = self.now();
        let at =
            lock(&self.inner).rows.values().filter(|r| r.state == State::Available && r.job.queue == queue).map(|r| r.scheduled_at).min();
        Self::ready(Ok(at.map(|t| t.duration_since(now).unwrap_or_default())))
    }

    fn periodic_due<'a>(&'a self, name: &'a str) -> BoxFut<'a, Result<Option<Duration>, JobError>> {
        let now = self.now();
        let at = lock(&self.inner).periodic.get(name).copied();
        Self::ready(Ok(at.map(|t| t.duration_since(now).unwrap_or_default())))
    }

    fn wakeups(&self) -> tokio::sync::watch::Receiver<u64> {
        self.wake.subscribe()
    }

    fn wake(&self) {
        self.wake.send_modify(|n| *n += 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InsertOpts, JobArgs, PingArgs, Unique};
    use mek_core::clock::Fake;
    use std::sync::Arc;

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        let mut f = std::pin::pin!(f);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        loop {
            if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Plain(u32);
    impl JobArgs for Plain {
        const KIND: &'static str = "plain";
        fn opts() -> InsertOpts {
            InsertOpts { max_attempts: 2, ..InsertOpts::default() }
        }
    }

    /// Found by the model test: a retry or snooze delay past `SystemTime`'s range panicked.
    #[test]
    fn a_delay_past_the_clock_schedules_never_instead_of_panicking() {
        let (clock, s) = setup();
        let job = |max| NewJob {
            kind: "k".into(),
            queue: "q".into(),
            args: serde_json::Value::Null,
            priority: 0,
            max_attempts: max,
            scheduled_at: None,
            unique_key: None,
            keep_unique: false,
        };
        block_on(s.insert(job(2))).expect("insert");
        block_on(s.insert(job(2))).expect("insert");
        let got = block_on(s.fetch("q", 2, "w")).expect("fetch");
        block_on(s.fail(&got[0], "boom", Duration::MAX)).expect("fail");
        block_on(s.snooze(&got[1], Duration::MAX)).expect("snooze");
        clock.advance(Duration::from_hours(100 * 365 * 24));
        assert!(block_on(s.fetch("q", 2, "w")).expect("fetch").is_empty(), "never due");
        assert_eq!(block_on(s.counts()).expect("counts").available, 2);
    }

    fn setup() -> (Fake, MemStore) {
        let clock = Fake::default();
        let store = MemStore::new(Arc::new(clock.clone()));
        (clock, store)
    }

    fn now(c: &Fake) -> SystemTime {
        UNIX_EPOCH + mek_core::clock::Clock::unix(c)
    }

    #[test]
    fn retries_with_backoff_then_discards() {
        let (clock, s) = setup();
        let id = block_on(s.insert(NewJob::from_args(&Plain(1), now(&clock)).expect("job"))).expect("insert").expect("id");
        let job = block_on(s.fetch("default", 10, "w")).expect("fetch").remove(0);
        assert_eq!((job.id, job.attempt), (id, 1));
        block_on(s.fail(&job, "boom", Duration::from_secs(10))).expect("fail");
        assert!(block_on(s.fetch("default", 10, "w")).expect("fetch").is_empty(), "not before the backoff");
        clock.advance(Duration::from_secs(10));
        let job = block_on(s.fetch("default", 10, "w")).expect("fetch").remove(0);
        assert_eq!(job.attempt, 2);
        block_on(s.fail(&job, "boom again", Duration::from_secs(10))).expect("fail");
        assert_eq!(block_on(s.counts()).expect("counts").discarded, 1, "attempts used up");
        assert_eq!(s.errors(id).len(), 2);
    }

    #[test]
    fn scheduled_priority_snooze_and_rescue() {
        let (clock, s) = setup();
        let later = now(&clock) + Duration::from_secs(60);
        let opts = InsertOpts { scheduled_at: Some(later), ..InsertOpts::default() };
        block_on(s.insert(NewJob::with_opts(&Plain(1), opts, now(&clock)).expect("job"))).expect("insert");
        let urgent = InsertOpts { priority: 0, ..InsertOpts::default() };
        block_on(s.insert(NewJob::with_opts(&Plain(2), InsertOpts::default(), now(&clock)).expect("job"))).expect("insert");
        block_on(s.insert(NewJob::with_opts(&Plain(3), urgent, now(&clock)).expect("job"))).expect("insert");
        let got: Vec<_> = block_on(s.fetch("default", 10, "w")).expect("fetch").iter().map(|j| j.args.clone()).collect();
        assert_eq!(got, vec![serde_json::json!(3), serde_json::json!(2)], "priority first; scheduled job not yet");

        let (clock2, s2) = setup();
        block_on(s2.insert(NewJob::from_args(&Plain(9), now(&clock2)).expect("job"))).expect("insert");
        let job = block_on(s2.fetch("default", 1, "w")).expect("fetch").remove(0);
        block_on(s2.snooze(&job, Duration::from_secs(5))).expect("snooze");
        clock2.advance(Duration::from_secs(5));
        let job = block_on(s2.fetch("default", 1, "w")).expect("fetch").remove(0);
        assert_eq!(job.attempt, 1, "snooze doesn't consume an attempt");
        clock2.advance(Duration::from_secs(301));
        assert_eq!(block_on(s2.rescue(Duration::from_secs(300))), Ok(1));
        assert_eq!(block_on(s2.fetch("default", 1, "w")).expect("fetch").len(), 1);
    }

    #[test]
    fn uniqueness_periodic_and_clean() {
        let (clock, s) = setup();
        let ping = PingArgs { message: "hi".into() };
        let first = block_on(s.insert(NewJob::from_args(&ping, now(&clock)).expect("job"))).expect("insert");
        assert!(first.is_some());
        assert_eq!(block_on(s.insert(NewJob::from_args(&ping, now(&clock)).expect("job"))), Ok(None), "deduped");
        let job = block_on(s.fetch("default", 1, "w")).expect("fetch").remove(0);
        block_on(s.complete(&job)).expect("complete");
        assert_eq!(block_on(s.insert(NewJob::from_args(&ping, now(&clock)).expect("job"))), Ok(None), "period key kept");

        let by_args = InsertOpts { unique: Unique::ByArgs, ..InsertOpts::default() };
        let a = block_on(s.insert(NewJob::with_opts(&Plain(5), by_args.clone(), now(&clock)).expect("job"))).expect("insert");
        assert!(a.is_some());
        assert_eq!(block_on(s.insert(NewJob::with_opts(&Plain(5), by_args.clone(), now(&clock)).expect("job"))), Ok(None));
        let job = block_on(s.fetch("default", 1, "w")).expect("fetch").remove(0);
        block_on(s.complete(&job)).expect("complete");
        assert!(
            block_on(s.insert(NewJob::with_opts(&Plain(5), by_args, now(&clock)).expect("job"))).expect("insert").is_some(),
            "args-only key released on finish"
        );

        let every = Duration::from_secs(60);
        assert_eq!(block_on(s.tick_periodic("p", every)), Ok(true), "first tick runs");
        assert_eq!(block_on(s.tick_periodic("p", every)), Ok(false));
        clock.advance(every);
        assert_eq!(block_on(s.tick_periodic("p", every)), Ok(true));

        clock.advance(Duration::from_secs(3600));
        assert_eq!(block_on(s.clean(Duration::from_secs(600))), Ok(2));
    }
}

/// Model test (tear, fake clock): random action sequences against a small reference of each
/// job's state. Postgres implements the same contract (conformance.rs), so what this pins down
/// holds there too. Replay a failure with the `PBT_REPLAY` token it prints.
#[cfg(test)]
mod model {
    use super::*;
    use mek_core::clock::{Clock as _, Fake};
    use std::sync::Arc;
    use tear_pbt::prelude::*;

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        let mut f = std::pin::pin!(f);
        match f.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())) {
            std::task::Poll::Ready(v) => v,
            std::task::Poll::Pending => panic!("MemStore futures are ready at once"),
        }
    }

    #[derive(Clone, Debug)]
    enum Act {
        Insert {
            key: Option<u8>,
            max: i32,
            delay_s: u64,
        },
        Fetch(u32),
        /// Outcomes for the n-th held job (mod the number held).
        Complete(usize),
        Fail(usize, Duration),
        Snooze(usize, Duration),
        Rescue(u64),
        Clean(u64),
        AdvanceS(u64),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum S {
        Available,
        Running,
        Completed,
        Discarded,
    }

    /// The reference: what each job should be, in the store's own time.
    struct Job {
        state: S,
        attempt: i32,
        max: i32,
        key: Option<u8>,
        scheduled: SystemTime,
        attempted: Option<SystemTime>,
        finalized: Option<SystemTime>,
    }

    fn delay() -> tear_pbt::gens::Gen<Duration> {
        gens::frequency([
            (4, gens::u64_range(0..=10).map(Duration::from_secs)),
            // Far past any clock: a handler that snoozes "forever", a misconfigured backoff.
            (1, gens::constant(Duration::MAX)),
            (1, gens::u64_range(0..=u64::MAX).map(Duration::from_secs)),
        ])
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one model: the reference's step for each action, side by side")]
    fn mem_store_matches_the_reference() {
        let act = gens::frequency([
            (
                3,
                gens::tuple((
                    gens::one_of(vec![gens::constant(None), gens::u32_range(0..=2).map(|k| Some(u8::try_from(k).expect("0..=2")))]),
                    gens::u32_range(1..=3),
                    gens::u64_range(0..=3),
                ))
                .map(|(key, max, delay_s)| Act::Insert { key, max: i32::try_from(max).expect("1..=3"), delay_s }),
            ),
            (3, gens::u32_range(0..=3).map(Act::Fetch)),
            (2, gens::usize_range(0..=4).map(Act::Complete)),
            (2, gens::tuple((gens::usize_range(0..=4), delay())).map(|(i, d)| Act::Fail(i, d))),
            (1, gens::tuple((gens::usize_range(0..=4), delay())).map(|(i, d)| Act::Snooze(i, d))),
            (1, gens::u64_range(0..=6).map(Act::Rescue)),
            (1, gens::u64_range(0..=6).map(Act::Clean)),
            (3, gens::u64_range(0..=4).map(Act::AdvanceS)),
        ]);
        property(gens::vec(act, 0..=40), |_cx, acts: Vec<Act>| {
            let clock = Fake::default();
            let store = MemStore::new(Arc::new(clock.clone()));
            let now = || UNIX_EPOCH + clock.unix();
            let mut jobs: BTreeMap<JobId, Job> = BTreeMap::new();
            let mut held: Vec<RawJob> = Vec::new();
            for act in &acts {
                match act.clone() {
                    Act::Insert { key, max, delay_s } => {
                        let at = now() + Duration::from_secs(delay_s);
                        let new = NewJob {
                            kind: "k".into(),
                            queue: "q".into(),
                            args: serde_json::Value::Null,
                            priority: 0,
                            max_attempts: max,
                            scheduled_at: Some(at),
                            unique_key: key.map(|k| vec![k]),
                            keep_unique: false,
                        };
                        let taken = key.is_some() && jobs.values().any(|j| j.key == key);
                        let got = block_on(store.insert(new)).expect("insert");
                        prop_assert_eq!(got.is_none(), taken, "{act:?}: a live job with that key refuses the insert");
                        if let Some(id) = got {
                            jobs.insert(
                                id,
                                Job { state: S::Available, attempt: 0, max, key, scheduled: at, attempted: None, finalized: None },
                            );
                        }
                    }
                    Act::Fetch(limit) => {
                        let t = now();
                        let mut due: Vec<(SystemTime, JobId)> = jobs
                            .iter()
                            .filter(|(_, j)| j.state == S::Available && j.scheduled <= t)
                            .map(|(id, j)| (j.scheduled, *id))
                            .collect();
                        due.sort();
                        let want: Vec<JobId> = due.iter().take(limit as usize).map(|(_, id)| *id).collect();
                        let got = block_on(store.fetch("q", limit, "w")).expect("fetch");
                        prop_assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), want, "{act:?}: due jobs, oldest first");
                        for r in got {
                            let j = jobs.get_mut(&r.id).expect("known job");
                            j.state = S::Running;
                            j.attempt += 1;
                            j.attempted = Some(t);
                            prop_assert_eq!(r.attempt, j.attempt);
                            prop_assert!(r.attempt <= r.max_attempts, "{r:?} past its attempts");
                            held.push(r);
                        }
                    }
                    Act::Complete(i) | Act::Fail(i, _) | Act::Snooze(i, _) if !held.is_empty() => {
                        let r = held.remove(i % held.len());
                        let j = jobs.get_mut(&r.id).expect("held jobs are live");
                        let t = now();
                        match act {
                            Act::Complete(_) => {
                                block_on(store.complete(&r)).expect("complete");
                                (j.state, j.finalized) = (S::Completed, Some(t));
                                j.key = None;
                            }
                            Act::Fail(_, retry) => {
                                block_on(store.fail(&r, "boom", *retry)).expect("fail");
                                if j.attempt >= j.max {
                                    (j.state, j.finalized) = (S::Discarded, Some(t));
                                    j.key = None;
                                } else {
                                    j.state = S::Available;
                                    j.scheduled = after(t, *retry);
                                }
                            }
                            Act::Snooze(_, delay) => {
                                block_on(store.snooze(&r, *delay)).expect("snooze");
                                j.state = S::Available;
                                j.attempt -= 1;
                                j.scheduled = after(t, *delay);
                            }
                            _ => unreachable!(),
                        }
                    }
                    Act::Complete(_) | Act::Fail(..) | Act::Snooze(..) => {}
                    Act::Rescue(s) => {
                        let t = now();
                        let older = Duration::from_secs(s);
                        let stuck: Vec<JobId> = jobs
                            .iter()
                            .filter(|(_, j)| j.state == S::Running && j.attempted.is_some_and(|a| a + older < t))
                            .map(|(id, _)| *id)
                            .collect();
                        let n = block_on(store.rescue(older)).expect("rescue");
                        prop_assert_eq!(n, stuck.len() as u64, "{act:?}");
                        for id in &stuck {
                            let j = jobs.get_mut(id).expect("stuck job");
                            if j.attempt >= j.max {
                                (j.state, j.finalized, j.key) = (S::Discarded, Some(t), None);
                            } else {
                                (j.state, j.scheduled) = (S::Available, t);
                            }
                        }
                        // Their workers' handles are stale now.
                        held.retain(|r| !stuck.contains(&r.id));
                    }
                    Act::Clean(s) => {
                        let t = now();
                        let older = Duration::from_secs(s);
                        let before = jobs.len();
                        jobs.retain(|_, j| j.finalized.is_none_or(|f| f + older >= t));
                        let n = block_on(store.clean(older)).expect("clean");
                        prop_assert_eq!(n, (before - jobs.len()) as u64, "{act:?}");
                    }
                    Act::AdvanceS(s) => clock.advance(Duration::from_secs(s)),
                }
                let c = block_on(store.counts()).expect("counts");
                let count = |s: S| jobs.values().filter(|j| j.state == s).count() as u64;
                prop_assert_eq!(
                    (c.available, c.running, c.completed, c.discarded),
                    (count(S::Available), count(S::Running), count(S::Completed), count(S::Discarded)),
                    "after {act:?}"
                );
                prop_assert_eq!(c.running, held.len() as u64, "every running job has exactly one live handle");
            }
        })
        .check();
    }
}
