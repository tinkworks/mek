//! What a machine provider does for mek: start a machine for a job, stop it, and say what state it
//! is in and what it has cost. Fly Machines is the first; another provider implements these three.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::money::{Cents, Size};

tokio::task_local! {
    /// The provider's calls while a machine starts, each with what it was and how long it took in milliseconds: what
    /// a job's `start` time is made of. Set only around [`Provider::start`] by the dispatcher.
    pub static START_STEPS: std::cell::RefCell<Vec<(&'static str, u64)>>;
    /// Turns true once nobody wants the job that starts. Set only around [`Provider::start`] by the dispatcher.
    pub(crate) static UNWANTED: tokio::sync::watch::Receiver<bool>;
}

/// Refuses a start that nobody wants any more, before a call that would start a machine.
pub(crate) fn wanted() -> Result<(), ProviderError> {
    if UNWANTED.try_with(|unwanted| *unwanted.borrow()).unwrap_or(false) { Err(unwanted()) } else { Ok(()) }
}

/// `wait`, which starts nothing, or a refusal as soon as nobody wants the job that waits.
pub(crate) async fn while_wanted<T>(wait: impl Future<Output = T>) -> Result<T, ProviderError> {
    let Ok(mut told) = UNWANTED.try_with(Clone::clone) else { return Ok(wait.await) };
    tokio::select! {
        biased;
        Ok(_) = told.wait_for(|unwanted| *unwanted) => Err(unwanted()),
        waited = wait => Ok(waited),
    }
}

fn unwanted() -> ProviderError {
    ProviderError::Refused("the job's run has ended, so nobody waits for it".to_owned())
}

/// Notes a provider call of `ms` milliseconds as one of the start's steps, when a start is being timed.
pub fn note_step(what: &'static str, ms: u64) {
    let _ = START_STEPS.try_with(|steps| steps.borrow_mut().push((what, ms)));
}

/// The steps as one text, e.g. `get 0.12 s, update 0.80 s, start 1.20 s`; calls of the same kind are added up.
#[must_use]
pub fn steps_text(steps: &[(&'static str, u64)]) -> String {
    let mut summed: Vec<(&'static str, u64)> = Vec::new();
    for (what, ms) in steps {
        match summed.iter_mut().find(|(w, _)| w == what) {
            Some((_, total)) => *total = total.saturating_add(*ms),
            None => summed.push((what, *ms)),
        }
    }
    let text: Vec<String> = summed.iter().map(|(w, ms)| format!("{w} {}.{:02} s", ms / 1000, ms % 1000 / 10)).collect();
    text.join(", ")
}

/// A job that needs a machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    /// The job's id in mek-runs.
    pub id: String,
    /// The machine it needs.
    pub size: Size,
    /// The longest it may run: mek's program on the machine ends it then, and the booking is the
    /// size's price for this long.
    pub time_limit: Duration,
    /// More of the machine's environment: how `mek job` finds mek and proves which job it is
    /// (`MEK_URL`, `MEK_JOB_TOKEN`). The token is a secret: a provider passes it on and never logs it.
    pub env: Vec<(String, String)>,
    /// The repository's warm slots, when a provider may give it one that keeps that repository's build
    /// between jobs ([`crate::slots`]); `None` for a clean machine only.
    pub pool: Option<Pool>,
}

/// The warm slots a job may run on ([`crate::slots`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pool {
    /// The repository (`owner/name`) whose code it runs.
    pub repo: String,
    /// What kind of job it is, so it takes the slot that last ran the same kind (warm for the same target and
    /// features): the function and the options that change what cargo builds. Empty: no preference.
    pub kind: String,
    /// How long it waits for a slot when every one is busy rather than take a clean machine. A repository with
    /// no slots still gets a clean machine at once.
    pub wait: Wait,
}

/// How long a job waits for a busy repository's slot ([`Pool::wait`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// A clean machine at once.
    Never,
    /// Up to this long, then a clean machine: a warm build answers in seconds, a cold one in minutes.
    For(std::time::Duration),
    /// Until one is free: a job that outgrows a clean machine's 8 GB root file system (a Bazel build).
    Always,
}

/// The provider's id for a machine.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MachineId(pub String);

impl fmt::Display for MachineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a machine is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Asked for, not running yet.
    Starting,
    /// Running the job.
    Running,
    /// Asked to stop, not stopped yet: it may still cost. Stopping is asynchronous on Fly.
    Stopping,
    /// Stopped: it costs nothing more.
    Stopped,
}

/// A machine's state and what it has cost so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    /// Where it is in its life.
    pub state: State,
    /// What it has cost so far; final once it is [`State::Stopped`].
    pub cost: Cents,
}

/// A call to the provider failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    /// The provider has no machine with this id.
    #[error("no machine {0}")]
    Unknown(MachineId),
    /// The provider refused the call, and it changed nothing: for [`Provider::start`], no machine
    /// was made. The text says why, with nothing secret in it.
    #[error("the provider refused: {0}")]
    Refused(String),
    /// The call may or may not have taken effect: the provider couldn't be reached, timed out or
    /// answered unclearly. For [`Provider::start`], a machine may be running with no id known to
    /// mek. The text says why, with nothing secret in it.
    #[error("the provider failed: {0}")]
    Failed(String),
    /// The machine was asked to stop and is not stopped yet; ask again later.
    #[error("machine {0} is still stopping")]
    NotStopped(MachineId),
}

