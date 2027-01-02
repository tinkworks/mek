//! What a pipeline's machine functions run on: [`Machines`], which `mek serve` fills with a
//! [`Dispatcher`] over Fly when it has the settings for one.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::dispatch_key::{PLACE_FLY, PLACE_RUNNER, dispatch_key, legacy_key};
use futures_util::future::BoxFuture;
use mek_core::cache::BoxFut;
use mek_machines::dispatch::{Dispatcher, Done, Earlier, Request};
use mek_machines::job::Spec;
use mek_machines::provider::{List, Pool};
use mek_machines::{Cents, RunState, RunnerDispatcher, Size, SweepError, Swept};
use tokio::sync::{oneshot, watch};

/// A boxed future that owns what it needs: a machine job outlives the call that started it.
pub type Running = Pin<Box<dyn Future<Output = Result<Done, String>> + Send + 'static>>;

/// Runs a spec on a machine paid for by `tenant`, for job `job` of mek-runs. `pool` names the repository when
/// the machine may be a warm slot that keeps its build between jobs (`MEK_MACHINE_SLOTS`).
pub trait Machines: Send + Sync + 'static {
    fn run(&self, tenant: String, pool: Option<Pool>, job: String, size: Size, spec: Spec) -> Running;

    /// As [`Machines::run`], and `reported` gets the job's end once its machine has reported, before the machine is
    /// stopped and its booking settled ([`Request::reported`]). Where nothing is settled, `reported` is dropped and the
    /// end is this future's.
    fn run_reporting(
        &self,
        tenant: String,
        pool: Option<Pool>,
        job: String,
        size: Size,
        spec: Spec,
        reported: oneshot::Sender<Done>,
    ) -> Running {
        drop(reported);
        self.run(tenant, pool, job, size, spec)
    }

    /// Stops the machines nobody waits for and closes their bookings ([`mek_machines::sweep()`]); `runs` tells the runs
    /// of the jobs it is given. Nothing to do where nothing is booked.
    fn sweep<'a>(&'a self, _runs: RunsOf<'a>) -> BoxFut<'a, Result<Swept, SweepError>> {
        Box::pin(std::future::ready(Ok(Swept::default())))
    }

    /// Whether a sweep has something to do that the last one left ([`Dispatcher::unsettled`]).
    fn unsettled(&self) -> bool {
        false
    }

    /// Resolves when a job's end left something to a sweep, which can be after its run has ended ([`Dispatcher::left`]).
    fn left(&self) -> BoxFut<'_, ()> {
        Box::pin(std::future::pending())
    }

    /// Settles what an earlier start of mek left of the job `spec` (its booking and machine) when its answer is no
    /// longer wanted, and starts nothing ([`Dispatcher::settle_earlier`]). The error says why, with no secret in it.
    /// A provider with no bookings has nothing to settle.
    fn settle_earlier(&self, _tenant: String, _size: Size, _spec: &Spec) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// Goes on with a job an earlier mek dispatched, and never runs its command twice ([`Dispatcher::resume`]).
    fn resume(&self, _job: Resumed) -> Running {
        Box::pin(std::future::ready(Err("these machines can't go on with an earlier job".to_owned())))
    }

    /// Ends what is left of job `id`, whose answer is known, and gives its cost ([`Dispatcher::settle`]).
    fn settle(&self, _id: String) -> BoxFuture<'static, Result<Cents, String>> {
        Box::pin(std::future::ready(Ok(Cents::ZERO)))
    }
}

/// Runs a job on `machines` to its machine's report, for a check that waits for nothing else (#408). What is left, stopping
/// the machine and settling its booking, goes on in a task of its own. [`Stoppable`] ends that task as it ends any work, and
/// a mek that stops in the middle of it leaves an open booking for the next one's sweep.
pub(crate) async fn answer(
    machines: &dyn Machines,
    tenant: String,
    pool: Option<Pool>,
    job: String,
    size: Size,
    spec: Spec,
) -> Result<Done, String> {
    let (reported, report) = oneshot::channel();
    let mut whole = tokio::spawn(machines.run_reporting(tenant, pool, job, size, spec, reported));
    tokio::select! {
        biased;
        Ok(done) = report => Ok(done),
        done = &mut whole => done.unwrap_or_else(|error| Err(format!("the job's task ended: {error}"))),
    }
}

