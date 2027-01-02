//! Runs of pipelines and the jobs they call for, as docs/design.md describes them.
//!
//! - A **run** is the pipeline on one set of files. The files belong to main or to a pull request ([`Scope`]).
//! - A **job** is one call of one of mek's functions. The same call in the same run is the same job, so
//!   a program that runs again from its first line, after a restart, finds its jobs and their answers. If another
//!   version of mek makes other calls of the same program, those are other jobs, and the old ones no longer count.
//! - A job can get the **answer of an earlier one** with the same [`Inputs`]. If a machine made it, only main's
//!   answers are for everyone; a pull request's are for that pull request.
//! - [`Outcome::NoAnswer`] is the machine's fault, or GitHub's, not the code's. The job gets one more attempt,
//!   and nothing of it is reused.
//! - An answer that turns out to be wrong can be [taken back](Store::take_back), with every copy of it.
//!
//! One mek at a time has a run. [`Store::take_over`] gives the open ones of earlier starts ([`Boot`]) to the mek
//! that started last, and from then on what the one before still writes is refused ([`Error::Lost`]). No lease has
//! to be renewed for that, so an idle mek never asks the database.
//!
//! Which of two meks acts at all, while a deploy has both running, is [`handover`]'s.
//!
//! [`MemStore`] is the store for tests, and `PgStore` (feature `postgres`) the real one.

pub mod bisect;
#[cfg(any(test, feature = "conformance"))]
pub mod conformance;
pub mod first;
pub mod handover;
pub mod main_runs;
mod mem;
#[cfg(feature = "postgres")]
mod pg;
pub mod posted;
pub mod trace;
mod traced;

#[cfg(feature = "postgres")]
pub use first::PgFirsts;
pub use first::{FIRST_LIFE, Firsts, MemFirsts};
#[cfg(feature = "postgres")]
pub use handover::PgHolder;
#[cfg(feature = "postgres")]
pub use main_runs::PgMainRuns;
pub use main_runs::{Coverage, MainRun, MainRuns, MemMainRuns, RunConclusion, RunStatus};
pub use mem::MemStore;
#[cfg(feature = "postgres")]
pub use pg::PgStore;
#[cfg(feature = "postgres")]
pub use posted::PgPosted;
pub use posted::{MemPosted, Place, Posted};
pub use trace::Trace;
pub use traced::Traced;

use mek_core::cache::BoxFut;
use ring::digest::{Context, SHA256};
use serde_json::Value;

pub type RunId = i64;
pub type JobId = i64;
/// A local answer's number (see [`LocalAnswer`]).
pub type LocalId = i64;

/// The most jobs a run may have.
pub const MAX_JOBS: usize = 40;

/// How often a job is tried when the machine fails, not the code.
pub const MAX_ATTEMPTS: i16 = 2;

/// The longest arguments or value of a job, as JSON, in bytes: a pipeline's source has the same limit.
const MAX_JSON: usize = 64 << 10;
const MAX_DEPTH: usize = 64;

/// The longest name of a repository, in bytes.
const MAX_NAME: usize = 200;

/// The longest summary, in characters. GitHub takes 65,535 in a check.
const MAX_SUMMARY: usize = 60_000;

/// How long a job's log can be read after it was written. What a check on GitHub shows of it stays there.
pub const LOG_LIFE: std::time::Duration = std::time::Duration::from_hours(7 * 24);

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum Error {
    /// A later start of mek has the run now. Whoever gets this stops, and cancels nothing.
    #[error("another mek has the run")]
    Lost,
    #[error("the run has ended")]
    Ended,
    #[error("a pipeline starts at most {MAX_JOBS} jobs")]
    TooManyJobs,
    /// The store never takes this, however often it is tried.
    #[error("{0}")]
    Refused(String),
    #[error("run store: {0}")]
    Store(String),
}

/// How a run or a job ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    /// The machine failed, or GitHub did, so nobody knows.
    NoAnswer,
    /// Nobody needs the answer any more.
    Cancelled,
    /// Only a job: the change doesn't need it.
    Skipped,
}

impl Outcome {
    pub const ALL: &[Outcome] = &[Outcome::Passed, Outcome::Failed, Outcome::NoAnswer, Outcome::Cancelled, Outcome::Skipped];

    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Passed => "passed",
            Outcome::Failed => "failed",
            Outcome::NoAnswer => "no_answer",
            Outcome::Cancelled => "cancelled",
            Outcome::Skipped => "skipped",
        }
    }

    /// Whether a run can be green with such a job.
    pub fn is_fine(self) -> bool {
        matches!(self, Outcome::Passed | Outcome::Skipped)
    }
}

/// What whoever ran the program knows at its end. The [`Outcome`] follows from that and from the jobs: see
/// [`Store::end`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// The program ended well.
    Done,
    /// The program is wrong, or one of its calls.
    Broken,
    /// mek, the machine or GitHub failed, so the program didn't get to its end.
    GaveUp,
    /// Nobody needs the answer any more.
    Cancelled,
}

/// Whether a call's arguments make it advisory: its one object of options says `advisory: true`. An advisory job
/// runs, is recorded and reused like any other, and its answer is shown, but it never decides the run's verdict.
/// The flag is in the arguments, which both stores keep: no store needs a column for it, and the job of an advisory
/// call is another job than the same call without it.
pub fn is_advisory(arguments: &Value) -> bool {
    match arguments.as_array().map(Vec::as_slice) {
        Some([Value::Object(fields)]) => fields.get("advisory") == Some(&Value::Bool(true)),
        _ => false,
    }
}

