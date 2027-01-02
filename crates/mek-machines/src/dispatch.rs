//! Runs one job on a machine and pays for it: book the tenant's money, post the spec on the
//! [`Board`], start a machine that runs `mek job`, wait for its report, stop the machine and settle
//! the booking at what it cost.
//!
//! What can go wrong, and what is left: a refused booking starts nothing; a refused start gives the
//! booking back; a start whose outcome is unknown (the provider may have made the machine) keeps the
//! booking open for the job's next attempt or the sweep, which find the machine by its label. A machine
//! that never reports is stopped at its limit and paid for.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mek_core::clock::{SharedClock, lock};
use mek_core::idgen::IdGen;
use tokio::sync::oneshot;

use crate::board::{Board, Posted};
use crate::bookings::{Ask, BookingError, Bookings, Over};
use crate::job::{Report, Spec};
use crate::ledger::Refusal;
use crate::money::{Cents, Size};
use crate::provider::{Job, List, MachineId, ProviderError, Work};
use crate::sweep::{RunState, SweepError, Swept};

/// Time a machine gets beyond its command's limit: booting, fetching the source and the `prepare`
/// commands. Paid for, so kept short.
pub const GRACE: Duration = Duration::from_mins(5);

/// How often [`Dispatcher::resume`] asks the provider about a machine before it gives up, and the pause between.
const LOOKS: u32 = 5;
const LOOK_AGAIN: Duration = Duration::from_secs(2);

/// What a job asks for.
#[derive(Debug)]
pub struct Request {
    /// Whose limit pays.
    pub tenant: String,
    /// The job in mek-runs, for the booking.
    pub job: String,
    /// The machine.
    pub size: Size,
    /// The spec; its `id` is replaced by the booking's.
    pub spec: Spec,
    /// The repository, for a warm slot ([`Job::pool`]).
    pub pool: Option<crate::provider::Pool>,
    /// What names this dispatch across restarts of mek, such as the run's job and its attempt: the booking's id
    /// is derived from it, so a mek that starts again in the middle of the job finds its machine still running
    /// and takes its report instead of starting another ([`Dispatcher::run`]). `None`: a random id.
    pub key: Option<String>,
    /// Gets the job's end as soon as its machine has reported, for an answer that doesn't wait until the machine is
    /// stopped and the booking settled (#408): [`Dispatcher::run`] goes on to do both, so its future must still be run
    /// to its end. What is sent has no [`Timing::settle_ms`], and its cost is the price of the time mek saw the machine
    /// run. Nothing is sent for a job with no report.
    pub reported: Option<oneshot::Sender<Done>>,
}

/// The booking id for `key` of `tenant`: 32 hex digits of their SHA-256, a valid booking and job id.
#[must_use]
pub fn stable_id(tenant: &str, key: &str) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(tenant.as_bytes());
    ctx.update(b"\0");
    ctx.update(key.as_bytes());
    ctx.finish().as_ref().iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// How a dispatched job ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Done {
    /// The booking's id, which is the job's on the machine.
    pub id: String,
    pub machine: MachineId,
    /// The machine's report; `None` when it never sent one before its limit.
    pub report: Option<Report>,
    /// The log as it came, and how many bytes past its cap were dropped.
    pub log: Vec<u8>,
    pub dropped: usize,
    /// What the booking was settled at, or an estimate before that ([`Request::reported`]).
    pub cost: Cents,
    /// The tenant's month past its limit when this was booked, for a budget that only warns; `None` too
    /// for a job taken over from a mek that stopped.
    pub over: Option<Over>,
    /// Where mek's own part of the time went, beside the machine's [`Report::phases`].
    pub timing: Timing,
}

/// mek's side of a job's time, in milliseconds: with the machine's phases, every millisecond from dispatch to
/// answer is attributed, but for a job that was [taken over](TakenOver).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timing {
    /// Booking the job and starting its machine: the provider's calls (for Fly, a slot's update and start).
    pub start_ms: u64,
    /// Of `start_ms`, the provider's calls by kind ([`crate::provider::steps_text`]); empty when it made none it timed.
    pub start_steps: String,
    /// From the machine's start to its report: its boot, then the phases it reports, then the report's way back. Of a job
    /// that was [taken over](TakenOver), its start too, or only a part.
    pub report_ms: u64,
    /// Stopping the machine, asking what it cost and settling the booking; 0 when the answer didn't wait for it
    /// ([`Request::reported`]).
    pub settle_ms: u64,
    /// Whether an earlier attempt began the job, and what `report_ms` is then.
    pub taken_over: Option<TakenOver>,
}

/// What [`Timing::report_ms`] counts from for a job that an earlier attempt began: one of a mek that stopped since, or
/// one of this mek whose start got no clear answer. Its `start_ms` is 0: how long the start took went with that attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TakenOver {
    /// Its booking: the start is in `report_ms`.
    Booked,
    /// The takeover, as nothing says when it began: the job took longer than `report_ms`, which is at least what the
    /// machine says of its own phases.
    Unknown,
}

/// Why a job got no machine.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    /// The booking was refused: the tenant's limit, no budget, or the store.
    #[error("no booking: {0}")]
    Booking(#[from] BookingError),
    /// The provider refused or failed to start a machine.
    #[error("no machine: {0}")]
    Start(ProviderError),
}

/// What [`Dispatcher::settle_earlier`] found, and what it paid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Earlier {
    /// No booking: no earlier start dispatched it.
    NoBooking,
    /// Already closed.
    Closed,
    /// Open, and it names no machine: one may have started all the same, so it is left to the sweep.
    Unnamed,
    /// Its machine ended; paid what it cost.
    Ended(Cents),
    /// Its machine was running and is stopped; paid what it cost.
    Stopped(Cents),
    /// The provider has no such machine, or it works for another job now; paid the most it could cost.
    Gone(Cents),
}

/// Which attempt at a job started the machine mek waits for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Attempt {
    /// The job's first: no other machine can have its label.
    First,
    /// This one, after an earlier one that may have made a machine too.
    Next,
    /// An earlier one.
    Adopted,
}

/// Who began a job that mek waits for.
#[derive(Clone, Copy)]
enum Began {
    Here,
    /// An earlier attempt, of this mek or one before it, which booked it then, if that is known.
    Earlier(Option<Duration>),
}

/// A job whose machine has started, until its booking is settled.
struct Started {
    id: String,
    machine: MachineId,
    posted: Posted,
    size: Size,
    limit: Duration,
    attempt: Attempt,
    over: Option<Over>,
    start_ms: u64,
    start_steps: String,
    began: Began,
    reported: Option<oneshot::Sender<Done>>,
}

/// Starts machines for jobs, within each tenant's budget.
pub struct Dispatcher<P> {
    provider: P,
    bookings: Arc<dyn Bookings>,
    board: Arc<Board>,
    clock: SharedClock,
    ids: Arc<dyn IdGen>,
    /// The address machines reach mek at, as `MEK_URL`.
    server: String,
    /// The last sweep left something to do, or a start since then left its booking open.
    unsettled: AtomicBool,
    /// Told when a job's end left something to the sweep, maybe after its run's end: nothing else would say so.
    left: tokio::sync::Notify,
    /// When a sweep first saw each booking of no known run that names no machine ([`crate::sweep()`]).
    unnamed: std::sync::Mutex<BTreeMap<String, Duration>>,
}

impl<P: List> Dispatcher<P> {
    /// A dispatcher whose machines call mek back at `server`.
    pub fn new(provider: P, bookings: Arc<dyn Bookings>, board: Arc<Board>, clock: SharedClock, ids: Arc<dyn IdGen>, server: &str) -> Self {
        let server = server.to_owned();
        Dispatcher {
            provider,
            bookings,
            board,
            clock,
            ids,
            server,
            unsettled: AtomicBool::default(),
            left: tokio::sync::Notify::new(),
            unnamed: std::sync::Mutex::default(),
        }
    }

    /// The provider, for the sweep.
    pub fn provider(&self) -> &P {
        &self.provider
    }