/// A job an earlier mek dispatched, for [`Machines::resume`].
pub struct Resumed {
    pub tenant: String,
    pub pool: Option<Pool>,
    /// The job's name in its booking.
    pub job: String,
    pub size: Size,
    /// The spec, with the job's id ([`booking_id`]).
    pub spec: Spec,
    /// Whether it may still start when no machine was made for it.
    pub fresh: bool,
}

/// Tells the run of each job, by the job names of the bookings.
pub type RunsOf<'a> = Box<dyn FnOnce(Vec<String>) -> BoxFut<'a, Result<BTreeMap<String, RunState>, String>> + Send + 'a>;

/// The tenant's own runners (`on: "mac"`): nothing is booked, as a runner costs mek nothing.
impl Machines for Arc<RunnerDispatcher> {
    fn run(&self, tenant: String, _pool: Option<Pool>, _job: String, size: Size, spec: Spec) -> Running {
        let dispatcher = self.clone();
        Box::pin(async move {
            // Keyed like a Fly machine's job, so a mek that starts again finds the job its runner still runs.
            let key = dispatch_key(&spec, PLACE_RUNNER, size);
            // What the version before started under its own key is stopped: it is never taken for this call.
            if dispatcher.stop_earlier(&tenant, &legacy_key(&spec)) {
                tracing::info!(function = spec.function, "stopped a job an earlier version of mek started on a runner");
            }
            RunnerDispatcher::run(&dispatcher, &tenant, spec, Some(&key)).await.map_err(|e| e.to_string())
        })
    }
}

/// [`Machines::run`] on a dispatcher's machines, and [`Machines::run_reporting`] with a `reported`.
fn dispatched<P: List + 'static>(
    dispatcher: Arc<Dispatcher<P>>,
    tenant: String,
    pool: Option<Pool>,
    job: String,
    size: Size,
    spec: Spec,
    reported: Option<oneshot::Sender<Done>>,
) -> Running {
    Box::pin(async move {
        let key = Some(dispatch_key(&spec, PLACE_FLY, size));
        // A machine the version before started has a booking under its own key, which this one never asks for: it
        // is stopped and paid for what it cost, not taken for this call (its key was the same for calls that
        // differed in `env`, so it can't be told which it ran) and not left running for nobody (#490).
        match Dispatcher::settle_earlier(&dispatcher, &tenant, &legacy_key(&spec)).await {
            Ok(Earlier::NoBooking | Earlier::Closed) => {}
            Ok(earlier) => {
                tracing::info!(job, function = spec.function, ?earlier, "settled a machine an earlier version of mek started");
            }
            // Not worth failing the job for: the sweep at the next start of mek finds what this left.
            Err(error) => {
                tracing::warn!(job, function = spec.function, %error, "couldn't settle a machine an earlier version of mek started");
            }
        }
        Dispatcher::run(&dispatcher, Request { key, tenant, job, size, spec, pool, reported }).await.map_err(|e| e.to_string())
    })
}

