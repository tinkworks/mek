//! Vouches and reports, scoped to one project (docs/vouching.md, docs/platform.md, issue #76).
//!
//! A [`Statement`] is a person's word about another person in one [`Project`] (a repository): a vouch
//! ("I trust them here") or a report ("this went wrong"), with why, in the author's own words. The
//! store stamps when, from its [`Clock`], never the caller's. Who wrote it is a person, or for a report an
//! agent (below): an agent never vouches, retracts or hides, even on a person's behalf, since each step up
//! the trust ladder is a human decision. Nobody vouches for or reports themselves.
//!
//! An author has at most one standing statement about a person in a project: a second vouch, or a
//! report while their vouch stands, is refused with the standing one's id ([`Refused::Standing`]).
//! Only the author retracts it; a retracted statement stays, with when it was retracted, and the
//! author may then make a new one. Nothing is deleted. [`Store::about`] is what a project's
//! maintainers read: every statement about a person there, standing or retracted, newest first.
//! Who may read it is decided before the store is asked, as for every other permission.
//!
//! A maintainer may hide a report ([`Store::hide`]; the owner's decision of 2026-12-20, issue #76):
//! it stays stored, whole, with who hid it and when, and the hiding is an entry in the
//! [action log](crate::action) ([`target`]), written with it. Hiding is a person's decision, never
//! an agent's, never of a vouch, and never of a report about oneself; a maintainer unhides it the
//! same way. [`Store::about`] leaves hidden reports out unless asked for them. That the one hiding is a
//! maintainer is decided in the store too, on the level it reads under the tenant's trust lock.
//!
//! Who may say what (the owner's decisions on mek#482): to vouch, a person is vetted or above ([`may_vouch`]);
//! any person who signs in to the tenant may report, a stranger on the ladder included. A report by
//! someone who counts as vouched ([`counts_as_vouched`]) is handled as before: it is in what maintainers
//! read about the person. Every other report is queued: stored whole like any, marked
//! [`Statement::queued`], left out of [`Store::about`], never counted or announced, and read only through
//! [`Store::queue`] by a maintainer or the owner, who is a person. Nothing surfaces it by itself: that
//! is tot's, later. That is decided when the report is made, by the store, on the author's level as it is
//! then, read in the same step that records it and under the same lock as a change of level (so not on
//! a level read earlier, which may have moved), and stored with it: a later change of level moves
//! nothing. An agent never vouches; it may report someone other than its own person, and its
//! report is always queued, whatever its own or its person's level: it never has an effect on its own.
//! Its author is `agent@person`, as its level is. How much a person may store is bounded: one standing
//! statement per author and person, [`MAX_REASON_BYTES`] a reason, [`MAX_REPORTS`] reports an author
//! has in a project and [`MAX_REPORTS_IN_TENANT`] in all the projects of a tenant (queued or not,
//! retracted or not, so that reaching a limit tells nobody which they were), [`MAX_VOUCHES`] vouches of theirs
//! that stand in a project and [`MAX_VOUCHES_IN_TENANT`] they ever made in a tenant's projects.
//!
//! The reason is the author's text, which may be a stranger's: it is plain text, capped at
//! [`MAX_REASON_BYTES`], and is shown to people, never given to an agent. There is no score here:
//! how statements weigh is the design in docs/vouching.md, for when scoring comes with tot.
//!
//! The rules are one check ([`Statement::check`] for a new statement, [`Entry::retractable_by`] for a
//! retraction), which both stores run inside the record's lock or transaction, so the memory store and
//! Postgres refuse the same things. [`MemStore`] is for tests and a server without a database;
//! [`PgStore`] (feature `postgres`) is the same contract on Postgres, checked by [`conformance`].
//!
//! **The limit** (the owner's decision of 2026-12-20, mek#482, answer 6; docs/vouching.md, "The limit"): a report
//! by someone who counts as vouched puts a rate limit on the reported person for [`LIMIT_MS`], 24 hours, not a
//! moment more. A report that may carry one says so ([`Statement::limit`], decided by the store when it
//! records, on the levels it reads then) and which report does carry it is derived from the reports about the
//! person, when it is read ([`Store::limit_of`]), by one rule: they are limited at most 24 hours in any 48,
//! whatever is done to the reports (`vouch/derive.rs`). The end is a time read against the store's clock, so
//! no timer runs. A maintainer lifts it ([`Store::lift`]), for good. It ends when its report is retracted or
//! hidden, or when its author stops counting as vouched, and it never applies to a maintainer or the owner.
#![deny(clippy::arithmetic_side_effects)]

mod derive;
use derive::running;

use crate::action::{self, Action, Name, Principal};
use crate::store::{NameError, Scope};
use crate::trust::{self, Level};
use mek_core::cache::BoxFut;
use mek_core::clock::{Clock, SharedClock};
use std::fmt;
use std::sync::{Arc, Mutex};

#[cfg(feature = "postgres")]
mod pg;
#[cfg(feature = "postgres")]
pub use pg::PgStore;

/// The most statements one read returns.
pub const MAX_LIST: usize = 100;

/// The action log's `what` for hiding a report, and for showing it again.
pub const HIDE: &str = "vouch.hide";
pub const UNHIDE: &str = "vouch.unhide";

/// The action log's `what` for lifting a limit, on the report that put it there.
pub const LIFT: &str = "vouch.lift";

/// How long a report's limit lasts: 24 hours, always (the owner, mek#482).
pub const LIMIT_MS: u64 = 24 * 60 * 60 * 1000;

/// How long after a limit ended, or was lifted, no report starts another on the same person. Our own choice
/// (not the owner's), so that a second reporter, or a first one after a maintainer's lift, can't keep someone
/// limited for ever: at most half of any time.
pub const COOLDOWN_MS: u64 = LIMIT_MS;

/// How strict a limit is: an organization's setting (`limit`, [`crate::Key::Limit`]), read when the report
/// is made and stored with it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Strictness {
    /// What a stranger has (our own default): no vouching, and what the limited person reports is queued.
    #[default]
    Stranger,
    /// A stranger's, and they make no statement at all, vouch or report, until it ends.
    Quiet,
}

impl Strictness {
    pub const ALL: &'static [Strictness] = &[Strictness::Stranger, Strictness::Quiet];

    pub fn name(self) -> &'static str {
        match self {
            Strictness::Stranger => "stranger",
            Strictness::Quiet => "quiet",
        }
    }

    pub fn named(name: &str) -> Option<Strictness> {
        Strictness::ALL.iter().copied().find(|s| s.name() == name)
    }

    /// A strictness as stored; one this build doesn't know (a newer mek wrote it) is the default.
    #[cfg(feature = "postgres")]
    pub(crate) fn stored(name: &str) -> Strictness {
        Strictness::named(name).unwrap_or_default()
    }
}

impl fmt::Display for Strictness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A limit that runs on a person: which report put it there, how strict it is and when it ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limit {
    /// The report that put it there, and where.
    pub report: u64,
    pub project: Project,
    /// Who reported. Told to maintainers only, never to the limited person.
    pub reporter: Name,
    pub strictness: Strictness,
    /// When it ends on its own, ms since 1970: the report's time and [`LIMIT_MS`].
    pub until_ms: u64,
}

/// What the store knows, when it records a statement, besides the author's level: whether the author is
/// limited, and what a report would start.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Around {
    /// The author's own limit, as it is now: how strict and until when.
    pub limited: Option<(Strictness, u64)>,
    /// The level of the person a report is about.
    pub subject_level: Level,
}

/// The person a statement's author stands for: themselves, or the person of an agent (`agent@person`).
fn person_of(author: &Name) -> Name {
    match agent_of(author) {
        Some(person) => Name::new(person).unwrap_or_else(|_| author.clone()),
        None => author.clone(),
    }
}

/// The action log's target for statement `id` of `project`.
pub fn target(project: &Project, id: u64) -> String {
    format!("vouch/{project}/{id}")
}

/// How many reports one author has in all the projects of one tenant, counted as [`MAX_REPORTS`] is. A
/// project is a name anyone may give, so this is what bounds a stranger who makes names up.
pub const MAX_REPORTS_IN_TENANT: usize = 100;

/// How many reports one author has in one project, retracted or not, queued or not. Counting all of them
/// bounds what a stranger stores (50 reasons of 2,048 bytes) and a refusal says nothing of the queue.
pub const MAX_REPORTS: usize = 50;

/// How many vouches of one author stand in one project: a retraction makes room, so this is how many people one
/// person speaks for at a time. Our own choice, as [`MAX_VOUCHES_IN_TENANT`] is (mek#491).
pub const MAX_VOUCHES: usize = 100;

/// How many vouches one author has in all the projects of one tenant, retracted or not. A retracted one is
/// stored still, so this is what bounds someone, or a stolen token, that vouches and retracts over and over.
pub const MAX_VOUCHES_IN_TENANT: usize = 1000;

/// Whether someone at `level` may vouch: vetted or above (owner, mek#482).
pub fn may_vouch(level: Level) -> bool {
    level >= Level::Vetted
}

/// Whether someone at `level` counts as vouched, so that their report is handled as reports are, not
/// queued. OPEN with the owner (mek#482): the ladder level vetted or above, as here, or having a vouch
/// that stands. Until it is answered it is the first; changing it is changing this one function.
pub fn counts_as_vouched(level: Level) -> bool {
    level >= Level::Vetted
}

/// The kind a queued report is stored under. Not one the version before knows, so it skips the row: it
/// never shows a queued report as a normal one.
#[cfg(feature = "postgres")]
pub(crate) const QUEUED: &str = "queued-report";

/// The longest reason, in bytes, after its line endings are made `\n` and its ends trimmed.
pub const MAX_REASON_BYTES: usize = 2048;

/// What a statement says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Vouch,
    Report,
}

impl Kind {
    pub const ALL: &'static [Kind] = &[Kind::Report, Kind::Vouch];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Report => "report",
            Kind::Vouch => "vouch",
        }
    }

    pub fn named(name: &str) -> Option<Kind> {
        Kind::ALL.iter().copied().find(|k| k.name() == name)
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A project: one repository, `OWNER/NAME`, lowercased as GitHub ignores case.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Project(Scope);

impl Project {
    /// A repository's scope; a tenant's is refused: statements are per project.
    pub fn new(scope: Scope) -> Result<Project, Invalid> {
        if scope.repository_name().is_some() { Ok(Project(scope)) } else { Err(Invalid::Project) }
    }

    /// `OWNER/NAME`.
    pub fn parse(text: &str) -> Result<Project, Invalid> {
        Project::new(Scope::parse(text).map_err(Invalid::Name)?)
    }

    pub fn owner(&self) -> &str {
        self.0.tenant_name()
    }

    pub fn name(&self) -> &str {
        self.0.repository_name().unwrap_or_default()
    }
}

impl fmt::Display for Project {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Why a statement or a retraction was refused before any store was asked.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Invalid {
    #[error("statements are made in a project, `OWNER/NAME`, not for a whole tenant")]
    Project,
    #[error(transparent)]
    Name(NameError),
    #[error("an agent never vouches, retracts or hides, even on a person's behalf")]
    Agent,
    #[error("an agent reports someone other than its own person")]
    OwnPerson,
    #[error("to vouch, be vetted or above")]
    NotVetted,
    #[error("nobody vouches for or reports themselves")]
    Myself,
    #[error("a reason is 1 to {MAX_REASON_BYTES} bytes of text, with no control characters but newlines and nothing invisible")]
    Reason,
    #[error("a report says why")]
    NoReason,
}

/// Why a store refused a statement or a retraction.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error(transparent)]
    Invalid(#[from] Invalid),
    #[error("statement {0} by the same author about the same person stands in this project; retract it first")]
    Standing(u64),
    #[error("no statement {0} in this project")]
    Unknown(u64),
    #[error("only the person who made a statement retracts it")]
    NotAuthor,
    #[error("statement {0} is already retracted")]
    Retracted(u64),
    #[error("statement {0} is a vouch: only a report is hidden")]
    NotAReport(u64),
    #[error("nobody hides or shows a report about themselves")]
    AboutYou,
    #[error("report {0} is hidden already")]
    AlreadyHidden(u64),
    #[error("report {0} is not hidden")]
    NotHidden(u64),
    #[error("report {0} is in the queue: what becomes of it is decided apart, not hidden by hand")]
    Queued(u64),
    #[error(
        "{MAX_REPORTS} reports by one author in a project, or {MAX_REPORTS_IN_TENANT} in a tenant, are the most; this one is not recorded"
    )]
    TooManyReports,
    #[error(
        "{MAX_VOUCHES} vouches by one author that stand in a project (retract one to make room), or {MAX_VOUCHES_IN_TENANT} ever made in a tenant, are the most; this one is not recorded"
    )]
    TooManyVouches,
    #[error("only a maintainer or the owner hides or shows a report")]
    NotMaintainer,
    /// The author is limited until this time, ms since 1970 (the store's clock).
    #[error("you are limited until {0} (ms since 1970): this is not recorded")]
    Limited(u64),
    #[error("no limit runs on that person")]
    NotLimited,
    #[error("nobody lifts a limit on themselves")]
    OwnLimit,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    #[error(transparent)]
    Refused(#[from] Refused),
    #[error("vouch store: {0}")]
    Store(String),
}

