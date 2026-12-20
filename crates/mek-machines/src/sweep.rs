//! The sweep: stops each of mek's machines that nobody waits for and closes its booking at what it cost. The rule,
//! which machines may be stopped and what protects one, is in docs/design.md, "The sweep".
//!
//! mek writes a booking, with its id, before it asks for a machine, and labels the machine with that id. So the sweep
//! lists the machines first, reads the open bookings next and the runs they are for last: a machine in the listing had
//! its booking written before the listing, and a run that has ended by the last read never opens again. Read the other
//! way round, a machine started in between would look like nobody's.
//!
//! It is safe to stop in the middle and to run again: a machine that was stopped and whose booking is still open is
//! found by the next sweep.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;

use crate::board::Board;
use crate::bookings::{Booked, BookingError, Bookings};
use crate::money::Cents;
use crate::provider::{List, Listed, MachineId, ProviderError, State, Work};

/// How long after a run ended a booking of its with no machine may still get one: the wait for a slot
/// ([`crate::fly::SLOT_LIMIT`], 5 minutes), then the calls that start a machine, with room to spare.
pub const ON_ITS_WAY: Duration = Duration::from_mins(15);

/// Whether the run a booking's job belongs to still goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    /// Some mek waits for the job's answer, or will once it has resumed the run, whose number this is.
    Open(i64),
    /// Nobody waits. When it ended, since the Unix epoch, if that is known.
    Ended(Option<Duration>),
}

/// What a sweep did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Swept {
    /// Machines it stopped, with the booking each was started for.
    pub stopped: Vec<(MachineId, String)>,
    /// Bookings it closed, each with its cost.
    pub closed: Vec<(String, Cents)>,
    /// Open bookings somebody waits for.
    pub kept: usize,
    /// The open runs that the kept bookings are for, this mek's own jobs apart: when one ends, a sweep may find more.
    pub runs: BTreeSet<i64>,
    /// Machines without mek's label, left alone.
    pub foreign: usize,
    /// Bookings, and machines by their label, that were left because mek can't tell, each with the reason.
    pub unsure: Vec<(String, &'static str)>,
    /// Bookings, and machines by their label, for which a call failed; the next sweep tries again.
    pub failed: Vec<(String, String)>,
}

/// Why a sweep did nothing.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SweepError {
    #[error("listing machines failed: {0}")]
    List(ProviderError),
    #[error("reading the open bookings failed: {0}")]
    Bookings(BookingError),
    #[error("reading the runs of the open bookings failed: {0}")]
    Runs(String),
}

/// Why mek leaves what it leaves.
const NO_RUN: &str = "its job is of no run mek knows, so mek can't tell who waits for it";
const ON_WAY: &str = "its run has ended, but its machine may still be on its way";
const RELABELED: &str = "its machine works under another label";
const SHARED: &str = "another open booking names its machine";
const NO_BOOKING: &str = "its label has no booking here";
const UNPLACED: &str = "its booking is closed, but an open one has no machine yet, and this could be it";

