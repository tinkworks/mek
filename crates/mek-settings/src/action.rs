//! The action log: every action is attributable to a person and as reversible as possible
//! (docs/platform.md, issue #78).
//!
//! An [`Entry`] names who acted ([`Principal`]: a person, or an agent on behalf of a person under a
//! grant), what they did and on what, when (milliseconds from the store's [`Clock`], never the
//! caller's), and how to undo it. A reversible action carries its undo as data the domain that did it
//! reads back; undoing it is itself an entry, which carries how to redo it.
//!
//! Three actions are irreversible, and only these unless the owner approves more ([`Exception`]):
//! project ownership transfer, secret purges and legal takedowns. Each has its own verb
//! ([`Exception::verb`]), which no reversible action may use. Each is asked twice: a
//! [`Step::Request`], by a person or an agent, and then a [`Step::Confirm`] in an entry of its own,
//! always by a person: the one who asked, or the person the agent that asked acts for. An agent never
//! confirms. The confirmation starts the waiting period the request names (at least 1 ms, at most
//! [`MAX_WAIT_MS`]); [`Step::Complete`] is refused until it has passed, unless a person's
//! [`Step::Override`] came after the confirmation, which acts at once. Anyone may complete or cancel:
//! completing needs a person's confirmation and the wait or a person's override, so an agent alone
//! never gets an irreversible action done. Until it completes, it can be cancelled. Every step is an
//! entry and names who took it. Which people may override is decided before the store is asked, as for
//! every other permission (docs/settings.md, "Who may change them"); the store refuses an agent and
//! records which person did. This is the safe default until the owner decides who confirms.
//!
//! The rules are one function, [`State::next`], which both stores run on the entries they read inside
//! the append's lock or transaction, so the memory store and Postgres refuse the same steps. Both
//! check the action again on append ([`Action::check`]): a route that builds an [`Action`] by hand
//! gets the same refusals as one that uses the constructors.
//! [`MemStore`] is for tests and a server without a database; [`PgStore`] (feature `postgres`) is the
//! same contract on Postgres, checked by [`conformance`].
#![deny(clippy::arithmetic_side_effects)]

use mek_core::cache::BoxFut;
use mek_core::clock::{Clock, SharedClock};
use std::fmt;
use std::sync::Mutex;

#[cfg(feature = "postgres")]
pub(crate) mod pg;
#[cfg(feature = "postgres")]
pub use pg::{PgStore, append_issue_in, append_request_in, get_issue_in, get_request_in};

/// The most entries one read returns.
pub const MAX_LOG: usize = 100;

/// The longest [`Name`], in bytes.
pub const MAX_NAME_BYTES: usize = 100;

/// The longest `what` or target, in bytes.
pub const MAX_TEXT_BYTES: usize = 256;

/// The longest undo, in bytes.
pub const MAX_UNDO_BYTES: usize = 4096;

/// The longest waiting period an irreversible action may name: what Postgres's `bigint` holds, so
/// both stores refuse the same waits. The shortest is 1 ms: an irreversible action always waits.
pub const MAX_WAIT_MS: u64 = i64::MAX.unsigned_abs();

/// Why an action was refused, by its constructor or by the store that checks it again.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidAction {
    #[error("a name is 1 to {MAX_NAME_BYTES} letters, digits, `-`, `_`, `.` and `@`")]
    Name,
    #[error("`what` and the target are 1 to {MAX_TEXT_BYTES} bytes of printable text")]
    Text,
    #[error("an undo is 1 to {MAX_UNDO_BYTES} bytes without control characters other than newlines")]
    Undo,
    #[error("an irreversible action waits 1 to {MAX_WAIT_MS} ms")]
    Wait,
    #[error("an irreversible action is asked for with its own verb, which nothing reversible uses")]
    Verb,
}

/// A person's, an agent's or a grant's name: ASCII, lowercased, since GitHub logins are ASCII and
/// case-insensitive, so `Sam` and `sam` are one person.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(String);

impl Name {
    pub fn new(name: &str) -> Result<Name, InvalidAction> {
        let ok = !name.is_empty()
            && name.len() <= MAX_NAME_BYTES
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@'));
        if ok { Ok(Name(name.to_ascii_lowercase())) } else { Err(InvalidAction::Name) }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who acted. An agent always names the person it acts for and the grant it acts under: there is no
/// agent without them. The server builds it from the credential it checked, never from the request.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Principal {
    Person { user: Name },
    Agent { agent: Name, user: Name, grant: Name },
}

impl Principal {
    pub fn person(user: Name) -> Principal {
        Principal::Person { user }
    }

    pub fn agent(agent: Name, user: Name, grant: Name) -> Principal {
        Principal::Agent { agent, user, grant }
    }

    /// The person the action is attributed to: the actor, or the one an agent acts for.
    pub fn user(&self) -> &Name {
        match self {
            Principal::Person { user } | Principal::Agent { user, .. } => user,
        }
    }
}

impl fmt::Display for Principal {
    /// `user:alice`, or `agent:waaagh for user:alice under grant:g1`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Principal::Person { user } => write!(f, "user:{user}"),
            Principal::Agent { agent, user, grant } => write!(f, "agent:{agent} for user:{user} under grant:{grant}"),
        }
    }
}

/// The irreversible actions: these and no others. Adding one needs the owner's direct approval
/// (docs/platform.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Exception {
    OwnershipTransfer,
    SecretPurge,
    LegalTakedown,
}

impl Exception {
    pub const ALL: &'static [Exception] = &[Exception::LegalTakedown, Exception::OwnershipTransfer, Exception::SecretPurge];

    pub fn name(self) -> &'static str {
        match self {
            Exception::LegalTakedown => "legal-takedown",
            Exception::OwnershipTransfer => "ownership-transfer",
            Exception::SecretPurge => "secret-purge",
        }
    }

    pub fn named(name: &str) -> Option<Exception> {
        Exception::ALL.iter().copied().find(|e| e.name() == name)
    }

    /// The `what` of its request and of every step that follows it.
    pub fn verb(self) -> &'static str {
        match self {
            Exception::LegalTakedown => "legal.takedown",
            Exception::OwnershipTransfer => "project.transfer",
            Exception::SecretPurge => "secret.purge",
        }
    }
}

/// What kind of line an entry is. Every step after the first names the entry it follows (`of`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// A reversible action, done. `undo` says how to reverse it.
    Done { undo: String },
    /// Reverses action `of`, which is reversible and not undone yet. `undo` says how to redo it, so an
    /// undo can be undone in turn.
    Undo { of: u64, undo: String },
    /// Asks for an irreversible action, the first time. `wait_ms` is the waiting period after the
    /// confirmation, from configuration when it was asked.
    Request { exception: Exception, wait_ms: u64 },
    /// Asks the second time: by a person, the one who requested it or the one whose agent did. Starts
    /// the wait.
    Confirm { of: u64 },
    /// A person acts at once: the confirmed request may complete without waiting.
    Override { of: u64 },
    /// The irreversible action was done: by anyone, once confirmed and waited for or overridden.
    Complete { of: u64 },
    /// The request was dropped before it completed.
    Cancel { of: u64 },
}

