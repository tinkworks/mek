//! Vouches and reports, scoped to one project (docs/vouching.md, docs/platform.md, issue #76).
//!
//! A [`Statement`] is a person's word about another person in one [`Project`] (a repository): a vouch
//! ("I trust them here") or a report ("this went wrong"), with why, in the author's own words. The
//! store stamps when, from its [`Clock`], never the caller's. Who wrote it is a person: an agent never
//! vouches, reports or retracts, even on a person's behalf, since each step up the trust ladder is a
//! human decision. Nobody vouches for or reports themselves.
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
//! maintainer is decided before the store is asked, with the rest of who may do what.
//! An agent can't vouch for or report anyone, so not its own person either.
//!
//! The reason is the author's text, which may be a stranger's: it is plain text, capped at
//! [`MAX_REASON_BYTES`], and is shown to people, never given to an agent. There is no score here:
//! how statements weigh is the design in docs/vouching.md, for when scoring comes with tot.
//!
//! The rules are one check ([`Statement::check`] for a new statement, [`Entry::retractable_by`] for a
//! retraction), which both stores run inside the record's lock or transaction, so the memory store and
//! Postgres refuse the same things. [`MemStore`] is for tests and a server without a database;
//! [`PgStore`] (feature `postgres`) is the same contract on Postgres, checked by [`conformance`].
#![deny(clippy::arithmetic_side_effects)]

use crate::action::{self, Action, Name, Principal};
use crate::store::{NameError, Scope};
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

/// The action log's target for statement `id` of `project`.
pub fn target(project: &Project, id: u64) -> String {
    format!("vouch/{project}/{id}")
}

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
    #[error("a person vouches, reports, retracts and hides; an agent never does, even on a person's behalf, nor about its own person")]
    Agent,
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

/// The person who acts; an agent is refused.
fn author(by: &Principal) -> Result<Name, Invalid> {
    match by {
        Principal::Person { user } => person(user),
        Principal::Agent { .. } => Err(Invalid::Agent),
    }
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
}

impl Statement {
    /// `by` vouches for `subject` in `project`, with why if they say.
    pub fn vouch(project: Project, by: &Principal, subject: &Name, why: Option<&str>) -> Result<Statement, Invalid> {
        let reason = match why {
            Some(text) => reason(text)?,
            None => None,
        };
        Statement::checked(project, Kind::Vouch, by, subject, reason)
    }

    /// `by` reports `subject` in `project`, saying why.
    pub fn report(project: Project, by: &Principal, subject: &Name, why: &str) -> Result<Statement, Invalid> {
        Statement::checked(project, Kind::Report, by, subject, reason(why)?)
    }

    fn checked(project: Project, kind: Kind, by: &Principal, subject: &Name, reason: Option<String>) -> Result<Statement, Invalid> {
        let statement = Statement { project, kind, author: author(by)?, subject: person(subject)?, reason };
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
}

impl Entry {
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
    /// That `by` is a maintainer is decided before the store is asked.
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
        if who == self.statement.subject {
            return Err(Refused::AboutYou);
        }
        Ok(())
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
    /// unless its author already has a statement standing about the same person in the project.
    fn record<'a>(&'a self, statement: &'a Statement) -> BoxFut<'a, Result<Entry, RecordError>>;

    /// Retracts statement `id` of `project` ([`Entry::retractable_by`]), stamped with the store's
    /// clock, and answers it as it is now.
    fn retract<'a>(&'a self, project: &'a Project, id: u64, by: &'a Principal) -> BoxFut<'a, Result<Entry, RecordError>>;

    /// Hides report `id` of `project` (`hide`), or shows it again, as the action log's entry
    /// [`HIDE`] or [`UNHIDE`] by `by` says, written in the same step ([`Entry::hideable_by`],
    /// [`Entry::showable_by`]). The report stays whole. Answers it as it is now.
    fn hide<'a>(&'a self, project: &'a Project, id: u64, by: &'a Principal, hide: bool) -> BoxFut<'a, Result<Entry, RecordError>>;

    /// The newest `limit` statements (at most [`MAX_LIST`]) about `subject` in `project`, standing
    /// or retracted, newest first: what the project's maintainers see. Hidden reports are left out
    /// unless `hidden`. A statement of a kind this build doesn't know (written by a newer mek) is
    /// skipped.
    fn about<'a>(
        &'a self,
        project: &'a Project,
        subject: &'a Name,
        limit: usize,
        hidden: bool,
    ) -> BoxFut<'a, Result<Vec<Entry>, StoreError>>;
}

