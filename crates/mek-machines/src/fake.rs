//! [`FakeProvider`]: machines in memory whose cost runs on a [`mek_core::clock::Clock`].
#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mek_core::clock::{SharedClock, lock};
use tokio::sync::Semaphore;

use crate::money::{Cents, Size};
use crate::provider::{Job, List, Listed, MachineId, Provider, ProviderError, State, Status, Work};

#[derive(Debug)]
struct Machine {
    job: String,
    size: Size,
    started: Duration,
    stopping: bool,
    stopped: Option<Duration>,
    reused: bool,
}

#[derive(Debug, Default)]
struct Inner {
    /// Each [`Provider::note_output_base`], in order.
    noted: Vec<(MachineId, bool)>,
    machines: BTreeMap<MachineId, Machine>,
    next: u64,
    fail_starts: u32,
    lose_starts: u32,
    drop_starts: u32,
    fail_stops: u32,
    slow_stops: u32,
    fail_lists: u32,
    keeps_volumes: bool,
    fail_statuses: u32,
    /// Machines that removed themselves: on no list, and still known by their id.
    destroyed: BTreeMap<MachineId, Machine>,
}

type OnStart = Box<dyn Fn(&str) + Send>;

/// A provider for tests: a machine runs from `start` to `stop`, and costs its size's price for that
/// time on the clock. Starts can be refused or lost, stops can fail or take a while, and a machine
/// can vanish.
pub struct FakeProvider {
    clock: SharedClock,
    inner: Mutex<Inner>,
    /// Told the job of each start before the start is answered.
    starting: Mutex<Option<OnStart>>,
    /// What stops wait for ([`FakeProvider::hold_stops`]).
    held: Mutex<Option<Arc<Semaphore>>>,
}

impl std::fmt::Debug for FakeProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeProvider").field("inner", &self.inner).finish_non_exhaustive()
    }
}

impl FakeProvider {
    /// No machines, on `clock`.
    pub fn new(clock: SharedClock) -> Self {
        FakeProvider { clock, inner: Mutex::default(), starting: Mutex::default(), held: Mutex::default() }
    }

    /// Calls `f` with the job of each start, before the start is answered: what a machine does meanwhile.
    pub fn on_start(&self, f: impl Fn(&str) + Send + 'static) {
        *lock(&self.starting) = Some(Box::new(f));
    }

    /// The next `n` starts are refused: no machine is made.
    pub fn fail_starts(&self, n: u32) {
        lock(&self.inner).fail_starts = n;
    }

    /// The next `n` starts make a machine and then fail, as a call that timed out after the
    /// provider acted.
    pub fn lose_starts(&self, n: u32) {
        lock(&self.inner).lose_starts = n;
    }

    /// The next `n` starts get no answer, and no machine is made: what a caller can't tell from a lost one.
    pub fn drop_starts(&self, n: u32) {
        lock(&self.inner).drop_starts = n;
    }

    /// Every [`Provider::stop`] from now on waits until [`FakeProvider::let_stops`].
    pub fn hold_stops(&self) {
        *lock(&self.held) = Some(Arc::new(Semaphore::new(0)));
    }

    /// The stops that wait go on, and later ones don't wait.
    pub fn let_stops(&self) {
        if let Some(held) = lock(&self.held).take() {
            held.close();
        }
    }

    /// The next `n` stops fail.
    pub fn fail_stops(&self, n: u32) {
        lock(&self.inner).fail_stops = n;
    }

    /// The next `n` stops are accepted but leave the machine [`State::Stopping`], still costing,
    /// until a later stop.
    pub fn slow_stops(&self, n: u32) {
        lock(&self.inner).slow_stops = n;
    }

    /// Every machine is a warm slot's from now on ([`Provider::keeps_volume`]).
    pub fn keep_volumes(&self) {
        lock(&self.inner).keeps_volumes = true;
    }

    /// The next `n` [`Provider::status`]es get no answer.
    pub fn fail_statuses(&self, n: u32) {
        lock(&self.inner).fail_statuses = n;
    }

    /// The next `n` listings fail.
    pub fn fail_lists(&self, n: u32) {
        lock(&self.inner).fail_lists = n;
    }

    /// Machine `id` stops now, as one whose job has ended, and, with `destroy`, removes itself.
    pub fn exit(&self, id: &MachineId, destroy: bool) {
        let now = self.clock.unix();
        let mut inner = lock(&self.inner);
        if let Some(m) = inner.machines.get_mut(id) {
            m.stopped.get_or_insert(now);
        }
        if destroy && let Some(m) = inner.machines.remove(id) {
            inner.destroyed.insert(id.clone(), m);
        }
    }

    /// Machine `id`, a warm slot's, starts again for `job`.
    pub fn reuse(&self, id: &MachineId, job: &str) {
        let started = self.clock.unix();
        if let Some(m) = lock(&self.inner).machines.get_mut(id) {
            (m.job, m.started, m.stopping, m.stopped, m.reused) = (job.to_owned(), started, false, None, true);
        }
    }