/// The verdict on a run, the same for both stores: from the jobs that its program called for, each with its outcome,
/// whether that was taken back, and whether it is [advisory](is_advisory). Advisory jobs don't count, so a program
/// that calls for nothing else calls for nothing.
fn verdict(ending: Ending, jobs: &[(Option<Outcome>, bool, bool)]) -> Outcome {
    let jobs: Vec<(Option<Outcome>, bool)> =
        jobs.iter().filter(|(_, _, advisory)| !advisory).map(|(outcome, taken_back, _)| (*outcome, *taken_back)).collect();
    let any = |outcome| jobs.iter().any(|(o, _)| *o == outcome);
    let nobody_knows = any(Some(Outcome::NoAnswer)) || jobs.iter().any(|(_, taken_back)| *taken_back);
    match ending {
        Ending::Cancelled => Outcome::Cancelled,
        Ending::Broken => Outcome::Failed,
        _ if any(Some(Outcome::Failed)) => Outcome::Failed,
        Ending::GaveUp => Outcome::NoAnswer,
        // A program that calls for nothing, or didn't wait for something.
        Ending::Done if jobs.is_empty() || any(None) || any(Some(Outcome::Cancelled)) => Outcome::Failed,
        Ending::Done if nobody_knows => Outcome::NoAnswer,
        Ending::Done => Outcome::Passed,
    }
}

/// Whose files a run is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scope {
    Main,
    /// The pull request with this number.
    Pull(u64),
    /// A merge group that holds the pull request with this number alone, or `Group(0)` for one whose pull requests
    /// aren't known (a pull request's number is never 0). Its machine answers are its own: no run of another scope
    /// reads them, main's included, since the group may never land. It reads main's machine answers and those that
    /// need no machine, as any run does, and, with [`Call::proved_by`], those of its pull request's run.
    ///
    /// A deploy rolls back, not the database: the mek before reads `group/<n>` as a scope it doesn't know. It reports
    /// the run when it takes runs over ([`Found::unknown`]) and leaves it alone, but its listings
    /// ([`Store::recent`], [`Store::at_head`]) fail while the run is among those they read, and the run is never
    /// written by it. That is the cost of a scope the group's answers can't leak from (docs/hosting.md).
    Group(u64),
    /// Work that isn't pushed (#45), on the branch that this number stands for: the worker makes it from the branch's
    /// name. What a machine answered for it would be for that branch alone; what needs none is for everyone with the
    /// same inputs, as any run's is, and that is how the push finds its answers. The mek before reads `unpushed/<n>` as
    /// it reads a group's scope.
    Unpushed(u64),
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Scope::Main => f.write_str("main"),
            Scope::Pull(number) => write!(f, "pull/{number}"),
            Scope::Group(number) => write!(f, "group/{number}"),
            Scope::Unpushed(branch) => write!(f, "unpushed/{branch}"),
        }
    }
}

impl Scope {
    #[cfg_attr(not(any(test, feature = "postgres")), expect(dead_code, reason = "only a database has text"))]
    fn parse(text: &str) -> Option<Scope> {
        let scope = match text.split_once('/') {
            Some(("pull", number)) => Scope::Pull(number.parse().ok()?),
            Some(("group", number)) => Scope::Group(number.parse().ok()?),
            Some(("unpushed", branch)) => Scope::Unpushed(branch.parse().ok()?),
            _ => Scope::Main,
        };
        (scope.to_string() == text).then_some(scope)
    }
}

/// A commit's full id.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Commit(String);

impl Commit {
    /// `None` unless `id` is 40 lowercase hex digits, or 64 as in a SHA-256 repository.
    pub fn new(id: &str) -> Option<Commit> {
        let hex = id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        (hex && matches!(id.len(), 40 | 64)).then(|| Commit(id.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A repository on GitHub. Its number says which it is: a name can be given to another one later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    pub id: u64,
    /// `owner/name` when the run was opened, only to show it.
    pub name: String,
}

impl Repository {
    /// As the database has it.
    fn number(&self) -> Result<i64, Error> {
        i64::try_from(self.id).map_err(|_| Error::Refused(format!("{} is not a repository's number", self.id)))
    }
}

/// What a run is about. Two with the same `repository`, `scope`, `files` and `round` are the same run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRun {
    pub repository: Repository,
    pub scope: Scope,
    /// The commit that has the files. For a pull request that is GitHub's merge of it into main.
    pub files: Commit,
    /// The commit that gets the checks, if there is one.
    pub head: Option<Commit>,
    /// 1, or more to run the same files again on purpose.
    pub round: i32,
}

/// The `round` of a run of main's own push. The queue moves main to a merge group's commit, so the push and the group
/// can be about the same files: the group's run has a scope of its own ([`Scope::Group`]), and this round marks the
/// push's, so that nothing takes one for the other (docs/design.md, "Who may write the cache"). No run is repeated on
/// purpose this often.
pub const PUSH_ROUND: i32 = i32::MAX;

/// The `round` of the first run that checks a local answer ([`NewRun::checking`]): one that nobody gets to by asking again.
const CHECK_ROUNDS: i32 = 1 << 30;

impl NewRun {
    /// The run in which mek does the jobs of `run` itself that have a [`LocalAnswer`], to compare. It is of the same pull
    /// request and the same files, and there is one for each run. No commit gets its checks, so [`Store::at_head`] leaves it
    /// out. `None` for a run that can have no local answer.
    #[must_use]
    pub fn checking(run: &Run) -> Option<NewRun> {
        let round = i32::try_from(run.id).ok()?.checked_add(CHECK_ROUNDS)?;
        let pull = matches!(run.about.scope, Scope::Pull(_)) && run.about.checks().is_none();
        pull.then(|| NewRun { head: None, round, ..run.about.clone() })
    }

    /// The run whose local answers this one checks, if it is such a run ([`NewRun::checking`]).
    #[must_use]
    pub fn checks(&self) -> Option<RunId> {
        let run = self.round.checked_sub(CHECK_ROUNDS).filter(|run| *run >= 0)?;
        matches!(self.scope, Scope::Pull(_)).then(|| RunId::from(run))
    }

    /// Whether this is a run of a push to main, not a merge group's or a pull request's.
    #[must_use]
    pub fn is_push(&self) -> bool {
        self.scope == Scope::Main && self.round == PUSH_ROUND
    }

    fn check(&self) -> Result<(), Error> {
        self.repository.number()?;
        let name = &self.repository.name;
        if !name.is_empty() && name.len() <= MAX_NAME && !name.contains(char::is_control) && self.round >= 1 {
            return Ok(());
        }
        Err(Error::Refused(format!("{name:.200?}, round {}, is not a run", self.round)))
    }
}

/// One start of mek. A later one is greater, and can take over the runs of an earlier one, never the reverse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Boot(i32);

/// The right to write to a run, until another mek takes it over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    run: RunId,
    epoch: i32,
}

impl Held {
    pub fn run(self) -> RunId {
        self.run
    }
}

/// What [`Store::open`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    /// The caller runs the program.
    New(Held),
    /// There was such a run already, it is open, and this start of mek has it. Either a delivery came twice, or the
    /// reply to the first call was lost: then the caller doesn't run the program yet, and has to.
    Mine(Held),
    /// There was such a run already. It has ended, or another start of mek has it.
    Known(RunId),
}