/// One sweep of `provider`'s machines and the open bookings. `board` has the jobs this mek waits for, `now` is the time
/// since the Unix epoch, and `runs` tells the run of each of the jobs it is given, leaving out those it doesn't know.
pub async fn sweep<P, F, Fut>(provider: &P, bookings: &dyn Bookings, board: &Board, now: Duration, runs: F) -> Result<Swept, SweepError>
where
    P: List,
    F: FnOnce(Vec<String>) -> Fut,
    Fut: Future<Output = Result<BTreeMap<String, RunState>, String>>,
{
    let listed = provider.list().await.map_err(SweepError::List)?;
    let open = bookings.all_open().await.map_err(SweepError::Bookings)?;
    let runs = if open.is_empty() {
        BTreeMap::new()
    } else {
        runs(open.iter().map(|b| b.job.clone()).collect()).await.map_err(SweepError::Runs)?
    };
    let mut swept = Swept::default();
    let (mut over, mut unknown) = (Vec::new(), Vec::new());
    // The machines of the bookings that stay open, whatever their label says: a label can fail to go on.
    let mut protected: BTreeSet<&str> = BTreeSet::new();
    let mut unplaced = false;
    for b in &open {
        let state = runs.get(&b.job);
        match state {
            _ if board.has(&b.id) => swept.kept = swept.kept.saturating_add(1),
            Some(RunState::Open(run)) => {
                swept.kept = swept.kept.saturating_add(1);
                swept.runs.insert(*run);
            }
            Some(RunState::Ended(at)) => {
                over.push((b, *at));
                continue;
            }
            None => unknown.push(b),
        }
        protected.extend(b.machine.as_deref());
        unplaced |= b.machine.is_none() && !listed.iter().any(|m| m.job.as_ref() == Some(&b.id));
    }
    let sweep = Sweep { provider, bookings, protected };
    for b in unknown {
        sweep.unknown(b, &mut swept).await;
    }
    for (b, at) in over {
        sweep.over(b, at, &listed, now, &mut swept).await;
    }
    let ids: BTreeSet<&str> = open.iter().map(|b| b.id.as_str()).collect();
    for m in &listed {
        match m.job.as_deref().filter(|j| !j.is_empty()) {
            None => swept.foreign = swept.foreign.saturating_add(1),
            Some(id) if !ids.contains(id) && matches!(m.state, State::Starting | State::Running) => {
                sweep.closed(&m.id, id, unplaced, &mut swept).await;
            }
            Some(_) => {}
        }
    }
    Ok(swept)
}

struct Sweep<'a, P> {
    provider: &'a P,
    bookings: &'a dyn Bookings,
    protected: BTreeSet<&'a str>,
}