impl From<Invalid> for RecordError {
    fn from(e: Invalid) -> Self {
        RecordError::Refused(Refused::Invalid(e))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("vouch store: {0}")]
    Store(String),
}

/// A person's name, lowercased as GitHub ignores case, so `Alice` can't vouch again as `alice`.
fn person(name: &Name) -> Result<Name, Invalid> {
    Name::new(&name.as_str().to_ascii_lowercase()).map_err(|_| Invalid::Name(NameError::Actor))
}

/// The person who acts; an agent is refused. A person's name has no `@`: that is an agent's.
fn author(by: &Principal) -> Result<Name, Invalid> {
    match by {
        Principal::Person { user } if user.as_str().contains('@') => Err(Invalid::Name(NameError::Actor)),
        Principal::Person { user } => person(user),
        Principal::Agent { .. } => Err(Invalid::Agent),
    }
}

/// Who makes a report: a person, or an agent as `agent@person`, lowercased.
fn reporter(by: &Principal) -> Result<Name, Invalid> {
    match by {
        Principal::Agent { agent, user, .. } => {
            let name = trust::agent_subject(agent, user).map_err(|_| Invalid::Name(NameError::Actor))?;
            person(&name)
        }
        Principal::Person { .. } => author(by),
    }
}

/// An agent's author name is `agent@person`: the person it acts for.
fn agent_of(author: &Name) -> Option<&str> {
    author.as_str().split_once('@').map(|(_, person)| person)
}

/// `\r\n` made `\n` and the ends trimmed; `None` if nothing is left.
fn reason(text: &str) -> Result<Option<String>, Invalid> {
    let text = text.replace("\r\n", "\n");
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let hidden = |c: char| (c.is_control() && c != '\n') || mek_core::text::is_hidden(c);
    let ok = text.len() <= MAX_REASON_BYTES && !text.chars().any(hidden);
    if ok { Ok(Some(text.to_owned())) } else { Err(Invalid::Reason) }
}

/// A vouch or a report to record, checked. The store stamps the time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    project: Project,
    kind: Kind,
    author: Name,
    subject: Name,
    reason: Option<String>,
    /// A report that goes to the queue (see the module's docs). Never a vouch.
    queued: bool,
    /// How strict a limit this report puts on its subject, if the store judged that it does (see the
    /// module's docs). Only a report that isn't queued, and only [`Statement::judged`] sets it.
    limit: Option<Strictness>,
    /// How strict a limit the report would put, if it does: the organization's setting, read by the caller.
    /// Not stored; what was judged is [`Statement::limit`].
    asks: Strictness,
}

impl Statement {
    /// `by` vouches for `subject` in `project`, with why if they say. Whether `by` is vetted is for the
    /// store to say (when it records), on their level as it is when it records.
    pub fn vouch(project: Project, by: &Principal, subject: &Name, why: Option<&str>) -> Result<Statement, Invalid> {
        let reason = match why {
            Some(text) => reason(text)?,
            None => None,
        };
        Statement::checked(project, Kind::Vouch, by, subject, reason, false)
    }

    /// `by` reports `subject` in `project`, saying why. An agent's is queued from the start; a person's
    /// is queued or not as the store judges (when it records).
    pub fn report(project: Project, by: &Principal, subject: &Name, why: &str) -> Result<Statement, Invalid> {
        let queued = matches!(by, Principal::Agent { .. });
        Statement::checked(project, Kind::Report, by, subject, reason(why)?, queued)
    }

    /// Puts the limit a report would carry at `strictness`, the organization's setting. A vouch carries none.
    #[must_use]
    pub fn limited_as(mut self, strictness: Strictness) -> Statement {
        self.asks = strictness;
        self
    }

    /// The person whose limit applies to this statement: its author, or for an agent, the person it acts for.
    pub fn person(&self) -> Name {
        person_of(&self.author)
    }

    /// This statement as its author's `level`, read by the store when it records, makes it: a vouch needs
    /// a vetted author ([`may_vouch`]); a report is queued unless its author counts as vouched
    /// ([`counts_as_vouched`]), an agent's always is. Whatever `queued` said before, it can only be lowered.
    ///
    /// `around` is what else the store read in the same step. A limited author is a stranger to the rules
    /// above and may not vouch ([`Refused::Limited`]; at [`Strictness::Quiet`] they may not report either). A
    /// report that isn't queued may carry a limit unless its subject is a maintainer or the owner; whether
    /// it does is derived when the limit is read, not decided here.
    pub(crate) fn judged(&self, level: Level, around: &Around) -> Result<Statement, Refused> {
        let mut judged = self.clone();
        let mut level = level;
        if let Some((strictness, until)) = around.limited {
            if strictness == Strictness::Quiet || self.kind == Kind::Vouch {
                return Err(Refused::Limited(until));
            }
            level = Level::Stranger;
        }
        match self.kind {
            Kind::Vouch if !may_vouch(level) => return Err(Invalid::NotVetted.into()),
            Kind::Vouch => judged.queued = false,
            Kind::Report => judged.queued = self.by_agent() || !counts_as_vouched(level),
        }
        judged.limit = (self.kind == Kind::Report && !judged.queued && around.subject_level < Level::Maintainer).then_some(self.asks);
        judged.check()?;
        Ok(judged)
    }

    fn checked(
        project: Project,
        kind: Kind,
        by: &Principal,
        subject: &Name,
        reason: Option<String>,
        queued: bool,
    ) -> Result<Statement, Invalid> {
        let author = if kind == Kind::Report { reporter(by)? } else { author(by)? };
        let statement =
            Statement { project, kind, author, subject: person(subject)?, reason, queued, limit: None, asks: Strictness::default() };
        statement.check()?;
        Ok(statement)
    }

    /// What the constructors check, checked again: both stores run it on every record, so a statement
    /// built some other way gets the same refusals.
    pub fn check(&self) -> Result<(), Invalid> {
        Project::new(self.project.0.clone())?;
        let lower = |n: &Name| n.as_str().bytes().all(|b| !b.is_ascii_uppercase());
        if !lower(&self.author) || !lower(&self.subject) {
            return Err(Invalid::Name(NameError::Actor));
        }
        if self.author == self.subject {
            return Err(Invalid::Myself);
        }
        if self.subject.as_str().contains('@') {
            return Err(Invalid::Name(NameError::Actor));
        }
        // An agent's report, and only that, is by `agent@person`: always queued, never of its own person.
        match agent_of(&self.author) {
            Some(_) if self.kind != Kind::Report || !self.queued => return Err(Invalid::Agent),
            Some(person) if person == self.subject.as_str() => return Err(Invalid::OwnPerson),
            _ => {}
        }
        if self.queued && self.kind != Kind::Report {
            return Err(Invalid::Agent);
        }
        match &self.reason {
            Some(text) if reason(text)?.as_deref() != Some(text.as_str()) => return Err(Invalid::Reason),
            None if self.kind == Kind::Report => return Err(Invalid::NoReason),
            _ => {}
        }
        Ok(())
    }

    pub fn project(&self) -> &Project {
        &self.project
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Who made it: a person, lowercased.
    pub fn author(&self) -> &Name {
        &self.author
    }

    /// Who it is about, lowercased.
    pub fn subject(&self) -> &Name {
        &self.subject
    }

    /// Why, in the author's words: shown to people, never given to an agent.
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    /// How strict a limit this report puts on its subject, if the store judged that it puts one.
    pub fn limit(&self) -> Option<Strictness> {
        self.limit
    }

    /// Whether it is in the queue, not in what maintainers read about the person.
    pub fn queued(&self) -> bool {
        self.queued
    }

    /// Whether an agent made it.
    pub fn by_agent(&self) -> bool {
        agent_of(&self.author).is_some()
    }

    /// The kind as stored: [`QUEUED`] for a queued report, else [`Kind::name`].
    #[cfg(feature = "postgres")]
    fn stored_kind(&self) -> &'static str {
        if self.queued { QUEUED } else { self.kind.name() }
    }

    /// A kind as stored, read back: the kind and whether it is queued; `None` for one this build doesn't know.
    #[cfg(feature = "postgres")]
    fn from_stored(text: &str) -> Option<(Kind, bool)> {
        if text == QUEUED { Some((Kind::Report, true)) } else { Kind::named(text).map(|k| (k, false)) }
    }
}

/// Who hid a report, and when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hidden {
    pub by: Name,
    pub at_ms: u64,
}

/// A recorded statement. mek never deletes one; retracting it stamps `retracted_at_ms`, hiding it
/// `hidden`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Unique, given by the store, increasing in the order statements were recorded.
    pub id: u64,
    pub at_ms: u64,
    pub statement: Statement,
    /// When its author retracted it; `None` while it stands.
    pub retracted_at_ms: Option<u64>,
    /// Who hid it and when, for a report a maintainer hid; `None` while it is shown.
    pub hidden: Option<Hidden>,
    /// Who lifted the limit it put on its subject and when; `None` while nobody did, and for a report that
    /// put none.
    pub lifted: Option<Hidden>,
    /// When a maintainer first hid it, kept when it is shown again: a limit it put on someone ended then, and
    /// doesn't come back (what was true of a moment doesn't change later).
    pub first_hidden_at_ms: Option<u64>,
}

impl Entry {
    /// When the limit this report put on its subject ends, or ended: after [`LIMIT_MS`], or sooner if it was
    /// lifted, retracted or hidden. `None` for a report that put none. It is a time: nothing wakes at it.
    pub fn limit_end_ms(&self) -> Option<u64> {
        self.statement.limit?;
        let stops =
            [self.lifted.as_ref().map(|l| l.at_ms), self.retracted_at_ms, self.hidden.as_ref().map(|h| h.at_ms), self.first_hidden_at_ms];
        Some(stops.into_iter().flatten().fold(self.at_ms.saturating_add(LIMIT_MS), u64::min))
    }

    pub fn stands(&self) -> bool {
        self.retracted_at_ms.is_none()
    }

    /// Whether `by` may retract it now: its author, a person, while it stands.
    pub fn retractable_by(&self, by: &Principal) -> Result<(), Refused> {
        if author(by)? != self.statement.author {
            return Err(Refused::NotAuthor);
        }
        if !self.stands() {
            return Err(Refused::Retracted(self.id));
        }
        Ok(())
    }

    /// Whether `by` may hide it now: a person, who isn't who it is about, and it is a report, shown.
    /// That `by` is a maintainer the store decides, on the level it reads when it hides.
    pub fn hideable_by(&self, by: &Principal) -> Result<(), Refused> {
        self.moderated_by(by)?;
        if self.hidden.is_some() {
            return Err(Refused::AlreadyHidden(self.id));
        }
        Ok(())
    }

    /// Whether `by` may show it again: as [`Entry::hideable_by`], and it is hidden.
    pub fn showable_by(&self, by: &Principal) -> Result<(), Refused> {
        self.moderated_by(by)?;
        if self.hidden.is_none() {
            return Err(Refused::NotHidden(self.id));
        }
        Ok(())
    }

    fn moderated_by(&self, by: &Principal) -> Result<(), Refused> {
        let who = author(by)?;
        if self.statement.kind != Kind::Report {
            return Err(Refused::NotAReport(self.id));
        }
        if self.statement.queued {
            return Err(Refused::Queued(self.id));
        }
        if who == self.statement.subject {
            return Err(Refused::AboutYou);
        }
        Ok(())
    }

    /// The action log's entry for lifting the limit it put on its subject. Not undone by a step of its own:
    /// the limit would have ended within the day, and a stronger step is a change of level.
    pub(crate) fn lifting(&self, by: &Principal) -> Result<Action, RecordError> {
        let undo = "a lift is not undone: it only ends what ends within a day; a stronger step is a change of level";
        Action::done(by.clone(), LIFT, &target(&self.statement.project, self.id), undo).map_err(|e| RecordError::Store(e.to_string()))
    }

    /// The action log's entry for hiding or showing it: by `by`, with how to reverse it.
    fn moderation(&self, by: &Principal, hide: bool) -> Result<Action, RecordError> {
        let (what, undo) = if hide { (HIDE, "unhide") } else { (UNHIDE, "hide") };
        Action::done(by.clone(), what, &target(&self.statement.project, self.id), undo).map_err(|e| RecordError::Store(e.to_string()))
    }
}

/// Where vouches and reports live.
pub trait Store: Send + Sync {
    /// Checks `statement` ([`Statement::check`]) and records it, stamped with the store's clock,
    /// unless its author already has a statement standing about the same person in the project, or
    /// already has as many reports or vouches as they may ([`MAX_REPORTS`], [`MAX_REPORTS_IN_TENANT`],
    /// [`MAX_VOUCHES`], [`MAX_VOUCHES_IN_TENANT`]) and this is one more.
    fn record<'a>(&'a self, statement: &'a Statement) -> BoxFut<'a, Result<Entry, RecordError>>;