impl Step {
    /// The entry this one follows; `None` for one that starts a thread of its own.
    pub fn of(&self) -> Option<u64> {
        match self {
            Step::Done { .. } | Step::Request { .. } => None,
            Step::Undo { of, .. } | Step::Confirm { of } | Step::Override { of } | Step::Complete { of } | Step::Cancel { of } => Some(*of),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Step::Done { .. } => "done",
            Step::Undo { .. } => "undo",
            Step::Request { .. } => "request",
            Step::Confirm { .. } => "confirm",
            Step::Override { .. } => "override",
            Step::Complete { .. } => "complete",
            Step::Cancel { .. } => "cancel",
        }
    }
}

fn text(value: &str) -> Result<String, InvalidAction> {
    let ok = !value.is_empty() && value.len() <= MAX_TEXT_BYTES && !value.chars().any(char::is_control);
    if ok { Ok(value.to_owned()) } else { Err(InvalidAction::Text) }
}

fn undo_text(value: &str) -> Result<String, InvalidAction> {
    let ok = !value.is_empty() && value.len() <= MAX_UNDO_BYTES && !value.chars().any(|c| c.is_control() && c != '\n');
    if ok { Ok(value.to_owned()) } else { Err(InvalidAction::Undo) }
}

fn wait(wait_ms: u64) -> Result<u64, InvalidAction> {
    if (1..=MAX_WAIT_MS).contains(&wait_ms) { Ok(wait_ms) } else { Err(InvalidAction::Wait) }
}

fn irreversible_verb(what: &str) -> bool {
    Exception::ALL.iter().any(|e| e.verb() == what)
}

/// Verbs only their domain's store writes, each with the change it records in one transaction or
/// under one lock: [`Store::append`] refuses them, and so an undo of one (which copies its `what`).
const RESERVED_PREFIXES: &[&str] = &["issue.", "request.", "trust.", "vouch."];

fn reserved_verb(what: &str) -> bool {
    RESERVED_PREFIXES.iter().any(|p| what.starts_with(p))
}

/// Whether `action` removes the text of a stranger's request: a secret purge or a legal takedown on a target of the
/// requests' store. Its completion is the removal, so only that store writes any step of it.
fn removes_a_request(action: &Action) -> bool {
    let removal = [Exception::SecretPurge, Exception::LegalTakedown].iter().any(|e| e.verb() == action.what);
    removal && action.target.starts_with("requests/")
}

/// What [`Store::append`] refuses beyond [`Action::check`]: what its own domain's store writes.
fn check_open(action: &Action) -> Result<(), Refused> {
    if reserved_verb(&action.what) || removes_a_request(action) { Err(Refused::Reserved(action.what.clone())) } else { Ok(()) }
}

/// What the issue store may append: its own verbs and no other domain's.
fn check_issue(action: &Action) -> Result<(), Refused> {
    if action.what.starts_with("issue.") { Ok(()) } else { Err(Refused::Reserved(action.what.clone())) }
}

/// What the requests' store may append: its own verbs and the removal of a request, and no other domain's.
fn check_request(action: &Action) -> Result<(), Refused> {
    if action.what.starts_with("request.") || removes_a_request(action) { Ok(()) } else { Err(Refused::Reserved(action.what.clone())) }
}

/// An action to append, checked: a principal, what (a verb such as `settings.set`), on what (a
/// target such as `acme/widgets`), and its step. A step after the first copies `what` and the target
/// from the entry it follows. The store stamps the time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    pub principal: Principal,
    pub what: String,
    pub target: String,
    pub step: Step,
}

impl Action {
    /// A reversible action, done, and how to undo it. `what` is not an irreversible action's verb.
    pub fn done(principal: Principal, what: &str, target: &str, undo: &str) -> Result<Action, InvalidAction> {
        let action = Action { principal, what: text(what)?, target: text(target)?, step: Step::Done { undo: undo_text(undo)? } };
        action.check()?;
        Ok(action)
    }

    /// Undoes `entry`, and how to redo it.
    pub fn undo(principal: Principal, entry: &Entry, redo: &str) -> Result<Action, InvalidAction> {
        Ok(entry.follow(principal, Step::Undo { of: entry.id, undo: undo_text(redo)? }))
    }

    /// Asks for an irreversible action the first time, under its verb, with the waiting period
    /// configured now: 1 ms to [`MAX_WAIT_MS`].
    pub fn request(principal: Principal, target: &str, exception: Exception, wait_ms: u64) -> Result<Action, InvalidAction> {
        let step = Step::Request { exception, wait_ms: wait(wait_ms)? };
        Ok(Action { principal, what: exception.verb().to_owned(), target: text(target)?, step })
    }

    /// What the constructors check, checked again: both stores run it on every append. A step that
    /// follows another is checked against it by [`State::next`] (same `what` and target).
    pub fn check(&self) -> Result<(), InvalidAction> {
        text(&self.what)?;
        text(&self.target)?;
        match &self.step {
            Step::Done { undo } => {
                undo_text(undo)?;
                if irreversible_verb(&self.what) {
                    return Err(InvalidAction::Verb);
                }
            }
            Step::Undo { undo, .. } => {
                undo_text(undo)?;
            }
            Step::Request { exception, wait_ms } => {
                if self.what != exception.verb() {
                    return Err(InvalidAction::Verb);
                }
                wait(*wait_ms)?;
            }
            Step::Confirm { .. } | Step::Override { .. } | Step::Complete { .. } | Step::Cancel { .. } => {}
        }
        Ok(())
    }

    pub fn confirm(principal: Principal, request: &Entry) -> Action {
        request.follow(principal, Step::Confirm { of: request.id })
    }

    pub fn override_wait(principal: Principal, request: &Entry) -> Action {
        request.follow(principal, Step::Override { of: request.id })
    }

    pub fn complete(principal: Principal, request: &Entry) -> Action {
        request.follow(principal, Step::Complete { of: request.id })
    }

    pub fn cancel(principal: Principal, request: &Entry) -> Action {
        request.follow(principal, Step::Cancel { of: request.id })
    }
}

/// One line of the log. mek never deletes one nor changes what it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Unique, given by the store. The steps on one action are serialized, so their ids increase in
    /// the order they happened; across actions on Postgres ids follow the order of the inserts, not of
    /// the commits, so they need not agree with `at_ms`.
    pub id: u64,
    pub at_ms: u64,
    pub action: Action,
}

impl Entry {
    fn follow(&self, principal: Principal, step: Step) -> Action {
        Action { principal, what: self.action.what.clone(), target: self.action.target.clone(), step }
    }
}