    /// One sweep ([`crate::sweep()`]) of this dispatcher's machines and every open booking; `runs` as there.
    pub async fn sweep<F, Fut>(&self, runs: F) -> Result<Swept, SweepError>
    where
        F: FnOnce(Vec<String>) -> Fut,
        Fut: Future<Output = Result<BTreeMap<String, RunState>, String>>,
    {
        // Before the sweep: a start that fails while it goes on counts for the next one.
        self.unsettled.store(false, Ordering::Relaxed);
        let mut unnamed = std::mem::take(&mut *lock(&self.unnamed));
        let swept = crate::sweep::sweep(&self.provider, &*self.bookings, &self.board, self.clock.unix(), &mut unnamed, runs).await;
        *lock(&self.unnamed) = unnamed;
        if swept.as_ref().map_or(true, |swept| !swept.failed.is_empty()) {
            self.unsettled.store(true, Ordering::Relaxed);
        }
        swept
    }

    /// Whether a sweep has something to do that the last one left: it failed, or a start since then got no clear answer
    /// and its booking is open.
    pub fn unsettled(&self) -> bool {
        self.unsettled.load(Ordering::Relaxed)
    }

    /// Resolves when a job's end has left something to a sweep since the last time.
    pub async fn left(&self) {
        self.left.notified().await;
    }

    /// Notes that a job's end left something to the sweep: after the job is off the board, or a sweep that still sees it
    /// there passes it over and clears the note.
    fn leave_to_sweep(&self) {
        self.unsettled.store(true, Ordering::Relaxed);
        self.left.notify_one();
    }

    /// Runs `request` on a machine, to its report or its limit. With a [`Request::key`] whose booking is open and
    /// whose machine still runs, an earlier start of mek dispatched it and stopped before its report: this takes
    /// that machine's report (its token is the same) rather than starting another.
    ///
    /// An open booking that names no machine is of an attempt that got no answer, or of a mek that died before it wrote
    /// the name. This attempt goes on with that booking, so one maximum is held for the key, and takes over a machine
    /// that works for it. The booking then pays for every machine found for it.
    pub async fn run(&self, request: Request) -> Result<Done, DispatchError> {
        let limit = Duration::from_secs(request.spec.time_limit_secs).saturating_add(GRACE);
        if let Some(key) = &request.key {
            let id = stable_id(&request.tenant, key);
            match self.bookings.get(&id).await? {
                None => return self.start(id, request, limit).await,
                // Two of this mek's jobs with one key at a time, or one that has answered and isn't settled yet: each has
                // its own booking.
                Some(_) if self.board.has(&id) => {}
                Some(booked) if !booked.closed => {
                    if let Some(machine) = booked.machine.map(MachineId) {
                        if matches!(self.provider.look(&machine, &id).await, Ok(Work::Going { stopping: false })) {
                            return Ok(self.adopt(id, machine, request, limit, booked.at).await);
                        }
                        // What can't be told costs the most it could, so the limit holds.
                        let cost = match (self.ended(&id, &machine, booked.most).await, self.others(&id, &machine).await) {
                            (Ok(cost), Ok(others)) => sum(cost, others),
                            _ => booked.most,
                        };
                        if !self.close(&id, cost).await {
                            self.leave_to_sweep();
                        }
                    } else if booked.size == request.size.name && request.size.cost(limit).is_some_and(|most| most <= booked.most) {
                        return self.again(id, request, limit, booked.at).await;
                    }
                    // Booked for less than this attempt may cost: it stays open for the sweep, and this one books anew.
                }
                // This key ran to its end already; its answer never reached the run. A new dispatch.
                Some(_) => {}
            }
        }
        let id = self.ids.next_id();
        self.start(id, request, limit).await
    }

    /// Settles what an earlier start of mek left of the job `key` of `tenant`, when its answer is no longer wanted
    /// (its output, the archive, is in the store) and so no new dispatch will come to adopt it ([`Self::run`]'s arm
    /// for an open booking). It starts nothing and waits for nothing: no booking, or a closed one, is left as it
    /// is; an open one whose machine runs is stopped and paid at what it cost; one whose machine ended is paid at
    /// its cost; one whose machine the provider no longer knows, or that works for another job now, is paid at the most it could cost, so the limit
    /// holds; one that names no machine is left to the sweep, as one may have started. A failure (the store, the
    /// provider) leaves the booking as it was, to be tried again by the next call; nothing here retries on its own.
    pub async fn settle_earlier(&self, tenant: &str, key: &str) -> Result<Earlier, DispatchError> {
        self.settle_left(&stable_id(tenant, key)).await
    }

    /// Goes on with job `id`, which an earlier start of mek dispatched and somebody still waits for, such as a box
    /// run's developer. Unlike [`Self::run`] it never runs the command twice, which may have done things outside its
    /// machine: a job whose machine has ended, or whose booking is closed, is [`Done`] with no report. One for which no
    /// machine was made starts now if `fresh`, and otherwise is given up like that too.
    ///
    /// # Errors
    /// The store or the provider doesn't say what became of it: the booking is left as it is.
    pub async fn resume(&self, id: String, request: Request, fresh: bool) -> Result<Done, DispatchError> {
        let limit = Duration::from_secs(request.spec.time_limit_secs).saturating_add(GRACE);
        let Some(booked) = self.bookings.get(&id).await? else {
            return if fresh { self.start(id, request, limit).await } else { Ok(self.gone(id, None, Cents::ZERO)) };
        };
        if booked.closed {
            return Ok(self.gone(id, booked.machine, booked.cost.unwrap_or(Cents::ZERO)));
        }
        let made = match &booked.machine {
            Some(machine) => vec![MachineId(machine.clone())],
            None => self.provider.made_for(&id).await.map_err(DispatchError::Start)?,
        };
        for machine in &made {
            if matches!(self.look_again(machine, &id).await?, Some(Work::Going { stopping: false })) {
                return Ok(self.adopt(id, machine.clone(), request, limit, booked.at).await);
            }
        }
        if made.is_empty() {
            if fresh {
                return self.launch(id, request, limit, None, Attempt::Next).await;
            }
            // One may still have started: the booking is the sweep's.
            return Ok(self.gone(id, None, booked.most));
        }
        let cost = self.settle(&id).await.unwrap_or(booked.most);
        Ok(self.gone(id, booked.machine, cost))
    }

    /// What `machine` does for job `id`; `None` when the provider has no such machine. Asked again while the provider
    /// fails: an answer that didn't come is no sign that the machine ended.
    async fn look_again(&self, machine: &MachineId, id: &str) -> Result<Option<Work>, DispatchError> {
        let mut looked: u32 = 1;
        loop {
            match self.provider.look(machine, id).await {
                Ok(work) => return Ok(Some(work)),
                Err(ProviderError::Unknown(_)) => return Ok(None),
                Err(error) if looked >= LOOKS => return Err(DispatchError::Start(error)),
                Err(_) => tokio::time::sleep(LOOK_AGAIN).await,
            }
            looked = looked.saturating_add(1);
        }
    }

    /// The end of job `id`, whose machine is done and whose report no mek took.
    fn gone(&self, id: String, machine: Option<String>, cost: Cents) -> Done {
        let log = self.board.take_kept(&id).unwrap_or_default();
        let machine = MachineId(machine.unwrap_or_default());
        Done { id, machine, report: None, log, dropped: 0, cost, over: None, timing: Timing::default() }
    }

    /// Ends what is left of job `id`, whose answer mek has already, and gives what it cost: the machine is stopped if it
    /// still works for it, and the booking is closed. One that names no machine is left to the sweep and costs the most it
    /// could.
    ///
    /// # Errors
    /// The store or the provider failed: the booking is left as it is, for the sweep.
    pub async fn settle(&self, id: &str) -> Result<Cents, DispatchError> {
        match self.settle_left(id).await? {
            Earlier::Ended(cost) | Earlier::Stopped(cost) | Earlier::Gone(cost) => Ok(cost),
            Earlier::NoBooking => Ok(Cents::ZERO),
            Earlier::Closed => Ok(self.bookings.get(id).await?.and_then(|b| b.cost).unwrap_or(Cents::ZERO)),
            Earlier::Unnamed => Ok(self.bookings.get(id).await?.map_or(Cents::ZERO, |b| b.most)),
        }
    }