fn now_ms(clock: &dyn Clock) -> Result<u64, String> {
    u64::try_from(clock.unix().as_millis()).map_err(|e| e.to_string())
}

/// [`Store`] in memory, for tests and a server without a database: lost at a restart.
pub struct MemStore {
    clock: SharedClock,
    actions: Arc<action::MemStore>,
    entries: Mutex<Vec<Entry>>,
}

impl MemStore {
    /// `actions` is the log that hiding a report is entered in.
    pub fn new(clock: SharedClock, actions: Arc<action::MemStore>) -> Self {
        MemStore { clock, actions, entries: Mutex::new(Vec::new()) }
    }
}

impl Store for MemStore {
    fn record<'a>(&'a self, statement: &'a Statement) -> BoxFut<'a, Result<Entry, RecordError>> {
        Box::pin(async move {
            statement.check()?;
            let mut entries = mek_core::clock::lock(&self.entries);
            let standing = entries.iter().find(|e| {
                e.stands()
                    && e.statement.project == statement.project
                    && e.statement.author == statement.author
                    && e.statement.subject == statement.subject
            });
            if let Some(e) = standing {
                return Err(Refused::Standing(e.id).into());
            }
            let id = u64::try_from(entries.len()).ok().and_then(|n| n.checked_add(1)).ok_or_else(|| RecordError::Store("full".into()))?;
            let entry = Entry {
                id,
                at_ms: now_ms(self.clock.as_ref()).map_err(RecordError::Store)?,
                statement: statement.clone(),
                retracted_at_ms: None,
                hidden: None,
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
            let at_ms = now_ms(self.clock.as_ref()).map_err(RecordError::Store)?;
            // The entry first: if the log refuses, nothing is hidden.
            self.actions.append_now(&entry.moderation(by, hide)?).map_err(|e| RecordError::Store(e.to_string()))?;
            entry.hidden = if hide { Some(Hidden { by: author(by)?, at_ms }) } else { None };
            Ok(entry.clone())
        })
    }

    fn about<'a>(
        &'a self,
        project: &'a Project,
        subject: &'a Name,
        limit: usize,
        hidden: bool,
    ) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let subject = person(subject).map_err(|e| StoreError::Store(e.to_string()))?;
            let entries = mek_core::clock::lock(&self.entries);
            let about = |e: &&Entry| e.statement.project == *project && e.statement.subject == subject && (hidden || e.hidden.is_none());
            Ok(entries.iter().rev().filter(about).take(limit.min(MAX_LIST)).cloned().collect())
        })
    }
}