/// What [`Store::take_over`] found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// The caller's, in the order they were opened.
    pub runs: Vec<(Held, Run)>,
    /// Runs that this version of mek can't read, each with the reason: a newer one wrote them before a rollback.
    /// They wait for a mek that can.
    pub unknown: Vec<(RunId, String)>,
}

/// What kind of thing Git has at a path. A job can tell them apart, so an answer depends on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    File,
    Executable,
    /// A symbolic link. Its content is only the path that it points to: what is there is another file.
    Link,
    /// A submodule. Its id is the commit, which fixes all that is in it.
    Submodule,
}

impl Kind {
    /// From Git's mode, as in GitHub's trees. `None` for a directory, which has no content of its own, and for what
    /// Git doesn't write.
    pub fn from_mode(mode: &str) -> Option<Kind> {
        match mode {
            // Git checks out the second, from before 2005, like the first.
            "100644" | "100664" => Some(Kind::File),
            "100755" => Some(Kind::Executable),
            "120000" => Some(Kind::Link),
            "160000" => Some(Kind::Submodule),
            _ => None,
        }
    }

    fn mode(self) -> &'static str {
        match self {
            Kind::File => "100644",
            Kind::Executable => "100755",
            Kind::Link => "120000",
            Kind::Submodule => "160000",
        }
    }
}

/// A file that a job can see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct File<'a> {
    /// From the top of the repository: a file that moved is another one.
    pub path: &'a str,
    pub kind: Kind,
    /// Git's id for its content.
    pub id: &'a str,
}

/// A digest of everything a job's answer depends on: equal inputs, equal answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Inputs([u8; 32]);

impl Inputs {
    /// Inputs that were named elsewhere, such as on the owner's machine by this same code, by their digest.
    pub fn from_digest(digest: [u8; 32]) -> Inputs {
        Inputs(digest)
    }

    /// The digest.
    pub fn digest(&self) -> [u8; 32] {
        self.0
    }

    /// `files` are all that the job can see, in any order: also what a link points to, and nothing that isn't
    /// there. `facts` is everything else that the answer depends on, by name and in any order:
    ///
    /// - mek's version, which fixes that of its tools, and Rust's if the job uses it
    /// - the kind of machine, if one does the work
    /// - the commit, for a job that can read the history, and main's newest for one that compares with it
    /// - what is outside the repository and changes by itself, such as the day's list of advisories or the newest
    ///   release of a crate. A job that can't name it has no inputs at all, and its answer isn't reused.
    pub fn new<'a>(
        function: &str,
        arguments: &Value,
        facts: impl IntoIterator<Item = (&'a str, &'a str)>,
        files: impl IntoIterator<Item = File<'a>>,
    ) -> Inputs {
        let mut facts: Vec<(&str, &str)> = facts.into_iter().collect();
        facts.sort_unstable();
        let mut files: Vec<[&str; 3]> = files.into_iter().map(|f| [f.path, f.kind.mode(), f.id]).collect();
        files.sort_unstable();
        let (arguments, count) = (arguments.to_string(), facts.len().to_string());
        let facts = facts.into_iter().flat_map(|(name, value)| [name, value]);
        // With their number, so that a fact can't pass for a file.
        Inputs(digest([function, &arguments, &count].into_iter().chain(facts).chain(files.into_iter().flatten())))
    }
}

/// SHA-256 over the parts, each after its length: no two lists of parts look the same.
fn digest<'a>(parts: impl IntoIterator<Item = &'a str>) -> [u8; 32] {
    let mut context = Context::new(&SHA256);
    for part in parts {
        context.update(&(part.len() as u64).to_be_bytes());
        context.update(part.as_bytes());
    }
    let mut out = [0; 32];
    out.copy_from_slice(context.finish().as_ref());
    out
}

/// The rules by which machines get the files that their answers are about, as part of each machine call's key: a run takes
/// no machine's answer that another number of them made. Raised with them.
pub const MACHINE_RULES: &str = "2";

/// A call of one of mek's functions.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    function: String,
    arguments: Value,
    machine: bool,
    inputs: Option<Inputs>,
    key: [u8; 32],
    local: bool,
    below: Option<Below>,
    proof: Option<RunId>,
}