    /// [`Self::settle_earlier`] for booking `id`.
    async fn settle_left(&self, id: &str) -> Result<Earlier, DispatchError> {
        let Some(booked) = self.bookings.get(id).await? else { return Ok(Earlier::NoBooking) };
        if booked.closed {
            return Ok(Earlier::Closed);
        }
        let Some(machine) = booked.machine.map(MachineId) else {
            return Ok(Earlier::Unnamed);
        };
        // Its job is done (the archive is there), so it is not paid for any longer than it takes to stop it.
        let ended = self.provider.end(&machine, id).await;
        let others = self.others(id, &machine).await.map_err(DispatchError::Start)?;
        let (earlier, cost): (fn(Cents) -> Earlier, Cents) = match ended {
            Ok(Work::Over { cost, stopped: true }) => (Earlier::Stopped, cost),
            Ok(Work::Over { cost, stopped: false }) => (Earlier::Ended, cost),
            Ok(Work::Another { .. }) | Err(ProviderError::Unknown(_)) => (Earlier::Gone, booked.most),
            Ok(Work::Going { .. }) => return Err(DispatchError::Start(ProviderError::NotStopped(machine))),
            Err(error) => return Err(DispatchError::Start(error)),
        };
        let cost = sum(cost, others);
        self.bookings.settle(id, cost).await?;
        Ok(earlier(cost))
    }

    /// Another attempt at job `id`, whose open booking names no machine.
    async fn again(&self, id: String, request: Request, limit: Duration, booked: Option<Duration>) -> Result<Done, DispatchError> {
        // Without this list mek can't tell whether the job runs already, so it starts nothing.
        for machine in self.provider.made_for(&id).await.map_err(DispatchError::Start)? {
            // For whom, not only that it runs: a slot can have gone on to another job since the list.
            match self.provider.look(&machine, &id).await {
                Ok(Work::Going { stopping: false }) => return Ok(self.adopt(id, machine, request, limit, booked).await),
                Ok(_) | Err(ProviderError::Unknown(_)) => {}
                Err(error) => return Err(DispatchError::Start(error)),
            }
        }
        self.launch(id, request, limit, None, Attempt::Next).await
    }

    /// Waits for the report of job `id` on `machine`, which an earlier attempt started and which works for it as of now:
    /// the seat is taken before anything else is waited for. `booked`: when its booking was made.
    async fn adopt(&self, id: String, machine: MachineId, request: Request, limit: Duration, booked: Option<Duration>) -> Done {
        let posted = self.board.post_again(Spec { id: id.clone(), ..request.spec });
        // A reused machine that asks again after the restart finds its job.
        self.board.seat(&machine.0, &id);
        let _ = self.bookings.placed(&id, &machine.0).await;
        self.finish(Started {
            id,
            machine,
            posted,
            size: request.size,
            limit,
            attempt: Attempt::Adopted,
            over: None,
            start_ms: 0,
            start_steps: String::new(),
            began: Began::Earlier(booked),
            reported: request.reported,
        })
        .await
    }

    /// Ends `machine` if it still works for job `id`, and gives what the job cost there: `most` if that is unknown, as the
    /// machine is gone or went on to another job, which is left alone.
    async fn ended(&self, id: &str, machine: &MachineId, most: Cents) -> Result<Cents, ProviderError> {
        match self.provider.end(machine, id).await {
            Ok(Work::Over { cost, .. }) => Ok(cost),
            Ok(Work::Another { .. }) | Err(ProviderError::Unknown(_)) => Ok(most),
            Ok(Work::Going { .. }) => Err(ProviderError::NotStopped(machine.clone())),
            Err(error) => Err(error),
        }
    }

    /// A machine made for job `id`, if the provider knows one.
    async fn one_made_for(&self, id: &str) -> Option<MachineId> {
        self.provider.made_for(id).await.ok()?.pop()
    }

    /// Ends the machines made for job `id` apart from `but`, and gives what they cost.
    async fn others(&self, id: &str, but: &MachineId) -> Result<Cents, ProviderError> {
        let mut cost = Cents::ZERO;
        for machine in self.provider.made_for(id).await?.into_iter().filter(|m| m != but) {
            match self.provider.end(&machine, id).await? {
                Work::Over { cost: its, .. } => cost = sum(cost, its),
                Work::Going { .. } | Work::Another { .. } => return Err(ProviderError::NotStopped(machine)),
            }
        }
        Ok(cost)
    }

    /// Books, posts and starts job `id`, then [`Self::finish`]es it.
    async fn start(&self, id: String, request: Request, limit: Duration) -> Result<Done, DispatchError> {
        let ask = Ask {
            id: id.clone(),
            tenant: request.tenant.clone(),
            job: request.job.clone(),
            size: request.size,
            time_limit: limit,
            now: self.clock.unix(),
        };
        let booked = self.bookings.book(&ask).await;
        // The amounts are in this log only: what the job's check says names none (#560).
        if let Err(BookingError::Refused(Refusal::AtLimit { committed, asked, limit })) = &booked {
            tracing::warn!(tenant = ask.tenant, job = ask.job, %committed, %asked, %limit, "a booking would pass the month's limit: no machine starts");
        }
        let over = booked?.over;
        if let Some(Over { month, committed, limit }) = over {
            tracing::warn!(tenant = ask.tenant, job = ask.job, %month, %committed, %limit, "booked past the month's limit, which only warns: the machine starts");
        }
        self.launch(id, request, limit, over, Attempt::First).await
    }

    /// Posts job `id`, whose booking is open, starts it and [`Self::finish`]es it.
    async fn launch(
        &self,
        id: String,
        request: Request,
        limit: Duration,
        over: Option<Over>,
        attempt: Attempt,
    ) -> Result<Done, DispatchError> {
        let starting = self.clock.now();
        let mut spec = request.spec;
        spec.id.clone_from(&id);
        let posted = self.board.post(spec);
        if request.pool.is_none() {
            // A warm slot's job gets none (docs/machines.md), and one that finds no slot free asks for its own.
            self.board.ask_ahead(&id);
        }
        let env = vec![("MEK_URL".to_owned(), self.server.clone()), ("MEK_JOB_TOKEN".to_owned(), posted.token.clone())];
        let job = Job { id: id.clone(), size: request.size, time_limit: limit, env, pool: request.pool };
        let (started, steps) = crate::provider::START_STEPS
            .scope(std::cell::RefCell::new(Vec::new()), async {
                let started = crate::provider::UNWANTED.scope(posted.unwanted(), self.provider.start(&job)).await;
                (started, crate::provider::START_STEPS.with(std::cell::RefCell::take))
            })
            .await;
        let (machine, attempt) = match started {
            Ok(machine) => (machine, attempt),
            // It got no answer, yet its machine did the job meanwhile: that report counts.
            Err(_)
                if posted.reported()
                    && let Some(machine) = self.one_made_for(&id).await =>
            {
                (machine, Attempt::Adopted)
            }
            Err(error) => {
                self.board.forget(&id);
                if matches!(error, ProviderError::Refused(_)) && attempt == Attempt::First {
                    // Nothing was made: the money goes back. A failed start may have made a machine, so its
                    // booking stays open until the sweep has stopped whatever carries this label.
                    let _ = self.bookings.release(&id).await;
                } else {
                    self.unsettled.store(true, Ordering::Relaxed);
                }
                return Err(DispatchError::Start(error));
            }
        };
        // The machine is known now; if this write fails, the sweep still finds it by its label.
        let _ = self.bookings.placed(&id, &machine.0).await;
        let start_ms = ms(self.clock.now().saturating_duration_since(starting));
        let start_steps = crate::provider::steps_text(&steps);
        let (size, reported) = (request.size, request.reported);
        Ok(self
            .finish(Started { id, machine, posted, size, limit, attempt, over, start_ms, start_steps, began: Began::Here, reported })
            .await)
    }

    /// Closes booking `id` at `cost`; false when that write failed, and the next sweep has it to do.
    async fn close(&self, id: &str, cost: Cents) -> bool {
        let settled = self.bookings.settle(id, cost).await;
        if let Err(error) = &settled {
            tracing::warn!(booking = id, %error, "a booking wasn't settled; the sweep does it");
        }
        settled.is_ok()
    }