impl<P: List + 'static> Machines for Arc<Dispatcher<P>> {
    fn run(&self, tenant: String, pool: Option<Pool>, job: String, size: Size, spec: Spec) -> Running {
        dispatched(self.clone(), tenant, pool, job, size, spec, None)
    }

    fn run_reporting(
        &self,
        tenant: String,
        pool: Option<Pool>,
        job: String,
        size: Size,
        spec: Spec,
        reported: oneshot::Sender<Done>,
    ) -> Running {
        dispatched(self.clone(), tenant, pool, job, size, spec, Some(reported))
    }

    fn sweep<'a>(&'a self, runs: RunsOf<'a>) -> BoxFut<'a, Result<Swept, SweepError>> {
        Box::pin(Dispatcher::sweep(self, runs))
    }

    fn unsettled(&self) -> bool {
        Dispatcher::unsettled(self)
    }

    fn left(&self) -> BoxFut<'_, ()> {
        Box::pin(Dispatcher::left(self))
    }

    fn settle_earlier(&self, tenant: String, size: Size, spec: &Spec) -> BoxFuture<'static, Result<(), String>> {
        let (dispatcher, key) = (self.clone(), dispatch_key(spec, PLACE_FLY, size));
        Box::pin(async move { Dispatcher::settle_earlier(&dispatcher, &tenant, &key).await.map(drop).map_err(|e| e.to_string()) })
    }

    fn resume(&self, job: Resumed) -> Running {
        let dispatcher = self.clone();
        Box::pin(async move {
            let Resumed { tenant, pool, job, size, spec, fresh } = job;
            let (id, key) = (spec.id.clone(), None);
            let request = Request { key, tenant, job, size, spec, pool, reported: None };
            Dispatcher::resume(&dispatcher, id, request, fresh).await.map_err(|e| e.to_string())
        })
    }

    fn settle(&self, id: String) -> BoxFuture<'static, Result<Cents, String>> {
        let dispatcher = self.clone();
        Box::pin(async move { Dispatcher::settle(&dispatcher, &id).await.map_err(|e| e.to_string()) })
    }
}

/// [`Machines`] that stop acting once `stopping` says so: what a job's task still does there (booking, starting,
/// stopping a machine) is dropped where it is, and its answer never comes. A job's task outlives the worker that
/// asked for it, so a mek that hands over to another (`mek_runs::handover`) stops them before it releases. A booking
/// left open is what a restart leaves: the next mek adopts its machine or sweeps it.
pub struct Stoppable {
    inner: Arc<dyn Machines>,
    stopping: watch::Receiver<bool>,
}

impl Stoppable {
    pub fn new(inner: Arc<dyn Machines>, stopping: watch::Receiver<bool>) -> Stoppable {
        Stoppable { inner, stopping }
    }

    /// Resolves once `stopping` says to stop; a sender that is gone never does.
    async fn stopped(mut stopping: watch::Receiver<bool>) {
        if stopping.wait_for(|stop| *stop).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// `work`, dropped where it is once `stopping` says to stop: its answer then never comes.
    fn until_stopped<T: Send + 'static>(&self, work: impl Future<Output = T> + Send + 'static) -> BoxFuture<'static, T> {
        let stopping = self.stopping.clone();
        Box::pin(async move {
            tokio::select! {
                biased;
                () = Stoppable::stopped(stopping) => std::future::pending().await,
                done = work => done,
            }
        })
    }
}

impl Machines for Stoppable {
    fn run(&self, tenant: String, pool: Option<Pool>, job: String, size: Size, spec: Spec) -> Running {
        let inner = self.inner.clone();
        self.until_stopped(async move { inner.run(tenant, pool, job, size, spec).await })
    }

    fn run_reporting(
        &self,
        tenant: String,
        pool: Option<Pool>,
        job: String,
        size: Size,
        spec: Spec,
        reported: oneshot::Sender<Done>,
    ) -> Running {
        let inner = self.inner.clone();
        self.until_stopped(async move { inner.run_reporting(tenant, pool, job, size, spec, reported).await })
    }

    fn sweep<'a>(&'a self, runs: RunsOf<'a>) -> BoxFut<'a, Result<Swept, SweepError>> {
        self.inner.sweep(runs)
    }

    fn unsettled(&self) -> bool {
        self.inner.unsettled()
    }

    fn left(&self) -> BoxFut<'_, ()> {
        self.inner.left()
    }

    fn settle_earlier(&self, tenant: String, size: Size, spec: &Spec) -> BoxFuture<'static, Result<(), String>> {
        self.until_stopped(self.inner.settle_earlier(tenant, size, spec))
    }

    fn resume(&self, job: Resumed) -> Running {
        let inner = self.inner.clone();
        self.until_stopped(async move { inner.resume(job).await })
    }

    fn settle(&self, id: String) -> BoxFuture<'static, Result<Cents, String>> {
        self.until_stopped(self.inner.settle(id))
    }
}