/// The pull request below another in a stack (docs/stacks.md): the run's files have its newest commit in them, so
/// the run runs all of its code anyway. A job may take a machine's answer from a run of that commit, not only from
/// main's or its own pull request's. Never a fork's: the worker names one only for the repository's own branches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Below {
    pub number: u64,
    /// Its newest commit, which the run's files have in them: only runs of it count.
    pub head: Commit,
}

impl Call {
    /// `machine`: whether a machine makes the answer, which decides who may use it. Without `inputs` the
    /// answer is for this run alone, and no earlier one is looked for.
    ///
    /// Refuses arguments that are too long, too deep, or have a NUL, which Postgres can't store.
    pub fn new(function: &str, arguments: Value, machine: bool, inputs: Option<Inputs>) -> Result<Call, Error> {
        if function.is_empty() || !function.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Error::Refused(format!("{function:?} is not a function's name")));
        }
        let text = storable(&arguments).map_err(|why| Error::Refused(format!("{function}: its arguments {why}")))?;
        let key = digest([function, text.as_str()].into_iter().chain(machine.then_some(MACHINE_RULES)));
        Ok(Call { function: function.to_owned(), arguments, machine, inputs, key, local: false, below: None, proof: None })
    }

    /// Lets the job take a [`LocalAnswer`] of its own pull request when no answer of mek's fits: for a change whose
    /// `trust` setting resolves to `local` (mek-settings), and only for a call that would need a machine. Answers that
    /// need none, mek gives faster itself.
    #[must_use]
    pub fn trusting_local(mut self) -> Call {
        self.local = self.machine;
        self
    }

    /// Lets a job of a [`Scope::Group`] run take the answer that `proof`, a passed run of the pull request that the
    /// group holds alone, has for the same call (the same function and arguments), when the group has the very tree that
    /// run was judged on: the caller proved that, and the store checks only what it can: the run is of the
    /// repository, of `Scope::Pull(n)` for this group's `Scope::Group(n)`, and passed.
    ///
    /// For a call that needs a machine. The answer is the proof's own, never a copy of another's, and still not taken
    /// back. A call with inputs needs the same inputs there, and one without needs none there: the run's code is the
    /// group's, so what was not named is the same too (owner, 2026-12-20). Otherwise nothing is reused for a call
    /// without inputs.
    #[must_use]
    pub fn proved_by(mut self, proof: RunId) -> Call {
        self.proof = self.machine.then_some(proof);
        self
    }

    /// Lets the job take a machine's answer from a run of `below`'s newest commit too (see [`Below`]).
    #[must_use]
    pub fn sharing_below(mut self, below: Below) -> Call {
        self.below = Some(below);
        self
    }
}

/// A job's answer that a developer's own machine reported, signed (reseetz's check receipt, docs/design.md "Answers
/// from the owner's machine"). It is for its own pull request only, never main's, and only for a call that
/// [trusts local answers](Call::trusting_local). The store keeps the receipt it came with, as evidence.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalAnswer {
    pub repository: Repository,
    /// Always a pull request.
    pub scope: Scope,
    pub inputs: Inputs,
    /// The Ed25519 key that signed the receipt.
    pub signer: [u8; 32],
    /// The signed receipt, as it came.
    pub receipt: Vec<u8>,
    /// The same key's signature over `scope`'s pull request and the receipt, which doesn't name it. The caller checked
    /// it; the store keeps it as evidence, and takes an answer without one (from a mek before it) for no job.
    pub pull_signature: [u8; 64],
    pub answer: Answer,
}

impl LocalAnswer {
    /// The signer's name, as the server that took the answer wrote it.
    fn name(&self) -> &str {
        self.answer.value["signer"].as_str().unwrap_or(NO_NAME)
    }

    /// Whether `other` says the same, whatever bytes its signature over the pull request has.
    fn says_the_same(&self, other: &LocalAnswer) -> bool {
        self == &LocalAnswer { pull_signature: self.pull_signature, ..other.clone() }
    }

    fn check(&self) -> Result<(), Error> {
        self.repository.number()?;
        if self.scope == Scope::Main {
            return Err(Error::Refused("main's answers come from mek's machines only".to_owned()));
        }
        if !matches!(self.answer.outcome, Outcome::Passed | Outcome::Failed) {
            return Err(Error::Refused(format!("a local answer has passed or failed, not {}", self.answer.outcome.as_str())));
        }
        if self.receipt.is_empty() || self.receipt.len() > MAX_RECEIPT {
            return Err(Error::Refused(format!("a receipt has 1 to {MAX_RECEIPT} bytes")));
        }
        Ok(())
    }
}

/// What [`Store::contradict`] took back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Contradicted {
    /// The names of the signers, sorted, whose answers with these inputs for the job's own pull request were contradicted,
    /// now or before.
    pub signers: Vec<String>,
    /// The runs with an answer that this job contradicts, oldest first.
    pub runs: Vec<RunId>,
}

/// A signer whose local answers mek contradicted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Disagreements {
    pub signer: [u8; 32],
    /// The name it had at its newest contradicted answer.
    pub name: String,
    /// For how many inputs, each in one repository, mek has not agreed since.
    pub inputs: i64,
}

/// The longest receipt a [`LocalAnswer`] keeps: reseetz's limit for a check receipt.
const MAX_RECEIPT: usize = 1_024;

/// The value as JSON, if both stores can keep it. The depth comes first: the rest works by recursion.
fn storable(value: &Value) -> Result<String, &'static str> {
    fn check(value: &Value, room: usize) -> Result<(), &'static str> {
        let Some(room) = room.checked_sub(1) else { return Err("are nested too deep") };
        let text = |s: &str| if s.contains('\0') { Err("have a NUL character") } else { Ok(()) };
        match value {
            Value::String(s) => text(s),
            Value::Array(items) => items.iter().try_for_each(|v| check(v, room)),
            Value::Object(fields) => fields.iter().try_for_each(|(k, v)| text(k).and_then(|()| check(v, room))),
            Value::Null | Value::Bool(_) | Value::Number(_) => Ok(()),
        }
    }
    check(value, MAX_DEPTH)?;
    let text = value.to_string();
    if text.len() > MAX_JSON { Err("are over 64 KiB") } else { Ok(text) }
}