/// A provider of machines.
pub trait Provider: Send + Sync {
    /// What the job on `machine` reported of its volume: whether it holds Bazel's output base, so the next `bazel` job
    /// can go to it ([`crate::slots`]). Before the [`Provider::stop`] that frees its slot. Nothing for a provider that
    /// keeps no slots.
    fn note_output_base(&self, machine: &MachineId, holds: bool) {
        let _ = (machine, holds);
    }

    /// Whether what the job on `machine` writes outlives it, on a warm slot's volume: a stop in the middle of a
    /// toolchain's install could leave a half-made one for the jobs after it. Known for a machine this provider started.
    fn keeps_volume(&self, machine: &MachineId) -> bool {
        let _ = machine;
        false
    }

    /// Starts a machine for `job`, labeled with the job's id so a sweep can find it.
    /// [`ProviderError::Refused`] means no machine was made; [`ProviderError::Failed`], that one
    /// may have been.
    fn start(&self, job: &Job) -> impl Future<Output = Result<MachineId, ProviderError>> + Send;

    /// Asks machine `id` to stop; asking one that is stopped already succeeds. The machine may still
    /// be [`State::Stopping`] when this returns.
    fn stop(&self, id: &MachineId) -> impl Future<Output = Result<(), ProviderError>> + Send;

    /// Machine `id`'s state and what it has cost so far.
    fn status(&self, id: &MachineId) -> impl Future<Output = Result<Status, ProviderError>> + Send;
}

/// A machine as a listing of the provider's shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    /// The provider's id for it.
    pub id: MachineId,
    /// The job it was started for, from its label; `None` for a machine mek didn't start.
    pub job: Option<String>,
    /// Where it is in its life.
    pub state: State,
    /// Whether it works for one job after another (a warm slot or a spare), so that its label can be an earlier job's.
    pub reused: bool,
}

/// What a machine is doing about one job, as [`List::look`] and [`List::end`] find it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work {
    /// It works for the job, or is on its way to it or, when `stopping`, from it.
    Going { stopping: bool },
    /// Its work for the job is over, and cost this. `stopped`: because this call stopped it.
    Over { cost: Cents, stopped: bool },
    /// Its label names another job, or none, and it is `running` or not. What the job cost there is unknown.
    Another { running: bool },
}

/// A provider that can list its machines and end one for a given job, for the sweep (docs/design.md, "The sweep").
pub trait List: Provider {
    /// Every machine that isn't gone, mek's and others'.
    fn list(&self) -> impl Future<Output = Result<Vec<Listed>, ProviderError>> + Send;

    /// Every machine made for job `job`, those that are gone included, as far as the provider still knows them.
    fn made_for(&self, job: &str) -> impl Future<Output = Result<Vec<MachineId>, ProviderError>> + Send;

    /// What machine `id` is doing about `job`. Changes nothing.
    fn look(&self, id: &MachineId, job: &str) -> impl Future<Output = Result<Work, ProviderError>> + Send;

    /// Stops machine `id` if it still works for `job`, and waits a while until it has stopped, so that the cost is
    /// final; never [`Work::Going`]. A reused machine that has gone on to another job is left alone: this provider
    /// starts no job on it between the look at its label and the stop. [`ProviderError::NotStopped`] when it was asked to
    /// stop and still hasn't.
    fn end(&self, id: &MachineId, job: &str) -> impl Future<Output = Result<Work, ProviderError>> + Send;

    /// Job `job`, which this mek started on machine `id`, is over: frees the machine's slot for the next job at once,
    /// and asks the machine to stop if it still works for `job`. Gives what the job cost by now, without waiting for the
    /// machine to stop; `None` when the machine has gone on to another job, which is left alone: its run's cost isn't
    /// `job`'s. Needed only where a machine is reused; else a stop, whatever it answers, and the status.
    fn leave(&self, id: &MachineId, job: &str) -> impl Future<Output = Result<Option<Cents>, ProviderError>> + Send {
        let _ = job;
        async move {
            let _ = self.stop(id).await;
            Ok(Some(self.status(id).await?.cost))
        }
    }
}

impl<P: Provider> Provider for Arc<P> {
    fn note_output_base(&self, machine: &MachineId, holds: bool) {
        (**self).note_output_base(machine, holds);
    }

    fn keeps_volume(&self, machine: &MachineId) -> bool {
        (**self).keeps_volume(machine)
    }

    fn start(&self, job: &Job) -> impl Future<Output = Result<MachineId, ProviderError>> + Send {
        (**self).start(job)
    }
    fn stop(&self, id: &MachineId) -> impl Future<Output = Result<(), ProviderError>> + Send {
        (**self).stop(id)
    }
    fn status(&self, id: &MachineId) -> impl Future<Output = Result<Status, ProviderError>> + Send {
        (**self).status(id)
    }
}

impl<P: List> List for Arc<P> {
    fn list(&self) -> impl Future<Output = Result<Vec<Listed>, ProviderError>> + Send {
        (**self).list()
    }
    fn made_for(&self, job: &str) -> impl Future<Output = Result<Vec<MachineId>, ProviderError>> + Send {
        (**self).made_for(job)
    }
    fn look(&self, id: &MachineId, job: &str) -> impl Future<Output = Result<Work, ProviderError>> + Send {
        (**self).look(id, job)
    }
    fn end(&self, id: &MachineId, job: &str) -> impl Future<Output = Result<Work, ProviderError>> + Send {
        (**self).end(id, job)
    }
    fn leave(&self, id: &MachineId, job: &str) -> impl Future<Output = Result<Option<Cents>, ProviderError>> + Send {
        (**self).leave(id, job)
    }
}