impl<P: List> Sweep<'_, P> {
    /// An open booking of no known run: closed if its machine has ended, which takes nothing from whoever waits.
    async fn unknown(&self, b: &Booked, swept: &mut Swept) {
        let Some(machine) = b.machine.clone().map(MachineId) else {
            swept.unsure.push((b.id.clone(), NO_RUN));
            return;
        };
        match self.provider.look(&machine, &b.id).await {
            Ok(Work::Over { cost, .. }) => self.close(b, Some(cost), swept).await,
            // It has run another job since, or is gone.
            Ok(Work::Another { running: false }) | Err(ProviderError::Unknown(_)) => self.close(b, Some(b.most), swept).await,
            Ok(Work::Going | Work::Another { running: true }) => swept.unsure.push((b.id.clone(), NO_RUN)),
            Err(e) => swept.failed.push((b.id.clone(), e.to_string())),
        }
    }

    /// An open booking whose run ended `at`: nobody waits for its machine.
    async fn over(&self, b: &Booked, at: Option<Duration>, listed: &[Listed], now: Duration, swept: &mut Swept) {
        let mut machines: BTreeSet<MachineId> = b.machine.clone().map(MachineId).into_iter().collect();
        machines.extend(listed.iter().filter(|m| m.job.as_ref() == Some(&b.id) && m.state != State::Stopped).map(|m| m.id.clone()));
        if machines.is_empty() {
            if at.is_none_or(|at| now.saturating_sub(at) < ON_ITS_WAY) {
                swept.unsure.push((b.id.clone(), ON_WAY));
                return;
            }
            match self.provider.made_for(&b.id).await {
                Ok(made) if made.is_empty() => return self.close(b, None, swept).await,
                Ok(made) => machines.extend(made),
                Err(e) => return swept.failed.push((b.id.clone(), e.to_string())),
            }
        }
        // More than one only when a start was refused halfway, or got no answer.
        let (mut cost, mut left) = (Cents::ZERO, false);
        for machine in machines {
            let here = match self.provider.look(&machine, &b.id).await {
                Ok(Work::Going) if self.protected.contains(machine.0.as_str()) => {
                    swept.unsure.push((b.id.clone(), SHARED));
                    left = true;
                    continue;
                }
                Ok(Work::Going) => self.provider.end(&machine, &b.id).await,
                other => other,
            };
            let here = match here {
                Ok(Work::Over { cost, stopped }) => {
                    if stopped {
                        swept.stopped.push((machine, b.id.clone()));
                    }
                    cost
                }
                Ok(Work::Another { running: false }) | Err(ProviderError::Unknown(_)) => b.most,
                // Perhaps another job's label, perhaps this job's that didn't go on.
                Ok(Work::Going | Work::Another { running: true }) => {
                    swept.unsure.push((b.id.clone(), RELABELED));
                    left = true;
                    continue;
                }
                Err(e) => {
                    swept.failed.push((b.id.clone(), e.to_string()));
                    left = true;
                    continue;
                }
            };
            cost = Cents(cost.0.saturating_add(here.0));
        }
        if !left {
            self.close(b, Some(cost), swept).await;
        }
    }

    /// A running machine whose label `id` is of no open booking.
    async fn closed(&self, machine: &MachineId, id: &str, unplaced: bool, swept: &mut Swept) {
        let why = match self.bookings.get(id).await {
            Ok(Some(b)) if !b.closed => return,
            Ok(Some(_)) if self.protected.contains(machine.0.as_str()) => SHARED,
            Ok(Some(_)) if unplaced => UNPLACED,
            Ok(Some(_)) => {
                match self.provider.end(machine, id).await {
                    Ok(Work::Over { stopped: true, .. }) => swept.stopped.push((machine.clone(), id.to_owned())),
                    Ok(_) | Err(ProviderError::Unknown(_)) => {}
                    Err(e) => swept.failed.push((id.to_owned(), e.to_string())),
                }
                return;
            }
            Ok(None) => NO_BOOKING,
            Err(e) => return swept.failed.push((id.to_owned(), e.to_string())),
        };
        swept.unsure.push((id.to_owned(), why));
    }

    /// Closes `b`, at no cost when no machine was made for it. One that its own job closed meanwhile keeps its cost.
    async fn close(&self, b: &Booked, cost: Option<Cents>, swept: &mut Swept) {
        let closed = match cost {
            Some(cost) => self.bookings.settle(&b.id, cost).await,
            None => self.bookings.release(&b.id).await,
        };
        match closed {
            Ok(()) => swept.closed.push((b.id.clone(), cost.unwrap_or(Cents::ZERO))),
            Err(e) => swept.failed.push((b.id.clone(), e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mek_core::clock::{Clock as _, Fake};

    use super::*;
    use crate::bookings::{Ask, MemBookings};
    use crate::fake::FakeProvider;
    use crate::job::{Network, Source, Spec};
    use crate::ledger::Budget;
    use crate::money::Size;
    use crate::provider::{Job, Provider as _};

    const LIMIT: Duration = Duration::from_hours(1);

    struct World {
        clock: Arc<Fake>,
        provider: FakeProvider,
        bookings: MemBookings,
        board: Board,
        runs: BTreeMap<String, RunState>,
    }

    impl World {
        async fn new() -> World {
            let clock = Arc::new(Fake::at_unix(1_766_000_000));
            let bookings = MemBookings::new();
            bookings.set_budget("o", Budget { limit: Cents(2_500), server: Cents::ZERO, warns: false }).await.expect("budget");
            let board = Board::new(b"a secret of thirty-two characters".to_vec());
            World { provider: FakeProvider::new(clock.clone()), clock, bookings, board, runs: BTreeMap::new() }
        }

        /// Books `id` for a job of its own, whose run is as `state` says.
        async fn book(&mut self, id: &str, state: impl Into<Option<RunState>>) {
            let (job, size) = (format!("job-{id}"), Size::PERFORMANCE_2X);
            let ask = Ask { id: id.to_owned(), tenant: "o".to_owned(), job: job.clone(), size, time_limit: LIMIT, now: self.clock.unix() };
            self.bookings.book(&ask).await.expect("booked");
            self.runs.extend(state.into().map(|state| (job, state)));
        }

        async fn start(&self, id: &str) -> MachineId {
            let job = Job { id: id.to_owned(), size: Size::PERFORMANCE_2X, time_limit: LIMIT, env: Vec::new(), pool: None };
            self.provider.start(&job).await.expect("started")
        }

        /// [`World::book`], with its machine running and known.
        async fn run(&mut self, id: &str, state: impl Into<Option<RunState>>) -> MachineId {
            self.book(id, state).await;
            let machine = self.start(id).await;
            self.bookings.placed(id, &machine.0).await.expect("placed");
            machine
        }

        async fn sweep(&self) -> Swept {
            self.try_sweep().await.expect("swept")
        }

        async fn try_sweep(&self) -> Result<Swept, SweepError> {
            let runs = async |_| Ok(self.runs.clone());
            sweep(&self.provider, &self.bookings, &self.board, self.clock.unix(), runs).await
        }

        /// Whether booking `id` is closed, and its cost.
        async fn booked(&self, id: &str) -> (bool, Option<Cents>) {
            let b = self.bookings.get(id).await.expect("store").expect("booked");
            (b.closed, b.cost)
        }

        fn ended(&self) -> RunState {
            RunState::Ended(Some(self.clock.unix()))
        }
    }

    fn spec(id: &str) -> Spec {
        Spec {
            id: id.to_owned(),
            function: "test".to_owned(),
            source: Source::Tarball { url: "https://example.invalid/t".to_owned(), token: "t".to_owned(), commit: "abc".to_owned() },
            workspace: String::new(),
            prepare: vec![],
            fetch: crate::fetch::Fetch::default(),
            argv: vec!["true".to_owned()],
            env: BTreeMap::new(),
            time_limit_secs: 60,
            overlay: Vec::new(),
            git: false,
            packages: None,
            network: Network::None,
            handoff: None,
            round: 0,
        }
    }

    const OPEN: (bool, Option<Cents>) = (false, None);

    #[tokio::test]
    async fn a_machine_of_an_ended_run_is_stopped_and_its_booking_closed_at_its_cost() {
        let mut w = World::new().await;
        let machine = w.run("orphan01", w.ended()).await;
        w.clock.advance(Duration::from_mins(30));
        let swept = w.sweep().await;
        let (stopped, closed) = (vec![(machine, "orphan01".to_owned())], vec![("orphan01".to_owned(), Cents(5))]);
        assert_eq!(swept, Swept { stopped, closed, ..Swept::default() });
        assert_eq!(w.provider.running(), vec![]);
        assert_eq!(w.booked("orphan01").await, (true, Some(Cents(5))), "half an hour, not the hour it was booked for");
        assert_eq!(w.sweep().await, Swept::default(), "nothing is left to do");
    }

    /// A run that is open in the database, this mek's or the other's, and a job on this mek's board.
    #[tokio::test]
    async fn a_machine_somebody_waits_for_is_kept() {
        let mut w = World::new().await;
        let resumed = w.run("resumed1", RunState::Open(7)).await;
        let here = w.run("waiting1", w.ended()).await;
        let _posted = w.board.post(spec("waiting1"));
        let swept = w.sweep().await;
        assert_eq!(swept, Swept { kept: 2, runs: BTreeSet::from([7]), ..Swept::default() });
        assert_eq!(w.provider.running(), vec![resumed, here]);
        assert_eq!((w.booked("resumed1").await, w.booked("waiting1").await), (OPEN, OPEN));
    }

    #[tokio::test]
    async fn a_booking_whose_machine_is_on_no_list_yet_is_kept() {
        let mut w = World::new().await;
        w.book("starting", RunState::Open(7)).await;
        w.book("justnow1", w.ended()).await;
        w.book("notime01", RunState::Ended(None)).await;
        let swept = w.sweep().await;
        let unsure = vec![("justnow1".to_owned(), ON_WAY), ("notime01".to_owned(), ON_WAY)];
        assert_eq!(swept, Swept { kept: 1, runs: BTreeSet::from([7]), unsure, ..Swept::default() });
        for id in ["starting", "justnow1", "notime01"] {
            assert_eq!(w.booked(id).await, OPEN, "{id}");
        }
    }

    /// Long after the run ended: no machine was made, or one was whose start got no answer and that has ended since.
    #[tokio::test]
    async fn a_booking_without_a_machine_is_closed_once_none_can_come() {
        let mut w = World::new().await;
        w.book("nevermad", w.ended()).await;
        w.book("lostmade", w.ended()).await;
        let lost = w.start("lostmade").await;
        w.clock.advance(Duration::from_mins(30));
        w.provider.exit(&lost, true);
        let swept = w.sweep().await;
        assert_eq!((swept.unsure, swept.failed, swept.stopped), (vec![], vec![], vec![]));
        assert_eq!(w.booked("nevermad").await, (true, None), "no machine, no cost");
        assert_eq!(w.booked("lostmade").await, (true, Some(Cents(5))));
    }

    #[tokio::test]
    async fn a_start_whose_answer_was_lost_is_found_by_its_label() {
        let mut w = World::new().await;
        w.book("lost0001", w.ended()).await;
        w.provider.lose_starts(1);
        let job = Job { id: "lost0001".to_owned(), size: Size::PERFORMANCE_2X, time_limit: LIMIT, env: Vec::new(), pool: None };
        assert!(w.provider.start(&job).await.is_err());
        w.clock.advance(Duration::from_hours(1));
        assert_eq!(w.sweep().await.stopped.len(), 1);
        assert_eq!(w.booked("lost0001").await, (true, Some(Cents(9))));
    }

    /// Stopped machines: a slot's whose last job was settled, and one whose booking its run left open.
    #[tokio::test]
    async fn an_idle_warm_slot_is_never_stopped() {
        let mut w = World::new().await;
        let settled = w.run("settled1", w.ended()).await;
        let left = w.run("leftopen", w.ended()).await;
        w.clock.advance(Duration::from_mins(30));
        w.provider.exit(&settled, false);
        w.provider.exit(&left, false);
        w.bookings.settle("settled1", Cents(5)).await.expect("settled");
        w.clock.advance(Duration::from_mins(30));
        w.provider.fail_stops(1);
        let swept = w.sweep().await;
        assert_eq!(swept, Swept { closed: vec![("leftopen".to_owned(), Cents(5))], ..Swept::default() }, "and no stop was asked for");
    }

    /// A slot that has gone on to another job: that job's machine is kept, and the first one's cost is unknown.
    #[tokio::test]
    async fn a_slot_that_works_for_another_job_is_kept() {
        let mut w = World::new().await;
        let slot = w.run("first001", w.ended()).await;
        w.provider.exit(&slot, false);
        w.book("second01", RunState::Open(7)).await;
        w.provider.reuse(&slot, "second01");
        let swept = w.sweep().await;
        assert_eq!((swept.stopped, swept.unsure), (vec![], vec![("first001".to_owned(), RELABELED)]));
        assert_eq!(w.provider.running(), vec![slot.clone()]);
        assert_eq!((w.booked("first001").await, w.booked("second01").await), (OPEN, OPEN));
        // The second's label didn't go on, but its booking names the machine.
        w.bookings.placed("second01", &slot.0).await.expect("placed");
        w.provider.reuse(&slot, "first001");
        let swept = w.sweep().await;
        assert_eq!((swept.stopped, swept.unsure), (vec![], vec![("first001".to_owned(), SHARED)]));
        // Once it has stopped, the first closes at the most it could have cost.
        w.provider.reuse(&slot, "second01");
        w.provider.exit(&slot, false);
        assert_eq!(w.sweep().await.closed, vec![("first001".to_owned(), Cents(9))]);
        assert_eq!(w.booked("second01").await, OPEN);
    }

    #[tokio::test]
    async fn a_machine_mek_didnt_make_or_has_no_booking_for_is_kept() {
        let w = World::new().await;
        let foreign = w.provider.foreign("another-runner");
        let other = w.start("prewarm-ab12_0").await;
        let swept = w.sweep().await;
        assert_eq!(swept, Swept { foreign: 1, unsure: vec![("prewarm-ab12_0".to_owned(), NO_BOOKING)], ..Swept::default() });
        assert_eq!(w.provider.running(), vec![foreign, other]);
    }

    /// A box run is of no run in mek-runs: only the mek that started it knows whether somebody waits.
    #[tokio::test]
    async fn a_job_of_no_known_run_is_kept_until_its_machine_has_ended() {
        let mut w = World::new().await;
        let machine = w.run("boxrun01", None).await;
        w.clock.advance(Duration::from_mins(30));
        let swept = w.sweep().await;
        assert_eq!(swept, Swept { unsure: vec![("boxrun01".to_owned(), NO_RUN)], ..Swept::default() });
        assert_eq!(w.provider.running(), vec![machine.clone()]);
        w.provider.exit(&machine, true);
        w.clock.advance(Duration::from_hours(2));
        assert_eq!(w.sweep().await.closed, vec![("boxrun01".to_owned(), Cents(5))]);
    }

    /// Its job was settled, but the stop after it failed.
    #[tokio::test]
    async fn a_machine_that_runs_on_after_its_booking_closed_is_stopped() {
        let mut w = World::new().await;
        let machine = w.run("settled1", w.ended()).await;
        w.bookings.settle("settled1", Cents(3)).await.expect("settled");
        // Another mek may be starting a job on it whose label isn't on yet.
        w.book("starting", RunState::Open(7)).await;
        assert_eq!(w.sweep().await.unsure, vec![("settled1".to_owned(), UNPLACED)]);
        w.bookings.release("starting").await.expect("released");
        assert_eq!(w.sweep().await.stopped, vec![(machine, "settled1".to_owned())]);
        assert_eq!(w.booked("settled1").await, (true, Some(Cents(3))), "the cost stays");
    }

    #[tokio::test]
    async fn a_provider_that_fails_halfway_leaves_the_rest_to_the_next_sweep() {
        let mut w = World::new().await;
        w.provider.fail_lists(1);
        assert!(matches!(w.try_sweep().await, Err(SweepError::List(_))));
        w.run("orphan01", w.ended()).await;
        w.run("orphan02", w.ended()).await;
        w.run("orphan03", w.ended()).await;
        w.clock.advance(Duration::from_mins(30));
        w.provider.fail_stops(1);
        w.provider.slow_stops(1);
        let swept = w.sweep().await;
        assert_eq!(swept.failed.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["orphan01", "orphan02"], "{swept:?}");
        assert_eq!(swept.closed, vec![("orphan03".to_owned(), Cents(5))]);
        assert_eq!((w.booked("orphan01").await, w.booked("orphan02").await), (OPEN, OPEN), "no cost is made up");
        let swept = w.sweep().await;
        assert_eq!((swept.closed.len(), swept.failed.len()), (2, 0));
        assert_eq!(w.provider.running(), vec![]);
    }

    /// The provider has forgotten the machine: the most it could have cost, so the limit holds.
    #[tokio::test]
    async fn a_machine_the_provider_forgot_closes_at_the_most() {
        let mut w = World::new().await;
        let machine = w.run("orphan01", w.ended()).await;
        w.provider.forget(&machine);
        w.sweep().await;
        assert_eq!(w.booked("orphan01").await, (true, Some(Cents(9))));
    }

    #[tokio::test]
    async fn failed_reads_stop_nothing() {
        let mut w = World::new().await;
        w.run("orphan01", w.ended()).await;
        let swept = sweep(&w.provider, &w.bookings, &w.board, w.clock.unix(), async |_| Err("down".to_owned())).await;
        assert_eq!(swept, Err(SweepError::Runs("down".to_owned())));
        assert_eq!((w.provider.running().len(), w.booked("orphan01").await), (1, OPEN));
    }

    /// The job ends by itself, and its own mek settles it, after the sweep has read that it is open: one cost stays.
    #[tokio::test]
    async fn a_job_that_ends_during_the_sweep_closes_once() {
        let mut w = World::new().await;
        let machine = w.run("orphan01", w.ended()).await;
        w.clock.advance(Duration::from_mins(30));
        let runs = async |_| {
            w.provider.exit(&machine, true);
            w.bookings.settle("orphan01", Cents(5)).await.expect("settled");
            w.clock.advance(Duration::from_hours(5));
            Ok(w.runs.clone())
        };
        let swept = sweep(&w.provider, &w.bookings, &w.board, w.clock.unix(), runs).await.expect("swept");
        assert_eq!((swept.stopped, swept.failed), (vec![], vec![]));
        assert_eq!(w.booked("orphan01").await, (true, Some(Cents(5))));
        let month = w.bookings.month("o", crate::money::Month::of(w.clock.unix())).await.expect("month");
        assert_eq!((month.settled, month.booked), (Cents(5), Cents::ZERO));
    }

    /// The listing comes first: a machine booked and started after it is not in it, whatever is read later.
    #[tokio::test]
    async fn a_machine_started_after_the_listing_is_kept() {
        let mut w = World::new().await;
        w.book("orphan01", w.ended()).await;
        let runs = async |_| {
            w.start("late0001").await;
            Ok(w.runs.clone())
        };
        let swept = sweep(&w.provider, &w.bookings, &w.board, w.clock.unix(), runs).await.expect("swept");
        assert_eq!((swept.stopped, w.provider.running().len()), (vec![], 1));
    }
}