/// Where an action that starts a thread (done, undo or request) stands, from its entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Reversible; `undone_by` is the undo's entry once it is undone. From [`Store::state`], the newest
    /// undo in the chain of undos that starts there, when that chain leaves it undone.
    Reversible {
        undone_by: Option<u64>,
    },
    /// Only from [`Store::state`]: undone and redone (an undo of its undo, perhaps several times), so
    /// it stands again. `by` is the newest redo; to undo the action again, undo `by`.
    Redone {
        by: u64,
    },
    /// Requested once, not confirmed yet.
    Requested {
        wait_ms: u64,
    },
    /// Confirmed: it may complete at `until_ms`, or at once once `overridden_by` is set.
    Confirmed {
        until_ms: u64,
        overridden_by: Option<u64>,
    },
    Completed {
        by: u64,
    },
    Cancelled {
        by: u64,
    },
    /// Only from [`Store::state`]: the action has followers this build can't read (a step from a newer
    /// mek), so its real state is not known here. It may be completed or cancelled already: nothing
    /// treats it as cancellable or completable, and a step that follows it is refused as wrong.
    /// [`MemStore`] never answers it (it holds only what this build wrote).
    Unknown,
}

/// Why a step was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("there is no action {0} to follow")]
    Unknown(u64),
    #[error("action {0} follows another, so nothing can follow it")]
    NotAThread(u64),
    #[error("a step of action {0} must name its `what` and target")]
    Mismatch(u64),
    #[error("action {of} is {state}, so it can't take `{step}`")]
    Wrong { of: u64, state: &'static str, step: &'static str },
    #[error(transparent)]
    Invalid(#[from] InvalidAction),
    #[error("only {by}, who asked or whose agent asked, may confirm action {of}")]
    NotRequester { of: u64, by: String },
    #[error("only a person may {step} action {of}, never an agent")]
    NotAPerson { of: u64, step: &'static str },
    #[error("action {of} waits until {until_ms} ms; it is {now_ms} ms")]
    Waiting { of: u64, until_ms: u64, now_ms: u64 },
    #[error("action {0}'s waiting period runs past the end of time")]
    Overflow(u64),
    #[error("`{0}` is written only by its own store, never appended directly")]
    Reserved(String),
}

impl State {
    /// The state an entry that starts a thread begins in; `None` for a step that follows another.
    pub fn start(step: &Step) -> Option<State> {
        match step {
            Step::Done { .. } | Step::Undo { .. } => Some(State::Reversible { undone_by: None }),
            Step::Request { wait_ms, .. } => Some(State::Requested { wait_ms: *wait_ms }),
            Step::Confirm { .. } | Step::Override { .. } | Step::Complete { .. } | Step::Cancel { .. } => None,
        }
    }

    /// Where `thread` stands once its followers (the entries naming it, in id order) are applied.
    pub fn of(thread: &Entry, followers: &[Entry]) -> Result<State, Refused> {
        let mut state = State::start(&thread.action.step).ok_or(Refused::NotAThread(thread.id))?;
        for f in followers {
            state = state.next(thread, &f.action, f.id, f.at_ms)?;
        }
        Ok(state)
    }

    fn label(self) -> &'static str {
        match self {
            State::Reversible { undone_by: None } => "reversible",
            State::Reversible { undone_by: Some(_) } => "undone",
            State::Redone { .. } => "redone",
            State::Requested { .. } => "requested, not confirmed",
            State::Confirmed { .. } => "confirmed",
            State::Completed { .. } => "completed",
            State::Cancelled { .. } => "cancelled",
            State::Unknown => "in a state this mek can't read",
        }
    }

    /// The state after `action` (entry `id`, at `now_ms`) follows `thread`, or why it is refused.
    pub fn next(self, thread: &Entry, action: &Action, id: u64, now_ms: u64) -> Result<State, Refused> {
        let of = thread.id;
        if action.what != thread.action.what || action.target != thread.action.target {
            return Err(Refused::Mismatch(of));
        }
        let wrong = || Refused::Wrong { of, state: self.label(), step: action.step.name() };
        let person = || match &action.principal {
            Principal::Person { user } => Ok(user),
            Principal::Agent { .. } => Err(Refused::NotAPerson { of, step: action.step.name() }),
        };
        match (&action.step, self) {
            (Step::Undo { .. }, State::Reversible { undone_by: None }) => Ok(State::Reversible { undone_by: Some(id) }),
            (Step::Confirm { .. }, State::Requested { wait_ms }) => {
                // The person who asked, or the one the agent that asked acts for: never the agent.
                let asker = thread.action.principal.user();
                if person()? != asker {
                    return Err(Refused::NotRequester { of, by: Principal::person(asker.clone()).to_string() });
                }
                let until_ms = now_ms.checked_add(wait_ms).ok_or(Refused::Overflow(of))?;
                Ok(State::Confirmed { until_ms, overridden_by: None })
            }
            (Step::Override { .. }, State::Confirmed { until_ms, overridden_by: None }) => {
                person()?;
                Ok(State::Confirmed { until_ms, overridden_by: Some(id) })
            }
            (Step::Complete { .. }, State::Confirmed { until_ms, overridden_by }) => {
                if overridden_by.is_none() && now_ms < until_ms {
                    return Err(Refused::Waiting { of, until_ms, now_ms });
                }
                Ok(State::Completed { by: id })
            }
            (Step::Cancel { .. }, State::Requested { .. } | State::Confirmed { .. }) => Ok(State::Cancelled { by: id }),
            _ => Err(wrong()),
        }
    }
}

/// What [`Store::state`] answers: `first` is where the action stands on its own, `undos` the chain of
/// undos that starts there (its undo, that undo's undo, and on), oldest first. An even number of undos
/// leaves the action standing again.
fn chained(first: State, undos: &[u64]) -> State {
    let stands = undos.iter().fold(true, |stands, _| !stands);
    match undos.last() {
        None => first,
        Some(&by) if stands => State::Redone { by },
        Some(&u) => State::Reversible { undone_by: Some(u) },
    }
}

/// Why an append failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AppendError {
    #[error(transparent)]
    Refused(#[from] Refused),
    #[error("action store: {0}")]
    Store(String),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("action store: {0}")]
    Store(String),
}

/// Where the action log lives.
pub trait Store: Send + Sync {
    /// Checks `action` ([`Action::check`]) and against the entries it follows, and appends it, stamped
    /// with the store's clock read once the action is locked: the check and the append are one, so two
    /// steps on one action never both pass. An action that follows a step this build doesn't know
    /// (written by a newer mek) is not judged: that is an [`AppendError::Store`]. A verb its own
    /// domain's store writes (`trust.*`, [`crate::trust`]; `issue.*`, `mek-issues`; `request.*`, the requests' store in
    /// `mek-server`) is refused ([`Refused::Reserved`]), and so is any step that follows one, an undo
    /// included.
    fn append<'a>(&'a self, action: &'a Action) -> BoxFut<'a, Result<Entry, AppendError>>;

    /// Entry `id`, if there is one this build can read. (Unlike [`Store::state`], `get` and `log` skip
    /// rows they can't read.)
    fn get(&self, id: u64) -> BoxFut<'_, Result<Option<Entry>, StoreError>>;

    /// Where the action `id` starts stands: `None` if there is no such entry, it follows another or
    /// this build doesn't know its step. A reversible action is followed down its chain of undos, so
    /// one undone and redone is [`State::Redone`]. An action with followers this build doesn't know (a step
    /// from a newer mek) is [`State::Unknown`], never the state the readable ones alone would give.
    fn state(&self, id: u64) -> BoxFut<'_, Result<Option<State>, StoreError>>;