    /// Machine `id` is gone from the provider, as one removed by hand.
    pub fn forget(&self, id: &MachineId) {
        lock(&self.inner).machines.remove(id);
    }

    /// What was noted of machines' output bases ([`Provider::note_output_base`]).
    pub fn noted(&self) -> Vec<(MachineId, bool)> {
        lock(&self.inner).noted.clone()
    }

    /// The machines that are running.
    pub fn running(&self) -> Vec<MachineId> {
        lock(&self.inner).machines.iter().filter(|(_, m)| m.stopped.is_none()).map(|(id, _)| id.clone()).collect()
    }

    fn status_now(&self, id: &MachineId) -> Result<Status, ProviderError> {
        let inner = lock(&self.inner);
        let m = inner.machines.get(id).or_else(|| inner.destroyed.get(id)).ok_or_else(|| ProviderError::Unknown(id.clone()))?;
        let end = m.stopped.unwrap_or_else(|| self.clock.unix());
        let cost = m.size.cost(end.saturating_sub(m.started)).unwrap_or(Cents(u64::MAX));
        let state = match (m.stopped, m.stopping) {
            (Some(_), _) => State::Stopped,
            (None, true) => State::Stopping,
            (None, false) => State::Running,
        };
        Ok(Status { state, cost })
    }
}

impl Provider for FakeProvider {
    fn note_output_base(&self, machine: &MachineId, holds: bool) {
        lock(&self.inner).noted.push((machine.clone(), holds));
    }

    fn keeps_volume(&self, _: &MachineId) -> bool {
        lock(&self.inner).keeps_volumes
    }

    fn start(&self, job: &Job) -> impl Future<Output = Result<MachineId, ProviderError>> + Send {
        // As Fly's provider does for each call, so a dispatch's timing names it.
        crate::provider::note_step("create", 0);
        std::future::ready(self.start_now(job))
    }

    async fn stop(&self, id: &MachineId) -> Result<(), ProviderError> {
        let held = lock(&self.held).clone();
        if let Some(held) = held {
            // Closed, never given: that is the sign to go on.
            let _ = held.acquire().await;
        }
        self.stop_now(id)
    }

    fn status(&self, id: &MachineId) -> impl Future<Output = Result<Status, ProviderError>> + Send {
        let mut inner = lock(&self.inner);
        let failed = inner.fail_statuses.checked_sub(1);
        inner.fail_statuses = failed.unwrap_or(0);
        drop(inner);
        std::future::ready(if failed.is_some() { Err(ProviderError::Failed("timed out".into())) } else { self.status_now(id) })
    }
}

impl List for FakeProvider {
    fn list(&self) -> impl Future<Output = Result<Vec<Listed>, ProviderError>> + Send {
        let inner = lock(&self.inner);
        let listed = inner.machines.iter().map(|(id, m)| {
            let state = match (m.stopped, m.stopping) {
                (Some(_), _) => State::Stopped,
                (None, true) => State::Stopping,
                (None, false) => State::Running,
            };
            Listed { id: id.clone(), job: Some(m.job.clone()), state, reused: m.reused }
        });
        let listed = listed.collect();
        let failed = inner.fail_lists.checked_sub(1);
        drop(inner);
        std::future::ready(match failed {
            Some(left) => {
                lock(&self.inner).fail_lists = left;
                Err(ProviderError::Failed("timed out".into()))
            }
            None => Ok(listed),
        })
    }

    fn made_for(&self, job: &str) -> impl Future<Output = Result<Vec<MachineId>, ProviderError>> + Send {
        let inner = lock(&self.inner);
        let all = inner.machines.iter().chain(&inner.destroyed);
        std::future::ready(Ok(all.filter(|(_, m)| m.job == job).map(|(id, _)| id.clone()).collect()))
    }

    fn look(&self, id: &MachineId, job: &str) -> impl Future<Output = Result<Work, ProviderError>> + Send {
        std::future::ready(self.look_now(id, job))
    }

    fn end(&self, id: &MachineId, job: &str) -> impl Future<Output = Result<Work, ProviderError>> + Send {
        let ended = self.look_now(id, job).and_then(|work| match work {
            Work::Going { .. } => {
                self.stop_now(id)?;
                match self.look_now(id, job)? {
                    Work::Over { cost, .. } => Ok(Work::Over { cost, stopped: true }),
                    _ => Err(ProviderError::NotStopped(id.clone())),
                }
            }
            over => Ok(over),
        });
        std::future::ready(ended)
    }
}

impl FakeProvider {
    /// A machine that mek didn't start, such as another runner in the same app: it has no job.
    pub fn foreign(&self, name: &str) -> MachineId {
        let id = MachineId(name.to_owned());
        let machine = Machine {
            job: String::new(),
            size: Size::PERFORMANCE_2X,
            started: self.clock.unix(),
            stopping: false,
            stopped: None,
            reused: false,
        };
        lock(&self.inner).machines.insert(id.clone(), machine);
        id
    }