/// The booking id `spec` gets when `tenant` dispatches it: the job's id on its machine and on the board, known
/// before the machine starts, so its log can be read while it runs.
#[must_use]
pub fn booking_id(tenant: &str, size: Size, spec: &Spec) -> String {
    mek_machines::dispatch::stable_id(tenant, &dispatch_key(spec, PLACE_FLY, size))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mek_machines::dispatch::stable_id;
    use mek_machines::job::{Ending, Phases, Report, Source};
    use mek_machines::{Bookings as _, Cents, MemBookings};

    use super::*;

    fn spec(env: &[(&str, &str)]) -> Spec {
        Spec {
            id: String::new(),
            function: "lint".to_owned(),
            source: Source::Tarball { url: "https://example.invalid/t".to_owned(), token: "t".to_owned(), commit: "abc".to_owned() },
            workspace: String::new(),
            prepare: vec![],
            fetch: mek_machines::fetch::Fetch::default(),
            argv: vec!["cargo".to_owned(), "clippy".to_owned()],
            env: env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
            time_limit_secs: 600,
            overlay: Vec::new(),
            git: false,
            tree: None,
            packages: None,
            network: mek_machines::job::Network::None,
            handoff: None,
            round: 1,
            parts: Vec::new(),
        }
    }

    /// A deploy while a job runs: the version before keyed its job without `env`, and a machine it started is stopped
    /// and paid for what it cost. The new version's call, which may differ from the one that machine ran in its `env`, gets a
    /// machine of its own and its own report, never that machine's.
    #[tokio::test(start_paused = true)]
    async fn a_machine_the_version_before_started_is_stopped_and_never_taken_for_a_call() {
        let clock = Arc::new(mek_core::clock::Fake::at_unix(1_766_000_000));
        let bookings = Arc::new(MemBookings::new());
        let budget = mek_machines::ledger::Budget { limit: Cents(1000), server: Cents::ZERO, warns: false };
        bookings.set_budget("octo", budget).await.expect("budget");
        let provider = Arc::new(mek_machines::FakeProvider::new(clock.clone()));
        let board = Arc::new(mek_machines::board::Board::new(b"a secret of thirty-two characters".to_vec()));
        let ids: Arc<dyn mek_core::idgen::IdGen> = Arc::new(mek_core::idgen::Sequence::new("job"));
        let dispatcher =
            Arc::new(Dispatcher::new(provider.clone(), bookings.clone(), board.clone(), clock.clone(), ids, "https://mek.example"));

        // The old version dispatches the call with `env` A under its key, and stops while the machine runs.
        let old_call = spec(&[("A", "1")]);
        let old_id = stable_id("octo", &legacy_key(&old_call));
        let request = Request {
            key: Some(legacy_key(&old_call)),
            tenant: "octo".to_owned(),
            job: "run-1".to_owned(),
            size: Size::PERFORMANCE_8X,
            spec: old_call,
            pool: None,
            reported: None,
        };
        let old = tokio::spawn({
            let dispatcher = dispatcher.clone();
            async move { Dispatcher::run(&dispatcher, request).await }
        });
        while bookings.get(&old_id).await.expect("store").is_none_or(|b| b.machine.is_none()) {
            tokio::task::yield_now().await;
        }
        old.abort();
        let old_machine = provider.running().pop().expect("the old version's machine runs");
        clock.advance(Duration::from_mins(10));

        // The new version asks for the call with `env` B, which the old key can't tell from A.
        let new_call = spec(&[("A", "2")]);
        assert_eq!(legacy_key(&new_call), legacy_key(&spec(&[("A", "1")])), "the old key couldn't tell them apart");
        let new_id = stable_id("octo", &dispatch_key(&new_call, PLACE_FLY, Size::PERFORMANCE_8X));
        let running = tokio::spawn(Machines::run(&dispatcher, "octo".to_owned(), None, "run-1".to_owned(), Size::PERFORMANCE_8X, new_call));
        while bookings.get(&new_id).await.expect("store").is_none_or(|b| b.machine.is_none()) {
            tokio::task::yield_now().await;
        }
        let old_booking = bookings.get(&old_id).await.expect("store").expect("booked");
        assert!(old_booking.closed, "the old machine's booking is closed, not left open");
        assert!(old_booking.cost.is_some_and(|c| c < old_booking.most), "at what it cost, not at its maximum");
        let new_booking = bookings.get(&new_id).await.expect("store").expect("booked");
        let new_machine = mek_machines::MachineId(new_booking.machine.expect("placed"));
        assert_ne!(new_machine, old_machine, "the call has a machine of its own");
        assert_eq!(provider.running(), vec![new_machine], "and the old one is stopped: nothing runs for nobody");
        assert_eq!(board.spec(&new_id).map(|s| s.env.get("A").cloned()), Some(Some("2".to_owned())), "with this call's env");
        assert!(board.finish(
            &new_id,
            Report {
                ending: Ending::Passed,
                exit: Some(0),
                summary: "ok".to_owned(),
                phases: Phases::default(),
                parts: None,
                output_base: None,
                compared: true,
            }
        ));
        let done = running.await.expect("joined").expect("dispatched");
        assert_eq!(done.id, new_id);
        assert_eq!(done.report.map(|r| r.ending), Some(Ending::Passed));
    }

    /// `test()` and `test({ on: "mac" })` are one spec on two dispatchers that share one board: each has its own job, in
    /// either order of the calls, and after a restart a runner's old token opens nothing of the Fly call's.
    #[tokio::test(start_paused = true)]
    async fn the_same_call_on_fly_and_on_a_runner_are_two_jobs_on_one_board() {
        use mek_machines::runner::{Claim, Runners};
        let key = |place: &str, size: Size| stable_id("octo", &dispatch_key(&spec(&[]), place, size));
        let (fly_id, runner_id) = (key(PLACE_FLY, Size::PERFORMANCE_8X), key(PLACE_RUNNER, Size::OWN));
        assert_ne!(fly_id, runner_id);
        let ids = || -> Arc<dyn mek_core::idgen::IdGen> { Arc::new(mek_core::idgen::Sequence::new("job")) };
        for fly_first in [true, false] {
            let clock = Arc::new(mek_core::clock::Fake::at_unix(1_766_000_000));
            let bookings = Arc::new(MemBookings::new());
            let budget = mek_machines::ledger::Budget { limit: Cents(1000), server: Cents::ZERO, warns: false };
            bookings.set_budget("octo", budget).await.expect("budget");
            let provider = Arc::new(mek_machines::FakeProvider::new(clock.clone()));
            let board = Arc::new(mek_machines::board::Board::new(b"a secret of thirty-two characters".to_vec()));
            let fly = Arc::new(Dispatcher::new(provider, bookings, board.clone(), clock.clone(), ids(), "https://mek.example"));
            let runners = Arc::new(Runners::new(b"s".to_vec(), vec![("mac".to_owned(), "octo".to_owned())], clock));
            let _ = runners.claim("mac", &Claim { free: 0, running: vec![] }, Duration::ZERO).await;
            let mac = Arc::new(RunnerDispatcher::new(runners.clone(), board.clone(), ids(), "https://mek.example"));
            let on_fly = || Machines::run(&fly, "octo".to_owned(), None, "j1".to_owned(), Size::PERFORMANCE_8X, spec(&[]));
            let on_mac = || Machines::run(&mac, "octo".to_owned(), None, "j2".to_owned(), Size::OWN, spec(&[]));
            let (first, second) =
                if fly_first { (tokio::spawn(on_fly()), tokio::spawn(on_mac())) } else { (tokio::spawn(on_mac()), tokio::spawn(on_fly())) };
            for _ in 0..1000 {
                if board.spec(&fly_id).is_some() && board.spec(&runner_id).is_some() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(
                board.spec(&fly_id).is_some() && board.spec(&runner_id).is_some(),
                "each call has its own entry (fly first: {fly_first})"
            );
            assert!(!first.is_finished() && !second.is_finished(), "neither call replaced the other's entry (fly first: {fly_first})");
            let got = runners.claim("mac", &Claim { free: 1, running: vec![] }, Duration::ZERO).await.job.expect("the runner's job");
            assert_eq!(got.id, runner_id);
            let token = got.env.iter().find(|(k, _)| k == "MEK_JOB_TOKEN").map(|(_, v)| v.clone()).expect("a token");
            // A restart: a new board and a new mek, while the Mac still runs its job. The Fly call's entry isn't the Mac's.
            let after = mek_machines::board::Board::new(b"a secret of thirty-two characters".to_vec());
            let _ = after.post(Spec { id: fly_id.clone(), ..spec(&[]) });
            assert!(!after.known(&fly_id, &token));
            first.abort();
            second.abort();
        }
    }

    /// Machines that count what reaches them and never answer.
    #[derive(Default)]
    struct Never {
        started: std::sync::atomic::AtomicU32,
        dropped: Arc<std::sync::atomic::AtomicU32>,
    }

    impl Machines for Never {
        fn run(&self, _tenant: String, _pool: Option<Pool>, _job: String, _size: Size, _spec: Spec) -> Running {
            struct Dropped(Arc<std::sync::atomic::AtomicU32>);
            impl Drop for Dropped {
                fn drop(&mut self) {
                    self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            self.started.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let guard = Dropped(self.dropped.clone());
            Box::pin(async move {
                let _guard = guard;
                std::future::pending().await
            })
        }
    }

    /// A job's task outlives the worker: what it does on a machine ends before mek releases to the next one.
    #[tokio::test]
    async fn stopped_machines_drop_the_work_in_hand_and_take_no_more() {
        use std::sync::atomic::Ordering;
        let never = Arc::new(Never::default());
        let (stop, stopping) = watch::channel(false);
        let machines = Stoppable::new(never.clone(), stopping);
        let run = |job: &str| machines.run("octo".to_owned(), None, job.to_owned(), Size::PERFORMANCE_8X, spec(&[]));
        let going = tokio::spawn(run("j1"));
        while never.started.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
        stop.send(true).expect("a receiver");
        while never.dropped.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
        let later = tokio::spawn(run("j2"));
        tokio::task::yield_now().await;
        assert_eq!(never.started.load(Ordering::Relaxed), 1, "nothing new reaches a machine");
        assert!(!going.is_finished() && !later.is_finished(), "neither answers: an answer would be written to the run");
        going.abort();
        later.abort();
    }

    /// #408: what is left of a job after its answer is work in hand too. It ends where it is, as the next mek may have
    /// given the machine another job by then, and the open booking is that mek's to sweep.
    #[tokio::test(start_paused = true)]
    async fn stopped_machines_drop_what_is_left_of_an_answered_job() {
        use mek_machines::dispatch::Dispatcher;
        let clock = Arc::new(mek_core::clock::Fake::at_unix(1_766_000_000));
        let bookings = Arc::new(MemBookings::new());
        let budget = mek_machines::Budget { limit: Cents(1_000), server: Cents::ZERO, warns: false };
        bookings.set_budget("octo", budget).await.expect("budget");
        let provider = Arc::new(mek_machines::FakeProvider::new(clock.clone()));
        provider.hold_stops();
        let board = Arc::new(mek_machines::board::Board::new(b"a secret of thirty-two characters".to_vec()));
        let ids = Arc::new(mek_core::idgen::Sequence::new("job"));
        let dispatcher = Dispatcher::new(provider.clone(), bookings.clone(), board.clone(), clock, ids, "https://mek.example");
        let (stop, stopping) = watch::channel(false);
        let machines = Stoppable::new(Arc::new(Arc::new(dispatcher)), stopping);
        let going =
            tokio::spawn(async move { answer(&machines, "octo".to_owned(), None, "j1".to_owned(), Size::PERFORMANCE_8X, spec(&[])).await });
        while provider.running().is_empty() {
            tokio::task::yield_now().await;
        }
        let id = booking_id("octo", Size::PERFORMANCE_8X, &spec(&[]));
        let report = Report {
            ending: Ending::Passed,
            exit: Some(0),
            summary: String::new(),
            phases: Phases::default(),
            parts: None,
            output_base: None,
            compared: true,
        };
        assert!(board.finish(&id, report.clone()));
        assert_eq!(going.await.expect("joined").expect("an answer").report, Some(report));

        stop.send(true).expect("a receiver");
        // Time for the task to see it.
        tokio::time::sleep(Duration::from_secs(1)).await;
        provider.let_stops();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(provider.running().len(), 1, "no stop after this mek gave its machines up");
        assert!(!bookings.get(&id).await.expect("store").expect("booked").closed);
    }
}