/// How a job ended, and what it says.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub outcome: Outcome,
    /// What the program gets.
    pub value: Value,
    /// What people get, in the job's check.
    pub summary: String,
    /// The part of a machine's log that the check shows after the summary. `None`: it has none, or it is in the summary,
    /// where the mek before migration 42 kept it.
    pub log: Option<Log>,
}

/// The part of a job's log that its check shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Log {
    /// The text, masked. A store that is given one keeps it itself, for [`LOG_LIFE`] after its job ended.
    Text(String),
    /// Where object storage has the text: [`with_log`] reads it.
    Key(String),
    /// It was written longer than [`LOG_LIFE`] ago.
    Expired,
    /// Object storage has it and didn't give it.
    Unread,
}

/// `job` with its log's text, where its store reads it from elsewhere. A listing leaves logs where they are.
pub async fn with_log(store: &dyn Store, mut job: Job) -> Job {
    if let Some(answer) = &mut job.answer
        && let Some(Log::Key(key)) = &answer.log
    {
        answer.log = Some(store.read_log(key).await);
    }
    job
}

impl Answer {
    /// Cuts a long summary. Refuses a value that is too long, too deep, or has a NUL.
    pub fn new(outcome: Outcome, value: Value, summary: &str) -> Result<Answer, Error> {
        storable(&value).map_err(|why| Error::Refused(format!("a job's values {why}")))?;
        Ok(Answer { outcome, value, summary: shown(summary), log: None })
    }

    /// The answer with `log`, cut so that it fits in a check with the summary.
    #[must_use]
    pub fn with_log(mut self, log: &str) -> Answer {
        let room = MAX_SUMMARY.saturating_sub(self.summary.chars().count()).saturating_sub(2);
        self.log = Some(Log::Text(shown(log).chars().take(room).collect()));
        self
    }

    /// Of a job that was open when its run ended.
    fn cancelled() -> Answer {
        Answer::cancelled_for("The run ended before this job did.")
    }

    /// Of a job whose run ended before it, and `why` that was.
    fn cancelled_for(why: &str) -> Answer {
        Answer { outcome: Outcome::Cancelled, value: Value::Null, summary: shown(why), log: None }
    }
}

/// Text that both stores can keep.
fn shown(text: &str) -> String {
    text.chars().take(MAX_SUMMARY).map(|c| if c == '\0' { '\u{fffd}' } else { c }).collect()
}

/// A job as the store has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub id: JobId,
    pub function: String,
    pub arguments: Value,
    pub machine: bool,
    pub inputs: Option<Inputs>,
    /// 1, or 2 after the machine failed once.
    pub attempt: i16,
    /// `None` until it has ended.
    pub answer: Option<Answer>,
    /// The job that the answer was made for, if it was an earlier one.
    pub answer_from: Option<JobId>,
    /// The local answer that this job's is, if it came from one.
    pub local_from: Option<LocalId>,
    /// The answer is wrong: see [`Store::take_back`].
    pub taken_back: bool,
}

/// Where a job's answer came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Computed for this run, by mek or on a machine it started.
    Mek,
    /// Copied from an earlier job with the same inputs.
    Reused,
    /// Copied from a [`LocalAnswer`]: a developer's own machine reported it, signed.
    Local,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Mek => "mek",
            Source::Reused => "reused",
            Source::Local => "local",
        }
    }
}

impl Job {
    /// Whether the job is [advisory](is_advisory): shown, never part of the verdict.
    pub fn advisory(&self) -> bool {
        is_advisory(&self.arguments)
    }

    /// Where the answer came from: an earlier job's, or this run's own.
    pub fn source(&self) -> Source {
        match (self.answer_from, self.local_from) {
            (_, Some(_)) => Source::Local,
            (Some(_), None) => Source::Reused,
            (None, None) => Source::Mek,
        }
    }
}

/// The timing of a finished run, and how its jobs were answered, as the worker measured it. Every
/// duration is in milliseconds.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Timing {
    /// `pull_request.updated_at` → the moment the `mek` verdict was posted. `None` when the push
    /// time was unknown (the event had no `updated_at`), never zero.
    pub push_to_verdict_ms: Option<i64>,
    /// Event time → the delivery's receipt. `None` with an unknown push time.
    pub webhook_ms: Option<i64>,
    /// Receipt → the run's end.
    pub run_ms: i64,
    /// Jobs answered from an earlier result (`answer_from` set).
    pub reused_jobs: i64,
    /// Jobs computed in this run.
    pub computed_jobs: i64,
    /// Jobs still open when the run ended.
    pub open_jobs: i64,
    /// Time spent computing jobs, the sum of each computed job's duration.
    pub computed_ms: i64,
    /// Requests made to GitHub's API by the attempt that posted the verdict, its token's included when it minted
    /// one. An earlier attempt that failed isn't counted. `None` in a timing recorded before mek counted them.
    #[serde(default)]
    pub api_calls: Option<i64>,
}

/// A run as the store has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub id: RunId,
    pub about: NewRun,
    /// `None` while it is open.
    pub outcome: Option<Outcome>,
    pub summary: Option<String>,
    /// `None` until the worker has recorded the timing (only for a run it posted a verdict for).
    pub timing: Option<Timing>,
}

/// A run and its jobs.
pub type Seen = (Run, Vec<Job>);

/// The most runs [`Store::at_head`] returns.
pub const MAX_AT_HEAD: usize = 20;

