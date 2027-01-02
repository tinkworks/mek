//! When mek sweeps the machines nobody waits for (docs/design.md, "The sweep"; the sweep itself is
//! [`mek_machines::sweep()`]): once at its start, after it has taken over the runs an earlier start left open, and again
//! when one of those runs ends for which a booking was left. A booking that can't be told yet, as its machine may still be
//! on its way, is looked at again when the next run of any kind ends after that time; what a failed sweep or a start with no
//! clear answer left, when the next run ends; what a job's own end left, as it says so ([`Machines::left`]), since its run
//! can be over by then. And at once when a run ends that nobody waits for, such as one a newer push supersedes: its jobs
//! may still be on machines ([`Sweeping::nobody_waits`]). Never on a timer.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use mek_core::clock::lock;
use mek_core::retry::{Executor, Sleeper, Verdict};
use mek_machines::{RunState, Swept};
use mek_runs::{JobId, RunId, Store};

use crate::machines::Machines;
use crate::stages::Apart;

/// What the sweeps wait for.
#[derive(Default)]
pub(crate) struct Sweeping {
    seen: std::sync::Mutex<Seen>,
    due: tokio::sync::Notify,
}

#[derive(Default)]
struct Seen {
    /// The last sweep is over, and `waited` is what it left.
    swept: bool,
    /// The open runs for which it left a booking.
    waited: BTreeSet<RunId>,
    /// The runs that ended while it went on: it may have read them as open.
    ended: BTreeSet<RunId>,
    /// A run that nobody waits for ended while it went on.
    again: bool,
    /// From when on a sweep can tell more ([`Swept::later`]), since the Unix epoch.
    later: Option<Duration>,
}

impl Sweeping {
    /// Run `run` is over, or this look at it is, at `now` since the Unix epoch: what its bookings kept may be nobody's.
    /// `unsettled` is [`Machines::unsettled`].
    pub(crate) fn ended(&self, run: RunId, now: Duration, unsettled: bool) {
        let mut seen = lock(&self.seen);
        if !seen.swept {
            seen.ended.insert(run);
        } else if seen.waited.remove(&run) || unsettled || seen.later.is_some_and(|later| later <= now) {
            self.due.notify_one();
        }
    }

    /// A run was ended in the middle: the sweep tells its jobs' machines to stop.
    pub(crate) fn nobody_waits(&self) {
        let mut seen = lock(&self.seen);
        if seen.swept {
            self.due.notify_one();
        } else {
            seen.again = true;
        }
    }

    /// Sweeps now, and after each [`Sweeping::ended`] that may leave more to do. Never returns.
    pub(crate) async fn run<S: Sleeper>(&self, machines: Option<&dyn Machines>, runs: &dyn Store, retry: &Executor<S>, apart: &Apart) {
        let Some(machines) = machines else {
            // Nothing will ever be swept, so nothing is remembered either.
            *lock(&self.seen) = Seen { swept: true, ..Seen::default() };
            return std::future::pending().await;
        };
        loop {
            let (waited, later) = apart.run("sweep", sweep(machines, runs, retry)).await;
            let again = {
                let mut seen = lock(&self.seen);
                let ended = std::mem::take(&mut seen.ended);
                let again = std::mem::take(&mut seen.again)
                    || waited.iter().any(|run| ended.contains(run))
                    || (machines.unsettled() && !ended.is_empty());
                (seen.waited, seen.later) = (waited, later);
                seen.waited.retain(|run| !ended.contains(run));
                seen.swept = !again;
                again
            };
            if !again {
                tokio::select! {
                    () = self.due.notified() => {}
                    () = machines.left() => {}
                }
                lock(&self.seen).swept = false;
            }
        }
    }
}