    /// Retracts statement `id` of `project` ([`Entry::retractable_by`]), stamped with the store's
    /// clock, and answers it as it is now.
    fn retract<'a>(&'a self, project: &'a Project, id: u64, by: &'a Principal) -> BoxFut<'a, Result<Entry, RecordError>>;

    /// Hides report `id` of `project` (`hide`), or shows it again, as the action log's entry
    /// [`HIDE`] or [`UNHIDE`] by `by` says, written in the same step ([`Entry::hideable_by`],
    /// [`Entry::showable_by`]). The report stays whole. Answers it as it is now.
    fn hide<'a>(&'a self, project: &'a Project, id: u64, by: &'a Principal, hide: bool) -> BoxFut<'a, Result<Entry, RecordError>>;

    /// The newest `limit` statements (at most [`MAX_LIST`] plus one) about `subject` in `project`, standing
    /// or retracted, newest first: what the project's maintainers see. Hidden reports are left out
    /// unless `hidden`. A statement of a kind this build doesn't know (written by a newer mek) is
    /// skipped.
    ///
    /// Only the ones with an id below `before`, if given: the next page of a read is the ids below the
    /// last one of the page before. At most [`MAX_LIST`] plus one come back, so a caller who asks for one
    /// more than it shows can tell that there is another page.
    fn about<'a>(
        &'a self,
        project: &'a Project,
        subject: &'a Name,
        limit: usize,
        hidden: bool,
        before: Option<u64>,
    ) -> BoxFut<'a, Result<Vec<Entry>, StoreError>>;

    /// The newest `limit` queued reports (at most [`MAX_LIST`] plus one, as for [`Store::about`], which
    /// `before` pages the same way) of `project`, about anyone, standing or retracted, newest first: what
    /// a maintainer or the owner opens. Nothing else reads them, and [`Store::about`] never returns one.
    /// That the reader is one of them is decided before the store is asked.
    fn queue<'a>(&'a self, project: &'a Project, limit: usize, before: Option<u64>) -> BoxFut<'a, Result<Vec<Entry>, StoreError>>;

    /// The limit that runs on `person` in `tenant` now, by the store's clock, if one does: put there by a
    /// report of any project of the tenant (see the module's docs). Nothing is stored for it but the report.
    fn limit_of<'a>(&'a self, tenant: &'a Name, person: &'a Name) -> BoxFut<'a, Result<Option<Limit>, StoreError>>;

    /// Lifts the limit that runs on `subject` in `tenant`, as `by`, a maintainer or the owner the store reads
    /// as one in the same step: the report stays, stamped with who lifted it and when, and the action log's
    /// entry [`LIFT`] is written with it. Answers the limit as it was. [`Refused::NotLimited`] if none runs.
    fn lift<'a>(&'a self, tenant: &'a Name, subject: &'a Name, by: &'a Principal) -> BoxFut<'a, Result<Limit, RecordError>>;
}

/// How many entries a read returns for `limit`: that many, at most [`MAX_LIST`] plus one, so that a caller
/// who asks for one more than it shows can tell whether there is another page.
fn page(limit: usize) -> usize {
    limit.min(MAX_LIST.saturating_add(1))
}

fn now_ms(clock: &dyn Clock) -> Result<u64, String> {
    u64::try_from(clock.unix().as_millis()).map_err(|e| e.to_string())
}

/// [`Store`] in memory, for tests and a server without a database: lost at a restart.
pub struct MemStore {
    clock: SharedClock,
    actions: Arc<action::MemStore>,
    trust: Arc<trust::MemStore>,
    entries: Mutex<Vec<Entry>>,
}

impl MemStore {
    /// `actions` is the log that hiding a report is entered in; `trust` is where the levels of the people
    /// who vouch, report and hide are read, in the same step as the statement is recorded.
    pub fn new(clock: SharedClock, actions: Arc<action::MemStore>, trust: Arc<trust::MemStore>) -> Self {
        MemStore { clock, actions, trust, entries: Mutex::new(Vec::new()) }
    }

    /// `who`'s level in `project`'s tenant, as it is now.
    fn level_of(&self, project: &Project, who: &Name) -> Result<Level, RecordError> {
        self.level_in(project.owner(), who)
    }

    /// `who`'s level in `tenant`, as it is now.
    fn level_in(&self, tenant: &str, who: &Name) -> Result<Level, RecordError> {
        let tenant = Name::new(tenant).map_err(|e| RecordError::Store(e.to_string()))?;
        Ok(self.trust.level_now(&tenant, who))
    }

    /// As [`MemStore::level_in`], for a name known to be good: a tenant that isn't one is a stranger's level.
    fn level_now(&self, tenant: &str, who: &Name) -> Level {
        self.level_in(tenant, who).unwrap_or(Level::Stranger)
    }
}

/// How many statements of one kind an author has, counted by the store in the step that records one more.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Made {
    /// In all the projects of the tenant, retracted or not.
    pub in_tenant: usize,
    /// In the project, retracted or not.
    pub in_project: usize,
    /// In the project, not retracted.
    pub standing: usize,
}

impl Made {
    /// Whether the author may make one more of `kind`.
    pub(crate) fn room_for(&self, kind: Kind) -> Result<(), Refused> {
        match kind {
            Kind::Report if self.in_project >= MAX_REPORTS || self.in_tenant >= MAX_REPORTS_IN_TENANT => Err(Refused::TooManyReports),
            Kind::Vouch if self.standing >= MAX_VOUCHES || self.in_tenant >= MAX_VOUCHES_IN_TENANT => Err(Refused::TooManyVouches),
            Kind::Report | Kind::Vouch => Ok(()),
        }
    }
}

/// The reports about `subject` in `tenant` that put a limit on them, in the order they were made.
fn effects<'e>(entries: &'e [Entry], tenant: &str, subject: &Name) -> Vec<&'e Entry> {
    let mut found: Vec<&Entry> = entries
        .iter()
        .filter(|e| e.statement.limit.is_some() && e.statement.project.owner() == tenant && e.statement.subject == *subject)
        .collect();
    found.reverse();
    found
}

impl Store for MemStore {
    fn record<'a>(&'a self, statement: &'a Statement) -> BoxFut<'a, Result<Entry, RecordError>> {
        Box::pin(async move {
            statement.check()?;
            let mut entries = mek_core::clock::lock(&self.entries);
            let at_ms = now_ms(self.clock.as_ref()).map_err(RecordError::Store)?;
            // Judged on the author's level as it is now, with the entries locked: a level that moved while
            // the caller waited for the body of a request is the one that counts. So are the limit on the author
            // and the one that may start on the subject.
            let tenant = statement.project.owner();
            let (person, level) = (statement.person(), self.level_in(tenant, &statement.author)?);
            let own = running(&effects(&entries, tenant, &person), at_ms, self.level_in(tenant, &person)?, |n| self.level_now(tenant, n));
            let around =
                Around { limited: own.map(|l| (l.strictness, l.until_ms)), subject_level: self.level_in(tenant, &statement.subject)? };
            let statement = &statement.judged(if statement.by_agent() { Level::Stranger } else { level }, &around)?;
            let standing = entries.iter().find(|e| {
                e.stands()
                    && e.statement.project == statement.project
                    && e.statement.author == statement.author
                    && e.statement.subject == statement.subject
            });
            if let Some(e) = standing {
                return Err(Refused::Standing(e.id).into());
            }
            let mut made = Made::default();
            let theirs = |e: &&Entry| {
                e.statement.project.owner() == tenant && e.statement.author == statement.author && e.statement.kind == statement.kind
            };
            for e in entries.iter().filter(theirs) {
                made.in_tenant = made.in_tenant.saturating_add(1);
                if e.statement.project == statement.project {
                    made.in_project = made.in_project.saturating_add(1);
                    made.standing = made.standing.saturating_add(usize::from(e.stands()));
                }
            }
            made.room_for(statement.kind)?;
            let id = u64::try_from(entries.len()).ok().and_then(|n| n.checked_add(1)).ok_or_else(|| RecordError::Store("full".into()))?;
            let entry = Entry {
                id,
                at_ms,
                statement: statement.clone(),
                retracted_at_ms: None,
                hidden: None,
                lifted: None,
                first_hidden_at_ms: None,
            };
            entries.push(entry.clone());
            Ok(entry)
        })
    }

    fn retract<'a>(&'a self, project: &'a Project, id: u64, by: &'a Principal) -> BoxFut<'a, Result<Entry, RecordError>> {
        Box::pin(async move {
            let mut entries = mek_core::clock::lock(&self.entries);
            let found = usize::try_from(id).ok().and_then(|i| i.checked_sub(1)).and_then(|i| entries.get_mut(i));
            let Some(entry) = found.filter(|e| e.statement.project == *project) else {
                return Err(Refused::Unknown(id).into());
            };
            entry.retractable_by(by)?;
            entry.retracted_at_ms = Some(now_ms(self.clock.as_ref()).map_err(RecordError::Store)?);
            Ok(entry.clone())
        })
    }

    fn hide<'a>(&'a self, project: &'a Project, id: u64, by: &'a Principal, hide: bool) -> BoxFut<'a, Result<Entry, RecordError>> {
        Box::pin(async move {
            let mut entries = mek_core::clock::lock(&self.entries);
            let found = usize::try_from(id).ok().and_then(|i| i.checked_sub(1)).and_then(|i| entries.get_mut(i));
            let Some(entry) = found.filter(|e| e.statement.project == *project) else {
                return Err(Refused::Unknown(id).into());
            };
            if hide {
                entry.hideable_by(by)?;
            } else {
                entry.showable_by(by)?;
            }
            if self.level_of(project, &author(by)?)? < Level::Maintainer {
                return Err(Refused::NotMaintainer.into());
            }
            let at_ms = now_ms(self.clock.as_ref()).map_err(RecordError::Store)?;
            // The entry first: if the log refuses, nothing is hidden.
            self.actions.append_now(&entry.moderation(by, hide)?).map_err(|e| RecordError::Store(e.to_string()))?;
            entry.hidden = if hide { Some(Hidden { by: author(by)?, at_ms }) } else { None };
            if hide {
                entry.first_hidden_at_ms.get_or_insert(at_ms);
            }
            Ok(entry.clone())
        })
    }

    fn about<'a>(
        &'a self,
        project: &'a Project,
        subject: &'a Name,
        limit: usize,
        hidden: bool,
        before: Option<u64>,
    ) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let subject = person(subject).map_err(|e| StoreError::Store(e.to_string()))?;
            let entries = mek_core::clock::lock(&self.entries);
            let about = |e: &&Entry| {
                e.statement.project == *project
                    && e.statement.subject == subject
                    && !e.statement.queued
                    && (hidden || e.hidden.is_none())
                    && before.is_none_or(|b| e.id < b)
            };
            Ok(entries.iter().rev().filter(about).take(page(limit)).cloned().collect())
        })
    }

    fn queue<'a>(&'a self, project: &'a Project, limit: usize, before: Option<u64>) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let entries = mek_core::clock::lock(&self.entries);
            let queued = |e: &&Entry| e.statement.project == *project && e.statement.queued && before.is_none_or(|b| e.id < b);
            Ok(entries.iter().rev().filter(queued).take(page(limit)).cloned().collect())
        })
    }

    fn limit_of<'a>(&'a self, tenant: &'a Name, person: &'a Name) -> BoxFut<'a, Result<Option<Limit>, StoreError>> {
        Box::pin(async move {
            let at_ms = now_ms(self.clock.as_ref()).map_err(StoreError::Store)?;
            let entries = mek_core::clock::lock(&self.entries);
            let subject = self.trust.level_now(tenant, person);
            Ok(running(&effects(&entries, tenant.as_str(), person), at_ms, subject, |n| self.level_now(tenant.as_str(), n)))
        })
    }

    fn lift<'a>(&'a self, tenant: &'a Name, subject: &'a Name, by: &'a Principal) -> BoxFut<'a, Result<Limit, RecordError>> {
        Box::pin(async move {
            let who = author(by)?;
            let mut entries = mek_core::clock::lock(&self.entries);
            if self.level_in(tenant.as_str(), &who)? < Level::Maintainer {
                return Err(Refused::NotMaintainer.into());
            }
            if who == *subject {
                return Err(Refused::OwnLimit.into());
            }
            let at_ms = now_ms(self.clock.as_ref()).map_err(RecordError::Store)?;
            let subject_level = self.level_in(tenant.as_str(), subject)?;
            let limit = running(&effects(&entries, tenant.as_str(), subject), at_ms, subject_level, |n| self.level_now(tenant.as_str(), n))
                .ok_or(Refused::NotLimited)?;
            let entry = usize::try_from(limit.report).ok().and_then(|i| i.checked_sub(1)).and_then(|i| entries.get_mut(i));
            let Some(entry) = entry else { return Err(Refused::Unknown(limit.report).into()) };
            // The entry first: if the log refuses, nothing is lifted.
            self.actions.append_now(&entry.lifting(by)?).map_err(|e| RecordError::Store(e.to_string()))?;
            entry.lifted = Some(Hidden { by: who, at_ms });
            Ok(limit)
        })
    }
}