    /// The newest `limit` entries (at most [`MAX_LOG`]) on `target`, newest first. Entries this build
    /// doesn't know (a step or an exception from a newer mek) are skipped, not an error.
    fn log<'a>(&'a self, target: &'a str, limit: usize) -> BoxFut<'a, Result<Vec<Entry>, StoreError>>;
}

/// [`Store`] in memory, for tests and a server without a database: lost at a restart.
pub struct MemStore {
    clock: SharedClock,
    log: Mutex<Vec<Entry>>,
}

impl MemStore {
    pub fn new(clock: SharedClock) -> Self {
        MemStore { clock, log: Mutex::new(Vec::new()) }
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        mek_core::clock::lock(&self.log)
    }

    /// [`Store::append`] without a future, so a domain store ([`crate::trust`]) can append under its
    /// own lock: its change and its entry are one.
    pub(crate) fn append_now(&self, action: &Action) -> Result<Entry, AppendError> {
        action.check().map_err(Refused::from)?;
        let mut log = self.entries();
        let now_ms = at_ms(self.clock.as_ref()).map_err(AppendError::Store)?;
        let id = u64::try_from(log.len()).ok().and_then(|n| n.checked_add(1)).ok_or_else(|| AppendError::Store("log full".into()))?;
        if let Some(of) = action.step.of() {
            let thread = find(&log, of).ok_or(Refused::Unknown(of))?;
            State::of(thread, &followers(&log, of))?.next(thread, action, id, now_ms)?;
        }
        let entry = Entry { id, at_ms: now_ms, action: action.clone() };
        log.push(entry.clone());
        Ok(entry)
    }

    /// `append_now` for the issue store (`mek-issues`): `issue.*` verbs.
    pub fn append_issue_now(&self, action: &Action) -> Result<Entry, AppendError> {
        check_issue(action)?;
        self.append_now(action)
    }

    /// `append_now` for the store of strangers' requests, in `mek-server`: `request.*` verbs and the removal of one.
    pub fn append_request_now(&self, action: &Action) -> Result<Entry, AppendError> {
        check_request(action)?;
        self.append_now(action)
    }

    /// [`Store::get`] without a future.
    pub fn get_now(&self, id: u64) -> Option<Entry> {
        find(&self.entries(), id).cloned()
    }

    /// The first entry after `after` with this `what` on `target`, if any.
    pub(crate) fn later_now(&self, what: &str, target: &str, after: u64) -> Option<u64> {
        self.entries().iter().find(|e| e.id > after && e.action.what == what && e.action.target == target).map(|e| e.id)
    }
}

fn at_ms(clock: &dyn Clock) -> Result<u64, String> {
    u64::try_from(clock.unix().as_millis()).map_err(|e| e.to_string())
}

fn find(log: &[Entry], id: u64) -> Option<&Entry> {
    usize::try_from(id).ok().and_then(|i| i.checked_sub(1)).and_then(|i| log.get(i))
}

fn followers(log: &[Entry], id: u64) -> Vec<Entry> {
    log.iter().filter(|e| e.action.step.of() == Some(id)).cloned().collect()
}

impl Store for MemStore {
    fn append<'a>(&'a self, action: &'a Action) -> BoxFut<'a, Result<Entry, AppendError>> {
        Box::pin(async move {
            check_open(action)?;
            self.append_now(action)
        })
    }

    fn get(&self, id: u64) -> BoxFut<'_, Result<Option<Entry>, StoreError>> {
        Box::pin(async move { Ok(self.get_now(id)) })
    }

    fn state(&self, id: u64) -> BoxFut<'_, Result<Option<State>, StoreError>> {
        Box::pin(async move {
            let log = self.entries();
            let Some(thread) = find(&log, id) else { return Ok(None) };
            if State::start(&thread.action.step).is_none() {
                return Ok(None);
            }
            let of = |e: &Entry| State::of(e, &followers(&log, e.id)).map_err(|e| StoreError::Store(e.to_string()));
            let first = of(thread)?;
            let (mut state, mut undos) = (first, Vec::new());
            while let State::Reversible { undone_by: Some(u) } = state {
                undos.push(u);
                state = of(find(&log, u).ok_or_else(|| StoreError::Store(format!("undo {u} is missing")))?)?;
            }
            Ok(Some(chained(first, &undos)))
        })
    }

    fn log<'a>(&'a self, target: &'a str, limit: usize) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let log = self.entries();
            Ok(log.iter().rev().filter(|e| e.action.target == target).take(limit.min(MAX_LOG)).cloned().collect())
        })
    }
}

/// The [`Store`] contract, for the e2e suite to run on memory and on Postgres. It expects an empty
/// store whose clock is `clock`.
#[cfg(any(test, feature = "conformance"))]
#[expect(clippy::arithmetic_side_effects, reason = "test code: small times on a fake clock")]
pub mod conformance {
    use super::{Action, AppendError, Entry, Exception, InvalidAction, MAX_LOG, MAX_WAIT_MS, Name, Principal, Refused, State, Step, Store};
    use mek_core::clock::{Clock as _, Fake};
    use std::time::Duration;

    fn name(n: &str) -> Name {
        Name::new(n).expect("a name")
    }