    fn look_now(&self, id: &MachineId, job: &str) -> Result<Work, ProviderError> {
        let status = self.status_now(id)?;
        let inner = lock(&self.inner);
        let over = status.state == State::Stopped;
        Ok(match inner.machines.get(id).or_else(|| inner.destroyed.get(id)) {
            Some(m) if m.job != job => Work::Another { running: !over },
            _ if over => Work::Over { cost: status.cost, stopped: false },
            _ => Work::Going { stopping: status.state == State::Stopping },
        })
    }

    fn start_now(&self, job: &Job) -> Result<MachineId, ProviderError> {
        if let Some(f) = &*lock(&self.starting) {
            f(&job.id);
        }
        let mut inner = lock(&self.inner);
        if let Some(left) = inner.fail_starts.checked_sub(1) {
            inner.fail_starts = left;
            return Err(ProviderError::Refused("no capacity".into()));
        }
        if let Some(left) = inner.drop_starts.checked_sub(1) {
            inner.drop_starts = left;
            return Err(ProviderError::Failed("no answer".into()));
        }
        let id = MachineId(format!("fake-{}", inner.next));
        inner.next = inner.next.checked_add(1).ok_or_else(|| ProviderError::Refused("out of ids".into()))?;
        let machine =
            Machine { job: job.id.clone(), size: job.size, started: self.clock.unix(), stopping: false, stopped: None, reused: false };
        inner.machines.insert(id.clone(), machine);
        if let Some(left) = inner.lose_starts.checked_sub(1) {
            inner.lose_starts = left;
            return Err(ProviderError::Failed("timed out".into()));
        }
        Ok(id)
    }

    fn stop_now(&self, id: &MachineId) -> Result<(), ProviderError> {
        let mut inner = lock(&self.inner);
        if let Some(left) = inner.fail_stops.checked_sub(1) {
            inner.fail_stops = left;
            return Err(ProviderError::Failed("timed out".into()));
        }
        let now = self.clock.unix();
        let slow = inner.slow_stops.checked_sub(1);
        let m = inner.machines.get_mut(id).ok_or_else(|| ProviderError::Unknown(id.clone()))?;
        if m.stopped.is_none()
            && let Some(left) = slow
        {
            m.stopping = true;
            inner.slow_stops = left;
            return Ok(());
        }
        m.stopped.get_or_insert(now);
        Ok(())
    }
}

/// Runs a future that never waits, such as one of [`FakeProvider`]'s, to its end.
#[cfg(test)]
pub(crate) fn ready<F: std::future::Future>(f: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let mut f = std::pin::pin!(f);
    match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("the future waited"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mek_core::clock::Fake;

    use super::*;

    fn job() -> Job {
        Job { id: "j1".into(), size: Size::PERFORMANCE_2X, time_limit: Duration::from_hours(1), env: Vec::new(), pool: None }
    }

    #[test]
    fn a_machine_costs_its_price_while_it_runs() {
        let clock = Fake::default();
        let p = FakeProvider::new(Arc::new(clock.clone()));
        let id = ready(p.start(&job())).expect("ok");
        assert_eq!(p.running(), vec![id.clone()]);
        clock.advance(Duration::from_mins(30));
        assert_eq!(ready(p.status(&id)), Ok(Status { state: State::Running, cost: Cents(5) }));
        clock.advance(Duration::from_mins(30));
        ready(p.stop(&id)).expect("ok");
        clock.advance(Duration::from_hours(10));
        assert_eq!(ready(p.status(&id)), Ok(Status { state: State::Stopped, cost: Cents(9) }));
        ready(p.stop(&id)).expect("ok");
        assert_eq!(p.running(), Vec::<MachineId>::new());
    }

    #[test]
    fn failures_are_injected_and_unknown_ids_refused() {
        let p = FakeProvider::new(Arc::new(Fake::default()));
        p.fail_starts(1);
        assert!(matches!(ready(p.start(&job())), Err(ProviderError::Refused(_))));
        assert_eq!(p.running(), Vec::<MachineId>::new());
        p.lose_starts(1);
        assert!(matches!(ready(p.start(&job())), Err(ProviderError::Failed(_))));
        assert_eq!(p.running().len(), 1);
        let id = ready(p.start(&job())).expect("ok");
        p.slow_stops(1);
        ready(p.stop(&id)).expect("ok");
        assert_eq!(ready(p.status(&id)).map(|s| s.state), Ok(State::Stopping));
        ready(p.stop(&id)).expect("ok");
        assert_eq!(ready(p.status(&id)).map(|s| s.state), Ok(State::Stopped));
        p.fail_stops(1);
        assert!(ready(p.stop(&id)).is_err());
        ready(p.stop(&id)).expect("ok");
        let other = MachineId("nope".into());
        assert_eq!(ready(p.status(&other)), Err(ProviderError::Unknown(other.clone())));
        assert_eq!(ready(p.stop(&other)), Err(ProviderError::Unknown(other)));
        p.forget(&id);
        assert_eq!(ready(p.status(&id)), Err(ProviderError::Unknown(id.clone())));
    }
}