    /// Waits for job `id`'s report on `machine`, stops it and settles its booking. Machines that earlier attempts may have
    /// made are ended and paid too; if that fails the booking stays open for the sweep.
    ///
    /// The job stays on the board until then: the sweep leaves its booking alone, and a job with its key doesn't take its
    /// machine for one that still works.
    async fn finish(&self, job: Started) -> Done {
        let Started { id, machine, posted, size, limit, attempt, over, start_ms, start_steps, began, reported } = job;
        let started = if let Began::Earlier(Some(booked)) = began { booked } else { self.clock.unix() };
        let waiting = self.clock.now();
        // A job whose run has ended is stopped now, not at its end, so that its machine is free for others. Not on a slot,
        // whose volume the next jobs read, nor on a machine an earlier start made, which may be one.
        let stops = attempt != Attempt::Adopted && !self.provider.keeps_volume(&machine);
        let report = if stops { posted.wanted_report(&id, limit).await } else { posted.report(limit).await };
        let waited = self.clock.now().saturating_duration_since(waiting);
        // No less than the machine's own phases: this host's clock can be behind the one that booked the job.
        let least = ms(waited).max(report.as_ref().map_or(0, |r| r.phases.on_machine_ms()));
        let (report_ms, taken_over) = match began {
            Began::Here => (ms(waited), None),
            Began::Earlier(Some(booked)) => (ms(self.clock.unix().saturating_sub(booked)).max(least), Some(TakenOver::Booked)),
            Began::Earlier(None) => (least, Some(TakenOver::Unknown)),
        };
        let settling = self.clock.now();
        let (log, dropped) = self.board.log(&id).unwrap_or_default();
        // The price for the time mek saw it run, which is no less than it ran.
        let seen = || size.cost(self.clock.unix().saturating_sub(started).max(Duration::from_millis(report_ms))).unwrap_or(Cents(u64::MAX));
        let timing = Timing { start_ms, start_steps, report_ms, settle_ms: 0, taken_over };
        let mut done = Done { id, machine, report, log, dropped, cost: seen(), over, timing };
        let answered = done.report.is_some() && reported.is_some_and(|reported| reported.send(done.clone()).is_ok());
        let (id, machine) = (&done.id, &done.machine);
        let mut whole = true;
        // `mek job` ends after its report and the machine removes itself; stopping is for one that didn't.
        let ended = if attempt == Attempt::Adopted {
            // Nothing here holds it for this job, so it may work for another by now.
            self.ended(id, machine, size.cost(limit).unwrap_or(Cents(u64::MAX))).await
        } else {
            if let Some(holds) = done.report.as_ref().and_then(|r| r.output_base) {
                self.provider.note_output_base(machine, holds);
            }
            let left = match self.provider.leave(machine, id).await {
                Ok(cost) => cost,
                Err(ProviderError::Unknown(_)) => None,
                Err(error) => {
                    tracing::warn!(booking = id, %machine, %error, "a job's machine may still run; the sweep stops it");
                    whole = false;
                    None
                }
            };
            // Gone already, or another job's by now: what mek saw.
            Ok(left.unwrap_or_else(seen))
        };
        let all = match ended {
            Ok(cost) if attempt != Attempt::First => self.others(id, machine).await.map(|others| sum(cost, others)),
            ended => ended,
        };
        let cost = match all {
            Ok(cost) => {
                whole &= self.close(id, cost).await;
                cost
            }
            Err(error) => {
                tracing::warn!(booking = id, %error, "couldn't end every machine of a job's attempts; the sweep does");
                whole = false;
                seen()
            }
        };
        self.board.forget(id);
        if !whole {
            self.leave_to_sweep();
        }
        let settle_ms = ms(self.clock.now().saturating_duration_since(settling));
        if answered {
            tracing::info!(booking = id, settle_ms, "ended a job's machine after its answer");
        }
        (done.cost, done.timing.settle_ms) = (cost, settle_ms);
        done
    }
}