    fn refused(r: Result<Entry, AppendError>) -> Refused {
        match r {
            Err(AppendError::Refused(why)) => why,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// Entries keep who acted, for whom and under which grant; an undo is recorded once and a redo
    /// shows; an exception is confirmed by a person, never an agent, waits on the clock, and completes
    /// early only when a person overrides. Then [`checks_again`] and [`races_smoke`].
    pub async fn run(store: &dyn Store, clock: &Fake) {
        let alice = Principal::person(name("alice"));
        let bob = Principal::person(name("bob"));
        let bot = Principal::agent(name("waaagh"), name("alice"), name("g1"));
        let start = clock.unix().as_millis();
        let ms = |e: &Entry| u128::from(e.at_ms);

        // A reversible action by an agent: who, for whom, under which grant, when.
        let set =
            store.append(&Action::done(bot.clone(), "settings.set", "acme/widgets", "trust=remote").expect("ok")).await.expect("append");
        assert_eq!(set.action.principal, bot);
        assert_eq!(set.action.principal.to_string(), "agent:waaagh for user:alice under grant:g1");
        assert_eq!(ms(&set), start);
        assert_eq!(store.get(set.id).await.expect("get"), Some(set.clone()));
        assert_eq!(store.state(set.id).await.expect("state"), Some(State::Reversible { undone_by: None }));

        // Undone once, recorded; a second undo is refused; the undo can itself be undone.
        clock.advance(Duration::from_millis(5));
        let undo = store.append(&Action::undo(alice.clone(), &set, "trust=local").expect("ok")).await.expect("append");
        assert!(undo.id > set.id);
        assert_eq!(ms(&undo), start + 5);
        assert_eq!(store.state(set.id).await.expect("state"), Some(State::Reversible { undone_by: Some(undo.id) }));
        let again = store.append(&Action::undo(alice.clone(), &set, "trust=local").expect("ok")).await;
        assert!(matches!(refused(again), Refused::Wrong { step: "undo", .. }));
        let redo = store.append(&Action::undo(alice.clone(), &undo, "trust=remote").expect("ok")).await.expect("append");
        assert_eq!(store.state(undo.id).await.expect("state"), Some(State::Reversible { undone_by: Some(redo.id) }));
        // Redone, `set` stands again: its state says so and names the redo, which is what to undo next.
        assert_eq!(store.state(set.id).await.expect("state"), Some(State::Redone { by: redo.id }));
        let undo_again = store.append(&Action::undo(bob.clone(), &redo, "trust=local").expect("ok")).await.expect("append");
        assert_eq!(store.state(set.id).await.expect("state"), Some(State::Reversible { undone_by: Some(undo_again.id) }));
        assert_eq!(store.state(redo.id).await.expect("state"), Some(State::Reversible { undone_by: Some(undo_again.id) }));

        // Steps that follow nothing, or another step, are refused; so is one naming another target.
        let mut stray = Action::confirm(alice.clone(), &set);
        stray.step = Step::Confirm { of: 1_000_000 };
        assert_eq!(refused(store.append(&stray).await), Refused::Unknown(1_000_000));
        let mut moved = Action::undo(alice.clone(), &set, "x").expect("ok");
        moved.target = "acme/gadgets".into();
        assert_eq!(refused(store.append(&moved).await), Refused::Mismatch(set.id));

        // An exception: irreversible, asked twice by the requester, then waits.
        let wait = 60_000;
        let ask = Action::request(alice.clone(), "acme/widgets", Exception::OwnershipTransfer, wait).expect("ok");
        let req = store.append(&ask).await.expect("append");
        assert_eq!(req.action.what, "project.transfer");
        assert_eq!(store.state(req.id).await.expect("state"), Some(State::Requested { wait_ms: wait }));
        assert!(matches!(refused(store.append(&Action::undo(alice.clone(), &req, "x").expect("ok")).await), Refused::Wrong { .. }));
        assert!(matches!(refused(store.append(&Action::complete(alice.clone(), &req)).await), Refused::Wrong { .. }));
        assert!(matches!(refused(store.append(&Action::override_wait(bob.clone(), &req)).await), Refused::Wrong { .. }));
        assert!(matches!(refused(store.append(&Action::confirm(bob.clone(), &req)).await), Refused::NotRequester { .. }));
        let confirm = store.append(&Action::confirm(alice.clone(), &req)).await.expect("append");
        let until_ms = confirm.at_ms + wait;
        clock.advance(Duration::from_millis(wait - 1));
        assert!(matches!(refused(store.append(&Action::complete(alice.clone(), &req)).await), Refused::Waiting { .. }));
        clock.advance(Duration::from_millis(1));
        let done = store.append(&Action::complete(alice.clone(), &req)).await.expect("append");
        assert_eq!(done.at_ms, until_ms);
        assert_eq!(store.state(req.id).await.expect("state"), Some(State::Completed { by: done.id }));
        assert!(matches!(refused(store.append(&Action::cancel(alice.clone(), &req)).await), Refused::Wrong { .. }));

        // An agent asks; only its person confirms, only a person overrides, and anyone completes then.
        let purge = Action::request(bot.clone(), "acme/widgets", Exception::SecretPurge, wait).expect("ok");
        let purge = store.append(&purge).await.expect("append");
        let by_bot = refused(store.append(&Action::confirm(bot.clone(), &purge)).await);
        assert_eq!(by_bot, Refused::NotAPerson { of: purge.id, step: "confirm" });
        let by_bob = refused(store.append(&Action::confirm(bob.clone(), &purge)).await);
        assert_eq!(by_bob, Refused::NotRequester { of: purge.id, by: "user:alice".into() });
        let confirm = store.append(&Action::confirm(alice.clone(), &purge)).await.expect("the agent's person confirms");
        assert_eq!(confirm.action.principal, alice);
        let by_bot = refused(store.append(&Action::override_wait(bot.clone(), &purge)).await);
        assert_eq!(by_bot, Refused::NotAPerson { of: purge.id, step: "override" });
        assert!(matches!(refused(store.append(&Action::complete(bot.clone(), &purge)).await), Refused::Waiting { .. }));
        let over = store.append(&Action::override_wait(bob.clone(), &purge)).await.expect("append");
        assert_eq!(over.action.principal, bob);
        let done = store.append(&Action::complete(bot.clone(), &purge)).await.expect("anyone completes once a person allowed it");
        assert_eq!(store.state(purge.id).await.expect("state"), Some(State::Completed { by: done.id }));

        // A request can be cancelled before it completes.
        let takedown = Action::request(bob.clone(), "acme/widgets", Exception::LegalTakedown, wait).expect("ok");
        let takedown = store.append(&takedown).await.expect("append");
        let cancel = store.append(&Action::cancel(bob.clone(), &takedown)).await.expect("append");
        assert_eq!(store.state(takedown.id).await.expect("state"), Some(State::Cancelled { by: cancel.id }));
        assert_eq!(store.state(cancel.id).await.expect("state"), None);
        assert_eq!(store.state(1_000_000).await.expect("state"), None);

        // The log: newest first, by target, capped.
        let log = store.log("acme/widgets", MAX_LOG).await.expect("log");
        assert_eq!(log.first(), Some(&cancel));
        assert!(log.windows(2).all(|w| w[0].id > w[1].id));
        assert_eq!(log.last(), Some(&set));
        assert_eq!(store.log("acme/widgets", 1).await.expect("log"), vec![cancel]);
        assert_eq!(store.log("acme/gadgets", MAX_LOG).await.expect("log"), vec![]);
        for _ in 0..=MAX_LOG {
            store.append(&Action::done(alice.clone(), "settings.set", "acme/gadgets", "x").expect("ok")).await.expect("append");
        }
        assert_eq!(store.log("acme/gadgets", usize::MAX).await.expect("log").len(), MAX_LOG);

        checks_again(store).await;
        races_smoke(store).await;
    }

    /// The store checks what it is given again: an action built by hand gets the constructors'
    /// refusals, as a refusal (not a store error) on every store alike.
    pub async fn checks_again(store: &dyn Store) {
        let alice = Principal::person(name("alice"));
        let target = "acme/checks";
        let ask = Action::request(alice.clone(), target, Exception::SecretPurge, 1).expect("ok");
        let with = |f: &dyn Fn(&mut Action)| {
            let mut a = ask.clone();
            f(&mut a);
            a
        };
        // A wait of 0 or past what Postgres holds; an exception under another verb, or none.
        for wait_ms in [0, MAX_WAIT_MS + 1, u64::MAX] {
            let a = with(&|a| a.step = Step::Request { exception: Exception::SecretPurge, wait_ms });
            assert_eq!(refused(store.append(&a).await), Refused::Invalid(InvalidAction::Wait), "{wait_ms}");
        }
        assert!(store.append(&with(&|a| a.step = Step::Request { exception: Exception::SecretPurge, wait_ms: MAX_WAIT_MS })).await.is_ok());
        for what in ["project.transfer", "settings.set"] {
            assert_eq!(refused(store.append(&with(&|a| a.what = what.into())).await), Refused::Invalid(InvalidAction::Verb), "{what}");
        }
        // An irreversible action logged as an undoable one.
        assert_eq!(Action::done(alice.clone(), "secret.purge", target, "x"), Err(InvalidAction::Verb));
        let mut done = Action::done(alice.clone(), "settings.set", target, "x").expect("ok");
        done.what = "legal.takedown".into();
        assert_eq!(refused(store.append(&done).await), Refused::Invalid(InvalidAction::Verb));
        // Text and undo limits.
        let mut long = Action::done(alice.clone(), "settings.set", target, "x").expect("ok");
        long.step = Step::Done { undo: "u".repeat(super::MAX_UNDO_BYTES + 1) };
        assert_eq!(refused(store.append(&long).await), Refused::Invalid(InvalidAction::Undo));
        long.step = Step::Done { undo: "x".into() };
        long.target = "a\tb".into();
        assert_eq!(refused(store.append(&long).await), Refused::Invalid(InvalidAction::Text));
    }

    /// Exactly one of two appends passes.
    fn one_passes(a: Result<Entry, AppendError>, b: Result<Entry, AppendError>) -> Entry {
        match (a, b) {
            (Ok(e), Err(AppendError::Refused(Refused::Wrong { .. }))) | (Err(AppendError::Refused(Refused::Wrong { .. })), Ok(e)) => e,
            other => panic!("expected exactly one to pass, the other refused: {other:?}"),
        }
    }

    /// A smoke test, not a proof of exclusion: two steps on one action, polled together on one thread,
    /// so on memory they run one after the other. Exactly one passes. The proof on Postgres is the
    /// e2e test that holds the action's row lock while two appends wait on it.
    pub async fn races_smoke(store: &dyn Store) {
        let (alice, bob) = (Principal::person(name("alice")), Principal::person(name("bob")));
        let ready = async |exception| {
            let req = store.append(&Action::request(alice.clone(), "acme/race", exception, 60_000).expect("ok")).await.expect("append");
            store.append(&Action::confirm(alice.clone(), &req)).await.expect("confirm");
            store.append(&Action::override_wait(bob.clone(), &req)).await.expect("override");
            req
        };
        let req = ready(Exception::SecretPurge).await;
        let (a, b) =
            futures_join(store.append(&Action::complete(alice.clone(), &req)), store.append(&Action::complete(bob.clone(), &req))).await;
        let done = one_passes(a, b);
        assert_eq!(store.state(req.id).await.expect("state"), Some(State::Completed { by: done.id }));
        let req = ready(Exception::LegalTakedown).await;
        let (a, b) =
            futures_join(store.append(&Action::complete(alice.clone(), &req)), store.append(&Action::cancel(bob.clone(), &req))).await;
        let won = one_passes(a, b);
        let state = store.state(req.id).await.expect("state");
        assert!(state == Some(State::Completed { by: won.id }) || state == Some(State::Cancelled { by: won.id }), "{state:?}");
    }

    /// Polls both futures together, so neither waits for the other to start.
    async fn futures_join<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
        let (mut a, mut b) = (std::pin::pin!(a), std::pin::pin!(b));
        let (mut ra, mut rb) = (None, None);
        std::future::poll_fn(|cx| {
            if ra.is_none()
                && let std::task::Poll::Ready(v) = a.as_mut().poll(cx)
            {
                ra = Some(v);
            }
            if rb.is_none()
                && let std::task::Poll::Ready(v) = b.as_mut().poll(cx)
            {
                rb = Some(v);
            }
            if ra.is_some() && rb.is_some() { std::task::Poll::Ready(()) } else { std::task::Poll::Pending }
        })
        .await;
        (ra.expect("polled to the end"), rb.expect("polled to the end"))
    }
}

#[cfg(test)]
#[expect(clippy::arithmetic_side_effects, reason = "test code: small amounts and times on a fake clock")]
mod tests {
    use super::*;
    use mek_core::clock::Fake;
    use std::sync::Arc;