/// The most runs [`Store::recent`] returns.
pub const MAX_RECENT: usize = 50;

/// The most repositories [`Store::repositories`] returns.
pub const MAX_REPOSITORIES: usize = 200;

/// A run without its jobs, and when it began and ended.
pub type Dated = (Run, Times);

/// When a run or a job began and ended, in milliseconds since the Unix epoch. `None` when it hasn't
/// ended, and both when the store keeps no time (a [`MemStore`] without a clock).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Times {
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
}

/// A run whose checks go on a commit, with its jobs in the order of their calls, and when each began
/// and ended: what GitHub's API shows of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub run: Run,
    pub times: Times,
    pub jobs: Vec<(Job, Times)>,
}

/// The run that a job belongs to, and whether it still goes on: see [`Store::runs_of`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunOf {
    pub run: RunId,
    /// Whether it is about main's files ([`Scope::Main`]).
    pub main: bool,
    pub open: bool,
    /// When it ended, in milliseconds since the Unix epoch, if it has and the store keeps time.
    pub ended_ms: Option<i64>,
}

/// Where runs and jobs are. Each method happens whole or not at all. When a reply was lost, the same call again
/// changes nothing more and gives the same answer.
pub trait Store: Send + Sync {
    /// Another start of mek, later than all before it.
    fn boot(&self) -> BoxFut<'_, Result<Boot, Error>>;

    /// Starts a run, unless there is one about the same.
    fn open<'a>(&'a self, boot: Boot, run: &'a NewRun) -> BoxFut<'a, Result<Opened, Error>>;

    /// Gives the caller every open run of an earlier start, and those it has already: it runs the ones that it
    /// doesn't run yet. The mek before can still open runs until it has stopped, so once isn't enough.
    fn take_over(&self, boot: Boot) -> BoxFut<'_, Result<Found, Error>>;

    /// The job of this call: the one the run already has, or a new one. If it has no answer yet and an earlier
    /// job has one that it may use, it gets that. The work of a job without an answer is the caller's to do.
    ///
    /// **An answer is stored only under the inputs of what really ran.** A restart begins work without a machine
    /// again, perhaps in another version of mek, so the job then gets the new call's inputs. A machine may go on with
    /// what it began with, or be gone and another start with what holds now (a setting, the image's tools), and the
    /// store can't tell which. So a machine job without an answer that is called with other inputs than it has loses
    /// them for good: its answer counts for its own run and is never reused.
    fn call<'a>(&'a self, held: Held, call: &'a Call) -> BoxFut<'a, Result<Job, Error>>;

    /// Keeps a local answer for the jobs of its pull request that may use it, and returns its number. The same
    /// answer again gets the same number and changes nothing; the same receipt with anything else is refused. A job
    /// already called keeps waiting for its machine: only jobs called after the report take it.
    fn report_local<'a>(&'a self, answer: &'a LocalAnswer) -> BoxFut<'a, Result<LocalId, Error>>;

    /// Ends the job and returns it. Two cases change less:
    ///
    /// - [`Outcome::NoAnswer`] on the first attempt only counts it: the job comes back without an answer, to be
    ///   tried again.
    /// - An answer that comes twice, late, or for an earlier attempt changes nothing.
    fn finish<'a>(&'a self, held: Held, job: JobId, attempt: i16, answer: &'a Answer) -> BoxFut<'a, Result<Job, Error>>;

    /// Notes what this attempt of the job started outside mek (an Actions run's id, say) and returns the note that
    /// stays: the first one of the attempt. A later start of mek reads it with [`Store::started`] and waits on that
    /// work instead of starting it again.
    fn note_started<'a>(&'a self, held: Held, job: JobId, attempt: i16, note: &'a str) -> BoxFut<'a, Result<String, Error>>;

    /// What this attempt of the job started outside mek, if [`Store::note_started`] noted it.
    fn started(&self, job: JobId, attempt: i16) -> BoxFut<'_, Result<Option<String>, Error>>;

    /// Ends the run, cancels its open jobs, and returns it with its outcome. A run that had ended stays as it was.
    ///
    /// Only the jobs count that the program called for since the last start of mek. The run has
    /// [`Passed`](Outcome::Passed) if the program ended well, called for a job, and each one passed or was skipped.
    /// It has [`NoAnswer`](Outcome::NoAnswer) if nothing is wrong with the code, as far as anybody knows, but a job
    /// has no answer or one that was taken back.
    fn end<'a>(&'a self, held: Held, ending: Ending, summary: &'a str) -> BoxFut<'a, Result<Run, Error>>;