/// One sweep, tried again a few times when a call failed. Gives the open runs for which it left a booking,
/// and [`Swept::later`].
async fn sweep<S: Sleeper>(machines: &dyn Machines, runs: &dyn Store, retry: &Executor<S>) -> (BTreeSet<RunId>, Option<Duration>) {
    // Of the last try that got to its end.
    let waited = std::sync::Mutex::new((BTreeSet::new(), None));
    let tried = retry
        .run(
            |_| async {
                let swept = machines.sweep(Box::new(|jobs| Box::pin(states(runs, jobs)))).await.map_err(|e| e.to_string())?;
                log(&swept);
                let failed = swept.failed.first().map(|(id, why)| format!("{id}: {why}"));
                *lock(&waited) = (swept.runs, swept.later);
                failed.map_or(Ok(()), Err)
            },
            |_: &String| Verdict::Retry,
        )
        .await;
    if let Err(error) = tried {
        tracing::warn!(error, "couldn't finish the sweep of machines nobody waits for; the next start tries again");
    }
    waited.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The run of each job, by the name a booking has for it: a job's number, or something else for what is no run's.
async fn states(runs: &dyn Store, jobs: Vec<String>) -> Result<BTreeMap<String, RunState>, String> {
    let ids: Vec<JobId> = jobs.iter().filter_map(|job| job.parse().ok()).collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let found = runs.runs_of(&ids).await.map_err(|e| e.to_string())?;
    let at = |ms: i64| u64::try_from(ms).ok().map(Duration::from_millis);
    let state = |of: mek_runs::RunOf| match (of.open, of.main) {
        (true, _) => RunState::Open(of.run),
        (false, false) => RunState::Ended(of.ended_ms.and_then(at)),
        (false, true) => RunState::EndedMain(of.ended_ms.and_then(at)),
    };
    Ok(found.into_iter().map(|(id, of)| (id.to_string(), state(of))).collect())
}

fn log(swept: &Swept) {
    for (machine, booking) in &swept.stopped {
        tracing::info!(%machine, booking, "stopped a machine nobody waits for");
    }
    for (booking, cost) in &swept.closed {
        tracing::info!(booking, %cost, "closed the booking of a job nobody waits for");
    }
    for (what, why) in &swept.unsure {
        tracing::info!(booking = what, why, "left a machine or a booking as it is");
    }
    for (what, error) in &swept.failed {
        tracing::warn!(booking = what, error, "couldn't end a machine nobody waits for");
    }
    let (stopped, closed, left) = (swept.stopped.len(), swept.closed.len(), swept.unsure.len());
    tracing::info!(stopped, closed, kept = swept.kept, left, foreign = swept.foreign, "swept the machines nobody waits for");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machines::{Running, RunsOf};
    use futures_util::FutureExt as _;
    use mek_core::cache::BoxFut;

    /// Counts its sweeps; each leaves a booking that can be told from second 900 on.
    #[derive(Default)]
    struct Counted(std::sync::atomic::AtomicU32, tokio::sync::Notify);

    impl Machines for Counted {
        fn run(
            &self,
            _: String,
            _: Option<mek_machines::provider::Pool>,
            _: String,
            _: mek_machines::Size,
            _: mek_machines::job::Spec,
        ) -> Running {
            Box::pin(async { Err("not asked".to_owned()) })
        }

        fn sweep<'a>(&'a self, _runs: RunsOf<'a>) -> BoxFut<'a, Result<Swept, mek_machines::SweepError>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async { Ok(Swept { later: Some(Duration::from_mins(15)), ..Swept::default() }) })
        }

        fn left(&self) -> BoxFut<'_, ()> {
            Box::pin(self.1.notified())
        }
    }

    fn apart() -> Apart {
        Apart { clock: std::sync::Arc::new(mek_core::clock::Fake::default()), metrics: None }
    }

    #[test]
    fn a_run_nobody_waits_for_is_swept_at_once_and_once() {
        let (sweeping, machines, runs) = (Sweeping::default(), Counted::default(), mek_runs::MemStore::default());
        let retry = Executor::new(mek_core::retry::Policy::default(), mek_core::retry::Instant::default());
        let count = || machines.0.load(std::sync::atomic::Ordering::Relaxed);
        let apart = apart();
        // Before the first sweep is over: one more after it.
        sweeping.nobody_waits();
        let mut run = std::pin::pin!(sweeping.run(Some(&machines), &runs, &retry, &apart));
        assert!(run.as_mut().now_or_never().is_none());
        assert_eq!(count(), 2);
        sweeping.nobody_waits();
        assert!(run.as_mut().now_or_never().is_none());
        assert!(run.as_mut().now_or_never().is_none());
        assert_eq!(count(), 3);
    }

    #[test]
    fn a_booking_that_could_not_be_told_is_looked_at_when_a_later_run_ends() {
        let (sweeping, machines, runs) = (Sweeping::default(), Counted::default(), mek_runs::MemStore::default());
        let retry = Executor::new(mek_core::retry::Policy::default(), mek_core::retry::Instant::default());
        let count = || machines.0.load(std::sync::atomic::Ordering::Relaxed);
        let apart = apart();
        let mut run = std::pin::pin!(sweeping.run(Some(&machines), &runs, &retry, &apart));
        assert!(run.as_mut().now_or_never().is_none());
        sweeping.ended(1, Duration::from_mins(14), false);
        assert!(run.as_mut().now_or_never().is_none());
        assert_eq!(count(), 1, "too early to tell");
        sweeping.ended(2, Duration::from_mins(15), false);
        assert!(run.as_mut().now_or_never().is_none());
        assert_eq!(count(), 2);
    }

    /// A job's end can fail after the last run's end, and no other run may follow for hours.
    #[test]
    fn what_a_jobs_end_left_is_swept_with_no_run_after_it() {
        let (sweeping, machines, runs) = (Sweeping::default(), Counted::default(), mek_runs::MemStore::default());
        let retry = Executor::new(mek_core::retry::Policy::default(), mek_core::retry::Instant::default());
        let count = || machines.0.load(std::sync::atomic::Ordering::Relaxed);
        let apart = apart();
        let mut run = std::pin::pin!(sweeping.run(Some(&machines), &runs, &retry, &apart));
        assert!(run.as_mut().now_or_never().is_none());
        sweeping.ended(1, Duration::ZERO, false);
        assert!(run.as_mut().now_or_never().is_none());
        assert_eq!(count(), 1);
        machines.1.notify_one();
        assert!(run.as_mut().now_or_never().is_none());
        assert!(run.as_mut().now_or_never().is_none());
        assert_eq!(count(), 2, "once, and not again");
    }

    #[test]
    fn without_machines_no_run_is_remembered() {
        let (sweeping, runs) = (Sweeping::default(), mek_runs::MemStore::default());
        let retry = Executor::new(mek_core::retry::Policy::default(), mek_core::retry::Instant::default());
        sweeping.ended(1, Duration::ZERO, false);
        assert!(sweeping.run(None, &runs, &retry, &apart()).now_or_never().is_none());
        sweeping.ended(2, Duration::ZERO, false);
        assert!(lock(&sweeping.seen).ended.is_empty());
    }
}