    fn name(n: &str) -> Name {
        Name::new(n).expect("a name")
    }

    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        let clock = Fake::default();
        conformance::run(&MemStore::new(Arc::new(clock.clone())), &clock).await;
    }

    #[test]
    fn names_and_text_are_checked() {
        for bad in ["", "a b", "a:b", "a\n", &"a".repeat(MAX_NAME_BYTES + 1)] {
            assert_eq!(Name::new(bad), Err(InvalidAction::Name), "{bad:?}");
        }
        assert!(Name::new("waaagh-1@alice.g_1").is_ok());
        // GitHub logins are ASCII and case-insensitive: one person, whatever the case.
        assert_eq!(Name::new("Sam"), Name::new("sam"));
        assert_eq!(Name::new("SAM").map(|n| n.as_str().to_owned()), Ok("sam".to_owned()));
        assert_eq!(Name::new("sám"), Err(InvalidAction::Name));
        let p = Principal::person(name("alice"));
        assert_eq!(p.to_string(), "user:alice");
        assert_eq!(Action::done(p.clone(), "", "t", "u"), Err(InvalidAction::Text));
        assert_eq!(Action::done(p.clone(), "w", "a\tb", "u"), Err(InvalidAction::Text));
        assert_eq!(Action::done(p.clone(), "w", "t", ""), Err(InvalidAction::Undo));
        assert_eq!(Action::done(p.clone(), "w", "t", &"u".repeat(MAX_UNDO_BYTES + 1)), Err(InvalidAction::Undo));
        assert!(Action::done(p, "w", "t", "line one\nline two").is_ok());
    }

    #[test]
    fn an_agent_is_attributed_to_its_person() {
        let bot = Principal::agent(name("waaagh"), name("alice"), name("g1"));
        assert_eq!(bot.user(), &name("alice"));
        assert_eq!(bot.to_string(), "agent:waaagh for user:alice under grant:g1");
    }

    #[test]
    fn only_three_actions_are_irreversible() {
        let names: Vec<_> = Exception::ALL.iter().map(|e| e.name()).collect();
        assert_eq!(names, ["legal-takedown", "ownership-transfer", "secret-purge"]);
        assert!(Exception::ALL.iter().all(|e| Exception::named(e.name()) == Some(*e)));
        assert_eq!(Exception::named("delete-repository"), None);
    }

    #[test]
    fn a_wait_past_the_end_of_time_is_refused() {
        let alice = Principal::person(name("alice"));
        let mut ask = Action::request(alice.clone(), "t", Exception::SecretPurge, 1).expect("ok");
        ask.step = Step::Request { exception: Exception::SecretPurge, wait_ms: u64::MAX };
        let req = Entry { id: 1, at_ms: 0, action: ask };
        let state = State::of(&req, &[]).expect("state");
        assert_eq!(state.next(&req, &Action::confirm(alice, &req), 2, 1), Err(Refused::Overflow(1)));
    }

