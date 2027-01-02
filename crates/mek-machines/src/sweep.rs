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
    /// The same of a run of main's. A job of it that this mek has goes on to its end: it can work for later runs, as one
    /// that keeps main's crates does.
    EndedMain(Option<Duration>),
}

/// What a sweep did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Swept {
    /// Machines it stopped, with the booking each was started for.
    pub stopped: Vec<(MachineId, String)>,
    /// Bookings it closed, each with its cost.
    pub closed: Vec<(String, Cents)>,
    /// Open bookings somebody waits for, and those of this mek's jobs that haven't ended.
    pub kept: usize,
    /// The open runs that the kept bookings are for, this mek's own jobs apart: when one ends, a sweep may find more.
    pub runs: BTreeSet<i64>,
    /// When a sweep can first tell more of a booking whose machine may still be on its way, since the Unix epoch.
    pub later: Option<Duration>,
    /// Machines without mek's label, left alone.
    pub foreign: usize,
    /// Bookings, and machines by their label, that were left because mek can't tell, each with the reason.
    pub unsure: Vec<(String, &'static str)>,
    /// Bookings, and machines by their label, for which a call failed; the next sweep tries again.
    pub failed: Vec<(String, String)>,
}

impl Swept {
    /// Notes that a sweep at `at` can tell more.
    fn later(&mut self, at: Option<Duration>) {
        self.later = self.later.into_iter().chain(at).min();
    }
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
const UNPLACED: &str = "nobody waits for its job, but another open booking has no machine yet, and this could be its";

/// One sweep of `provider`'s machines and the open bookings. `board` has the jobs this mek waits for, `now` is the time
/// since the Unix epoch, and `runs` tells the run of each of the jobs it is given, leaving out those it doesn't know.
/// `unnamed` is kept from one sweep to the next: when one first saw each booking of no known run that names no machine.
pub async fn sweep<P, F, Fut>(
    provider: &P,
    bookings: &dyn Bookings,
    board: &Board,
    now: Duration,
    unnamed: &mut BTreeMap<String, Duration>,
    runs: F,
) -> Result<Swept, SweepError>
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
    unnamed.retain(|id, _| open.iter().any(|b| b.id == *id));
    let mut swept = Swept::default();
    let (mut over, mut unknown) = (Vec::new(), Vec::new());
    // The machines of the bookings that stay open, whatever their label says: a label can fail to go on.
    let mut protected: BTreeSet<&str> = BTreeSet::new();
    let mut unplaced = false;
    for b in &open {
        let state = runs.get(&b.job);
        match state {
            _ if board.has(&b.id) => {
                // A run that has ended never opens again. The job's own end stops its machine and closes the booking.
                if matches!(state, Some(RunState::Ended(_))) {
                    board.unwant(&b.id);
                }
                swept.kept = swept.kept.saturating_add(1);
            }
            Some(RunState::Open(run)) => {
                swept.kept = swept.kept.saturating_add(1);
                swept.runs.insert(*run);
            }
            Some(RunState::Ended(at) | RunState::EndedMain(at)) => {
                over.push((b, *at));
                continue;
            }
            None => {
                // From when on its machine can't be on its way any more: a booking doesn't say when it was made.
                let tells = match b.machine {
                    Some(_) => Duration::ZERO,
                    None => unnamed.entry(b.id.clone()).or_insert(now).saturating_add(ON_ITS_WAY),
                };
                unknown.push((b, tells));
                if b.machine.is_none() && tells <= now {
                    continue;
                }
            }
        }
        protected.extend(b.machine.as_deref());
        unplaced |= b.machine.is_none() && !listed.iter().any(|m| m.job.as_ref() == Some(&b.id));
    }
    let sweep = Sweep { provider, bookings, protected, unplaced, now };
    for (b, tells) in unknown {
        sweep.unknown(b, tells, &mut swept).await;
    }
    for (b, at) in over {
        sweep.over(b, at, &listed, &mut swept).await;
    }
    let ids: BTreeSet<&str> = open.iter().map(|b| b.id.as_str()).collect();
    for m in &listed {
        match m.job.as_deref().filter(|j| !j.is_empty()) {
            None => swept.foreign = swept.foreign.saturating_add(1),
            // This mek's own job can have had its booking closed as its next attempt began.
            Some(id) if !ids.contains(id) && !board.has(id) && matches!(m.state, State::Starting | State::Running) => {
                sweep.closed(m, id, &mut swept).await;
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
    /// A booking that stays open has no machine yet: a reused one could be its, whose label didn't go on.
    unplaced: bool,
    now: Duration,
}

impl<P: List> Sweep<'_, P> {
    /// An open booking of no known run: closed if its machines have ended, which takes nothing from whoever waits. If it
    /// names none, that can be told from `tells` on.
    async fn unknown(&self, b: &Booked, tells: Duration, swept: &mut Swept) {
        if self.now < tells {
            swept.unsure.push((b.id.clone(), NO_RUN));
            return swept.later(Some(tells));
        }
        let mut machines: BTreeSet<MachineId> = b.machine.clone().map(MachineId).into_iter().collect();
        match self.provider.made_for(&b.id).await {
            Ok(made) => machines.extend(made),
            Err(e) => return swept.failed.push((b.id.clone(), e.to_string())),
        }
        let mut cost = if machines.is_empty() { b.most } else { Cents::ZERO };
        for machine in machines {
            let here = match self.provider.look(&machine, &b.id).await {
                Ok(Work::Over { cost, .. }) => cost,
                // It has run another job since, or is gone.
                Ok(Work::Another { running: false }) | Err(ProviderError::Unknown(_)) => b.most,
                Ok(Work::Going { .. } | Work::Another { running: true }) => return swept.unsure.push((b.id.clone(), NO_RUN)),
                Err(e) => return swept.failed.push((b.id.clone(), e.to_string())),
            };
            cost = Cents(cost.0.saturating_add(here.0));
        }
        self.close(b, cost, swept).await;
    }

    /// An open booking whose run ended `at`: nobody waits for its machine.
    async fn over(&self, b: &Booked, at: Option<Duration>, listed: &[Listed], swept: &mut Swept) {
        let mut machines: BTreeSet<MachineId> = b.machine.clone().map(MachineId).into_iter().collect();
        // A stopped one that is reused may have its label for a start that is still on its way, or that was refused.
        let its = |m: &&Listed| m.job.as_ref() == Some(&b.id) && (m.state != State::Stopped || !m.reused);
        machines.extend(listed.iter().filter(its).map(|m| m.id.clone()));
        if machines.is_empty() {
            let tells = at.map(|at| at.saturating_add(ON_ITS_WAY));
            if tells.is_none_or(|tells| self.now < tells) {
                swept.unsure.push((b.id.clone(), ON_WAY));
                swept.later(tells);
                return;
            }
            match self.provider.made_for(&b.id).await {
                // No proof that none started: its slot may have gone on to another job, or the provider forgot it.
                Ok(made) if made.is_empty() => return self.close(b, b.most, swept).await,
                Ok(made) => machines.extend(made),
                Err(e) => return swept.failed.push((b.id.clone(), e.to_string())),
            }
        } else {
            // With those that are gone, which no listing shows.
            match self.provider.made_for(&b.id).await {
                Ok(made) => machines.extend(made),
                Err(e) => return swept.failed.push((b.id.clone(), e.to_string())),
            }
        }
        // More than one only when a start was refused halfway, or got no answer: the booking pays for all.
        let (mut cost, mut left) = (Cents::ZERO, false);
        for machine in machines {
            let here = match self.provider.look(&machine, &b.id).await {
                Ok(Work::Going { .. }) if self.protected.contains(machine.0.as_str()) => {
                    swept.unsure.push((b.id.clone(), SHARED));
                    left = true;
                    continue;
                }
                Ok(Work::Going { .. }) if self.unplaced && listed.iter().any(|m| m.id == machine && m.reused) => {
                    swept.unsure.push((b.id.clone(), UNPLACED));
                    swept.later(Some(self.now.saturating_add(ON_ITS_WAY)));
                    left = true;
                    continue;
                }
                Ok(Work::Going { .. }) => self.provider.end(&machine, &b.id).await,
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
                Ok(Work::Going { .. } | Work::Another { running: true }) => {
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
            self.close(b, cost, swept).await;
        }
    }

    /// A running machine whose label `id` is of no open booking.
    async fn closed(&self, m: &Listed, id: &str, swept: &mut Swept) {
        let machine = &m.id;
        let why = match self.bookings.get(id).await {
            Ok(Some(b)) if !b.closed => return,
            Ok(Some(_)) if self.protected.contains(machine.0.as_str()) => SHARED,
            Ok(Some(_)) if self.unplaced && m.reused => {
                swept.later(Some(self.now.saturating_add(ON_ITS_WAY)));
                UNPLACED
            }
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

    /// Closes `b` at `cost`. One that its own job closed meanwhile keeps its cost.
    async fn close(&self, b: &Booked, cost: Cents, swept: &mut Swept) {
        match self.bookings.settle(&b.id, cost).await {
            Ok(()) => swept.closed.push((b.id.clone(), cost)),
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
        unnamed: std::sync::Mutex<BTreeMap<String, Duration>>,
    }

    impl World {
        async fn new() -> World {
            let clock = Arc::new(Fake::at_unix(1_766_000_000));
            let bookings = MemBookings::new();
            bookings.set_budget("o", Budget { limit: Cents(2_600), server: Cents::ZERO, warns: false }).await.expect("budget");
            let board = Board::new(b"a secret of thirty-two characters".to_vec());
            let (runs, unnamed) = (BTreeMap::new(), std::sync::Mutex::default());
            World { provider: FakeProvider::new(clock.clone()), clock, bookings, board, runs, unnamed }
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
            let mut unnamed = std::mem::take(&mut *mek_core::clock::lock(&self.unnamed));
            let swept = sweep(&self.provider, &self.bookings, &self.board, self.clock.unix(), &mut unnamed, runs).await;
            *mek_core::clock::lock(&self.unnamed) = unnamed;
            swept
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
            tree: None,
            packages: None,
            network: Network::None,
            handoff: None,
            round: 0,
            parts: Vec::new(),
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

    /// A run that is open in the database, this mek's or the other's, and a job on this mek's board. If that one's run has
    /// ended, the job is told so, and ends by itself; not if the run was main's.
    #[tokio::test]
    async fn a_machine_somebody_waits_for_is_kept() {
        let mut w = World::new().await;
        let resumed = w.run("resumed1", RunState::Open(7)).await;
        let here = w.run("waiting1", w.ended()).await;
        let _posted = w.board.post(spec("waiting1"));
        w.runs.insert("job-waiting1".to_owned(), RunState::EndedMain(None));
        w.sweep().await;
        assert_eq!(w.board.going_on().len(), 1, "main's job works on");
        w.runs.insert("job-waiting1".to_owned(), w.ended());
        let swept = w.sweep().await;
        let kept = || Swept { kept: 2, runs: BTreeSet::from([7]), ..Swept::default() };
        assert_eq!(swept, kept());
        assert_eq!(w.sweep().await, kept());
        assert_eq!(w.board.going_on(), [], "no later mek asks for its log");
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
        let later = Some(w.clock.unix().saturating_add(ON_ITS_WAY));
        assert_eq!(swept, Swept { kept: 1, runs: BTreeSet::from([7]), unsure, later, ..Swept::default() });
        for id in ["starting", "justnow1", "notime01"] {
            assert_eq!(w.booked(id).await, OPEN, "{id}");
        }
    }

    /// mek died between a machine's start and the write that names it, and the machine ended by itself. While its start may
    /// still be on its way nothing is closed; then it closes at the machine's cost.
    #[tokio::test]
    async fn a_machine_that_ended_before_its_booking_named_it_is_paid() {
        let mut w = World::new().await;
        w.book("cutoff01", w.ended()).await;
        let slot = w.start("cutoff01").await;
        w.provider.reuse(&slot, "cutoff01");
        w.clock.advance(Duration::from_mins(10));
        w.provider.exit(&slot, false);
        let swept = w.sweep().await;
        assert_eq!((&swept.unsure, &swept.closed), (&vec![("cutoff01".to_owned(), ON_WAY)], &vec![]));
        assert_eq!(swept.later, Some(w.clock.unix().saturating_add(Duration::from_mins(5))), "when it can be told");
        w.clock.advance(Duration::from_mins(5));
        assert_eq!(w.sweep().await.closed, vec![("cutoff01".to_owned(), Cents(2))]);
    }

    /// The same, but by then the slot has worked for another job, or the provider forgot the machine, or none was ever
    /// made: these look alike, so none of them is free.
    #[tokio::test]
    async fn a_booking_is_never_closed_at_nothing_without_proof() {
        let mut w = World::new().await;
        for id in ["cutoff01", "cutoff02", "nevermad"] {
            w.book(id, w.ended()).await;
        }
        let (slot, gone) = (w.start("cutoff01").await, w.start("cutoff02").await);
        w.provider.reuse(&slot, "cutoff01");
        w.provider.exit(&slot, false);
        w.provider.forget(&gone);
        assert_eq!(w.sweep().await.unsure.len(), 3);
        w.provider.reuse(&slot, "another1");
        w.provider.exit(&slot, false);
        w.clock.advance(Duration::from_mins(30));
        let swept = w.sweep().await;
        assert_eq!((swept.unsure, swept.failed, swept.stopped), (vec![], vec![], vec![]));
        for id in ["cutoff01", "cutoff02", "nevermad"] {
            assert_eq!(w.booked(id).await, (true, Some(Cents(9))), "{id}: the most it could cost");
        }
    }

    /// One made for this job alone is nobody else's: as soon as it has stopped, its cost is known.
    #[tokio::test]
    async fn a_stopped_machine_made_for_one_job_is_paid_at_once() {
        let mut w = World::new().await;
        w.book("cutoff01", w.ended()).await;
        let machine = w.start("cutoff01").await;
        w.clock.advance(Duration::from_mins(10));
        w.provider.exit(&machine, false);
        assert_eq!(w.sweep().await.closed, vec![("cutoff01".to_owned(), Cents(2))]);
    }

    /// One that removed itself is still known by its job.
    #[tokio::test]
    async fn a_booking_whose_lost_machine_is_still_known_closes_at_its_cost() {
        let mut w = World::new().await;
        w.book("lostmade", w.ended()).await;
        let lost = w.start("lostmade").await;
        w.clock.advance(Duration::from_mins(30));
        w.provider.exit(&lost, true);
        w.sweep().await;
        assert_eq!(w.booked("lostmade").await, (true, Some(Cents(5))));
    }

    /// A slot runs on under an ended job's label, while a job of an open run has no machine yet: it could be that job's,
    /// whose label didn't go on. A machine made for one job can't be.
    #[tokio::test]
    async fn a_reused_machine_is_kept_while_an_open_run_waits_for_one() {
        let mut w = World::new().await;
        let slot = w.run("first001", w.ended()).await;
        w.provider.reuse(&slot, "first001");
        let single = w.run("single01", w.ended()).await;
        w.book("second01", RunState::Open(7)).await;
        let swept = w.sweep().await;
        assert_eq!(swept.unsure, vec![("first001".to_owned(), UNPLACED)]);
        assert_eq!((swept.stopped, swept.runs), (vec![(single, "single01".to_owned())], BTreeSet::from([7])));
        w.runs.insert("job-second01".to_owned(), w.ended());
        assert_eq!(w.sweep().await.stopped, vec![(slot, "first001".to_owned())]);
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
        w.provider.reuse(&machine, "settled1");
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
        let swept = sweep(&w.provider, &w.bookings, &w.board, w.clock.unix(), &mut BTreeMap::new(), async |_| Err("down".to_owned())).await;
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
        let swept = sweep(&w.provider, &w.bookings, &w.board, w.clock.unix(), &mut BTreeMap::new(), runs).await.expect("swept");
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
        let swept = sweep(&w.provider, &w.bookings, &w.board, w.clock.unix(), &mut BTreeMap::new(), runs).await.expect("swept");
        assert_eq!((swept.stopped, w.provider.running().len()), (vec![], 1));
    }

    /// A box run's job is of no run. Its start got no answer, or mek died before it named the machine: for a while the
    /// booking may still get one, and any slot could be it; then it is closed, and the slots are swept again.
    #[tokio::test]
    async fn a_booking_of_no_run_with_no_machine_is_closed_and_holds_up_no_slot() {
        let mut w = World::new().await;
        w.book("boxlost1", None).await;
        let slot = w.run("first001", w.ended()).await;
        w.provider.reuse(&slot, "first001");
        assert_eq!(w.sweep().await.stopped, vec![]);
        w.clock.advance(Duration::from_mins(14));
        assert_eq!(w.sweep().await.stopped, vec![], "it may still come");
        w.clock.advance(Duration::from_mins(1));
        assert_eq!(w.sweep().await.stopped, vec![(slot, "first001".to_owned())]);
        assert_eq!(w.booked("boxlost1").await, (true, Some(Cents(9))));
    }

    /// The same, but its machine is there: while it runs, only the mek that started it knows who waits.
    #[tokio::test]
    async fn a_machine_of_no_run_is_paid_once_it_has_ended() {
        let mut w = World::new().await;
        w.book("boxlost1", None).await;
        let machine = w.start("boxlost1").await;
        w.sweep().await;
        w.clock.advance(Duration::from_mins(30));
        assert_eq!((w.sweep().await.stopped, w.booked("boxlost1").await), (vec![], OPEN));
        w.provider.exit(&machine, true);
        w.sweep().await;
        assert_eq!(w.booked("boxlost1").await, (true, Some(Cents(5))));
    }

    /// Two attempts of one job share its booking, and each may have made a machine: it pays for both, the one that
    /// removed itself included.
    #[tokio::test]
    async fn a_booking_pays_for_every_machine_found_for_it() {
        let mut w = World::new().await;
        w.book("twice001", w.ended()).await;
        let first = w.start("twice001").await;
        let second = w.start("twice001").await;
        w.bookings.placed("twice001", &second.0).await.expect("placed");
        w.clock.advance(Duration::from_mins(30));
        w.provider.exit(&first, true);
        assert_eq!(w.sweep().await.stopped, vec![(second, "twice001".to_owned())]);
        assert_eq!(w.booked("twice001").await, (true, Some(Cents(10))));
    }

    /// A sweep closed a job's booking just as its next attempt took it over: that attempt's machine is waited for.
    #[tokio::test]
    async fn a_machine_this_mek_waits_for_is_kept_though_its_booking_is_closed() {
        let mut w = World::new().await;
        w.run("closed01", w.ended()).await;
        w.bookings.settle("closed01", Cents(9)).await.expect("closed");
        let _posted = w.board.post(spec("closed01"));
        assert_eq!(w.sweep().await.stopped, vec![]);
        w.board.forget("closed01");
        assert_eq!(w.sweep().await.stopped.len(), 1);
    }
}
