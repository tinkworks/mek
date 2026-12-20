//! When mek sweeps the machines nobody waits for (docs/design.md, "The sweep"; the sweep itself is
//! [`mek_machines::sweep()`]): once at its start, after it has taken over the runs an earlier start left open, and again
//! when one of those runs ends for which a booking was left. After the last of them never, and never on a timer.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use mek_core::clock::lock;
use mek_core::retry::{Executor, Sleeper, Verdict};
use mek_machines::{RunState, Swept};
use mek_runs::{JobId, RunId, Store};

use crate::machines::Machines;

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
}

impl Sweeping {
    /// Run `run` is over, or this look at it is: what its bookings kept may be nobody's now.
    pub(crate) fn ended(&self, run: RunId) {
        let mut seen = lock(&self.seen);
        if !seen.swept {
            seen.ended.insert(run);
        } else if seen.waited.remove(&run) {
            self.due.notify_one();
        }
    }

    /// Sweeps now, and after each [`Sweeping::ended`] that may leave more to do. Never returns.
    pub(crate) async fn run<S: Sleeper>(&self, machines: Option<&dyn Machines>, runs: &dyn Store, retry: &Executor<S>) {
        let Some(machines) = machines else { return std::future::pending().await };
        loop {
            let waited = sweep(machines, runs, retry).await;
            let again = {
                let mut seen = lock(&self.seen);
                let ended = std::mem::take(&mut seen.ended);
                let again = waited.iter().any(|run| ended.contains(run));
                seen.waited = waited;
                seen.waited.retain(|run| !ended.contains(run));
                seen.swept = !again;
                again
            };
            if !again {
                self.due.notified().await;
                lock(&self.seen).swept = false;
            }
        }
    }
}

/// One sweep, tried again a few times when a call failed. Gives the open runs for which it left a booking.
async fn sweep<S: Sleeper>(machines: &dyn Machines, runs: &dyn Store, retry: &Executor<S>) -> BTreeSet<RunId> {
    // Of the last try that got to its end.
    let waited = std::sync::Mutex::new(BTreeSet::new());
    let tried = retry
        .run(
            |_| async {
                let swept = machines.sweep(Box::new(|jobs| Box::pin(states(runs, jobs)))).await.map_err(|e| e.to_string())?;
                log(&swept);
                let failed = swept.failed.first().map(|(id, why)| format!("{id}: {why}"));
                *lock(&waited) = swept.runs;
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
    let state = |of: mek_runs::RunOf| if of.open { RunState::Open(of.run) } else { RunState::Ended(of.ended_ms.and_then(at)) };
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