    /// Memory refuses a wait Postgres can't hold, as a refusal, as Postgres does (finding: memory
    /// accepted it and Postgres failed with a store error).
    #[tokio::test]
    async fn a_wait_postgres_cannot_hold_is_refused_on_memory_too() {
        let alice = Principal::person(name("alice"));
        assert_eq!(Action::request(alice.clone(), "t", Exception::SecretPurge, MAX_WAIT_MS + 1), Err(InvalidAction::Wait));
        assert_eq!(Action::request(alice.clone(), "t", Exception::SecretPurge, 0), Err(InvalidAction::Wait));
        let store = MemStore::new(Arc::new(Fake::default()));
        let mut ask = Action::request(alice, "t", Exception::SecretPurge, 1).expect("ok");
        ask.step = Step::Request { exception: Exception::SecretPurge, wait_ms: MAX_WAIT_MS + 1 };
        assert_eq!(store.append(&ask).await, Err(AppendError::Refused(Refused::Invalid(InvalidAction::Wait))));
    }

    #[test]
    fn the_requests_store_writes_only_its_own_verbs() {
        let store = MemStore::new(std::sync::Arc::new(mek_core::clock::Fake::at_unix(1)));
        let by = Principal::person(Name::new("max").expect("a name"));
        for (what, ok) in [("request.delete", true), ("trust.set", false), ("vouch.hide", false), ("settings.set", false)] {
            let action = Action::done(by.clone(), what, "x", "back").expect("an action");
            assert_eq!(store.append_request_now(&action).is_ok(), ok, "{what}");
        }
    }

    #[tokio::test]
    async fn the_memory_store_checks_what_it_is_given_again() {
        conformance::checks_again(&MemStore::new(Arc::new(Fake::default()))).await;
    }

    #[tokio::test]
    async fn two_steps_polled_together_on_memory_one_passes_smoke() {
        conformance::races_smoke(&MemStore::new(Arc::new(Fake::default()))).await;
    }

    /// The governance rule: an agent may ask, never confirm or override; the person it acts for may
    /// confirm its request; any person may override; anyone completes once that is done.
    #[test]
    fn only_a_person_confirms_or_overrides_and_the_agents_person_may() {
        let (alice, bob) = (Principal::person(name("alice")), Principal::person(name("bob")));
        let bot = Principal::agent(name("waaagh"), name("alice"), name("g1"));
        let req = Entry { id: 1, at_ms: 0, action: Action::request(bot.clone(), "t", Exception::OwnershipTransfer, 10).expect("ok") };
        let asked = State::of(&req, &[]).expect("state");
        let step = |who: &Principal, f: fn(Principal, &Entry) -> Action, state: State| state.next(&req, &f(who.clone(), &req), 2, 0);
        assert_eq!(step(&bot, Action::confirm, asked), Err(Refused::NotAPerson { of: 1, step: "confirm" }));
        assert_eq!(step(&bob, Action::confirm, asked), Err(Refused::NotRequester { of: 1, by: "user:alice".into() }));
        let confirmed = step(&alice, Action::confirm, asked).expect("the agent's person confirms");
        assert_eq!(confirmed, State::Confirmed { until_ms: 10, overridden_by: None });
        assert_eq!(step(&bot, Action::override_wait, confirmed), Err(Refused::NotAPerson { of: 1, step: "override" }));
        assert!(matches!(step(&bot, Action::complete, confirmed), Err(Refused::Waiting { .. })));
        let overridden = step(&bob, Action::override_wait, confirmed).expect("a person overrides");
        assert_eq!(step(&bot, Action::complete, overridden), Ok(State::Completed { by: 2 }));
    }

    /// Random steps on the memory store with a fake clock, checked against what the log shows: no
    /// exception completes without its person's confirmation and the wait or a person's override, nor
    /// twice; an agent never confirms or overrides; an undo restores what was done and is itself an
    /// entry; the log holds exactly the entries the store accepted, each with who took it.
    mod model {
        use super::*;
        use std::collections::BTreeMap;
        use std::time::Duration;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        const WAIT_MS: u64 = 1_000;

        #[derive(Clone, Debug)]
        enum Op {
            /// Who acts: 0 and 1 are people, 2 an agent for person 0.
            Add {
                who: u8,
                amount: u8,
            },
            Undo {
                who: u8,
                pick: u8,
            },
            Request {
                who: u8,
                wait: bool,
            },
            Confirm {
                who: u8,
                pick: u8,
            },
            Override {
                who: u8,
                pick: u8,
            },
            Complete {
                who: u8,
                pick: u8,
            },
            Cancel {
                who: u8,
                pick: u8,
            },
            AdvanceMs(u64),
        }

        fn ops() -> Gen<Vec<Op>> {
            let who = || gens::u8_range(0..=2);
            let pick = || gens::u8_range(0..=u8::MAX);
            let op = gens::frequency([
                (2, gens::tuple((who(), gens::u8_range(1..=9))).map(|(who, amount)| Op::Add { who, amount })),
                (2, gens::tuple((who(), pick())).map(|(who, pick)| Op::Undo { who, pick })),
                (3, gens::tuple((who(), gens::bool())).map(|(who, wait)| Op::Request { who, wait })),
                (3, gens::tuple((gens::u8_range(0..=5), pick())).map(|(who, pick)| Op::Confirm { who, pick })),
                (2, gens::tuple((who(), pick())).map(|(who, pick)| Op::Override { who, pick })),
                (3, gens::tuple((who(), pick())).map(|(who, pick)| Op::Complete { who, pick })),
                (1, gens::tuple((who(), pick())).map(|(who, pick)| Op::Cancel { who, pick })),
                (2, gens::u64_range(0..=2 * WAIT_MS).map(Op::AdvanceMs)),
                (1, gens::constant(Op::AdvanceMs(WAIT_MS))),
                (1, gens::constant(Op::AdvanceMs(WAIT_MS - 1))),
            ]);
            gens::vec(op, 0..=60)
        }

        fn principal(who: u8) -> Principal {
            match who {
                0 => Principal::person(Name::new("alice").expect("ok")),
                1 => Principal::person(Name::new("bob").expect("ok")),
                _ => Principal::agent(Name::new("waaagh").expect("ok"), Name::new("alice").expect("ok"), Name::new("g1").expect("ok")),
            }
        }

        /// The undo of adding `n` is adding `-n`: the domain reads it back from the entry.
        fn amount(step: &Step) -> i64 {
            match step {
                Step::Done { undo } | Step::Undo { undo, .. } => -undo.parse::<i64>().expect("an amount"),
                _ => 0,
            }
        }

        /// Restored: the counter is the sum of the adds that stand, each undo flipping the add at the
        /// root of its chain (an undo of an undo is a redo), whatever came between.
        fn restored(all: &[Entry], counter: i64) {
            let mut root: BTreeMap<u64, u64> = BTreeMap::new();
            let mut standing: BTreeMap<u64, i64> = BTreeMap::new();
            for e in all {
                match &e.action.step {
                    Step::Done { .. } => {
                        root.insert(e.id, e.id);
                        standing.insert(e.id, amount(&e.action.step));
                    }
                    Step::Undo { of, .. } => {
                        let r = *root.get(of).expect("an undo follows a reversible action");
                        root.insert(e.id, r);
                        if standing.remove(&r).is_none() {
                            let add = all.iter().find(|a| a.id == r).expect("the add");
                            standing.insert(r, amount(&add.action.step));
                        }
                    }
                    _ => {}
                }
            }
            prop_assert_eq!(counter, standing.values().sum::<i64>());
        }