fn sum(a: Cents, b: Cents) -> Cents {
    Cents(a.0.saturating_add(b.0))
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
pub(crate) mod tests {
    use mek_core::clock::Fake;
    use mek_core::idgen::Sequence;

    use super::*;
    use crate::bookings::MemBookings;
    use crate::fake::FakeProvider;
    use crate::job::{Ending, Phases, Source};
    use crate::ledger::Budget;
    use crate::provider::Provider as _;

    const T0: u64 = 1_766_000_000;

    struct World {
        clock: Arc<Fake>,
        bookings: Arc<MemBookings>,
        board: Arc<Board>,
        dispatcher: Arc<Dispatcher<Arc<FakeProvider>>>,
        provider: Arc<FakeProvider>,
    }

    async fn world(budget_cents: u64) -> World {
        let clock = Arc::new(Fake::at_unix(T0));
        let bookings = Arc::new(MemBookings::new());
        bookings.set_budget("tinkworks", Budget { limit: Cents(budget_cents), server: Cents::ZERO, warns: false }).await.expect("budget");
        let board = Arc::new(Board::new(b"a secret of thirty-two characters".to_vec()));
        let provider = Arc::new(FakeProvider::new(clock.clone()));
        let ids: Arc<dyn IdGen> = Arc::new(Sequence::new("job"));
        let dispatcher =
            Dispatcher::new(provider.clone(), bookings.clone(), board.clone(), clock.clone(), Arc::new(Ids(ids)), "https://mek.example");
        World { clock, bookings, board, dispatcher: Arc::new(dispatcher), provider }
    }

    /// Booking ids are letters and digits: `job-1` becomes `job00001`.
    struct Ids(Arc<dyn IdGen>);
    impl IdGen for Ids {
        fn next_id(&self) -> String {
            let n = self.0.next_id().trim_start_matches("job-").parse::<u32>().unwrap_or(0);
            format!("job{n:05}")
        }
    }

    pub(crate) fn request(limit_secs: u64) -> Request {
        let spec = Spec {
            id: String::new(),
            function: "test".to_owned(),
            source: Source::Tarball { url: "https://example.invalid/t".to_owned(), token: "t".to_owned(), commit: "abc".to_owned() },
            workspace: String::new(),
            prepare: vec![],
            fetch: crate::fetch::Fetch::default(),
            argv: vec!["cargo".to_owned(), "test".to_owned()],
            env: BTreeMap::new(),
            time_limit_secs: limit_secs,
            overlay: Vec::new(),
            git: false,
            tree: None,
            packages: None,
            network: crate::job::Network::None,
            handoff: None,
            round: 0,
            parts: Vec::new(),
        };
        Request {
            tenant: "tinkworks".to_owned(),
            job: "run1-test".to_owned(),
            size: Size::PERFORMANCE_2X,
            spec,
            pool: None,
            key: None,
            reported: None,
        }
    }

    fn passed() -> Report {
        Report {
            ending: Ending::Passed,
            exit: Some(0),
            summary: "ok".to_owned(),
            phases: Phases::default(),
            parts: None,
            output_base: None,
            compared: true,
        }
    }

    /// The machine: once it is running, it reads its spec, logs, waits `took` and reports.
    async fn machine(w: &World, took: Duration, report: Option<Report>) {
        let job = loop {
            if let Some(listed) = w.provider.list().await.expect("list").into_iter().next() {
                break listed.job.expect("labeled");
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(w.board.spec(&job).expect("posted").id, job);
        assert!(w.board.append(&job, b"compiling\n"));
        w.clock.advance(took);
        if let Some(report) = report {
            assert!(w.board.finish(&job, report));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_runs_to_its_report_and_pays_what_it_cost() {
        let w = world(100).await;
        let d = w.dispatcher.clone();
        let run = tokio::spawn(async move { d.run(request(600)).await });
        machine(&w, Duration::from_hours(1), Some(passed())).await;
        let done = run.await.expect("joined").expect("dispatched");
        assert_eq!(done.report, Some(passed()));
        assert_eq!(done.log, b"compiling\n");
        assert_eq!(done.cost, Cents(9), "an hour of performance-2x");
        assert_eq!(done.timing.start_steps, "create 0.00 s", "the provider's calls while it started the machine");
        assert!(w.provider.running().is_empty(), "the machine is stopped");
        assert_eq!(w.provider.noted(), [], "a report that says nothing of an output base");
        assert!(w.board.spec(&done.id).is_none(), "the board forgets the job");
        let booked = w.bookings.get(&done.id).await.expect("store").expect("booked");
        assert_eq!((booked.closed, booked.cost, booked.machine), (true, Some(Cents(9)), Some(done.machine.0.clone())));
    }

    /// #408: the answer comes with the report, while the machine still stops. Until the booking is settled the job is
    /// this mek's: a sweep leaves it alone, though its run has ended, and the same key gets a machine of its own.
    #[tokio::test(start_paused = true)]
    async fn a_report_is_told_before_the_machine_is_stopped_and_settled() {
        let w = world(100).await;
        w.provider.hold_stops();
        let keyed = |reported| Request { key: Some("k".to_owned()), reported, ..request(600) };
        let (reported, mut told) = oneshot::channel();
        let d = w.dispatcher.clone();
        let whole = tokio::spawn(async move { d.run(keyed(Some(reported))).await });
        while w.provider.running().is_empty() {
            tokio::task::yield_now().await;
        }
        let id = stable_id("tinkworks", "k");
        assert!(told.try_recv().is_err(), "nothing is told before the report");
        w.clock.advance(Duration::from_hours(1));
        assert!(w.board.finish(&id, passed()));
        let early = told.await.expect("told");
        assert_eq!((&early.id, &early.report), (&id, &Some(passed())));
        assert_eq!((early.cost, early.timing.settle_ms, early.timing.report_ms), (Cents(9), 0, 3_600_000));
        assert_eq!(early.timing.start_steps, "create 0.00 s");
        assert_eq!(w.provider.running(), vec![early.machine.clone()]);
        assert!(!w.bookings.get(&id).await.expect("store").expect("booked").closed);

        let ended = |jobs: Vec<String>| async { Ok(jobs.into_iter().map(|job| (job, RunState::Ended(None))).collect()) };
        let swept = w.dispatcher.sweep(ended).await.expect("swept");
        assert_eq!((swept.kept, swept.stopped.len(), swept.closed.len()), (1, 0, 0), "{swept:?}");
        let d = w.dispatcher.clone();
        let again = tokio::spawn(async move { d.run(keyed(None)).await });
        while w.provider.running().len() < 2 {
            tokio::task::yield_now().await;
        }
        assert!(w.board.finish("job00001", passed()), "a job of its own, not the machine that has reported");

        w.provider.let_stops();
        let done = whole.await.expect("joined").expect("dispatched");
        assert_eq!((&done.id, &done.report, done.cost), (&early.id, &early.report, Cents(9)));
        assert_eq!(again.await.expect("joined").expect("dispatched").id, "job00001");
        assert_eq!(w.provider.running(), vec![]);
        assert!(!w.board.has(&id), "the board forgets the job");
        assert_eq!(w.bookings.get(&id).await.expect("store").expect("booked").cost, Some(Cents(9)));
    }

    /// A job whose run has ended is stopped by the sweep's word, paid once for what it ran, and the jobs of open runs go on.
    /// On a warm slot it works to its end: a stop could leave its volume half written.
    #[tokio::test(start_paused = true)]
    async fn a_job_whose_run_has_ended_is_stopped_unless_it_is_on_a_slot() {
        for (ended, slot, stops) in [(true, false, true), (false, false, false), (true, true, false)] {
            let w = world(100).await;
            if slot {
                w.provider.keep_volumes();
            }
            let d = w.dispatcher.clone();
            let run = tokio::spawn(async move { d.run(request(7_200)).await });
            while w.provider.running().is_empty() {
                tokio::task::yield_now().await;
            }
            w.clock.advance(Duration::from_hours(1));
            let state = if ended { RunState::Ended(None) } else { RunState::Open(1) };
            let runs = |jobs: Vec<String>| async move { Ok(jobs.into_iter().map(|job| (job, state)).collect()) };
            let swept = w.dispatcher.sweep(runs).await.expect("swept");
            assert_eq!((swept.kept, swept.closed.len()), (1, 0), "its own end closes it: {swept:?}");
            if !stops {
                for _ in 0..100 {
                    tokio::task::yield_now().await;
                }
                assert!(!run.is_finished() && w.provider.running().len() == 1);
                assert!(w.board.finish("job00001", passed()));
            }
            let done = run.await.expect("joined").expect("dispatched");
            assert_eq!((done.report.is_none(), done.cost), (stops, Cents(9)));
            assert_eq!(w.provider.running(), vec![]);
            let booked = w.bookings.get(&done.id).await.expect("store").expect("booked");
            assert_eq!((booked.closed, booked.cost), (true, Some(Cents(9))));
        }
    }

    /// The stop of such a job fails: mek hears that there is a sweep to do, which stops the machine. Paid once.
    #[tokio::test(start_paused = true)]
    async fn a_failed_stop_of_a_job_whose_run_has_ended_is_swept() {
        let w = world(100).await;
        w.provider.fail_stops(1);
        w.provider.fail_statuses(1);
        let d = w.dispatcher.clone();
        let run = tokio::spawn(async move { d.run(request(7_200)).await });
        while w.provider.running().is_empty() {
            tokio::task::yield_now().await;
        }
        w.clock.advance(Duration::from_hours(1));
        let runs = |jobs: Vec<String>| async { Ok(jobs.into_iter().map(|job| (job, RunState::Ended(None))).collect()) };
        w.dispatcher.sweep(runs).await.expect("swept");
        let done = run.await.expect("joined").expect("dispatched");
        assert_eq!(w.provider.running().len(), 1, "the stop failed");
        let paid = w.bookings.get(&done.id).await.expect("store").expect("booked");
        assert_eq!((paid.closed, paid.cost), (true, Some(Cents(9))));
        tokio::time::timeout(Duration::ZERO, w.dispatcher.left()).await.expect("told");
        let swept = w.dispatcher.sweep(runs).await.expect("swept");
        assert_eq!((swept.stopped.len(), swept.closed.len()), (1, 0), "{swept:?}");
        assert_eq!(w.provider.running(), vec![]);
        assert_eq!(w.bookings.get(&done.id).await.expect("store").expect("booked").cost, Some(Cents(9)));
    }

    /// A booking that wasn't closed, or a machine that may still run, is the next sweep's: mek says there is one to do.
    #[tokio::test(start_paused = true)]
    async fn an_end_that_fails_is_left_to_the_next_sweep() {
        for settles in [true, false] {
            let w = world(100).await;
            if settles {
                w.bookings.fail_settles(1);
            } else {
                w.provider.fail_statuses(1);
            }
            let d = w.dispatcher.clone();
            let run = tokio::spawn(async move { d.run(request(600)).await });
            machine(&w, Duration::from_hours(1), Some(passed())).await;
            let done = run.await.expect("joined").expect("dispatched");
            assert_eq!((done.report, done.cost), (Some(passed()), Cents(9)));
            assert!(w.dispatcher.unsettled());
            assert_eq!(w.bookings.get(&done.id).await.expect("store").expect("booked").closed, !settles);
            let ended = |jobs: Vec<String>| async { Ok(jobs.into_iter().map(|job| (job, RunState::Ended(None))).collect()) };
            w.dispatcher.sweep(ended).await.expect("swept");
            assert!(w.bookings.get(&done.id).await.expect("store").expect("booked").closed);
            assert!(!w.dispatcher.unsettled());
        }
    }

    /// A sweep that goes on as the job ends still sees it on the board: what the end left is for another sweep, and mek
    /// hears of it.
    #[tokio::test(start_paused = true)]
    async fn a_sweep_under_way_does_not_clear_what_a_jobs_end_leaves() {
        let w = world(100).await;
        w.bookings.fail_settles(1);
        let d = w.dispatcher.clone();
        let run = tokio::spawn(async move { d.run(request(600)).await });
        while w.provider.running().is_empty() {
            tokio::task::yield_now().await;
        }
        w.provider.hold_stops();
        assert!(w.board.finish("job00001", passed()));
        let runs = |jobs: Vec<String>| async { Ok(jobs.into_iter().map(|job| (job, RunState::Ended(None))).collect()) };
        let swept = w.dispatcher.sweep(runs).await.expect("swept");
        assert_eq!(swept.kept, 1, "{swept:?}");
        assert!(tokio::time::timeout(Duration::ZERO, w.dispatcher.left()).await.is_err());
        w.provider.let_stops();
        run.await.expect("joined").expect("dispatched");
        assert!(w.dispatcher.unsettled());
        tokio::time::timeout(Duration::ZERO, w.dispatcher.left()).await.expect("told");
        let swept = w.dispatcher.sweep(runs).await.expect("swept");
        assert_eq!(swept.closed.len(), 1);
    }

    /// A machine that never reported has no answer to hurry: it is told of only by the end.
    #[tokio::test(start_paused = true)]
    async fn a_job_with_no_report_is_not_told_early() {
        let w = world(100).await;
        let (reported, told) = oneshot::channel();
        let d = w.dispatcher.clone();
        let whole = tokio::spawn(async move { d.run(Request { reported: Some(reported), ..request(60) }).await });
        machine(&w, Duration::from_mins(6), None).await;
        assert!(told.await.is_err());
        assert_eq!(whole.await.expect("joined").expect("dispatched").report, None);
        assert_eq!(w.provider.running(), vec![]);
    }

    #[tokio::test(start_paused = true)]
    async fn what_a_report_says_of_the_output_base_reaches_the_provider() {
        let w = world(100).await;
        let d = w.dispatcher.clone();
        let run = tokio::spawn(async move { d.run(request(600)).await });
        machine(&w, Duration::from_secs(1), Some(Report { output_base: Some(true), ..passed() })).await;
        let done = run.await.expect("joined").expect("dispatched");
        assert_eq!(w.provider.noted(), [(done.machine, true)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_machine_that_never_reports_is_stopped_at_its_limit_and_paid_for() {
        let w = world(100).await;
        let d = w.dispatcher.clone();
        let run = tokio::spawn(async move { d.run(request(60)).await });
        machine(&w, Duration::from_mins(6), None).await;
        let done = run.await.expect("joined").expect("dispatched");
        assert_eq!(done.report, None);
        assert_eq!(w.provider.running(), Vec::<MachineId>::new());
        assert!(w.bookings.get(&done.id).await.expect("store").expect("booked").closed);
    }

    #[tokio::test(start_paused = true)]
    async fn past_the_budget_no_machine_starts() {
        let w = world(0).await;
        let refused = w.dispatcher.run(request(600)).await;
        assert!(matches!(refused, Err(DispatchError::Booking(BookingError::Refused(_)))), "{refused:?}");
        assert_eq!(w.provider.list().await.expect("list"), vec![]);
    }

    #[tokio::test(start_paused = true)]
    async fn past_a_budget_that_warns_the_machine_starts_and_the_answer_says_so() {
        let w = world(0).await;
        w.bookings.set_budget("tinkworks", Budget { limit: Cents(1), server: Cents::ZERO, warns: true }).await.expect("budget");
        let d = w.dispatcher.clone();
        let run = tokio::spawn(async move { d.run(request(3600)).await });
        machine(&w, Duration::from_hours(1), Some(passed())).await;
        let done = run.await.expect("joined").expect("dispatched");
        assert_eq!(done.report, Some(passed()));
        let over = done.over.expect("past the limit");
        assert_eq!(over.limit, Cents(1));
        assert!(over.committed > over.limit, "{over:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_start_gives_the_money_back_and_a_lost_one_keeps_it_for_the_sweep() {
        let w = world(100).await;
        w.provider.fail_starts(1);
        assert!(matches!(w.dispatcher.run(request(600)).await, Err(DispatchError::Start(ProviderError::Refused(_)))));
        assert!(w.bookings.get("job00001").await.expect("store").expect("booked").closed, "released");
        w.provider.lose_starts(1);
        assert!(matches!(w.dispatcher.run(request(600)).await, Err(DispatchError::Start(ProviderError::Failed(_)))));
        assert!(!w.bookings.get("job00002").await.expect("store").expect("booked").closed, "open until the sweep");
        assert!(w.board.spec("job00002").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_keyed_job_whose_mek_restarted_is_adopted_not_started_again() {
        let w = world(100).await;
        let keyed = || Request { key: Some("run1-test-1".to_owned()), ..request(600) };
        let d = w.dispatcher.clone();
        let first = tokio::spawn(async move { d.run(keyed()).await });
        let job = loop {
            if let Some(listed) = w.provider.list().await.expect("list").into_iter().next() {
                break listed.job.expect("labeled");
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(job, stable_id("tinkworks", "run1-test-1"));
        // mek restarts: the first run is gone, and with it the board in memory.
        first.abort();
        w.clock.advance(Duration::from_secs(13));
        let board = Arc::new(Board::new(b"a secret of thirty-two characters".to_vec()));
        let ids: Arc<dyn IdGen> = Arc::new(Sequence::new("job"));
        let again = Arc::new(Dispatcher::new(
            w.provider.clone(),
            w.bookings.clone(),
            board.clone(),
            w.clock.clone(),
            Arc::new(Ids(ids)),
            "https://mek.example",
        ));
        let run = tokio::spawn(async move { again.run(keyed()).await });
        while board.spec(&job).is_none() {
            tokio::task::yield_now().await;
        }
        w.clock.advance(Duration::from_secs(20));
        assert!(board.append(&job, b"half a line\ntests\n"));
        assert!(board.finish(&job, passed()));
        let done = run.await.expect("joined").expect("adopted");
        assert_eq!(done.log, b"tests\n", "from the first whole line on, as the log's start is lost");
        assert_eq!((done.id.as_str(), done.report), (job.as_str(), Some(passed())));
        let counted = Timing { report_ms: 33_000, taken_over: Some(TakenOver::Booked), ..Timing::default() };
        assert_eq!(done.timing, counted, "from its booking, not from the restart");
        assert_eq!(w.provider.list().await.expect("list").len(), 1, "no second machine");
        assert!(w.bookings.get(&job).await.expect("store").expect("booked").closed);
        // The same key once its booking is closed: a new job.
        let d = w.dispatcher.clone();
        let next = tokio::spawn(async move { d.run(keyed()).await });
        machine(&w, Duration::from_mins(1), Some(passed())).await;
        assert_ne!(next.await.expect("joined").expect("dispatched").id, job);
    }

    /// Starts the keyed job and stops mek in the middle of it: its booking is open and its machine runs.
    async fn left_running(w: &World, key: &str) -> String {
        let keyed = Request { key: Some(key.to_owned()), ..request(600) };
        let d = w.dispatcher.clone();
        let first = tokio::spawn(async move { d.run(keyed).await });
        let id = stable_id("tinkworks", key);
        while w.bookings.get(&id).await.expect("store").is_none_or(|b| b.machine.is_none()) {
            tokio::task::yield_now().await;
        }
        first.abort();
        id
    }

    #[tokio::test(start_paused = true)]
    async fn an_earlier_start_that_booked_nothing_or_was_closed_is_left_alone() {
        let w = world(100).await;
        assert_eq!(w.dispatcher.settle_earlier("tinkworks", "none").await.expect("settled"), Earlier::NoBooking);
        let id = left_running(&w, "closed").await;
        w.bookings.settle(&id, Cents(1)).await.expect("closed");
        assert_eq!(w.dispatcher.settle_earlier("tinkworks", "closed").await.expect("settled"), Earlier::Closed);
        assert_eq!(w.bookings.get(&id).await.expect("store").expect("booked").cost, Some(Cents(1)), "its cost stays");
    }

    #[tokio::test(start_paused = true)]
    async fn an_earlier_start_whose_machine_runs_is_stopped_and_paid() {
        let w = world(100).await;
        let id = left_running(&w, "k").await;
        let open = w.bookings.get(&id).await.expect("store").expect("booked");
        assert!(!open.closed);
        w.clock.advance(Duration::from_hours(1));
        assert_eq!(w.dispatcher.settle_earlier("tinkworks", "k").await.expect("settled"), Earlier::Stopped(Cents(9)));
        assert!(w.provider.running().is_empty(), "the machine is stopped");
        let booked = w.bookings.get(&id).await.expect("store").expect("booked");
        assert_eq!((booked.closed, booked.cost), (true, Some(Cents(9))), "not the {} at its maximum", open.most.0);
        assert_eq!(w.dispatcher.settle_earlier("tinkworks", "k").await.expect("again"), Earlier::Closed);
    }

    #[tokio::test(start_paused = true)]
    async fn an_earlier_start_whose_machine_ended_is_paid_what_it_cost() {
        let w = world(100).await;
        let id = left_running(&w, "k").await;
        w.clock.advance(Duration::from_mins(30));
        let machine = MachineId(w.bookings.get(&id).await.expect("store").expect("booked").machine.expect("placed"));
        w.provider.stop(&machine).await.expect("stopped");
        w.clock.advance(Duration::from_hours(5));
        let cost = w.provider.status(&machine).await.expect("status").cost;
        assert_eq!(w.dispatcher.settle_earlier("tinkworks", "k").await.expect("settled"), Earlier::Ended(cost));
        assert_eq!(w.bookings.get(&id).await.expect("store").expect("booked").cost, Some(cost));
    }

    #[tokio::test(start_paused = true)]
    async fn an_earlier_start_whose_machine_is_gone_is_paid_the_most_it_could_cost() {
        let w = world(100).await;
        let id = left_running(&w, "k").await;
        let booked = w.bookings.get(&id).await.expect("store").expect("booked");
        w.provider.forget(&MachineId(booked.machine.clone().expect("placed")));
        assert_eq!(w.dispatcher.settle_earlier("tinkworks", "k").await.expect("settled"), Earlier::Gone(booked.most));
        assert!(w.bookings.get(&id).await.expect("store").expect("booked").closed);
    }

    /// A mek that starts after the one of `w` stopped: the same database and provider, and a board of its own.
    fn next_mek(w: &World) -> (Arc<Board>, Arc<Dispatcher<Arc<FakeProvider>>>) {
        let board = Arc::new(Board::new(b"a secret of thirty-two characters".to_vec()));
        let ids: Arc<dyn IdGen> = Arc::new(Sequence::new("job"));
        let d = Dispatcher::new(w.provider.clone(), w.bookings.clone(), board.clone(), w.clock.clone(), ids, "https://mek.example");
        (board, Arc::new(d))
    }

    #[tokio::test(start_paused = true)]
    async fn a_resumed_job_goes_on_with_its_machine_and_its_log() {
        let w = world(100).await;
        let id = left_running(&w, "k").await;
        let (board, next) = next_mek(&w);
        board.keep_log(&id, b"before\n".to_vec());
        let run = tokio::spawn({
            let (next, id) = (next.clone(), id.clone());
            async move { next.resume(id, request(600), false).await }
        });
        while !board.has(&id) {
            tokio::task::yield_now().await;
        }
        assert!(board.append(&id, b"after\n"));
        assert!(board.finish(&id, passed()));
        let done = run.await.expect("joined").expect("resumed");
        assert_eq!((done.id.as_str(), done.report, done.log), (id.as_str(), Some(passed()), b"before\nafter\n".to_vec()));
        assert_eq!(w.provider.list().await.expect("list").len(), 1, "no second machine");
        assert!(w.bookings.get(&id).await.expect("store").expect("booked").closed);
    }

    /// The price a run's answer carries is settled later: until then it is for the whole job, not for what this mek saw.
    #[tokio::test(start_paused = true)]
    async fn a_job_taken_over_is_priced_from_its_booking_before_it_is_settled() {
        let w = world(100).await;
        let id = left_running(&w, "k").await;
        w.clock.advance(Duration::from_mins(59));
        let (board, next) = next_mek(&w);
        let (reported, early) = oneshot::channel();
        let run = tokio::spawn({
            let id = id.clone();
            async move { next.resume(id, Request { reported: Some(reported), ..request(3_600) }, false).await }
        });
        while !board.has(&id) {
            tokio::task::yield_now().await;
        }
        w.clock.advance(Duration::from_mins(1));
        assert!(board.finish(&id, passed()));
        let early = early.await.expect("told");
        assert_eq!((early.cost, early.timing.report_ms), (Cents(9), 3_600_000));
        assert_eq!(run.await.expect("joined").expect("resumed").cost, Cents(9));
    }

    /// The next mek is on another host, whose clock can be behind.
    #[tokio::test(start_paused = true)]
    async fn a_job_taken_over_by_a_host_whose_clock_is_behind_took_no_less_than_its_phases() {
        let w = world(100).await;
        let id = left_running(&w, "k").await;
        let board = Arc::new(Board::new(b"a secret of thirty-two characters".to_vec()));
        let behind = Arc::new(Fake::at_unix(T0 - 7_200));
        let ids: Arc<dyn IdGen> = Arc::new(Sequence::new("job"));
        let next = Dispatcher::new(w.provider.clone(), w.bookings.clone(), board.clone(), behind, ids, "https://mek.example");
        let (reported, early) = oneshot::channel();
        let run = tokio::spawn({
            let id = id.clone();
            async move { next.resume(id, Request { reported: Some(reported), ..request(3_600) }, false).await }
        });
        while !board.has(&id) {
            tokio::task::yield_now().await;
        }
        let phases = Phases { fetch_ms: 600_000, run_ms: 3_000_000, ..Phases::default() };
        assert!(board.finish(&id, Report { phases, ..passed() }));
        let early = early.await.expect("told");
        assert_eq!((early.timing.report_ms, early.timing.taken_over), (3_600_000, Some(TakenOver::Booked)));
        assert_eq!(early.cost, Cents(9), "an hour's price");
        run.await.expect("joined").expect("resumed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_resumed_job_whose_machine_ended_is_not_run_again() {
        let w = world(100).await;
        let id = left_running(&w, "k").await;
        w.clock.advance(Duration::from_mins(30));
        let machine = MachineId(w.bookings.get(&id).await.expect("store").expect("booked").machine.expect("placed"));
        w.provider.stop(&machine).await.expect("stopped");
        let cost = w.provider.status(&machine).await.expect("status").cost;
        let (board, next) = next_mek(&w);
        board.keep_log(&id, b"before\n".to_vec());
        let done = next.resume(id.clone(), request(600), true).await.expect("resumed");
        assert_eq!((done.report, done.log, done.cost), (None, b"before\n".to_vec(), cost));
        assert!(w.bookings.get(&id).await.expect("store").expect("booked").closed);
        let again = next.resume(id, request(600), true).await.expect("resumed");
        assert_eq!((again.report, again.cost), (None, cost), "nor once its booking is closed");
        assert_eq!(w.provider.running(), []);
    }

    #[tokio::test(start_paused = true)]
    async fn a_resumed_job_that_never_started_starts_only_while_it_is_fresh() {
        let w = world(100).await;
        let stale = w.dispatcher.resume("job00007".to_owned(), request(600), false).await.expect("given up");
        assert_eq!((stale.report, stale.cost), (None, Cents::ZERO));
        assert_eq!(w.provider.running(), []);
        let run = tokio::spawn({
            let d = w.dispatcher.clone();
            async move { d.resume("job00007".to_owned(), request(600), true).await }
        });
        machine(&w, Duration::from_mins(1), Some(passed())).await;
        let done = run.await.expect("joined").expect("resumed");
        assert_eq!((done.id.as_str(), done.report), ("job00007", Some(passed())));
    }

    /// mek died between the machine's start and the write that names it, or before the start: these look alike, so a
    /// settlement leaves the booking to the sweep.
    #[tokio::test(start_paused = true)]
    async fn an_earlier_start_that_named_no_machine_is_left_to_the_sweep() {
        let w = world(100).await;
        w.provider.drop_starts(1);
        assert!(w.dispatcher.run(keyed()).await.is_err());
        assert_eq!(w.dispatcher.settle_earlier("tinkworks", "k").await.expect("looked"), Earlier::Unnamed);
        assert!(!w.bookings.get(&stable_id("tinkworks", "k")).await.expect("store").expect("booked").closed);
    }

    fn keyed() -> Request {
        Request { key: Some("k".to_owned()), ..request(600) }
    }

    async fn all_open(w: &World) -> Vec<crate::bookings::Booked> {
        w.bookings.all_open().await.expect("store")
    }

    /// The provider answers nothing: however often the job is tried, one maximum is held for it. Once a try works, that
    /// same booking pays.
    #[tokio::test(start_paused = true)]
    async fn attempts_of_one_job_hold_one_maximum() {
        let w = world(100).await;
        w.provider.drop_starts(3);
        for _ in 0..3 {
            assert!(matches!(w.dispatcher.run(keyed()).await, Err(DispatchError::Start(ProviderError::Failed(_)))));
            assert_eq!(all_open(&w).await.len(), 1);
        }
        let d = w.dispatcher.clone();
        let run = tokio::spawn(async move { d.run(keyed()).await });
        machine(&w, Duration::from_mins(30), Some(passed())).await;
        let done = run.await.expect("joined").expect("dispatched");
        let booked = w.bookings.get(&stable_id("tinkworks", "k")).await.expect("store").expect("booked");
        assert_eq!((done.id, booked.cost, all_open(&w).await.len()), (booked.id, Some(Cents(5)), 0));
    }

    /// The first attempt made a machine whose id never reached mek: the second takes its report and starts none.
    #[tokio::test(start_paused = true)]
    async fn a_second_attempt_takes_over_the_machine_the_first_one_lost() {
        let w = world(100).await;
        w.provider.lose_starts(1);
        assert!(w.dispatcher.run(keyed()).await.is_err());
        let lost = w.provider.running();
        let d = w.dispatcher.clone();
        let run = tokio::spawn(async move { d.run(keyed()).await });
        while !w.board.has(&stable_id("tinkworks", "k")) {
            tokio::task::yield_now().await;
        }
        machine(&w, Duration::from_mins(30), Some(passed())).await;
        let done = run.await.expect("joined").expect("dispatched");
        assert_eq!((vec![done.machine], done.cost, all_open(&w).await.len()), (lost, Cents(5), 0));
        assert_eq!(w.provider.list().await.expect("list").len(), 1);
    }

    /// The first attempt's machine ran and ended; the second's does the job. The key pays for both.
    #[tokio::test(start_paused = true)]
    async fn a_job_pays_for_the_machines_of_all_its_attempts() {
        let w = world(100).await;
        w.provider.lose_starts(1);
        assert!(w.dispatcher.run(keyed()).await.is_err());
        let first = w.provider.running().remove(0);
        w.clock.advance(Duration::from_mins(30));
        w.provider.exit(&first, true);
        let d = w.dispatcher.clone();
        let run = tokio::spawn(async move { d.run(keyed()).await });
        machine(&w, Duration::from_mins(30), Some(passed())).await;
        assert_eq!(run.await.expect("joined").expect("dispatched").cost, Cents(10));
        assert_eq!(w.bookings.get(&stable_id("tinkworks", "k")).await.expect("store").expect("booked").cost, Some(Cents(10)));
    }

    /// A refusal tells of its own attempt only.
    #[tokio::test(start_paused = true)]
    async fn a_refused_second_attempt_keeps_the_money_of_an_unanswered_first() {
        let w = world(100).await;
        w.provider.drop_starts(1);
        assert!(w.dispatcher.run(keyed()).await.is_err());
        w.provider.fail_starts(1);
        assert!(matches!(w.dispatcher.run(keyed()).await, Err(DispatchError::Start(ProviderError::Refused(_)))));
        assert_eq!(all_open(&w).await.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_to_settle_leaves_the_booking_open_for_the_next_call() {
        let w = world(100).await;
        let id = left_running(&w, "k").await;
        w.provider.fail_stops(1);
        assert!(w.dispatcher.settle_earlier("tinkworks", "k").await.is_err());
        assert!(!w.bookings.get(&id).await.expect("store").expect("booked").closed, "still open");
        assert!(matches!(w.dispatcher.settle_earlier("tinkworks", "k").await, Ok(Earlier::Stopped(_))));
        assert!(w.bookings.get(&id).await.expect("store").expect("booked").closed);
    }

    async fn until_posted(w: &World) {
        while !w.board.has(&stable_id("tinkworks", "k")) {
            tokio::task::yield_now().await;
        }
    }

    /// The machine the first attempt lost is on its way out, so no report will come from it.
    #[tokio::test(start_paused = true)]
    async fn a_machine_that_is_stopping_is_not_taken_over() {
        let w = world(100).await;
        w.provider.lose_starts(1);
        assert!(w.dispatcher.run(keyed()).await.is_err());
        let lost = w.provider.running().remove(0);
        w.provider.slow_stops(1);
        w.provider.stop(&lost).await.expect("asked");
        let d = w.dispatcher.clone();
        let run = tokio::spawn(async move { d.run(keyed()).await });
        until_posted(&w).await;
        while w.provider.list().await.expect("list").len() < 2 {
            tokio::task::yield_now().await;
        }
        assert!(w.board.finish(&stable_id("tinkworks", "k"), passed()));
        assert_ne!(run.await.expect("joined").expect("dispatched").machine, lost);
        assert!(w.provider.running().is_empty(), "both are stopped");
    }

    /// mek restarted, and the slot its booking names works for another job: that job keeps it, whether this one is asked
    /// for again or is settled.
    #[tokio::test(start_paused = true)]
    async fn a_slot_that_went_on_to_another_job_is_neither_taken_over_nor_stopped() {
        for settle in [false, true] {
            let w = world(100).await;
            let id = left_running(&w, "k").await;
            w.board.forget(&id);
            let slot = w.provider.running().remove(0);
            w.provider.reuse(&slot, "another1");
            let most = w.bookings.get(&id).await.expect("store").expect("booked").most;
            if settle {
                assert_eq!(w.dispatcher.settle_earlier("tinkworks", "k").await.expect("settled"), Earlier::Gone(most));
            } else {
                w.provider.fail_starts(1);
                let ran = tokio::time::timeout(Duration::from_secs(60), w.dispatcher.run(keyed())).await;
                assert!(ran.expect("it waits for nothing").is_err(), "it asked for a machine of its own");
            }
            assert_eq!(w.provider.running(), vec![slot], "{settle}");
            assert_eq!(w.bookings.get(&id).await.expect("store").expect("booked").cost, Some(most));
        }
    }

    /// The slot goes on to another job while this one waits for its report there: it isn't stopped for this one.
    #[tokio::test(start_paused = true)]
    async fn a_slot_taken_over_is_stopped_only_while_it_works_for_the_job() {
        let w = world(100).await;
        w.provider.lose_starts(1);
        assert!(w.dispatcher.run(keyed()).await.is_err());
        let slot = w.provider.running().remove(0);
        let d = w.dispatcher.clone();
        let run = tokio::spawn(async move { d.run(keyed()).await });
        until_posted(&w).await;
        w.provider.reuse(&slot, "another1");
        assert!(w.board.finish(&stable_id("tinkworks", "k"), passed()));
        assert_eq!(run.await.expect("joined").expect("dispatched").report, Some(passed()));
        assert_eq!(w.provider.running(), vec![slot]);
        let booked = w.bookings.get(&stable_id("tinkworks", "k")).await.expect("store").expect("booked");
        assert_eq!(booked.cost, Some(booked.most), "what it cost there is unknown");
    }

    /// The start got no answer, but its machine had reported by then: that is the job's answer.
    #[tokio::test(start_paused = true)]
    async fn a_lost_start_whose_machine_has_reported_is_done() {
        let w = world(100).await;
        let board = w.board.clone();
        w.provider.on_start(move |id| assert!(board.finish(id, passed())));
        w.provider.lose_starts(1);
        let done = w.dispatcher.run(keyed()).await.expect("done");
        assert_eq!((done.report, w.provider.running(), all_open(&w).await.len()), (Some(passed()), vec![], 0));
    }
}