    /// Ends, as [`Outcome::Cancelled`] and with `why`, every open run of `scope` in the repository that was named `name`
    /// (in any case) when they were opened, but those about the files `current`: nobody waits for them any more. Their
    /// open jobs are cancelled with them, and the answers they have stay, for whoever may reuse them. A run that checks local
    /// answers ([`NewRun::checking`]) goes on: whether they were right matters after a newer push and a merge too. Returns the runs it
    /// ended, oldest first. A later start's runs are left alone; whoever had one of an earlier start gets
    /// [`Error::Lost`] from then on.
    fn end_others<'a>(
        &'a self,
        boot: Boot,
        name: &'a str,
        scope: Scope,
        current: Option<&'a Commit>,
        why: &'a str,
    ) -> BoxFut<'a, Result<Vec<RunId>, Error>>;

    /// Takes an answer back that was found to be wrong, given the job that has it, the first or a copy: no job gets
    /// it any more, and no open run passes with it. Returns the runs that have it, oldest first, also those that
    /// ended: their outcome stays, and whether to run them again is the caller's decision. Refuses a job that hasn't
    /// passed, because only those answers are reused. A job with a local answer takes back that local answer, with
    /// every job that has it.
    fn take_back(&self, job: JobId) -> BoxFut<'_, Result<Vec<RunId>, Error>>;

    /// Says that `job`, which a machine of mek's ran, failed: every local answer that passed with the same inputs in its
    /// repository is wrong. Each is taken back with every job that has it, as [`Store::take_back`] does, and until a
    /// machine's own answer for these inputs passes, no job gets another answer of the same signer for them. Another signer's
    /// later answer counts. Where a machine's own answer for these inputs has passed already, in any run of the repository,
    /// that confirmed them: this failure is the odd one, and nothing is taken back. Called before the job is finished, so that its answer can say so.
    fn contradict(&self, job: JobId) -> BoxFut<'_, Result<Contradicted, Error>>;

    /// The signers that [`Store::contradict`] found wrong, those with the most inputs first.
    fn disagreements(&self) -> BoxFut<'_, Result<Vec<Disagreements>, Error>>;

    /// Revokes every local answer whose signer isn't in `keep`: no job gets one any more, and adding the key again
    /// doesn't bring it back. A job of an open run that has one loses it, so that its next call is work for a machine.
    /// A job of an ended run keeps it, marked as taken back. Returns the ended runs that have one newly marked, oldest
    /// first: their outcome stays, and whether to run them again is the caller's decision.
    ///
    /// For the start of mek, before it takes runs over: no program may be running one of the open runs.
    fn revoke_signers<'a>(&'a self, keep: &'a [[u8; 32]]) -> BoxFut<'a, Result<Vec<RunId>, Error>>;

    /// The run and its jobs, in the order of their calls.
    fn look(&self, run: RunId) -> BoxFut<'_, Result<Option<Seen>, Error>>;

    /// The run of each of `jobs`, whichever start of mek has it; a job the store doesn't know is left out. A run that
    /// has ended never opens again.
    fn runs_of<'a>(&'a self, jobs: &'a [JobId]) -> BoxFut<'a, Result<std::collections::BTreeMap<JobId, RunOf>, Error>>;

    /// Records the timing of a finished run, once: the first write wins, so a verdict posted again
    /// (a delivery that came twice, or another mek posting an ended run) never overwrites it.
    /// `Ok(true)` when it stored `timing`, `Ok(false)` when the run already had one.
    fn record_timing(&self, run: RunId, timing: Timing) -> BoxFut<'_, Result<bool, Error>>;

    /// Keeps where the time of an attempt at the run went, and returns which attempt that is: 1, or the one after the
    /// last kept. The same trace again is the same attempt. Any mek may say it, also one that lost the run: its time
    /// was spent all the same. Refuses a trace with an open span, and a run the store doesn't know.
    fn record_trace<'a>(&'a self, run: RunId, trace: &'a Trace) -> BoxFut<'a, Result<i32, Error>>;

    /// The run's traces, in the order of its attempts. One that this version of mek can't read is left out.
    fn traces(&self, run: RunId) -> BoxFut<'_, Result<Vec<Trace>, Error>>;

    /// The runs whose checks go on `head`, of the repository that was named `name` (`owner/name`, in
    /// any case) when they were opened: newest first, at most [`MAX_AT_HEAD`]. GitHub's API names a
    /// repository, not its number; a commit is in one repository's history, so a name given to
    /// another repository later doesn't mix their runs.
    fn at_head<'a>(&'a self, name: &'a str, head: &'a Commit) -> BoxFut<'a, Result<Vec<Listed>, Error>>;

    /// The newest runs of the repository that was named `name` (in any case) when they were opened, or of
    /// every repository without one: newest first, at most [`MAX_RECENT`], each with its jobs and times as
    /// [`Store::at_head`] gives them. What mek's runs page shows.
    fn recent<'a>(&'a self, name: Option<&'a str>) -> BoxFut<'a, Result<Vec<Listed>, Error>>;

    /// The newest run of each repository, by its name in any case: the one that ran last first, at most
    /// [`MAX_REPOSITORIES`] (of the first names, if there are more).
    fn repositories(&self) -> BoxFut<'_, Result<Vec<Dated>, Error>>;

    /// A page of the runs that [`Store::recent`] lists, without their jobs: newest first, only those before the run
    /// `before`, at most `limit` and never more than [`MAX_RECENT`].
    fn history<'a>(&'a self, name: Option<&'a str>, before: Option<RunId>, limit: usize) -> BoxFut<'a, Result<Vec<Dated>, Error>>;

    /// One run with its jobs and times, as [`Store::recent`] gives them.
    fn one(&self, run: RunId) -> BoxFut<'_, Result<Option<Listed>, Error>>;

    /// The log that an answer names with [`Log::Key`], as text or why there is none. A store alone has no object
    /// storage to read it from.
    fn read_log<'a>(&'a self, _key: &'a str) -> BoxFut<'a, Log> {
        Box::pin(std::future::ready(Log::Unread))
    }
}

/// For a signer whose answer has no name with it.
const NO_NAME: &str = "a key without a name";

fn cant_contradict(job: JobId) -> Error {
    Error::Refused(format!("job {job} has no inputs, or its answer isn't a machine's own, or it passed: it contradicts nothing"))
}

fn same_receipt_other_answer() -> Error {
    Error::Refused("this receipt was reported before with another repository, pull request, inputs or answer".to_owned())
}

fn no_such_job(job: JobId) -> Error {
    Error::Refused(format!("the run has no job {job}"))
}

fn no_such_run(run: RunId) -> Error {
    Error::Refused(format!("there is no run {run}"))
}

/// The trace as JSON, if both stores can keep it.
fn stored_trace(trace: &Trace) -> Result<Value, Error> {
    trace.stored().map_err(|why| Error::Refused(format!("a run's trace {why}")))
}