        /// An agent never confirmed or overrode; a confirmation is by the person who asked or whose
        /// agent asked.
        fn people_decide(all: &[Entry]) {
            for e in all.iter().filter(|e| matches!(e.action.step, Step::Confirm { .. } | Step::Override { .. })) {
                prop_assert!(matches!(e.action.principal, Principal::Person { .. }), "an agent took {e:?}");
                if let Step::Confirm { of } = e.action.step {
                    let req = all.iter().find(|r| r.id == of).expect("its request");
                    prop_assert_eq!(e.action.principal.user(), req.action.principal.user(), "{e:?} confirmed by someone else");
                }
            }
        }

        /// No exception completed without its person's confirmation and the wait or a person's
        /// override after it, after a cancel, or twice. Answers how each completed, for coverage.
        fn completions(all: &[Entry]) -> Vec<&'static str> {
            let mut how = Vec::new();
            for done in all.iter().filter(|e| matches!(e.action.step, Step::Complete { .. })) {
                let of = done.action.step.of().expect("follows");
                let req = all.iter().find(|e| e.id == of).expect("its request");
                let Step::Request { wait_ms, .. } = req.action.step else { panic!("completed {req:?}") };
                let steps = |s: &'static str| all.iter().filter(move |e| e.action.step.of() == Some(of) && e.action.step.name() == s);
                prop_assert_eq!(steps("complete").count(), 1, "{req:?} completed more than once");
                let before = |s: &'static str| steps(s).find(|e| e.id < done.id);
                let confirm = before("confirm");
                prop_assert!(
                    confirm.is_some_and(|c| c.action.principal == Principal::person(req.action.principal.user().clone())),
                    "{done:?} not confirmed by its person"
                );
                let waited = confirm.is_some_and(|c| done.at_ms >= c.at_ms + wait_ms);
                let over = before("override");
                let overridden =
                    over.is_some_and(|o| confirm.is_some_and(|c| o.id > c.id) && matches!(o.action.principal, Principal::Person { .. }));
                if overridden && !waited {
                    how.push("completed by override");
                } else {
                    how.push("completed after the wait");
                }
                if matches!(req.action.principal, Principal::Agent { .. }) {
                    how.push("an agent's request completed");
                }
                prop_assert!(waited || overridden, "{done:?} completed early");
                prop_assert!(before("cancel").is_none(), "{done:?} completed after a cancel");
            }
            how
        }

        #[test]
        fn exceptions_wait_and_undo_restores() {
            property(ops(), |cx, ops: Vec<Op>| {
                let clock = Fake::default();
                let store = MemStore::new(Arc::new(clock.clone()));
                let rt = tokio::runtime::Builder::new_current_thread().build().expect("rt");
                // The domain: a counter, and what each live action added to it.
                let mut counter: i64 = 0;
                let mut pickable: Vec<Entry> = Vec::new();
                let mut accepted: Vec<Entry> = Vec::new();
                for op in &ops {
                    let pick = |p: &u8| (!pickable.is_empty()).then(|| pickable[usize::from(*p) % pickable.len()].clone());
                    // A step after a request mostly follows a request; now and then anything.
                    let requests: Vec<&Entry> = pickable.iter().filter(|e| matches!(e.action.step, Step::Request { .. })).collect();
                    let pick_request = |p: &u8| {
                        if *p >= 224 || requests.is_empty() { pick(p) } else { Some(requests[usize::from(*p) % requests.len()].clone()) }
                    };
                    let action = match op {
                        Op::AdvanceMs(ms) => {
                            clock.advance(Duration::from_millis(*ms));
                            continue;
                        }
                        Op::Add { who, amount } => {
                            let n = i64::from(*amount);
                            Action::done(principal(*who), "add", "counter", &(-n).to_string()).expect("ok")
                        }
                        Op::Request { who, wait } => {
                            let wait_ms = if *wait { WAIT_MS } else { 1 };
                            Action::request(principal(*who), "counter", Exception::SecretPurge, wait_ms).expect("ok")
                        }
                        Op::Undo { who, pick: p } => {
                            let Some(e) = pick(p) else { continue };
                            // Redo adds back what the undo takes away: what `e` added.
                            let redo = amount(&e.action.step).to_string();
                            Action::undo(principal(*who), &e, &redo).expect("ok")
                        }
                        // `who` 3 and 4 confirm as the person who asked or whose agent asked, 5 as
                        // whoever asked (an agent, now and then); 0 to 2 may be someone else.
                        Op::Confirm { who, pick: p } => match pick_request(p) {
                            Some(e) if *who >= 5 => Action::confirm(e.action.principal.clone(), &e),
                            Some(e) if *who >= 3 => Action::confirm(Principal::person(e.action.principal.user().clone()), &e),
                            Some(e) => Action::confirm(principal(*who), &e),
                            None => continue,
                        },
                        Op::Override { who, pick: p } => match pick_request(p) {
                            Some(e) => Action::override_wait(principal(*who), &e),
                            None => continue,
                        },
                        Op::Complete { who, pick: p } => match pick_request(p) {
                            Some(e) => Action::complete(principal(*who), &e),
                            None => continue,
                        },
                        Op::Cancel { who, pick: p } => match pick_request(p) {
                            Some(e) => Action::cancel(principal(*who), &e),
                            None => continue,
                        },
                    };
                    match rt.block_on(store.append(&action)) {
                        Ok(entry) => {
                            prop_assert_eq!(&entry.action, &action, "the entry is what was asked, by whom it was asked");
                            accepted.push(entry.clone());
                            if matches!(entry.action.step, Step::Done { .. } | Step::Undo { .. }) {
                                // Doing adds the amount; an undo applies the undone entry's undo.
                                let undone = entry.action.step.of().and_then(|of| pickable.iter().find(|e| e.id == of));
                                counter += undone.map_or_else(|| amount(&entry.action.step), |u| -amount(&u.action.step));
                                cx.collect(if undone.is_some() { "undone" } else { "done" });
                            }
                            if matches!(entry.action.step, Step::Complete { .. }) {
                                cx.collect("completed");
                            }
                            if State::start(&entry.action.step).is_some() {
                                pickable.push(entry);
                            }
                        }
                        Err(AppendError::Refused(Refused::NotAPerson { .. })) => cx.collect("an agent refused"),
                        Err(AppendError::Refused(_)) => cx.collect("refused"),
                        Err(e) => panic!("store: {e}"),
                    }
                }

                let log = rt.block_on(store.log("counter", MAX_LOG)).expect("log");
                let all: Vec<Entry> = log.into_iter().rev().collect();
                // Attributable: the log is exactly what was accepted, in order, each with who acted.
                prop_assert_eq!(&all, &accepted);
                restored(&all, counter);
                people_decide(&all);
                for how in completions(&all) {
                    cx.collect(how);
                }
            })
            .cover("undone", 10.0)
            // Both ways to complete are reached; an override needs four steps in order, so it is rarer:
            // about 0.4% of runs, and a bar of 0.2% left the check undecided at 10,000 runs (#235).
            .cover("completed by override", 0.1)
            .cover("completed after the wait", 0.5)
            .cover("an agent refused", 1.0)
            .cover("an agent's request completed", 0.1)
            .check();
        }
    }
}