/// The [`Store`] contract, for the e2e suite to run on memory and on Postgres. It expects an empty
/// store whose clock is `clock`.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{Entry, HIDE, Invalid, Kind, MAX_LIST, Name, Principal, Project, RecordError, Refused, Statement, Store, UNHIDE, target};
    use crate::action;
    use mek_core::clock::{Clock, Fake};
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
    pub async fn run(store: &dyn Store, clock: &Fake, actions: &dyn action::Store) {
        let widgets = project("Acme/Widgets");
        let gadgets = project("acme/gadgets");
        let (alice, bob, carol) = (who("alice"), who("bob"), who("carol"));
        let bob_name = name("bob");

        assert_eq!(store.about(&widgets, &bob_name, MAX_LIST, false).await.expect("about"), Vec::<Entry>::new());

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

        assert_eq!(ids(&store.about(&widgets, &bob_name, MAX_LIST, false).await.expect("about")), vec![second.id, first.id]);
        assert_eq!(ids(&store.about(&widgets, &name("BOB"), MAX_LIST, false).await.expect("about")), vec![second.id, first.id]);
        assert_eq!(ids(&store.about(&gadgets, &bob_name, MAX_LIST, false).await.expect("about")), vec![elsewhere.id]);
        assert_eq!(ids(&store.about(&widgets, &name("carol"), MAX_LIST, false).await.expect("about")), vec![other.id]);
        assert_eq!(store.about(&widgets, &bob_name, 1, false).await.expect("about"), vec![second.clone()]);
        assert_eq!(store.about(&widgets, &name("alice"), MAX_LIST, false).await.expect("about"), Vec::<Entry>::new());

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
        let about = store.about(&widgets, &bob_name, MAX_LIST, false).await.expect("about");
        assert_eq!(ids(&about), vec![third.id, second.id, first.id]);
        assert_eq!(about[2], retracted);
        assert_eq!((about[0].statement.kind(), about[0].statement.reason()), (Kind::Report, Some("spam")));

        // The limit is capped.
        let many = project("acme/many");
        for i in 0..=MAX_LIST {
            let by = who(&format!("u{i}"));
            store.record(&Statement::vouch(many.clone(), &by, &bob_name, None).expect("ok")).await.expect("recorded");
        }
        let capped = store.about(&many, &bob_name, usize::MAX, false).await.expect("about");
        assert_eq!(capped.len(), MAX_LIST);
        assert_eq!(capped[0].statement.author().as_str(), format!("u{MAX_LIST}"));

        checks_again(store, &bob).await;
        hiding_a_report(store, clock, actions).await;
    }

    /// Decided 2026-12-20 (issue #76): a maintainer may hide a report, which is logged, and a report is
    /// never deleted. The report stays whole, with who hid it; only a person hides it, never one about
    /// themselves, never a vouch; and it is shown again the same way. (That the one hiding is a
    /// maintainer is decided before the store is asked.)
    pub async fn hiding_a_report(store: &dyn Store, clock: &Fake, actions: &dyn action::Store) {
        let p = project("acme/hide");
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
        let shown = store.about(&p, &bob_name, MAX_LIST, false).await.expect("about");
        assert_eq!(shown, Vec::<Entry>::new());
        assert_eq!(store.about(&p, &bob_name, MAX_LIST, true).await.expect("about"), vec![hidden.clone()]);
        assert_eq!(ids(&store.about(&p, &carol_name, MAX_LIST, false).await.expect("about")), vec![vouch.id], "a vouch is never hidden");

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
        assert_eq!(ids(&store.about(&p, &bob_name, MAX_LIST, false).await.expect("about")), vec![report.id]);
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
        assert_eq!(store.about(&p, &name("carol"), MAX_LIST, false).await.expect("about"), Vec::<Entry>::new());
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
        conformance::run(&MemStore::new(Arc::new(clock.clone()), actions.clone()), &clock, actions.as_ref()).await;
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
        assert_eq!(Statement::vouch(widgets(), &agent, &bob, None), Err(Invalid::Agent));
        // An agent can't vouch for or report its own person (decided 2026-12-20), nor anyone.
        assert_eq!(Statement::vouch(widgets(), &agent, &name("alice"), None), Err(Invalid::Agent));
        assert_eq!(Statement::report(widgets(), &agent, &name("alice"), "why"), Err(Invalid::Agent));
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
                let store = MemStore::new(Arc::new(clock.clone()), Arc::new(action::MemStore::new(Arc::new(clock.clone()))));
                let rt = tokio::runtime::Builder::new_current_thread().build().expect("rt");
                let other = Project::parse("acme/gadgets").expect("ok");
                // (project, author, subject) → the standing statement's id.
                let mut standing: BTreeMap<(bool, u8, u8), u64> = BTreeMap::new();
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
                            let author = if by == 3 { 0 } else { by };
                            let expected = if by == 3 {
                                Err(Invalid::Agent)
                            } else if by == about {
                                Err(Invalid::Myself)
                            } else {
                                Ok(())
                            };
                            prop_assert_eq!(made.as_ref().map(|_| ()).map_err(Clone::clone), expected);
                            let Ok(statement) = made else { continue };
                            let got = rt.block_on(store.record(&statement));
                            if let Some(id) = standing.get(&(other_project, author, about)) {
                                prop_assert_eq!(got, Err(RecordError::Refused(Refused::Standing(*id))));
                                cx.collect("refused as standing");
                            } else {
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
                        for e in rt.block_on(store.about(&project, &name(subject), MAX_LIST, true)).expect("about") {
                            let (_, _, retracted) = recorded[&e.id];
                            prop_assert_eq!(e.stands(), !retracted);
                        }
                    }
                }
            });
        }
    }
}