/// The [`Store`] contract, for the e2e suite to run on memory and on Postgres. It expects an empty
/// store whose clock is `clock`.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{
        COOLDOWN_MS, Entry, HIDE, Invalid, Kind, LIFT, LIMIT_MS, Level, MAX_LIST, MAX_REPORTS, MAX_REPORTS_IN_TENANT, MAX_VOUCHES,
        MAX_VOUCHES_IN_TENANT, Name, Principal, Project, RecordError, Refused, Statement, Store, Strictness, UNHIDE, target,
    };
    use crate::action;
    use crate::trust;
    use mek_core::clock::{Clock, Fake};
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn name(text: &str) -> Name {
        Name::new(text).expect("a name")
    }

    fn who(text: &str) -> Principal {
        Principal::person(name(text))
    }

    fn project(text: &str) -> Project {
        Project::parse(text).expect("a project")
    }

    /// Puts `who` at level `to` in tenant `acme`, whose owner `olive` is founded on first use: a step at a
    /// time up, in one down. The levels the store judges by are the trust store's, as the server has them.
    pub async fn level(trust: &dyn trust::Store, who: &str, to: Level) {
        let acme = name("acme");
        let olive = Principal::person(name("olive"));
        let _ = trust.found(&trust::conformance::account(&acme), &trust::conformance::account(&name("olive"))).await;
        let now = trust.level(&acme, &name(who)).await.expect("level");
        let steps: Vec<Level> = if to > now { Level::ALL.iter().copied().filter(|l| *l > now && *l <= to).collect() } else { vec![to] };
        for step in steps.into_iter().filter(|step| *step != now) {
            trust.change(&acme, &olive, &name(who), step).await.expect("a step");
        }
    }

    fn ms(clock: &Fake) -> u64 {
        u64::try_from(clock.unix().as_millis()).expect("ms")
    }

    fn ids(entries: &[Entry]) -> Vec<u64> {
        entries.iter().map(|e| e.id).collect()
    }

    fn refused(r: Result<Entry, RecordError>) -> Refused {
        match r {
            Err(RecordError::Refused(r)) => r,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// Statements are recorded with the store's time, one standing per author and person in a project,
    /// retracted only by their author, and read back per project and person, newest first.
    pub async fn run(store: &dyn Store, clock: &Fake, actions: &dyn action::Store, trust: &dyn trust::Store) {
        let widgets = project("Acme/Widgets");
        let gadgets = project("acme/gadgets");
        let (alice, bob, carol) = (who("alice"), who("bob"), who("carol"));
        let bob_name = name("bob");
        for person in ["alice", "carol"] {
            level(trust, person, Level::Vetted).await;
        }

        assert_eq!(store.about(&widgets, &bob_name, MAX_LIST, false, None).await.expect("about"), Vec::<Entry>::new());

        let vouch = Statement::vouch(widgets.clone(), &alice, &name("Bob"), Some("  Reviewed ten of their changes.\r\n ")).expect("ok");
        let first = store.record(&vouch).await.expect("recorded");
        assert_eq!((first.at_ms, first.retracted_at_ms, first.statement.kind()), (ms(clock), None, Kind::Vouch));
        assert_eq!((first.statement.author().as_str(), first.statement.subject().as_str()), ("alice", "bob"));
        assert_eq!(first.statement.reason(), Some("Reviewed ten of their changes."));
        assert_eq!(first.statement.project().to_string(), "acme/widgets");

        // One standing statement per author and person: a second vouch, or a report, is refused.
        assert_eq!(refused(store.record(&vouch).await), Refused::Standing(first.id));
        let as_upper = Statement::vouch(widgets.clone(), &who("ALICE"), &bob_name, None).expect("ok");
        assert_eq!(refused(store.record(&as_upper).await), Refused::Standing(first.id));
        let report = Statement::report(widgets.clone(), &alice, &bob_name, "spam").expect("ok");
        assert_eq!(refused(store.record(&report).await), Refused::Standing(first.id));

        clock.advance(Duration::from_millis(5));
        let carol_reports = Statement::report(widgets.clone(), &carol, &bob_name, "Opened 40 empty issues.").expect("ok");
        let second = store.record(&carol_reports).await.expect("recorded");
        assert!(second.id > first.id, "ids increase: {} then {}", first.id, second.id);
        assert_eq!(second.at_ms, ms(clock));
        // Another project, another person: their own.
        let elsewhere = store.record(&Statement::vouch(gadgets.clone(), &alice, &bob_name, None).expect("ok")).await.expect("recorded");
        let other = store.record(&Statement::vouch(widgets.clone(), &alice, &name("carol"), None).expect("ok")).await.expect("recorded");

        assert_eq!(ids(&store.about(&widgets, &bob_name, MAX_LIST, false, None).await.expect("about")), vec![second.id, first.id]);
        assert_eq!(ids(&store.about(&widgets, &name("BOB"), MAX_LIST, false, None).await.expect("about")), vec![second.id, first.id]);
        assert_eq!(ids(&store.about(&gadgets, &bob_name, MAX_LIST, false, None).await.expect("about")), vec![elsewhere.id]);
        assert_eq!(ids(&store.about(&widgets, &name("carol"), MAX_LIST, false, None).await.expect("about")), vec![other.id]);
        assert_eq!(store.about(&widgets, &bob_name, 1, false, None).await.expect("about"), vec![second.clone()]);
        assert_eq!(store.about(&widgets, &name("alice"), MAX_LIST, false, None).await.expect("about"), Vec::<Entry>::new());

        // Only the author retracts, in the statement's own project, and only once.
        let agent = Principal::agent(name("waaagh"), name("alice"), name("g1"));
        assert_eq!(refused(store.retract(&widgets, first.id, &carol).await), Refused::NotAuthor);
        assert_eq!(refused(store.retract(&widgets, first.id, &agent).await), Refused::Invalid(Invalid::Agent));
        assert_eq!(refused(store.retract(&gadgets, first.id, &alice).await), Refused::Unknown(first.id));
        assert_eq!(refused(store.retract(&widgets, 1_000_000, &alice).await), Refused::Unknown(1_000_000));
        clock.advance(Duration::from_millis(7));
        let retracted = store.retract(&widgets, first.id, &who("Alice")).await.expect("retracted");
        assert_eq!((retracted.id, retracted.at_ms, retracted.retracted_at_ms), (first.id, first.at_ms, Some(ms(clock))));
        assert_eq!(retracted.statement, first.statement);
        assert_eq!(refused(store.retract(&widgets, first.id, &alice).await), Refused::Retracted(first.id));

        // Retracted, it stays where maintainers see it, and its author may say something new.
        let third = store.record(&report).await.expect("recorded");
        let about = store.about(&widgets, &bob_name, MAX_LIST, false, None).await.expect("about");
        assert_eq!(ids(&about), vec![third.id, second.id, first.id]);
        assert_eq!(about[2], retracted);
        assert_eq!((about[0].statement.kind(), about[0].statement.reason()), (Kind::Report, Some("spam")));

        // The limit is capped.
        let many = project("acme/many");
        for i in 0..=MAX_LIST {
            let by = who(&format!("u{i}"));
            level(trust, &format!("u{i}"), Level::Vetted).await;
            store.record(&Statement::vouch(many.clone(), &by, &bob_name, None).expect("ok")).await.expect("recorded");
        }
        let capped = store.about(&many, &bob_name, usize::MAX, false, None).await.expect("about");
        assert_eq!(capped.len(), MAX_LIST + 1, "a page and one more, to tell that there is another");
        assert_eq!(capped[0].statement.author().as_str(), format!("u{MAX_LIST}"));
        // A cursor past every id, even past what a database holds, is every id there is.
        let all = store.about(&many, &bob_name, MAX_LIST, false, None).await.expect("about");
        assert_eq!(store.about(&many, &bob_name, MAX_LIST, false, Some(u64::MAX)).await.expect("about"), all);
        assert_eq!(store.queue(&many, MAX_LIST, Some(u64::MAX)).await.expect("queue"), Vec::<Entry>::new());
        // A page is the ids below the last one before it.
        let first_page = store.about(&many, &bob_name, MAX_LIST, false, None).await.expect("about");
        let next = store.about(&many, &bob_name, MAX_LIST, false, first_page.last().map(|e| e.id)).await.expect("about");
        assert_eq!((first_page.len(), ids(&next)), (MAX_LIST, vec![capped[MAX_LIST].id]));

        checks_again(store, &bob).await;
        hiding_a_report(store, clock, actions, trust).await;
        queued_reports(store, trust).await;
        judged_when_recorded(store, trust).await;
        reports_are_bounded(store, trust).await;
        vouches_are_bounded(store, trust).await;
        limits(store, clock, actions, trust).await;
        limit_table(store, clock, trust).await;
        limits_after_a_transfer(store, trust).await;
    }

    /// A person at maintainer or above is never limited, also one who got there after the report: a new owner
    /// by a transfer, and the old owner who stays a maintainer. In a tenant of its own, whose owner moves.
    pub async fn limits_after_a_transfer(store: &dyn Store, trust: &dyn trust::Store) {
        let (tenant, p) = (name("moving"), project("moving/widgets"));
        let (ona, nia) = (who("ona"), name("nia"));
        trust.found(&trust::conformance::account(&tenant), &trust::conformance::account(&name("ona"))).await.expect("found");
        for person in ["nia", "ray", "sol"] {
            trust.change(&tenant, &ona, &name(person), Level::Vetted).await.expect("vetted");
        }
        let report = async |by: &str, about: &str| {
            store.record(&Statement::report(p.clone(), &who(by), &name(about), "rude").expect("ok")).await.expect("recorded")
        };
        let limited = async |about: &str| store.limit_of(&tenant, &name(about)).await.expect("limit").is_some();
        report("ray", "nia").await;
        assert!(limited("nia").await);
        for level in [Level::Contributor, Level::Collaborator, Level::Maintainer] {
            trust.change(&tenant, &ona, &nia, level).await.expect("a step");
        }
        assert!(!limited("nia").await, "a maintainer");
        trust.start_transfer(&tenant, &ona, &nia).await.expect("started");
        trust.accept_transfer(&tenant, &who("nia")).await.expect("accepted");
        assert_eq!(trust.level(&tenant, &nia).await.expect("level"), Level::Owner);
        assert!(!limited("nia").await, "the new owner");
        for (by, about) in [("nia", "ona"), ("sol", "nia")] {
            let made = report(by, about).await;
            assert_eq!(made.statement.limit, None, "{about}");
            assert!(!limited(about).await, "{about}");
        }
    }

    /// Decided on mek#482: a report by someone who counts as vouched is in what maintainers read about the
    /// person; every other one, an agent's included, is queued: stored whole, left out of that read, in
    /// the queue only, never hidden by hand, retracted by its author like any. Decided when it is made.
    pub async fn queued_reports(store: &dyn Store, trust: &dyn trust::Store) {
        let p = project("acme/queue");
        let (sam, vic, olive) = (who("sam"), who("vic"), who("olive"));
        level(trust, "vic", Level::Vetted).await;
        let bob_name = name("bob");
        let agent = Principal::agent(name("waaagh"), name("olive"), name("g1"));
        // A stranger's report and an agent's, whatever its person's level, are queued; a vetted person's isn't.
        let strangers =
            store.record(&Statement::report(p.clone(), &sam, &bob_name, "Opened 40 empty issues.").expect("ok")).await.expect("recorded");
        let vouched = store.record(&Statement::report(p.clone(), &vic, &bob_name, "Spam.").expect("ok")).await.expect("recorded");
        let bots = store.record(&Statement::report(p.clone(), &agent, &bob_name, "It looked odd.").expect("ok")).await.expect("recorded");
        assert_eq!((strangers.statement.queued(), vouched.statement.queued(), bots.statement.queued()), (true, false, true));
        assert_eq!(bots.statement.author().as_str(), "waaagh@olive");
        // Whole, and only where it belongs: the usual read has the one, the queue the others, newest first.
        assert_eq!(ids(&store.about(&p, &bob_name, MAX_LIST, false, None).await.expect("about")), vec![vouched.id]);
        assert_eq!(ids(&store.about(&p, &bob_name, MAX_LIST, true, None).await.expect("about")), vec![vouched.id]);
        let queue = store.queue(&p, MAX_LIST, None).await.expect("queue");
        assert_eq!(ids(&queue), vec![bots.id, strangers.id]);
        assert_eq!(queue[1], strangers);
        assert_eq!(queue[1].statement.reason(), Some("Opened 40 empty issues."));
        assert_eq!(store.queue(&project("acme/elsewhere"), MAX_LIST, None).await.expect("queue"), Vec::<Entry>::new());
        // One standing statement per author and person holds in the queue too.
        let again = Statement::report(p.clone(), &sam, &bob_name, "More.").expect("ok");
        assert_eq!(refused(store.record(&again).await), Refused::Standing(strangers.id));
        // Nobody hides a queued report by hand; nobody but its author retracts it, and an agent never.
        assert_eq!(refused(store.hide(&p, strangers.id, &olive, true).await), Refused::Queued(strangers.id));
        assert_eq!(refused(store.retract(&p, bots.id, &agent).await), Refused::Invalid(Invalid::Agent));
        assert_eq!(refused(store.retract(&p, bots.id, &olive).await), Refused::NotAuthor);
        let retracted = store.retract(&p, strangers.id, &sam).await.expect("retracted");
        assert!(retracted.statement.queued() && retracted.retracted_at_ms.is_some());
        assert_eq!(ids(&store.queue(&p, 1, None).await.expect("queue")), vec![bots.id], "the limit holds");
        assert_eq!(store.queue(&p, MAX_LIST, None).await.expect("queue")[1], retracted, "retracted, it stays in the queue");
        // Decided when it is made: a stranger who is vetted later has their queued report as it was; a
        // new report is judged on the level then.
        level(trust, "sam", Level::Vetted).await;
        let later = store.record(&Statement::report(p.clone(), &sam, &bob_name, "Again.").expect("ok")).await.expect("recorded");
        assert!(!later.statement.queued());
        assert_eq!(ids(&store.about(&p, &bob_name, MAX_LIST, false, None).await.expect("about")), vec![later.id, vouched.id]);
        assert_eq!(ids(&store.queue(&p, MAX_LIST, None).await.expect("queue")), vec![bots.id, strangers.id]);
        // A statement built by hand: a queued vouch, an agent's report not queued, an agent's of its person.
        let report = Statement::report(p.clone(), &agent, &name("carol"), "x").expect("ok");
        let unqueued = Statement { queued: false, ..report.clone() };
        assert_eq!(refused(store.record(&unqueued).await), Refused::Invalid(Invalid::Agent));
        let vouch = Statement::vouch(p.clone(), &vic, &name("carol"), None).expect("ok");
        assert_eq!(refused(store.record(&Statement { queued: true, ..vouch }).await), Refused::Invalid(Invalid::Agent));
        let own = Statement { subject: name("olive"), ..report };
        assert_eq!(refused(store.record(&own).await), Refused::Invalid(Invalid::OwnPerson));
    }

    /// What counts is the author's level when the store records, not when the statement was made or the
    /// request was read: someone lowered in between vouches no more and their report is queued; and a
    /// person hides a report only while a maintainer then.
    pub async fn judged_when_recorded(store: &dyn Store, trust: &dyn trust::Store) {
        let p = project("acme/judged");
        let (drew, bob_name) = (who("drew"), name("bob"));
        level(trust, "drew", Level::Collaborator).await;
        // Built while drew was a collaborator, recorded after they were lowered to a stranger.
        let vouch = Statement::vouch(p.clone(), &drew, &bob_name, Some("good")).expect("ok");
        let report = Statement::report(p.clone(), &drew, &name("cy"), "spam").expect("ok");
        level(trust, "drew", Level::Stranger).await;
        assert_eq!(refused(store.record(&vouch).await), Refused::Invalid(Invalid::NotVetted));
        let recorded = store.record(&report).await.expect("recorded");
        assert!(recorded.statement.queued(), "judged on the level now, not the one when it was built");
        // Raised again, the same statements stand as they were judged.
        level(trust, "drew", Level::Vetted).await;
        assert!(store.queue(&p, MAX_LIST, None).await.expect("queue").iter().any(|e| e.id == recorded.id));
        assert!(!store.record(&vouch).await.expect("a vetted author vouches").statement.queued());
        // Hiding: a maintainer then, not before.
        level(trust, "bea", Level::Vetted).await;
        let reported = store.record(&Statement::report(p.clone(), &who("bea"), &name("cy"), "rude").expect("ok")).await.expect("recorded");
        assert!(!reported.statement.queued());
        for (hider, to) in [("eli", Level::Collaborator), ("fay", Level::Maintainer)] {
            level(trust, hider, to).await;
        }
        assert_eq!(refused(store.hide(&p, reported.id, &who("eli"), true).await), Refused::NotMaintainer);
        store.hide(&p, reported.id, &who("fay"), true).await.expect("a maintainer hides");
        level(trust, "fay", Level::Contributor).await;
        assert_eq!(refused(store.hide(&p, reported.id, &who("fay"), false).await), Refused::NotMaintainer);
    }

    /// An author has at most [`MAX_REPORTS`] reports in a project, queued or not, retracted or not, and the
    /// refusal is the same for both, so it says nothing of the queue. Another project and another author are
    /// their own. Vouches are not reports.
    pub async fn reports_are_bounded(store: &dyn Store, trust: &dyn trust::Store) {
        let p = project("acme/bounded");
        let (sam, vic) = (who("sam"), who("vic"));
        level(trust, "vic", Level::Vetted).await;
        level(trust, "sam", Level::Stranger).await;
        let report = |by: &Principal, about: String| Statement::report(p.clone(), by, &name(&about), "why").expect("ok");
        for i in 0..MAX_REPORTS.saturating_sub(1) {
            store.record(&report(&sam, format!("p{i}"))).await.expect("recorded");
            store.record(&report(&vic, format!("p{i}"))).await.expect("recorded");
        }
        // The last one passes, for a stranger and a vouched author alike; the next is refused. (Six at once
        // at the limit: e2e `reports_at_the_limit_at_once_on_test_backend`.)
        store.record(&report(&sam, "q0".into())).await.expect("the last one");
        store.record(&report(&vic, "q0".into())).await.expect("the last one");
        for by in [&sam, &vic] {
            assert_eq!(refused(store.record(&report(by, "q1".into())).await), Refused::TooManyReports);
        }
        // At the limit, reporting someone a standing report of yours is about is Standing, on every store.
        for by in [&sam, &vic] {
            let standing = store.about(&p, &name("p0"), MAX_LIST, true, None).await.expect("about");
            let mine = if by == &sam { store.queue(&p, MAX_LIST, None).await.expect("queue") } else { standing };
            let first = mine.iter().find(|e| {
                e.statement.subject().as_str() == "p0" && e.statement.author().as_str() == if by == &sam { "sam" } else { "vic" }
            });
            let id = first.expect("their report about p0").id;
            assert_eq!(refused(store.record(&report(by, "p0".into())).await), Refused::Standing(id));
        }
        // Retracting frees nothing: the report is stored still. Another subject is refused all the same.
        let queued = store.queue(&p, MAX_LIST, None).await.expect("queue");
        let mine = queued.iter().find(|e| e.statement.author().as_str() == "sam" && e.statement.subject().as_str() == "p0").expect("sam's");
        store.retract(&p, mine.id, &sam).await.expect("retracted");
        assert_eq!(refused(store.record(&report(&sam, "q3".into())).await), Refused::TooManyReports);
        assert_eq!(refused(store.record(&report(&vic, "q3".into())).await), Refused::TooManyReports);
        // Their own, in another project, and a vouch, and another author, still go.
        store.record(&Statement::report(project("acme/other"), &sam, &name("q3"), "why").expect("ok")).await.expect("recorded");
        store.record(&Statement::vouch(p.clone(), &vic, &name("q3"), None).expect("ok")).await.expect("a vouch is not a report");
        store.record(&report(&who("zed"), "q3".into())).await.expect("another author");
        // Made-up repositories don't get round it: the tenant has a limit of its own for one author.
        let kai = who("kai");
        let per_tenant = MAX_REPORTS_IN_TENANT / MAX_REPORTS;
        for repository in 0..per_tenant {
            let made_up = project(&format!("acme/made-up-{repository}"));
            for i in 0..MAX_REPORTS {
                store
                    .record(&Statement::report(made_up.clone(), &kai, &name(&format!("t{i}")), "why").expect("ok"))
                    .await
                    .expect("recorded");
            }
        }
        let over = Statement::report(project("acme/made-up-last"), &kai, &name("t0"), "why").expect("ok");
        assert_eq!(refused(store.record(&over).await), Refused::TooManyReports);
        let elsewhere = Statement::report(project("beta/widgets"), &kai, &name("t0"), "why").expect("ok");
        store.record(&elsewhere).await.expect("another tenant is another count");
    }

    /// An author has at most [`MAX_VOUCHES`] vouches standing in a project, where a retraction makes room, and
    /// [`MAX_VOUCHES_IN_TENANT`] in a tenant, where it doesn't: what is retracted is stored still. Their reports
    /// are counted apart, and so are another author and, for the standing ones, another project.
    pub async fn vouches_are_bounded(store: &dyn Store, trust: &dyn trust::Store) {
        let p = project("acme/vouched-0");
        let (val, kim) = (who("val"), who("kim"));
        level(trust, "val", Level::Vetted).await;
        level(trust, "kim", Level::Vetted).await;
        let vouch = |p: &Project, by: &Principal, about: String| Statement::vouch(p.clone(), by, &name(&about), None).expect("ok");
        let first = store.record(&vouch(&p, &val, "p0".into())).await.expect("recorded");
        for i in 1..MAX_VOUCHES {
            store.record(&vouch(&p, &val, format!("p{i}"))).await.expect("recorded");
        }
        assert_eq!(refused(store.record(&vouch(&p, &val, "q0".into())).await), Refused::TooManyVouches);
        // Someone they vouch for already is Standing, before the limit is looked at.
        assert_eq!(refused(store.record(&vouch(&p, &val, "p0".into())).await), Refused::Standing(first.id));
        store.record(&Statement::report(p.clone(), &val, &name("q0"), "why").expect("ok")).await.expect("a report is not a vouch");
        store.record(&vouch(&p, &kim, "q0".into())).await.expect("another author");
        // One retracted is room for one.
        store.retract(&p, first.id, &val).await.expect("retracted");
        store.record(&vouch(&p, &val, "q1".into())).await.expect("room again");
        assert_eq!(refused(store.record(&vouch(&p, &val, "q2".into())).await), Refused::TooManyVouches);

        // The tenant's limit counts the retracted one too.
        let mut made = MAX_VOUCHES.saturating_add(1);
        let mut last = None;
        for repository in 1..=MAX_VOUCHES_IN_TENANT / MAX_VOUCHES {
            let other = project(&format!("acme/vouched-{repository}"));
            for i in 0..MAX_VOUCHES.min(MAX_VOUCHES_IN_TENANT.saturating_sub(made)) {
                last = Some((other.clone(), store.record(&vouch(&other, &val, format!("t{i}"))).await.expect("recorded").id));
                made = made.saturating_add(1);
            }
        }
        assert_eq!(made, MAX_VOUCHES_IN_TENANT);
        let (other, id) = last.expect("some in other projects");
        let fresh = vouch(&project("acme/vouched-last"), &val, "t0".into());
        assert_eq!(refused(store.record(&fresh).await), Refused::TooManyVouches);
        store.retract(&other, id, &val).await.expect("retracted");
        assert_eq!(refused(store.record(&fresh).await), Refused::TooManyVouches, "a retraction frees no place in the tenant");
        store.record(&vouch(&project("acme/vouched-last"), &kim, "t0".into())).await.expect("another author");
    }

    /// Decided 2026-12-20 (issue #76): a maintainer may hide a report, which is logged, and a report is
    /// never deleted. The report stays whole, with who hid it; only a person hides it, never one about
    /// themselves, never a vouch; and it is shown again the same way. (That the one hiding is a
    /// maintainer the store decides, on the level it reads then: `judged_when_recorded`.)
    pub async fn hiding_a_report(store: &dyn Store, clock: &Fake, actions: &dyn action::Store, trust: &dyn trust::Store) {
        let p = project("acme/hide");
        for (person, to) in [("alice", Level::Vetted), ("max", Level::Maintainer), ("mia", Level::Maintainer)] {
            level(trust, person, to).await;
        }
        let (alice, bob, max) = (who("alice"), who("bob"), who("max"));
        let (bob_name, carol_name) = (name("bob"), name("carol"));
        let report =
            store.record(&Statement::report(p.clone(), &alice, &bob_name, "Opened 40 empty issues.").expect("ok")).await.expect("recorded");
        let vouch = store.record(&Statement::vouch(p.clone(), &alice, &carol_name, Some("good")).expect("ok")).await.expect("recorded");
        assert_eq!(report.hidden, None);

        // Not an agent, not a vouch, not the one it is about, nothing unknown, nothing from another project.
        let bot = Principal::agent(name("waaagh"), name("max"), name("g1"));
        assert_eq!(refused(store.hide(&p, report.id, &bot, true).await), Refused::Invalid(Invalid::Agent));
        assert_eq!(refused(store.hide(&p, vouch.id, &max, true).await), Refused::NotAReport(vouch.id));
        assert_eq!(refused(store.hide(&p, report.id, &bob, true).await), Refused::AboutYou);
        assert_eq!(refused(store.hide(&p, report.id, &who("BOB"), true).await), Refused::AboutYou);
        assert_eq!(refused(store.hide(&p, 1_000_000, &max, true).await), Refused::Unknown(1_000_000));
        assert_eq!(refused(store.hide(&project("acme/other"), report.id, &max, true).await), Refused::Unknown(report.id));
        assert_eq!(refused(store.hide(&p, report.id, &max, false).await), Refused::NotHidden(report.id));
        assert!(actions.log(&target(&p, report.id), action::MAX_LOG).await.expect("log").is_empty(), "refusals leave no entry");

        // Hidden, it stays: whole, with who hid it and when, and in the log by the same person.
        clock.advance(Duration::from_millis(9));
        let hidden = store.hide(&p, report.id, &who("Max"), true).await.expect("hidden");
        let by_max = hidden.hidden.clone().expect("hidden");
        assert_eq!((by_max.by.as_str(), by_max.at_ms), ("max", ms(clock)));
        assert_eq!(hidden.statement, report.statement, "the report is whole");
        assert_eq!(refused(store.hide(&p, report.id, &max, true).await), Refused::AlreadyHidden(report.id));
        let log = actions.log(&target(&p, report.id), action::MAX_LOG).await.expect("log");
        assert_eq!(log.len(), 1);
        assert_eq!((log[0].action.what.as_str(), &log[0].action.principal), (HIDE, &max));
        // Left out of the usual read, there when asked for, as it was.
        let shown = store.about(&p, &bob_name, MAX_LIST, false, None).await.expect("about");
        assert_eq!(shown, Vec::<Entry>::new());
        assert_eq!(store.about(&p, &bob_name, MAX_LIST, true, None).await.expect("about"), vec![hidden.clone()]);
        assert_eq!(
            ids(&store.about(&p, &carol_name, MAX_LIST, false, None).await.expect("about")),
            vec![vouch.id],
            "a vouch is never hidden"
        );

        // Its author may still retract it; it stays hidden, and stays.
        let retracted = store.retract(&p, report.id, &alice).await.expect("retracted");
        assert!(retracted.hidden.is_some() && retracted.retracted_at_ms.is_some());

        // Shown again by someone else, logged, and the one it is about still can't.
        assert_eq!(refused(store.hide(&p, report.id, &bob, false).await), Refused::AboutYou);
        let shown_again = store.hide(&p, report.id, &who("mia"), false).await.expect("shown");
        assert_eq!(shown_again.hidden, None);
        assert_eq!(refused(store.hide(&p, report.id, &max, false).await), Refused::NotHidden(report.id));
        let log = actions.log(&target(&p, report.id), action::MAX_LOG).await.expect("log");
        assert_eq!(log.iter().map(|e| e.action.what.as_str()).collect::<Vec<_>>(), vec![UNHIDE, HIDE]);
        assert_eq!(ids(&store.about(&p, &bob_name, MAX_LIST, false, None).await.expect("about")), vec![report.id]);
    }

    /// Decided on mek#482 (answer 6): a report by someone who counts as vouched limits the reported person
    /// for 24 hours by the store's clock, always; a second report doesn't extend it; a maintainer lifts it;
    /// it ends when its report is retracted or hidden or its author is lowered; it never applies to a
    /// maintainer. And our own choices: no new limit within a day of the last one's end or lift, and the
    /// default strictness is a stranger's.
    #[expect(clippy::too_many_lines, reason = "one story, told in order")]
    pub async fn limits(store: &dyn Store, clock: &Fake, actions: &dyn action::Store, trust: &dyn trust::Store) {
        let p = project("acme/limits");
        let (acme, hour) = (name("acme"), Duration::from_secs(3600));
        let ends = |at_ms: u64| at_ms.saturating_add(LIMIT_MS);
        for (person, to) in
            [("lia", Level::Vetted), ("lou", Level::Vetted), ("lyn", Level::Vetted), ("lex", Level::Vetted), ("tia", Level::Vetted)]
        {
            level(trust, person, to).await;
        }
        level(trust, "nat", Level::Maintainer).await;
        let (lia, lou, lyn, lex, tia, nat) = (who("lia"), who("lou"), who("lyn"), who("lex"), who("tia"), who("nat"));
        let tia_name = name("tia");
        let limit_of = async |person: &Name| store.limit_of(&acme, person).await.expect("limit");
        let report =
            async |by: &Principal, about: &str| store.record(&Statement::report(p.clone(), by, &name(about), "rude").expect("ok")).await;
        assert_eq!(limit_of(&tia_name).await, None);

        // A report by a vetted person limits for 24 hours from the report; one by a stranger doesn't (it is queued).
        let first = report(&lia, "tia").await.expect("recorded");
        assert_eq!(first.statement.limit, Some(Strictness::Stranger), "the default strictness is a stranger's");
        let until = ends(first.at_ms);
        let running = limit_of(&tia_name).await.expect("limited");
        assert_eq!((running.report, running.until_ms, running.strictness), (first.id, until, Strictness::Stranger));
        assert_eq!(running.reporter.as_str(), "lia");
        assert_eq!(limit_of(&name("zed")).await, None, "nobody else");
        let stranger = report(&who("uma"), "zed").await.expect("recorded");
        assert!(stranger.statement.queued() && stranger.statement.limit.is_none());
        assert_eq!(limit_of(&name("zed")).await, None, "a queued report has no effect by itself");
        // An agent's report never does either.
        let agent = Principal::agent(name("waaagh"), name("lia"), name("g1"));
        assert_eq!(report(&agent, "zed").await.expect("recorded").statement.limit, None);

        // What a stranger has, for the limited person: no vouching, and their report is queued, whatever
        // their level, and puts no limit on anyone.
        assert_eq!(
            refused(store.record(&Statement::vouch(p.clone(), &tia, &name("zed"), None).expect("ok")).await),
            Refused::Limited(until)
        );
        let theirs = report(&tia, "zed").await.expect("recorded");
        assert!(theirs.statement.queued() && theirs.statement.limit.is_none());
        assert_eq!(limit_of(&name("zed")).await, None);
        // Their agent is limited with them.
        let tias_agent = Principal::agent(name("waaagh"), name("tia"), name("g1"));
        assert_eq!(report(&tias_agent, "zed2").await.expect("recorded").statement.limit, None);
        // Still a retraction is theirs.
        store.retract(&p, theirs.id, &tia).await.expect("a limited person retracts");

        // A second report, by someone else or in another project of the tenant, extends nothing.
        clock.advance(hour);
        let second = report(&lou, "tia").await.expect("recorded");
        assert_eq!(second.statement.limit, Some(Strictness::Stranger), "it may carry one, if the first stops");
        store.record(&Statement::report(project("acme/gadgets"), &lyn, &tia_name, "rude").expect("ok")).await.expect("recorded");
        assert_eq!(limit_of(&tia_name).await.map(|l| (l.report, l.until_ms)), Some((first.id, until)));
        // Another tenant's people are strangers there: no limit.
        let other =
            store.record(&Statement::report(project("other/limits"), &lia, &tia_name, "rude").expect("ok")).await.expect("recorded");
        assert_eq!(other.statement.limit, None);
        assert_eq!(store.limit_of(&name("other"), &tia_name).await.expect("limit"), None);

        // It ends by the clock, at the millisecond, with nothing stored changing.
        let to_end = Duration::from_millis(until.saturating_sub(ms(clock)));
        clock.advance(to_end.saturating_sub(Duration::from_millis(1)));
        assert!(limit_of(&tia_name).await.is_some(), "a millisecond before the end");
        clock.advance(Duration::from_millis(1));
        assert_eq!(limit_of(&tia_name).await, None, "after 24 hours");
        assert!(store.record(&Statement::vouch(p.clone(), &tia, &name("zed"), None).expect("ok")).await.is_ok(), "no longer limited");
        store.retract(&p, second.id, &lou).await.expect("retracted");

        // No new limit within a day of the end, by anyone; then one again.
        report(&lex, "tia").await.expect("recorded");
        assert_eq!(limit_of(&tia_name).await, None, "cooling down");
        store.retract(&p, store.about(&p, &tia_name, MAX_LIST, false, None).await.expect("about")[0].id, &lex).await.expect("retracted");
        clock.advance(Duration::from_millis(COOLDOWN_MS));
        let again = report(&lex, "tia").await.expect("recorded");
        assert_eq!(again.statement.limit, Some(Strictness::Stranger));
        assert_eq!(limit_of(&tia_name).await.map(|l| l.until_ms), Some(ends(again.at_ms)));

        // A maintainer lifts it: only a maintainer, never for themselves, never an agent; logged; the report stays.
        assert_eq!(refused_lift(store.lift(&acme, &tia_name, &lia).await), Refused::NotMaintainer);
        assert_eq!(refused_lift(store.lift(&acme, &name("nat"), &nat).await), Refused::OwnLimit);
        let bot = Principal::agent(name("waaagh"), name("nat"), name("g1"));
        assert_eq!(refused_lift(store.lift(&acme, &tia_name, &bot).await), Refused::Invalid(Invalid::Agent));
        assert_eq!(refused_lift(store.lift(&acme, &name("zed"), &nat).await), Refused::NotLimited);
        clock.advance(hour);
        let lifted = store.lift(&acme, &tia_name, &who("Nat")).await.expect("lifted");
        assert_eq!(lifted.report, again.id);
        assert_eq!(limit_of(&tia_name).await, None);
        let stored = store.about(&p, &tia_name, MAX_LIST, false, None).await.expect("about");
        let stored = stored.iter().find(|e| e.id == again.id).expect("the report stays");
        assert_eq!(stored.lifted.as_ref().map(|l| (l.by.as_str(), l.at_ms)), Some(("nat", ms(clock))));
        assert_eq!(stored.statement, again.statement, "the report is whole");
        let log = actions.log(&target(&p, again.id), action::MAX_LOG).await.expect("log");
        assert_eq!((log.len(), log[0].action.what.as_str(), &log[0].action.principal), (1, LIFT, &nat));
        assert_eq!(refused_lift(store.lift(&acme, &tia_name, &nat).await), Refused::NotLimited, "once");
        // Lifted, no report restarts it within a day of the lift; after that one may.
        report(&lyn, "tia").await.expect("recorded");
        assert_eq!(limit_of(&tia_name).await, None);
        clock.advance(Duration::from_millis(COOLDOWN_MS));
        let later = report(&who("lev"), "tia").await.expect("recorded");
        assert_eq!(later.statement.limit, None, "lev is a stranger");
        level(trust, "lev", Level::Vetted).await;
        store.retract(&p, later.id, &who("lev")).await.expect("retracted");
        let later = report(&who("lev"), "tia").await.expect("recorded");
        assert_eq!(later.statement.limit, Some(Strictness::Stranger));

        // A retracted report ends its limit at once.
        assert!(limit_of(&tia_name).await.is_some());
        clock.advance(hour);
        store.retract(&p, later.id, &who("lev")).await.expect("retracted");
        assert_eq!(limit_of(&tia_name).await, None);

        // A reporter lowered below vetted during the day: it ends; vetted again within the day, it runs again.
        level(trust, "mo", Level::Vetted).await;
        let ira = name("ira");
        let by_mo = report(&who("mo"), "ira").await.expect("recorded");
        assert_eq!(limit_of(&ira).await.map(|l| l.report), Some(by_mo.id));
        level(trust, "mo", Level::Stranger).await;
        assert_eq!(limit_of(&ira).await, None, "its author no longer counts as vouched");
        level(trust, "mo", Level::Vetted).await;
        assert_eq!(limit_of(&ira).await.map(|l| l.until_ms), Some(ends(by_mo.at_ms)));

        // A report hidden during the day ends its limit, for good: shown again, it doesn't come back.
        let mia = who("nat");
        store.hide(&p, by_mo.id, &mia, true).await.expect("hidden");
        assert_eq!(limit_of(&ira).await, None);
        store.hide(&p, by_mo.id, &mia, false).await.expect("shown");
        assert_eq!(limit_of(&ira).await, None, "what a hide ended stays ended");

        // Never a maintainer or the owner: a report about one carries none, and one promoted meanwhile is none.
        for subject in ["nat", "olive"] {
            assert_eq!(report(&lia, subject).await.expect("recorded").statement.limit, None, "{subject}");
        }
        level(trust, "pia", Level::Vetted).await;
        let pia = report(&who("lou"), "pia").await.expect("recorded");
        assert_eq!(pia.statement.limit, Some(Strictness::Stranger));
        level(trust, "pia", Level::Maintainer).await;
        assert_eq!(limit_of(&name("pia")).await, None);

        // A stricter organization: the limited person says nothing at all until it ends, and still retracts.
        level(trust, "quin", Level::Vetted).await;
        let quin = who("quin");
        let strict = Statement::report(p.clone(), &who("lyn"), &name("quin"), "rude").expect("ok").limited_as(Strictness::Quiet);
        let strict = store.record(&strict).await.expect("recorded");
        assert_eq!(strict.statement.limit, Some(Strictness::Quiet));
        let quiet = Refused::Limited(ends(strict.at_ms));
        assert_eq!(refused(store.record(&Statement::report(p.clone(), &quin, &name("zed"), "why").expect("ok")).await), quiet);
        assert_eq!(refused(store.record(&Statement::vouch(p.clone(), &quin, &name("zed"), None).expect("ok")).await), quiet);
        let quins_agent = Principal::agent(name("waaagh"), name("quin"), name("g1"));
        assert_eq!(refused(store.record(&Statement::report(p.clone(), &quins_agent, &name("zed"), "why").expect("ok")).await), quiet);
        clock.advance(Duration::from_millis(LIMIT_MS));
        store.record(&Statement::report(p.clone(), &quin, &name("zed"), "why").expect("ok")).await.expect("limited no longer");
    }

    /// The table in docs/vouching.md ("Several reports"), a row at a time, each on its own person: what a
    /// report does to the limit, by who reported, retracted, was lifted, was lowered or was hidden. A limit
    /// ends by the clock, 24 hours after the report that carries it at the latest, and the person is limited
    /// 24 hours in 48 at most whatever is done to the reports (`limit_never_more_than_24_in_48` tries it).
    #[expect(clippy::too_many_lines, reason = "one row after another")]
    pub async fn limit_table(store: &dyn Store, clock: &Fake, trust: &dyn trust::Store) {
        let p = project("acme/table");
        let acme = name("acme");
        for who in ["ta", "tb", "tc", "td", "te"] {
            level(trust, who, Level::Vetted).await;
        }
        level(trust, "tnat", Level::Maintainer).await;
        let (ta, tb, tc, td, te, tnat) = (who("ta"), who("tb"), who("tc"), who("td"), who("te"), who("tnat"));
        let report = async |by: &Principal, about: &str| {
            store.record(&Statement::report(p.clone(), by, &name(about), "rude").expect("ok")).await.expect("recorded")
        };
        // Who carries the limit on `about` now, and until when.
        let carried = async |about: &str| {
            let limit = store.limit_of(&acme, &name(about)).await.expect("limit")?;
            Some((limit.report, limit.until_ms))
        };
        let (hour, day) = (Duration::from_hours(1), Duration::from_hours(24));
        let (ms1, day_ms) = (Duration::from_millis(1), LIMIT_MS);
        let ends = |e: &Entry| e.at_ms.saturating_add(day_ms);

        // Row 1: a limit that runs. Another report in its 24 hours is stored and moves nothing, and it ends by
        // the clock, to the millisecond.
        let r1 = report(&ta, "t1").await;
        clock.advance(hour);
        report(&tb, "t1").await;
        assert_eq!(carried("t1").await, Some((r1.id, ends(&r1))));
        clock.advance(day.saturating_sub(hour).saturating_sub(ms1));
        assert!(carried("t1").await.is_some());
        clock.advance(ms1);
        assert_eq!(carried("t1").await, None);

        // Row 2: it ran its 24 hours: no report limits anyone until 24 hours after its end; then the first does.
        report(&tc, "t1").await;
        assert_eq!(carried("t1").await, None);
        clock.advance(day.saturating_sub(ms1));
        report(&td, "t1").await;
        assert_eq!(carried("t1").await, None, "a millisecond early");
        clock.advance(ms1);
        let r2 = report(&te, "t1").await;
        assert_eq!(carried("t1").await, Some((r2.id, ends(&r2))));

        // Row 3: lifted by a maintainer: the reports that stand don't restart it, none carries one within 24
        // hours after the lift, and the one after that has what is left of the 24 hours in 48.
        let r3 = report(&ta, "t3").await;
        clock.advance(hour);
        let r3b = report(&tb, "t3").await;
        let lifted = store.lift(&acme, &name("t3"), &tnat).await.expect("lifted");
        assert_eq!(lifted.report, r3.id);
        assert_eq!(carried("t3").await, None);
        clock.advance(hour);
        report(&tc, "t3").await;
        assert_eq!(carried("t3").await, None, "within a day of the lift");
        clock.advance(day);
        let r3c = report(&td, "t3").await;
        let got = carried("t3").await.expect("limited again");
        assert_eq!(got.0, r3c.id);
        assert!(got.1 <= ends(&r3c) && got.1 > r3c.at_ms, "the time left of the 24 hours: {got:?}");
        assert_ne!(r3b.id, r3c.id);

        // Row 4: retracted by its author within the day: nothing carries from then, unless another stands. Reporting
        // again, or someone else reporting, has what is left of the 24 hours: never past 24 hours from the first.
        let r4 = report(&ta, "t4").await;
        clock.advance(hour);
        store.retract(&p, r4.id, &ta).await.expect("retracted");
        assert_eq!(carried("t4").await, None);
        let again = report(&ta, "t4").await;
        assert_eq!(carried("t4").await, Some((again.id, ends(&r4))), "retract and report again extends nothing");

        // Row 5, the friend: the friend reports first, a real report follows, the friend retracts: the real one carries
        // it to 24 hours after the friend's, not a moment longer.
        let r5 = report(&ta, "t5").await;
        clock.advance(hour);
        let r5b = report(&tb, "t5").await;
        assert_eq!(carried("t5").await.map(|c| c.0), Some(r5.id));
        clock.advance(hour);
        store.retract(&p, r5.id, &ta).await.expect("retracted");
        assert_eq!(carried("t5").await, Some((r5b.id, ends(&r5))));
        // And a friend who reports and retracts at once leaves the next report nearly all of its 24 hours.
        let friend = report(&tc, "t5b").await;
        store.retract(&p, friend.id, &tc).await.expect("retracted");
        clock.advance(Duration::from_secs(60));
        let real = report(&td, "t5b").await;
        assert_eq!(carried("t5b").await, Some((real.id, ends(&friend).saturating_add(60_000))), "all but a minute");

        // Row 6: retracted after its 24 hours: it ran them, as row 2.
        let r6 = report(&ta, "t6").await;
        clock.advance(day.saturating_add(hour));
        store.retract(&p, r6.id, &ta).await.expect("retracted");
        report(&tb, "t6").await;
        assert_eq!(carried("t6").await, None, "within a day of the end");

        // Row 7: its author is lowered below vetted: the limit ends, or the next report that stands carries it, to
        // 24 hours after the first. The lowered author's time still counts: a report made when only the lowered
        // one's 24 hours are left has none. Vetted again, the author's report stands again.
        let r7 = report(&ta, "t7").await;
        clock.advance(hour);
        level(trust, "ta", Level::Stranger).await;
        assert_eq!(carried("t7").await, None);
        clock.advance(hour);
        let r7b = report(&tb, "t7").await;
        assert_eq!(carried("t7").await, Some((r7b.id, ends(&r7))));
        level(trust, "ta", Level::Vetted).await;
        assert_eq!(carried("t7").await, Some((r7.id, ends(&r7))), "the earlier report that stands carries it");

        // Row 8: hidden by a maintainer within the day: it ends then, for good: shown again, it doesn't come back.
        let r8 = report(&ta, "t8").await;
        clock.advance(hour);
        store.hide(&p, r8.id, &tnat, true).await.expect("hidden");
        assert_eq!(carried("t8").await, None);
        clock.advance(hour);
        let r8b = report(&tb, "t8").await;
        assert_eq!(carried("t8").await.map(|c| c.0), Some(r8b.id));
        store.hide(&p, r8.id, &tnat, false).await.expect("shown");
        assert_eq!(carried("t8").await.map(|c| c.0), Some(r8b.id), "r8 stays ended");

        // Row 9: a lift is final for every report made before it, whatever happens to them after: a hidden one
        // shown again, a lowered author raised again.
        level(trust, "tc", Level::Vetted).await;
        let r9 = report(&ta, "t9").await;
        let r9b = report(&tb, "t9").await;
        let r9c = report(&tc, "t9").await;
        let r9d = report(&td, "t9").await;
        store.hide(&p, r9b.id, &tnat, true).await.expect("hidden");
        level(trust, "tc", Level::Stranger).await;
        level(trust, "td", Level::Stranger).await;
        clock.advance(hour);
        assert_eq!(store.lift(&acme, &name("t9"), &tnat).await.expect("lifted").report, r9.id);
        store.hide(&p, r9b.id, &tnat, false).await.expect("shown");
        level(trust, "tc", Level::Vetted).await;
        level(trust, "td", Level::Vetted).await;
        assert_eq!(carried("t9").await, None, "nothing made before a lift limits after it: {:?}", (r9b.id, r9c.id, r9d.id));
        clock.advance(day.saturating_mul(3));
        assert_eq!(carried("t9").await, None);
    }

    /// One step of a sequence of reports about one person, and of what is done to them.
    #[derive(Clone, Copy, Debug)]
    pub enum LimitOp {
        /// Vetted person `n` (0 to 4) reports the person.
        Report(u8),
        /// Person `n` retracts their latest report that stands.
        Retract(u8),
        /// A maintainer hides, or shows again, report number `n` (counting from the first).
        Hide(u8),
        Show(u8),
        /// Person `n` is lowered to a stranger, or raised to vetted.
        Lower(u8),
        Raise(u8),
        /// A maintainer lifts the limit, if one runs.
        Lift,
        /// Time passes, in milliseconds.
        Advance(u64),
    }

    /// A sequence of 40 steps from `seed`: the same on every run, weighted to the steps that matter (reports, then
    /// retractions, hides, lowerings and lifts, then waits from a minute to two days).
    pub fn limit_ops(seed: u64) -> Vec<LimitOp> {
        let mut x = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        let mut next = move |n: u64| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            x.checked_shr(33).unwrap_or(0).checked_rem(n).unwrap_or(0)
        };
        let waits: [u64; 9] = [1, 60, 3600, 6 * 3600, 12 * 3600, 23 * 3600, 24 * 3600, 30 * 3600, 47 * 3600];
        (0..40)
            .map(|_| {
                let who = u8::try_from(next(5)).unwrap_or(0);
                match next(22) {
                    0..=5 => LimitOp::Report(who),
                    6..=8 => LimitOp::Retract(who),
                    9 | 10 => LimitOp::Hide(who),
                    11 | 12 => LimitOp::Show(who),
                    13 | 14 => LimitOp::Lower(who),
                    15 | 16 => LimitOp::Raise(who),
                    17 | 18 => LimitOp::Lift,
                    _ => LimitOp::Advance(waits[usize::try_from(next(9)).unwrap_or(0)].saturating_mul(1000)),
                }
            })
            .collect()
    }

    /// Runs `ops` on one person (named from `case`, so that one store holds many runs) and checks, at every step
    /// and by the time that passed between steps, what the owner decided and what we added (docs/vouching.md):
    /// the person is limited at most 24 hours in any 48; a limit ends 24 hours after the report that carries it at
    /// the latest; and nothing made before a lift limits after it, nor does anything within 24 hours after it.
    pub async fn limit_run(store: &dyn Store, clock: &Fake, trust: &dyn trust::Store, case: &str, ops: &[LimitOp]) -> Result<(), String> {
        let p = project("acme/props");
        let (acme, victim) = (name("acme"), name(&format!("v{case}")));
        let authors: Vec<String> = (0..5).map(|i| format!("r{case}x{i}")).collect();
        for a in &authors {
            level(trust, a, Level::Vetted).await;
        }
        level(trust, "pm", Level::Maintainer).await;
        let maintainer = who("pm");
        // (id, author, retracted) of each report made; when each was made; the stretches limited; the times of lifts.
        let mut reports: Vec<(u64, usize, bool)> = Vec::new();
        let mut at: BTreeMap<u64, u64> = BTreeMap::new();
        let (mut limited, mut lifts): (Vec<(u64, u64)>, Vec<u64>) = (Vec::new(), Vec::new());
        let nth = |n: u8| usize::from(n);
        for (step, op) in ops.iter().enumerate() {
            match *op {
                LimitOp::Report(n) => {
                    let by = who(&authors[nth(n)]);
                    if let Ok(e) = store.record(&Statement::report(p.clone(), &by, &victim, "rude").expect("ok")).await {
                        at.insert(e.id, e.at_ms);
                        reports.push((e.id, nth(n), false));
                    }
                }
                LimitOp::Retract(n) => {
                    let mine = reports.iter_mut().rev().find(|(_, who, retracted)| *who == nth(n) && !*retracted);
                    if let Some((id, _, retracted)) = mine {
                        *retracted = store.retract(&p, *id, &who(&authors[nth(n)])).await.is_ok();
                    }
                }
                LimitOp::Hide(n) | LimitOp::Show(n) => {
                    if let Some((id, ..)) = reports.get(nth(n).checked_rem(reports.len()).unwrap_or(0)) {
                        let _ = store.hide(&p, *id, &maintainer, matches!(op, LimitOp::Hide(_))).await;
                    }
                }
                LimitOp::Lower(n) => level(trust, &authors[nth(n)], Level::Stranger).await,
                LimitOp::Raise(n) => level(trust, &authors[nth(n)], Level::Vetted).await,
                LimitOp::Lift => {
                    if store.lift(&acme, &victim, &maintainer).await.is_ok() {
                        lifts.push(ms(clock));
                    }
                }
                LimitOp::Advance(_) => {}
            }
            let now = ms(clock);
            let limit = store.limit_of(&acme, &victim).await.map_err(|e| e.to_string())?;
            if let Some(l) = &limit {
                let made = at.get(&l.report).copied().ok_or("a limit carried by a report nobody made")?;
                if l.until_ms > made.saturating_add(LIMIT_MS) {
                    return Err(format!("step {step} {op:?}: until {} is past 24 hours after report {} ({made})", l.until_ms, l.report));
                }
                for lift in &lifts {
                    if made < *lift || now < lift.saturating_add(COOLDOWN_MS) {
                        return Err(format!("step {step} {op:?}: limited at {now} by report {} ({made}) after a lift at {lift}", l.report));
                    }
                }
            }
            if let LimitOp::Advance(by) = *op {
                if let Some(l) = limit {
                    limited.push((now, now.saturating_add(by).min(l.until_ms)));
                }
                clock.advance(Duration::from_millis(by));
            }
        }
        // Limited at most 24 hours in any 48: the most is in a window that starts where a limit starts or ends where one ends.
        let within = |from: u64, to: u64| -> u64 {
            limited.iter().map(|(a, b)| (*b).min(to).saturating_sub((*a).max(from))).fold(0, u64::saturating_add)
        };
        for (a, b) in &limited {
            let (start, end) = (*a, b.saturating_sub(2 * LIMIT_MS));
            for (from, to) in [(start, start.saturating_add(2 * LIMIT_MS)), (end, *b)] {
                if within(from, to) > LIMIT_MS {
                    return Err(format!("limited {} ms between {from} and {to}: {limited:?}", within(from, to)));
                }
            }
        }
        Ok(())
    }

    fn refused_lift(r: Result<super::Limit, RecordError>) -> Refused {
        match r {
            Err(RecordError::Refused(r)) => r,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// A statement built by hand, past the constructors, gets the same refusals from the store.
    async fn checks_again(store: &dyn Store, bob: &Principal) {
        let p = project("acme/forged");
        let base = Statement::report(p.clone(), bob, &name("carol"), "why").expect("ok");
        let forged = |f: fn(&mut Statement)| {
            let mut s = base.clone();
            f(&mut s);
            s
        };
        let cases: [(Statement, Invalid); 5] = [
            (forged(|s| s.subject = s.author.clone()), Invalid::Myself),
            (forged(|s| s.reason = None), Invalid::NoReason),
            (forged(|s| s.reason = Some(" padded ".into())), Invalid::Reason),
            (forged(|s| s.reason = Some("a\u{0}b".into())), Invalid::Reason),
            (forged(|s| s.reason = Some("a\u{202e}b".into())), Invalid::Reason),
        ];
        for (statement, why) in cases {
            assert_eq!(refused(store.record(&statement).await), Refused::Invalid(why), "{statement:?}");
        }
        assert_eq!(store.about(&p, &name("carol"), MAX_LIST, false, None).await.expect("about"), Vec::<Entry>::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_core::clock::Fake;
    use std::sync::Arc;

    fn name(text: &str) -> Name {
        Name::new(text).expect("a name")
    }

    fn widgets() -> Project {
        Project::parse("acme/widgets").expect("ok")
    }

    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        let clock = Fake::default();
        let actions = Arc::new(action::MemStore::new(Arc::new(clock.clone())));
        let trust = Arc::new(trust::MemStore::new(actions.clone()));
        conformance::run(&MemStore::new(Arc::new(clock.clone()), actions.clone(), trust.clone()), &clock, actions.as_ref(), trust.as_ref())
            .await;
    }

    /// Whatever is done to the reports about one person (retracted, hidden and shown, their authors lowered and
    /// raised, a lift, time), the person is limited 24 hours in 48 at most and a lift is final.
    #[tokio::test]
    async fn a_limit_keeps_to_24_hours_in_48_whatever_is_done() {
        for seed in 0..300 {
            let clock = Fake::default();
            let actions = Arc::new(action::MemStore::new(Arc::new(clock.clone())));
            let trust = Arc::new(trust::MemStore::new(actions.clone()));
            let store = MemStore::new(Arc::new(clock.clone()), actions, trust.clone());
            let ops = conformance::limit_ops(seed);
            if let Err(e) = conformance::limit_run(&store, &clock, trust.as_ref(), &format!("s{seed}"), &ops).await {
                panic!("seed {seed}: {e}\n{ops:?}");
            }
        }
    }

    #[test]
    fn a_project_is_a_repository() {
        assert_eq!(Project::parse("Acme/Widgets").expect("ok").to_string(), "acme/widgets");
        assert_eq!(Project::parse("acme"), Err(Invalid::Project));
        assert!(matches!(Project::parse("acme/a b"), Err(Invalid::Name(_))));
        let p = widgets();
        assert_eq!((p.owner(), p.name()), ("acme", "widgets"));
    }

    #[test]
    fn a_statement_is_checked_when_it_is_made() {
        let alice = Principal::person(name("alice"));
        let agent = Principal::agent(name("waaagh"), name("alice"), name("g1"));
        let bob = name("bob");
        assert_eq!(Statement::vouch(widgets(), &alice, &name("Alice"), None), Err(Invalid::Myself));
        assert_eq!(Statement::report(widgets(), &alice, &name("alice"), "x"), Err(Invalid::Myself));
        // An agent never vouches, at any level. It reports someone other than its own person (owner,
        // mek#482), and its report is always queued, whatever its person's level.
        assert_eq!(Statement::vouch(widgets(), &agent, &bob, None), Err(Invalid::Agent));
        assert_eq!(Statement::vouch(widgets(), &agent, &name("alice"), None), Err(Invalid::Agent));
        assert_eq!(Statement::report(widgets(), &agent, &name("alice"), "why"), Err(Invalid::OwnPerson));
        for level in Level::ALL {
            let reported = Statement::report(widgets(), &agent, &bob, "why").expect("an agent reports someone else");
            assert!(reported.queued() && reported.by_agent(), "{level}");
            assert_eq!(reported.author().as_str(), "waaagh@alice");
        }
        assert_eq!(Statement::report(widgets(), &alice, &bob, " \r\n "), Err(Invalid::NoReason));
        assert_eq!(Statement::report(widgets(), &alice, &bob, "a\tb"), Err(Invalid::Reason));
        // Text that reads in another order, or hides, than it is stored.
        assert_eq!(Statement::report(widgets(), &alice, &bob, "spam\u{202e}evil"), Err(Invalid::Reason));
        assert_eq!(Statement::report(widgets(), &alice, &bob, "a\u{200b}b"), Err(Invalid::Reason));
        assert_eq!(Statement::report(widgets(), &alice, &bob, &"x".repeat(MAX_REASON_BYTES + 1)), Err(Invalid::Reason));
        let longest = Statement::report(widgets(), &alice, &bob, &format!(" {} ", "x".repeat(MAX_REASON_BYTES))).expect("ok");
        assert_eq!(longest.reason().map(str::len), Some(MAX_REASON_BYTES));
        let lines = Statement::report(widgets(), &alice, &bob, "one\r\ntwo\n").expect("ok");
        assert_eq!(lines.reason(), Some("one\ntwo"));
        // A vouch may say nothing; blank is nothing.
        assert_eq!(Statement::vouch(widgets(), &alice, &bob, Some("  ")).expect("ok").reason(), None);
        // A person's name has no `@`: that would pass for an agent's.
        let impostor = Principal::person(name("waaagh@alice"));
        assert!(matches!(Statement::report(widgets(), &impostor, &bob, "why"), Err(Invalid::Name(_))));
        assert_eq!(Kind::named("vouch"), Some(Kind::Vouch));
        assert_eq!(Kind::named("praise"), None);
    }

    mod model {
        use super::*;
        use std::collections::BTreeMap;
        use std::time::Duration;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        const PEOPLE: [&str; 3] = ["alice", "bob", "carol"];

        #[derive(Clone, Debug)]
        enum Op {
            /// 3 is an agent acting for alice.
            Record {
                by: u8,
                about: u8,
                report: bool,
                other_project: bool,
            },
            Retract {
                by: u8,
                pick: u8,
                other_project: bool,
            },
            AdvanceMs(u64),
        }

        fn ops() -> Gen<Vec<Op>> {
            let who = || gens::u8_range(0..=3);
            let op = gens::frequency([
                (
                    4,
                    gens::tuple((who(), gens::u8_range(0..=2), gens::bool(), gens::bool()))
                        .map(|(by, about, report, other_project)| Op::Record { by, about, report, other_project }),
                ),
                (
                    3,
                    gens::tuple((who(), gens::u8_range(0..=u8::MAX), gens::bool())).map(|(by, pick, other_project)| Op::Retract {
                        by,
                        pick,
                        other_project,
                    }),
                ),
                (1, gens::u64_range(0..=10).map(Op::AdvanceMs)),
            ]);
            gens::vec(op, 0..=60)
        }

        fn principal(by: u8) -> Principal {
            match PEOPLE.get(usize::from(by)) {
                Some(p) => Principal::person(name(p)),
                None => Principal::agent(name("waaagh"), name("alice"), name("g1")),
            }
        }

        /// The store refuses exactly what the model says: self, agents, a second standing statement,
        /// another's retraction, a second retraction; and nothing it accepted is lost or changed.
        #[test]
        fn one_standing_statement_per_author_and_person() {
            property(ops(), |cx, ops: Vec<Op>| {
                let clock = Fake::default();
                let actions = Arc::new(action::MemStore::new(Arc::new(clock.clone())));
                let trust = Arc::new(trust::MemStore::new(actions.clone()));
                let store = MemStore::new(Arc::new(clock.clone()), actions, trust.clone());
                let rt = tokio::runtime::Builder::new_current_thread().build().expect("rt");
                // Everyone is vetted, so that vouches are theirs to make: alice installed the App.
                rt.block_on(async {
                    use crate::trust::{AccountStore as _, Store as _};
                    let (acme, alice) = (name("acme"), Principal::person(name("alice")));
                    trust.found(&trust::conformance::account(&acme), &trust::conformance::account(&name("alice"))).await.expect("found");
                    for other in ["bob", "carol"] {
                        trust.change(&acme, &alice, &name(other), Level::Vetted).await.expect("vetted");
                    }
                });
                let other = Project::parse("acme/gadgets").expect("ok");
                // (project, author, subject) → the standing statement's id.
                let mut standing: BTreeMap<(bool, u8, u8), u64> = BTreeMap::new();
                // (project, author) → the reports they have made, retracted or not.
                let mut reports: BTreeMap<(bool, u8), usize> = BTreeMap::new();
                // id → (project, author, retracted).
                let mut recorded: BTreeMap<u64, (bool, u8, bool)> = BTreeMap::new();
                for op in &ops {
                    match *op {
                        Op::AdvanceMs(ms) => clock.advance(Duration::from_millis(ms)),
                        Op::Record { by, about, report, other_project } => {
                            let project = if other_project { other.clone() } else { widgets() };
                            let subject = name(PEOPLE[usize::from(about)]);
                            let made = if report {
                                Statement::report(project, &principal(by), &subject, "why")
                            } else {
                                Statement::vouch(project, &principal(by), &subject, None)
                            };
                            // The agent (3) is its own author, `waaagh@alice`.
                            let author = by;
                            let expected = if by == 3 && !report {
                                Err(Invalid::Agent)
                            } else if by == 3 && about == 0 {
                                Err(Invalid::OwnPerson)
                            } else if by == about {
                                Err(Invalid::Myself)
                            } else {
                                Ok(())
                            };
                            prop_assert_eq!(made.as_ref().map(|_| ()).map_err(Clone::clone), expected);
                            let Ok(statement) = made else { continue };
                            let got = rt.block_on(store.record(&statement));
                            let count = reports.entry((other_project, author)).or_default();
                            if let Some(id) = standing.get(&(other_project, author, about)) {
                                prop_assert_eq!(got, Err(RecordError::Refused(Refused::Standing(*id))));
                                cx.collect("refused as standing");
                            } else if report && *count >= MAX_REPORTS {
                                prop_assert_eq!(got, Err(RecordError::Refused(Refused::TooManyReports)));
                            } else {
                                *count = count.saturating_add(usize::from(report));
                                let entry = got.expect("recorded");
                                cx.collect("recorded");
                                standing.insert((other_project, author, about), entry.id);
                                recorded.insert(entry.id, (other_project, author, false));
                            }
                        }
                        Op::Retract { by, pick, other_project } => {
                            let project = if other_project { other.clone() } else { widgets() };
                            let id = u64::from(pick % 8);
                            let got = rt.block_on(store.retract(&project, id, &principal(by)));
                            let expected = match recorded.get(&id) {
                                Some((p, ..)) if *p != other_project => Err(Refused::Unknown(id)),
                                None => Err(Refused::Unknown(id)),
                                Some(_) if by == 3 => Err(Refused::Invalid(Invalid::Agent)),
                                Some((_, author, _)) if *author != by => Err(Refused::NotAuthor),
                                Some((.., true)) => Err(Refused::Retracted(id)),
                                Some(_) => Ok(()),
                            };
                            prop_assert_eq!(got.as_ref().map(|_| ()).map_err(Clone::clone), expected.map_err(RecordError::Refused));
                            if got.is_ok() {
                                cx.collect("retracted");
                                let at = recorded.get_mut(&id).expect("recorded");
                                at.2 = true;
                                standing.retain(|_, v| *v != id);
                            }
                        }
                    }
                }
                // Every statement is still there, standing or not as the model says.
                for project in [widgets(), other.clone()] {
                    for subject in PEOPLE {
                        for e in rt.block_on(store.about(&project, &name(subject), MAX_LIST, true, None)).expect("about") {
                            let (_, _, retracted) = recorded[&e.id];
                            prop_assert_eq!(e.stands(), !retracted);
                        }
                    }
                }
            });
        }
    }
}