/// The longest note [`Store::note_started`] keeps.
pub const MAX_NOTE: usize = 1_000;

/// A note for [`Store::note_started`]: some text, at most [`MAX_NOTE`] bytes, with no NUL.
fn check_note(note: &str) -> Result<(), Error> {
    if note.is_empty() || note.len() > MAX_NOTE || note.contains('\0') {
        return Err(Error::Refused(format!("a note of what a job started is 1 to {MAX_NOTE} bytes with no NUL")));
    }
    Ok(())
}

fn nothing_to_take_back(job: JobId) -> Error {
    Error::Refused(format!("there is no job {job} that passed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_machine_calls_key_has_the_rules_its_files_came_by() {
        let key = |machine| Call::new("format", Value::Null, machine, None).expect("a call").key;
        assert_eq!(key(false), digest(["format", "null"]), "the same as ever: no machine, no files");
        assert_eq!(key(true), digest(["format", "null", MACHINE_RULES]));
    }

    #[test]
    fn names_have_one_spelling() {
        for scope in [
            Scope::Main,
            Scope::Pull(0),
            Scope::Pull(u64::MAX),
            Scope::Group(0),
            Scope::Group(u64::MAX),
            Scope::Unpushed(0),
            Scope::Unpushed(u64::MAX),
        ] {
            assert_eq!(Scope::parse(&scope.to_string()), Some(scope));
        }
        for bad in [
            "",
            "Main",
            "main ",
            "pull",
            "pull/",
            "pull/05",
            "pull/+5",
            "pull/-1",
            "group",
            "group/",
            "group/05",
            "group/+5",
            "unpushed",
            "unpushed/05",
            "branch/main",
        ] {
            assert_eq!(Scope::parse(bad), None, "{bad}");
        }
        assert!(Commit::new(&"a1".repeat(20)).is_some() && Commit::new(&"0".repeat(64)).is_some());
        for bad in [String::new(), "a".repeat(39), "a".repeat(41), "A".repeat(40), "g".repeat(40), "é".repeat(20)] {
            assert_eq!(Commit::new(&bad), None, "{bad}");
        }
    }

    /// Each part of the inputs counts, and none can pass for another.
    #[test]
    fn other_inputs_are_another_digest() {
        let file = |path, kind, id| File { path, kind, id };
        let (a, b) = (file("a", Kind::File, "1"), file("b", Kind::File, "2"));
        let (none, mek) = (json!({}), [("mek", "1")]);
        let digests = [
            Inputs::new("test", &none, mek, [a, b]),
            Inputs::new("lint", &none, mek, [a, b]),
            Inputs::new("test", &json!([]), mek, [a, b]),
            Inputs::new("test", &none, [("mek", "2")], [a, b]),
            Inputs::new("test", &none, [("rust", "1")], [a, b]),
            Inputs::new("test", &none, [("mek", "1"), ("rust", "1")], [a, b]),
            Inputs::new("test", &none, mek, [a, file("b", Kind::File, "3")]),
            // The same content under another path, and as another kind of thing.
            Inputs::new("test", &none, mek, [a, file("c", Kind::File, "2")]),
            Inputs::new("test", &none, mek, [a, file("b", Kind::Executable, "2")]),
            Inputs::new("test", &none, mek, [a, file("b", Kind::Link, "2")]),
            Inputs::new("test", &none, mek, [a, file("b", Kind::Submodule, "2")]),
            Inputs::new("test", &none, mek, [a]),
            Inputs::new("test", &none, mek, []),
            Inputs::new("test", &none, [], []),
            // What is a fact here is a part of a file there.
            Inputs::new("test", &none, [("a", "100644"), ("1", "x")], []),
            Inputs::new("test", &none, [("a", "100644")], [file("1", Kind::File, "x")]),
        ];
        for (i, a) in digests.iter().enumerate() {
            assert!(digests[..i].iter().all(|b| a != b), "{i}");
        }
        assert_eq!(digests[0], Inputs::new("test", &none, mek, [b, a]), "the order of files says nothing");
        assert_eq!(digests[5], Inputs::new("test", &none, [("rust", "1"), ("mek", "1")], [a, b]), "nor that of facts");
    }

    #[test]
    fn a_mode_is_gits() {
        for kind in [Kind::File, Kind::Executable, Kind::Link, Kind::Submodule] {
            assert_eq!(Kind::from_mode(kind.mode()), Some(kind));
        }
        assert_eq!(Kind::from_mode("100664"), Some(Kind::File));
        for other in ["040000", "", "644", "100600"] {
            assert_eq!(Kind::from_mode(other), None, "{other}");
        }
    }

    #[test]
    fn what_a_store_cant_keep_is_refused() {
        let nested = |depth: usize| (1..depth).fold(json!(1), |inside, _| json!([inside]));
        let call = |arguments: Value| Call::new("test", arguments, false, None);
        assert!(call(nested(MAX_DEPTH)).is_ok() && call(json!("x".repeat(MAX_JSON - 2))).is_ok());
        for bad in [nested(MAX_DEPTH + 1), json!("x".repeat(MAX_JSON - 1)), json!({"a": ["\0"]}), json!({"\0": 1})] {
            assert!(matches!(call(bad.clone()), Err(Error::Refused(_))));
            assert!(matches!(Answer::new(Outcome::Passed, bad, ""), Err(Error::Refused(_))));
        }
        for name in ["", "a b", "a\0", "é"] {
            assert!(Call::new(name, Value::Null, false, None).is_err(), "{name}");
        }
        let answer = Answer::new(Outcome::Failed, Value::Null, &format!("a\0b{}", "é".repeat(MAX_SUMMARY))).expect("an answer");
        assert!(answer.summary.starts_with("a\u{fffd}bé") && answer.summary.chars().count() == MAX_SUMMARY);
    }
}
