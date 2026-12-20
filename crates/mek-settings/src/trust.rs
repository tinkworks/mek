//! The trust ladder (docs/platform.md, issue #75): each person's [`Level`] in a tenant, and its
//! changes, each one an entry in the [action log](crate::action) that can be undone.
//!
//! stranger (requests) → vetted (issues) → contributor (change requests) → collaborator (review) →
//! maintainer (merge, moderate) → owner. Someone with no level stored is a stranger. Each level may
//! do what the ones below it may ([`Level::may`]).
//!
//! The rules ([`check`]), the same on every store, as the owner decided them on 2026-12-20 (issue #75):
//! - Only a person changes a level, never an agent, not even for its person.
//! - Nobody changes their own level, by any path: a change, an undo, or two at once (changes in a
//!   tenant are serialized, and each reads the levels as they are at its turn).
//! - A level is changed only by someone above both the level it was and the level it becomes: a
//!   maintainer promotes up to collaborator and demotes a collaborator or lower.
//! - A promotion goes up one step: no level is skipped. A demotion may go down any number.
//! - The exception: an owner may make someone else an owner (a maintainer, one step). That change
//!   can't be undone, since nobody is above an owner to lower them again.
//! - Nobody lowers an owner, not even another owner. The decision doesn't say whether one owner may
//!   lower another, so it is refused until the owner says (open question, docs/platform.md).
//! - A tenant's first owner is recorded once, by [`Store::found`], before anyone else has a level:
//!   whoever installs the App.
//! - Each agent has a level of its own, kept under [`agent_subject`] (`agent@person`) and changed by
//!   the same rules. It is never above its person's: not when set, and not after the person's level is
//!   lowered, since [`Store::level`] reads the lower of the two.
//!
//! A change is a reversible entry with `what` [`VERB`] on the target [`target`], whose undo says the
//! level to go back to ([`Reversal`]). [`Store::undo`] reverses it (or an undo of it, which redoes it)
//! and restores exactly the level before it: only while nothing has changed that level since (not even
//! back to the same level), by a person above both levels, once. Only this store writes `trust.*`
//! entries: [`action::Store::append`] refuses them and any undo of them. A level this build doesn't
//! know ([`Level::Unknown`]) grants nothing and is never changed here. The level and its entry are
//! written together: under the memory store's lock, or in one Postgres transaction that holds the
//! tenant's advisory lock, so changes in one tenant are serialized and a level never moves without its
//! entry.
//!
//! [`MemStore`] is for tests and a server without a database; [`PgStore`] (feature `postgres`,
//! migration `000023_trust_ladder`) is the same contract on Postgres, checked by [`conformance`].
#![deny(clippy::arithmetic_side_effects)]

use crate::action::{self, Action, AppendError, Entry, Name, Principal, Step};
use mek_core::cache::BoxFut;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

#[cfg(feature = "postgres")]
mod pg;
#[cfg(feature = "postgres")]
pub use pg::PgStore;

/// The action log's `what` for every change of level.
pub const VERB: &str = "trust.set";

/// A rung of the ladder, lowest first: `Ord` follows the ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Not a rung: a level stored by a newer mek that this build doesn't know. It sorts below
    /// stranger, so it may do nothing and change nobody; a person at it is not changed here, nor is a
    /// tenant with one founded again.
    Unknown,
    Stranger,
    Vetted,
    Contributor,
    Collaborator,
    Maintainer,
    Owner,
}

/// What a level allows, each granted at one level and every level above it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ability {
    /// Send a request: stored apart, never read by an agent (docs/platform.md).
    Request,
    FileIssue,
    OpenChangeRequest,
    Review,
    Merge,
    Moderate,
}

impl Level {
    pub const ALL: &'static [Level] =
        &[Level::Stranger, Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer, Level::Owner];

    pub fn name(self) -> &'static str {
        match self {
            Level::Unknown => "unknown",
            Level::Stranger => "stranger",
            Level::Vetted => "vetted",
            Level::Contributor => "contributor",
            Level::Collaborator => "collaborator",
            Level::Maintainer => "maintainer",
            Level::Owner => "owner",
        }
    }

    /// The rung called `name`; `None` for any other, [`Level::Unknown`]'s name included.
    pub fn named(name: &str) -> Option<Level> {
        Level::ALL.iter().copied().find(|l| l.name() == name)
    }

    /// The rung a store holds as `name`: [`Level::Unknown`] if this build doesn't know it.
    pub fn stored(name: &str) -> Level {
        Level::named(name).unwrap_or(Level::Unknown)
    }

    /// The next level up; `None` for the owner and for an unknown level.
    pub fn up(self) -> Option<Level> {
        match self {
            Level::Stranger => Some(Level::Vetted),
            Level::Vetted => Some(Level::Contributor),
            Level::Contributor => Some(Level::Collaborator),
            Level::Collaborator => Some(Level::Maintainer),
            Level::Maintainer => Some(Level::Owner),
            Level::Unknown | Level::Owner => None,
        }
    }

    /// Whether this level may do `ability`.
    pub fn may(self, ability: Ability) -> bool {
        let lowest = match ability {
            Ability::Request => Level::Stranger,
            Ability::FileIssue => Level::Vetted,
            Ability::OpenChangeRequest => Level::Contributor,
            Ability::Review => Level::Collaborator,
            Ability::Merge | Ability::Moderate => Level::Maintainer,
        };
        self >= lowest
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Why a change was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("only a person changes a level, never an agent")]
    NotAPerson,
    #[error("nobody changes their own level")]
    OwnLevel,
    #[error("a name with `@` is an agent's level, `agent@person`, never a person's")]
    NotAPersonName,
    #[error("an owner's level is lowered by nobody; whether one owner may lower another is not decided")]
    OwnerStays,
    #[error("{agent}'s level can't be {to}: its person {person} is {above}")]
    AboveItsPerson { agent: Name, person: Name, to: Level, above: Level },
    #[error("{who} is {level} already")]
    Unchanged { who: Name, level: Level },
    #[error("a promotion goes one step at a time: {from} to {to} skips a level")]
    Skips { from: Level, to: Level },
    #[error("{by} is {level}; changing {from} to {to} needs someone above {needs}")]
    NotAbove { by: Name, level: Level, from: Level, to: Level, needs: Level },
    #[error("{who}'s level changed again in action {by}: the change was overtaken, so undoing it is refused")]
    Overtaken { who: Name, by: u64 },
    #[error("{who}'s level is one this mek doesn't know: a newer mek wrote it, so it is not changed here")]
    UnknownLevel { who: Name },
    #[error("unknown is not a level anyone can be moved to")]
    NotARung,
    #[error("action {0} is not a change of level in this tenant")]
    NotAChange(u64),
    #[error("tenant {0} has an owner already")]
    Founded(Name),
    #[error(transparent)]
    Action(#[from] action::Refused),
}

/// Why a change failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ChangeError {
    #[error(transparent)]
    Refused(#[from] Refused),
    #[error("trust store: {0}")]
    Store(String),
}

impl From<AppendError> for ChangeError {
    fn from(e: AppendError) -> Self {
        match e {
            AppendError::Refused(why) => ChangeError::Refused(Refused::Action(why)),
            AppendError::Store(e) => ChangeError::Store(e),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("trust store: {0}")]
    Store(String),
}

/// Whether `by`, at `level`, may move `who` from `from` to `to`. `undo` restores a level an entry
/// left, so it may go up more than one step.
pub fn check(by: &Principal, level: Level, who: &Name, from: Level, to: Level, undo: bool) -> Result<(), Refused> {
    let Principal::Person { user } = by else { return Err(Refused::NotAPerson) };
    if split(user).is_some() {
        // `agent@person` is an agent's name: a person can't take it to act as one.
        return Err(Refused::NotAPersonName);
    }
    if user == who {
        return Err(Refused::OwnLevel);
    }
    if !undo && to > from && from.up() != Some(to) {
        return Err(Refused::Skips { from, to });
    }
    // The owner's exception: an owner makes another person an owner. An agent, even one of their own
    // (`waaagh@olive`, which is not `olive`), stays below owner: nothing lowers an owner, so it would stay.
    if !undo && to == Level::Owner && level == Level::Owner && split(who).is_none() {
        return Ok(());
    }
    if from == Level::Owner {
        return Err(Refused::OwnerStays);
    }
    let needs = from.max(to);
    if level <= needs {
        return Err(Refused::NotAbove { by: user.clone(), level, from, to, needs });
    }
    Ok(())
}

/// The name an agent's level is kept under: `agent@person`. A person's name has no `@`.
pub fn agent_subject(agent: &Name, person: &Name) -> Result<Name, action::InvalidAction> {
    Name::new(&format!("{agent}@{person}"))
}

/// An agent's name and its person's, from the name its level is kept under; `None` for a person's.
fn split(subject: &Name) -> Option<(&str, &str)> {
    subject.as_str().split_once('@')
}

/// The name a principal's level is kept under: a person's own, an agent's [`agent_subject`].
pub fn subject_of(by: &Principal) -> Result<Name, action::InvalidAction> {
    match by {
        Principal::Person { user } => Ok(user.clone()),
        Principal::Agent { agent, user, .. } => agent_subject(agent, user),
    }
}

/// The level an agent has: never above its person's.
fn capped(stored: Level, person: Level) -> Level {
    stored.min(person)
}

/// The action log's target for `who`'s level in `tenant`.
pub fn target(tenant: &Name, who: &Name) -> String {
    format!("trust/{tenant}/{who}")
}

/// Whose level in `tenant` a target names; `None` for any other target.
fn subject(tenant: &Name, target: &str) -> Option<Name> {
    let rest = target.strip_prefix("trust/")?.strip_prefix(tenant.as_str())?.strip_prefix('/')?;
    Name::new(rest).ok()
}

/// An entry's undo: reversing it moves the level `from` back `to`. Written `from <a> to <b>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reversal {
    pub from: Level,
    pub to: Level,
}

impl Reversal {
    pub fn text(self) -> String {
        format!("from {} to {}", self.from, self.to)
    }

    pub fn parse(text: &str) -> Option<Reversal> {
        let mut words = text.split(' ');
        let (Some("from"), Some(from), Some("to"), Some(to), None) = (words.next(), words.next(), words.next(), words.next(), words.next())
        else {
            return None;
        };
        Some(Reversal { from: Level::named(from)?, to: Level::named(to)? })
    }
}

/// What a change of level is, worked out from the levels it reads, for a store to write.
struct Plan {
    who: Name,
    action: Action,
    to: Level,
}

/// Refuses `to` for an agent's name `who` when it is above its person's level `person`.
fn above_its_person(who: &Name, to: Level, person: Option<Level>) -> Result<(), ChangeError> {
    if let (Some((agent, person_name)), Some(person)) = (split(who), person)
        && to > person
    {
        let name = |n: &str| Name::new(n).map_err(action::Refused::from).map_err(Refused::from);
        return Err(Refused::AboveItsPerson { agent: name(agent)?, person: name(person_name)?, to, above: person }.into());
    }
    Ok(())
}

/// A change of `who` to `to`, read from the levels as they are. `person` is the level of the person an
/// agent's name belongs to, for the name of an agent.
fn plan_change(
    tenant: &Name,
    by: &Principal,
    by_level: Level,
    who: &Name,
    from: Level,
    to: Level,
    person: Option<Level>,
) -> Result<Plan, ChangeError> {
    if to == Level::Unknown {
        return Err(Refused::NotARung.into());
    }
    if from == Level::Unknown {
        return Err(Refused::UnknownLevel { who: who.clone() }.into());
    }
    if from == to {
        return Err(Refused::Unchanged { who: who.clone(), level: to }.into());
    }
    check(by, by_level, who, from, to, false)?;
    above_its_person(who, to, person)?;
    let undo = Reversal { from: to, to: from }.text();
    let action = Action::done(by.clone(), VERB, &target(tenant, who), &undo).map_err(action::Refused::from).map_err(Refused::from)?;
    Ok(Plan { who: who.clone(), action, to })
}

/// The change that reverses `entry`, given the subject's level now and the actor's, and `later`: the
/// first change of the subject's level after `entry` (its undo included), if there is one. A change is
/// undone only while nothing has changed that level since, even back to the same level. `person` is the
/// level of the person an agent's name belongs to, as for [`plan_change`]: restoring an agent's level
/// above it is refused, as setting it would be.
fn plan_undo(
    tenant: &Name,
    by: &Principal,
    entry: &Entry,
    later: Option<u64>,
    person: Option<Level>,
    level_of: impl Fn(&Name) -> Level,
) -> Result<Plan, ChangeError> {
    let not_one = || ChangeError::from(Refused::NotAChange(entry.id));
    let who = subject(tenant, &entry.action.target).filter(|_| entry.action.what == VERB).ok_or_else(not_one)?;
    let (Step::Done { undo } | Step::Undo { undo, .. }) = &entry.action.step else { return Err(not_one()) };
    let back = Reversal::parse(undo).ok_or_else(not_one)?;
    if let Some(by) = later {
        return Err(Refused::Overtaken { who, by }.into());
    }
    let now = level_of(&who);
    if now == Level::Unknown {
        return Err(Refused::UnknownLevel { who }.into());
    }
    if now != back.from {
        // The latest change of a level set it: the level and the log disagree.
        return Err(ChangeError::Store(format!("{who} is {now}, but action {} set {}", entry.id, back.from)));
    }
    check(by, level_of(by.user()), &who, back.from, back.to, true)?;
    above_its_person(&who, back.to, person)?;
    let redo = Reversal { from: back.to, to: back.from }.text();
    let action = Action::undo(by.clone(), entry, &redo).map_err(action::Refused::from).map_err(Refused::from)?;
    Ok(Plan { who, action, to: back.to })
}

/// The first owner's entry.
fn plan_found(tenant: &Name, owner: &Name) -> Result<Plan, ChangeError> {
    if split(owner).is_some() {
        return Err(Refused::NotAPersonName.into());
    }
    let undo = Reversal { from: Level::Owner, to: Level::Stranger }.text();
    let action = Action::done(Principal::person(owner.clone()), VERB, &target(tenant, owner), &undo)
        .map_err(action::Refused::from)
        .map_err(Refused::from)?;
    Ok(Plan { who: owner.clone(), action, to: Level::Owner })
}

/// Where each person's level in a tenant lives. Every change also appends to the action log, which
/// is where its history is read ([`action::Store::log`] on [`target`]).
pub trait Store: Send + Sync {
    /// `who`'s level in `tenant`: [`Level::Stranger`] if none is stored.
    fn level<'a>(&'a self, tenant: &'a Name, who: &'a Name) -> BoxFut<'a, Result<Level, StoreError>>;

    /// Everyone in `tenant` at a level other than stranger, by name: [`Level::Unknown`] included.
    fn members<'a>(&'a self, tenant: &'a Name) -> BoxFut<'a, Result<Vec<(Name, Level)>, StoreError>>;

    /// Records `owner` as the tenant's first owner, when nobody in it has a level stored yet, known or
    /// not (an install).
    fn found<'a>(&'a self, tenant: &'a Name, owner: &'a Name) -> BoxFut<'a, Result<Entry, ChangeError>>;

    /// `by` moves `who` to `to` ([`check`]), and the action log records it with its undo.
    fn change<'a>(&'a self, tenant: &'a Name, by: &'a Principal, who: &'a Name, to: Level) -> BoxFut<'a, Result<Entry, ChangeError>>;

    /// `by` reverses the change (or the undo) in entry `id`, restoring the level before it.
    fn undo<'a>(&'a self, tenant: &'a Name, by: &'a Principal, id: u64) -> BoxFut<'a, Result<Entry, ChangeError>>;
}

/// [`Store`] in memory, writing to an [`action::MemStore`]: lost at a restart.
pub struct MemStore {
    actions: Arc<action::MemStore>,
    levels: Mutex<BTreeMap<(Name, Name), Level>>,
}

impl MemStore {
    pub fn new(actions: Arc<action::MemStore>) -> Self {
        MemStore { actions, levels: Mutex::new(BTreeMap::new()) }
    }

    fn levels(&self) -> std::sync::MutexGuard<'_, BTreeMap<(Name, Name), Level>> {
        mek_core::clock::lock(&self.levels)
    }

    /// Appends the plan's entry and sets the level, under the lock the plan was read under.
    fn apply(&self, levels: &mut BTreeMap<(Name, Name), Level>, tenant: &Name, plan: Plan) -> Result<Entry, ChangeError> {
        let entry = self.actions.append_now(&plan.action)?;
        levels.insert((tenant.clone(), plan.who), plan.to);
        Ok(entry)
    }
}

/// The level stored for `who`: for an agent's name too, which [`effective_in`] caps.
fn level_in(levels: &BTreeMap<(Name, Name), Level>, tenant: &Name, who: &Name) -> Level {
    levels.get(&(tenant.clone(), who.clone())).copied().unwrap_or(Level::Stranger)
}

/// The level of the person an agent's name belongs to; `None` for a person's name.
fn person_in(levels: &BTreeMap<(Name, Name), Level>, tenant: &Name, who: &Name) -> Option<Level> {
    let (_, person) = split(who)?;
    Some(Name::new(person).map_or(Level::Unknown, |p| level_in(levels, tenant, &p)))
}

/// What `who` may do: the stored level, and for an agent no more than its person's.
fn effective_in(levels: &BTreeMap<(Name, Name), Level>, tenant: &Name, who: &Name) -> Level {
    let stored = level_in(levels, tenant, who);
    person_in(levels, tenant, who).map_or(stored, |person| capped(stored, person))
}

impl Store for MemStore {
    fn level<'a>(&'a self, tenant: &'a Name, who: &'a Name) -> BoxFut<'a, Result<Level, StoreError>> {
        Box::pin(async move { Ok(effective_in(&self.levels(), tenant, who)) })
    }

    fn members<'a>(&'a self, tenant: &'a Name) -> BoxFut<'a, Result<Vec<(Name, Level)>, StoreError>> {
        Box::pin(async move {
            let levels = self.levels();
            let members = levels.keys().filter(|(t, _)| t == tenant).map(|(_, w)| (w.clone(), effective_in(&levels, tenant, w)));
            Ok(members.filter(|(_, l)| *l != Level::Stranger).collect())
        })
    }

    fn found<'a>(&'a self, tenant: &'a Name, owner: &'a Name) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(async move {
            let mut levels = self.levels();
            if levels.keys().any(|(t, _)| t == tenant) {
                return Err(Refused::Founded(tenant.clone()).into());
            }
            let plan = plan_found(tenant, owner)?;
            self.apply(&mut levels, tenant, plan)
        })
    }

    fn change<'a>(&'a self, tenant: &'a Name, by: &'a Principal, who: &'a Name, to: Level) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(async move {
            let mut levels = self.levels();
            let by_level = level_in(&levels, tenant, by.user());
            let plan = plan_change(tenant, by, by_level, who, level_in(&levels, tenant, who), to, person_in(&levels, tenant, who))?;
            self.apply(&mut levels, tenant, plan)
        })
    }

    fn undo<'a>(&'a self, tenant: &'a Name, by: &'a Principal, id: u64) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(async move {
            let mut levels = self.levels();
            let entry = self.actions.get_now(id).ok_or(Refused::NotAChange(id))?;
            let later = self.actions.later_now(VERB, &entry.action.target, entry.id);
            let person = subject(tenant, &entry.action.target).and_then(|who| person_in(&levels, tenant, &who));
            let plan = plan_undo(tenant, by, &entry, later, person, |w| level_in(&levels, tenant, w))?;
            self.apply(&mut levels, tenant, plan)
        })
    }
}

/// The [`Store`] contract, for the e2e suite to run on memory and on Postgres. It expects empty
/// stores: `store` writing to `actions`.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{ChangeError, Level, Refused, Store, VERB, target};
    use crate::action::{self, Name, Principal, State, Step};

    fn name(n: &str) -> Name {
        Name::new(n).expect("a name")
    }

    fn refused<T: std::fmt::Debug>(r: Result<T, ChangeError>) -> Refused {
        match r {
            Err(ChangeError::Refused(why)) => why,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// A maintainer promotes a stranger to vetted, who may then file issues; the promotion is in the
    /// action log by who did it, and undoing it restores stranger. No level is skipped, an agent
    /// changes nothing, nobody acts at or above their own level, an overtaken change isn't undone.
    pub async fn run(store: &dyn Store, actions: &dyn action::Store) {
        let acme = name("acme");
        let other = name("other");
        let (owner, maint, sam) = (name("olive"), name("max"), name("sam"));
        let person = |n: &Name| Principal::person(n.clone());
        let bot = Principal::agent(name("waaagh"), owner.clone(), name("g1"));
        let level = async |who: &Name| store.level(&acme, who).await.expect("level");

        // Nobody has a level until the tenant is founded; then its owner does, once.
        assert_eq!(level(&sam).await, Level::Stranger);
        let founded = store.found(&acme, &owner).await.expect("found");
        assert_eq!(founded.action.what, VERB);
        assert_eq!(founded.action.target, target(&acme, &owner));
        assert_eq!(level(&owner).await, Level::Owner);
        assert_eq!(refused(store.found(&acme, &sam).await), Refused::Founded(acme.clone()));
        assert_eq!(store.level(&other, &owner).await.expect("level"), Level::Stranger, "levels are per tenant");
        // The founding can't be undone: it would be the owner changing their own level.
        assert_eq!(refused(store.undo(&acme, &person(&owner), founded.id).await), Refused::OwnLevel);

        // The owner climbs max up the ladder, one step at a time.
        let skip = store.change(&acme, &person(&owner), &maint, Level::Contributor).await;
        assert_eq!(refused(skip), Refused::Skips { from: Level::Stranger, to: Level::Contributor });
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&acme, &person(&owner), &maint, to).await.expect("one step");
        }
        assert_eq!(level(&maint).await, Level::Maintainer);

        // An agent never promotes, not even for the owner.
        assert_eq!(refused(store.change(&acme, &bot, &sam, Level::Vetted).await), Refused::NotAPerson);

        // Done when: a maintainer promotes a stranger to vetted, who may then file issues.
        assert!(!level(&sam).await.may(super::Ability::FileIssue));
        let promoted = store.change(&acme, &person(&maint), &sam, Level::Vetted).await.expect("promote");
        assert!(level(&sam).await.may(super::Ability::FileIssue));
        assert_eq!(promoted.action.principal, person(&maint));
        assert_eq!(promoted.action.target, target(&acme, &sam));
        let log = actions.log(&target(&acme, &sam), action::MAX_LOG).await.expect("log");
        assert_eq!(log, vec![promoted.clone()], "the promotion shows in the action log");
        assert_eq!(
            store.members(&acme).await.expect("members"),
            vec![(maint.clone(), Level::Maintainer), (owner.clone(), Level::Owner), (sam.clone(), Level::Vetted)]
        );

        // Nobody promotes to their own level or above, nor changes their own.
        let contributor = store.change(&acme, &person(&maint), &sam, Level::Contributor).await.expect("contributor");
        store.change(&acme, &person(&maint), &sam, Level::Collaborator).await.expect("collaborator");
        assert!(matches!(refused(store.change(&acme, &person(&maint), &sam, Level::Maintainer).await), Refused::NotAbove { .. }));
        assert_eq!(refused(store.change(&acme, &person(&sam), &sam, Level::Maintainer).await), Refused::OwnLevel);
        assert_eq!(refused(store.change(&acme, &person(&maint), &maint, Level::Stranger).await), Refused::OwnLevel);
        assert!(matches!(refused(store.change(&acme, &person(&maint), &sam, Level::Collaborator).await), Refused::Unchanged { .. }));

        // A demotion may drop several levels; undoing it restores exactly the level before.
        let dropped = store.change(&acme, &person(&maint), &sam, Level::Stranger).await.expect("demote");
        assert_eq!(level(&sam).await, Level::Stranger);
        assert_eq!(refused(store.undo(&acme, &bot, dropped.id).await), Refused::NotAPerson);
        let undone = store.undo(&acme, &person(&owner), dropped.id).await.expect("undo");
        assert_eq!(level(&sam).await, Level::Collaborator);
        assert_eq!(undone.action.step, Step::Undo { of: dropped.id, undo: "from collaborator to stranger".into() });
        assert_eq!(actions.state(dropped.id).await.expect("state"), Some(State::Reversible { undone_by: Some(undone.id) }));
        // Undone once; the undo can itself be undone, which redoes the demotion.
        assert_eq!(refused(store.undo(&acme, &person(&owner), dropped.id).await), Refused::Overtaken { who: sam.clone(), by: undone.id });
        let redo = store.undo(&acme, &person(&owner), undone.id).await.expect("redo");
        assert_eq!(level(&sam).await, Level::Stranger);
        assert_eq!(actions.state(dropped.id).await.expect("state"), Some(State::Redone { by: redo.id }));

        // An overtaken change isn't undone: the promotion to vetted was followed by others.
        assert_eq!(
            refused(store.undo(&acme, &person(&owner), promoted.id).await),
            Refused::Overtaken { who: sam.clone(), by: contributor.id }
        );
        // Undoing the latest promotion restores the level before it.
        let again = store.change(&acme, &person(&maint), &sam, Level::Vetted).await.expect("promote");
        let back = store.undo(&acme, &person(&maint), again.id).await.expect("undo");
        assert_eq!(level(&sam).await, Level::Stranger);
        assert_eq!(refused(store.undo(&acme, &person(&maint), again.id).await), Refused::Overtaken { who: sam.clone(), by: back.id });

        // Only this tenant's changes are undone here, and only changes of level.
        assert_eq!(refused(store.undo(&other, &person(&owner), again.id).await), Refused::NotAChange(again.id));
        let set = actions
            .append(&action::Action::done(person(&owner), "settings.set", "acme/widgets", "trust=local").expect("ok"))
            .await
            .expect("append");
        assert_eq!(refused(store.undo(&acme, &person(&owner), set.id).await), Refused::NotAChange(set.id));
        assert_eq!(refused(store.undo(&acme, &person(&owner), 1_000_000).await), Refused::NotAChange(1_000_000));

        // Another tenant is founded on its own.
        store.found(&other, &sam).await.expect("found");
        assert_eq!(store.level(&other, &sam).await.expect("level"), Level::Owner);
        assert_eq!(level(&sam).await, Level::Stranger);

        // Unknown is not a level anyone is moved to.
        assert_eq!(refused(store.change(&acme, &person(&owner), &sam, Level::Unknown).await), Refused::NotARung);

        trust_entries_are_the_trust_stores_alone(store, actions).await;
        an_owner_makes_another_owner_and_nobody_lowers_one(store, actions).await;
        nobody_changes_their_own_level(store).await;
        agents_have_levels_never_above_their_person(store, actions).await;
        an_agent_stays_below_owner_and_an_undo_keeps_it_below_its_person(store).await;
        an_undo_overtaken_back_to_the_same_level_is_refused(store).await;
        a_name_is_one_person_whatever_its_case(store).await;
    }

    /// The tenant `name` founded by `olive`, with `max` a maintainer.
    async fn ladder(store: &dyn Store, tenant: &str) -> (Name, Principal, Principal) {
        let tenant = name(tenant);
        store.found(&tenant, &name("olive")).await.expect("found");
        let olive = Principal::person(name("olive"));
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&tenant, &olive, &name("max"), to).await.expect("one step");
        }
        (tenant, olive, Principal::person(name("max")))
    }

    /// Only the trust store writes `trust.*` entries (review F2): a forged change of level appended to
    /// the action log is refused, and so is a plain undo of a real one, which would leave the log and
    /// the level apart. The trust store's own undo of it still works.
    pub async fn trust_entries_are_the_trust_stores_alone(store: &dyn Store, actions: &dyn action::Store) {
        let (tenant, olive, max) = ladder(store, "forged").await;
        let sam = name("sam");
        let forged = action::Action::done(max.clone(), VERB, &target(&tenant, &sam), "from stranger to collaborator").expect("ok");
        assert_eq!(actions.append(&forged).await, Err(action::AppendError::Refused(action::Refused::Reserved(VERB.into()))));
        let other = action::Action::done(max.clone(), "trust.grant", &target(&tenant, &sam), "x").expect("ok");
        assert!(matches!(actions.append(&other).await, Err(action::AppendError::Refused(action::Refused::Reserved(_)))));

        let real = store.change(&tenant, &max, &sam, Level::Vetted).await.expect("promote");
        let plain = action::Action::undo(olive.clone(), &real, "from stranger to vetted").expect("ok");
        assert_eq!(actions.append(&plain).await, Err(action::AppendError::Refused(action::Refused::Reserved(VERB.into()))));
        assert_eq!(actions.state(real.id).await.expect("state"), Some(State::Reversible { undone_by: None }));
        assert_eq!(store.level(&tenant, &sam).await.expect("level"), Level::Vetted);
        store.undo(&tenant, &olive, real.id).await.expect("the trust store's undo");
        assert_eq!(store.level(&tenant, &sam).await.expect("level"), Level::Stranger);
    }

    /// Decided 2026-12-20, rule 4: an owner may make someone else an owner, the exception to rule 1. It
    /// is one step (a maintainer), by an owner only, and entered in the action log. Nobody lowers an
    /// owner, not even another owner (the decision is silent on that, so it is refused), and so the
    /// promotion to owner can't be undone either.
    pub async fn an_owner_makes_another_owner_and_nobody_lowers_one(store: &dyn Store, actions: &dyn action::Store) {
        let (tenant, olive, max) = ladder(store, "owners").await;
        let (mia, sam) = (name("mia"), name("sam"));
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&tenant, &olive, &mia, to).await.expect("one step");
        }
        // A maintainer is above neither the old nor the new level: refused.
        let by_max = store.change(&tenant, &max, &mia, Level::Owner).await;
        assert!(matches!(refused(by_max), Refused::NotAbove { level: Level::Maintainer, to: Level::Owner, .. }));
        // The exception is one step, from maintainer.
        assert_eq!(
            refused(store.change(&tenant, &olive, &sam, Level::Owner).await),
            Refused::Skips { from: Level::Stranger, to: Level::Owner }
        );
        // An owner makes max an owner; max, an owner now, makes mia one.
        let made = store.change(&tenant, &olive, &name("max"), Level::Owner).await.expect("an owner makes an owner");
        assert_eq!(made.action.principal, olive);
        assert_eq!(made.action.target, target(&tenant, &name("max")));
        assert_eq!(store.level(&tenant, &name("max")).await.expect("level"), Level::Owner);
        let second = store.change(&tenant, &max, &mia, Level::Owner).await.expect("the new owner makes an owner");
        assert_eq!(store.level(&tenant, &mia).await.expect("level"), Level::Owner);
        assert_eq!(actions.log(&target(&tenant, &mia), action::MAX_LOG).await.expect("log").first(), Some(&second));
        // Nobody lowers an owner: not another owner, not by an undo, not the founder's own entry.
        for who in ["olive", "max", "mia"] {
            for by in [&olive, &max] {
                if by.user().as_str() == who {
                    continue;
                }
                let lowered = store.change(&tenant, by, &name(who), Level::Maintainer).await;
                assert_eq!(refused(lowered), Refused::OwnerStays, "{by} lowering {who}");
            }
        }
        assert_eq!(refused(store.undo(&tenant, &olive, made.id).await), Refused::OwnerStays);
        assert_eq!(refused(store.undo(&tenant, &max, second.id).await), Refused::OwnerStays);
        assert_eq!(store.level(&tenant, &name("max")).await.expect("level"), Level::Owner);
        // An owner doesn't take owner twice, nor lower or raise themself.
        assert!(matches!(refused(store.change(&tenant, &olive, &name("max"), Level::Owner).await), Refused::Unchanged { .. }));
        assert_eq!(refused(store.change(&tenant, &olive, &name("olive"), Level::Maintainer).await), Refused::OwnLevel);
        // Neither can an agent make an owner, for an owner or alone.
        let bot = Principal::agent(name("waaagh"), name("olive"), name("g1"));
        assert_eq!(refused(store.change(&tenant, &bot, &sam, Level::Vetted).await), Refused::NotAPerson);
    }

    /// Decided 2026-12-20, rule 1: nobody changes their own level, by a change, by an undo of an
    /// earlier change, or through an agent acting for them.
    pub async fn nobody_changes_their_own_level(store: &dyn Store) {
        let (tenant, olive, max) = ladder(store, "selfish").await;
        let sam = name("sam");
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator] {
            store.change(&tenant, &max, &sam, to).await.expect("one step");
        }
        let person = |n: &str| Principal::person(name(n));
        // Every person, to every level, by themself: refused, and the level is what it was.
        for who in ["olive", "max", "sam", "nobody"] {
            let before = store.level(&tenant, &name(who)).await.expect("level");
            for to in Level::ALL {
                let own = store.change(&tenant, &person(who), &name(who), *to).await;
                assert!(matches!(own, Err(ChangeError::Refused(_))), "{who} to {to}: {own:?}");
            }
            assert_eq!(store.level(&tenant, &name(who)).await.expect("level"), before, "{who}");
        }
        // Undoing: sam demoted by max, then sam can't undo it. Nor undo a promotion that raised sam.
        let demoted = store.change(&tenant, &max, &sam, Level::Contributor).await.expect("demote");
        assert_eq!(refused(store.undo(&tenant, &person("sam"), demoted.id).await), Refused::OwnLevel);
        let promoted = store.change(&tenant, &max, &sam, Level::Collaborator).await.expect("promote");
        assert_eq!(refused(store.undo(&tenant, &person("sam"), promoted.id).await), Refused::OwnLevel);
        // Max, a maintainer, can't undo the change that made max one either: olive's own entry.
        let own = store.change(&tenant, &olive, &name("max"), Level::Collaborator).await.expect("olive demotes max");
        assert_eq!(refused(store.undo(&tenant, &person("max"), own.id).await), Refused::OwnLevel);
        assert_eq!(store.level(&tenant, &name("max")).await.expect("level"), Level::Collaborator);
        store.undo(&tenant, &olive, own.id).await.expect("someone else undoes it");
        // An agent acting for someone changes no level, theirs included, by a change or an undo.
        for (agent, user) in [("waaagh", "olive"), ("waaagh", "max"), ("waaagh", "sam")] {
            let bot = Principal::agent(name(agent), name(user), name("g1"));
            assert_eq!(refused(store.change(&tenant, &bot, &name(user), Level::Stranger).await), Refused::NotAPerson);
            assert_eq!(refused(store.change(&tenant, &bot, &name(user), Level::Vetted).await), Refused::NotAPerson);
            assert_eq!(refused(store.undo(&tenant, &bot, promoted.id).await), Refused::NotAPerson);
        }
        // A person can't take an agent's name to act as one.
        let impostor = Principal::person(name("waaagh@olive"));
        assert_eq!(refused(store.change(&tenant, &impostor, &name("sam"), Level::Vetted).await), Refused::NotAPersonName);
        assert_eq!(store.level(&tenant, &sam).await.expect("level"), Level::Collaborator);
    }

    /// Decided 2026-12-20, rule 5: each agent has its own level, never above its person's, also after
    /// the person's level is lowered. It is changed by the same rules, so by a person above both ends.
    pub async fn agents_have_levels_never_above_their_person(store: &dyn Store, actions: &dyn action::Store) {
        let (tenant, olive, max) = ladder(store, "agents").await;
        let (sam, bot) = (name("sam"), name("waaagh"));
        let kept = super::agent_subject(&bot, &sam).expect("a name");
        assert_eq!(kept.as_str(), "waaagh@sam");
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator] {
            store.change(&tenant, &max, &sam, to).await.expect("one step");
        }
        // An agent with no level is a stranger, whatever its person is.
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Stranger);
        // Never above its person's, when set: sam is a collaborator, so a maintainer is too high.
        let first = store.change(&tenant, &olive, &kept, Level::Vetted).await.expect("one step");
        for to in [Level::Contributor, Level::Collaborator] {
            store.change(&tenant, &olive, &kept, to).await.expect("one step");
        }
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Collaborator);
        let too_high = store.change(&tenant, &olive, &kept, Level::Maintainer).await;
        assert_eq!(
            refused(too_high),
            Refused::AboveItsPerson { agent: bot.clone(), person: sam.clone(), to: Level::Maintainer, above: Level::Collaborator }
        );
        // The same rules as any level: a person above both ends, never an agent, never itself.
        assert_eq!(
            refused(store.change(&tenant, &Principal::agent(bot.clone(), olive.user().clone(), name("g1")), &kept, Level::Vetted).await),
            Refused::NotAPerson
        );
        let by_itself = Principal::agent(bot.clone(), sam.clone(), name("g1"));
        assert_eq!(refused(store.change(&tenant, &by_itself, &kept, Level::Owner).await), Refused::NotAPerson);
        let by_sam = store.change(&tenant, &Principal::person(sam.clone()), &kept, Level::Contributor).await;
        assert!(by_sam.is_err(), "sam is no higher than the agent's level: {by_sam:?}");
        // Its entry is in the action log under its own name, by whoever changed it.
        let log = actions.log(&target(&tenant, &kept), action::MAX_LOG).await.expect("log");
        assert_eq!(log.len(), 3);
        assert_eq!(log.last(), Some(&first));
        // Lowering the person lowers the agent with them, and nothing has to be written for it.
        store.change(&tenant, &max, &sam, Level::Vetted).await.expect("demote");
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Vetted);
        assert!(store.members(&tenant).await.expect("members").contains(&(kept.clone(), Level::Vetted)));
        store.change(&tenant, &max, &sam, Level::Stranger).await.expect("demote");
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Stranger);
        assert!(store.members(&tenant).await.expect("members").iter().all(|(w, _)| *w != kept));
        // No level for an agent whose person is a stranger, whatever is stored: it never rises above.
        let again = store.change(&tenant, &olive, &kept, Level::Vetted).await;
        assert!(matches!(refused(again), Refused::AboveItsPerson { .. } | Refused::Unchanged { .. }));
        // The agent's level is read through its principal.
        let acting = Principal::agent(bot, sam, name("g1"));
        assert_eq!(super::subject_of(&acting).expect("a name"), kept);
        assert_eq!(store.level(&tenant, &super::subject_of(&acting).expect("a name")).await.expect("level"), Level::Stranger);
    }

    /// An owner makes another person an owner, never an agent, even their own (`waaagh@olive`): nothing
    /// lowers an owner, so it would stay one for good. And an undo restores no agent level above its
    /// person's, as a change would not set one.
    pub async fn an_agent_stays_below_owner_and_an_undo_keeps_it_below_its_person(store: &dyn Store) {
        let (tenant, olive, max) = ladder(store, "agentcap").await;
        let (sam, bot) = (name("sam"), name("waaagh"));
        // Olive's own agent climbs to maintainer and no further, though its person is an owner.
        let mine = super::agent_subject(&bot, olive.user()).expect("a name");
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&tenant, &olive, &mine, to).await.expect("one step");
        }
        assert!(matches!(refused(store.change(&tenant, &olive, &mine, Level::Owner).await), Refused::NotAbove { .. }));
        assert_eq!(store.level(&tenant, &mine).await.expect("level"), Level::Maintainer);
        // The same for the agent of another owner.
        store.change(&tenant, &olive, max.user(), Level::Owner).await.expect("an owner makes an owner");
        let theirs = super::agent_subject(&bot, max.user()).expect("a name");
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&tenant, &olive, &theirs, to).await.expect("one step");
        }
        assert!(matches!(refused(store.change(&tenant, &olive, &theirs, Level::Owner).await), Refused::NotAbove { .. }));
        assert_eq!(store.level(&tenant, &theirs).await.expect("level"), Level::Maintainer);

        // sam is a collaborator and so is their agent; olive lowers the agent, then sam goes below it.
        let kept = super::agent_subject(&bot, &sam).expect("a name");
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator] {
            store.change(&tenant, &olive, &sam, to).await.expect("one step");
            store.change(&tenant, &olive, &kept, to).await.expect("one step");
        }
        let lowered = store.change(&tenant, &olive, &kept, Level::Vetted).await.expect("lower the agent");
        store.change(&tenant, &olive, &sam, Level::Vetted).await.expect("lower sam");
        // Restoring the agent's collaborator would put it above sam's vetted: refused, and nothing stored.
        let undone = store.undo(&tenant, &olive, lowered.id).await;
        assert!(matches!(refused(undone), Refused::AboveItsPerson { to: Level::Collaborator, above: Level::Vetted, .. }));
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Vetted);
        // With sam back up, the same undo works.
        store.change(&tenant, &olive, &sam, Level::Contributor).await.expect("raise sam");
        store.change(&tenant, &olive, &sam, Level::Collaborator).await.expect("raise sam");
        store.undo(&tenant, &olive, lowered.id).await.expect("undo");
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Collaborator);
    }

    /// Review F3: D demotes sam, E promotes and F demotes back to the level D set. Undoing D is refused,
    /// though the level is again the one D set: E and F changed it since. Undoing F still works.
    pub async fn an_undo_overtaken_back_to_the_same_level_is_refused(store: &dyn Store) {
        let (tenant, olive, max) = ladder(store, "aba").await;
        let sam = name("sam");
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator] {
            store.change(&tenant, &olive, &sam, to).await.expect("one step");
        }
        let d = store.change(&tenant, &max, &sam, Level::Stranger).await.expect("D");
        let e = store.change(&tenant, &olive, &sam, Level::Vetted).await.expect("E");
        let f = store.change(&tenant, &olive, &sam, Level::Stranger).await.expect("F");
        assert_eq!(refused(store.undo(&tenant, &olive, d.id).await), Refused::Overtaken { who: sam.clone(), by: e.id });
        assert_eq!(store.level(&tenant, &sam).await.expect("level"), Level::Stranger);
        store.undo(&tenant, &olive, f.id).await.expect("undo F");
        assert_eq!(store.level(&tenant, &sam).await.expect("level"), Level::Vetted);
    }

    /// Review F6: names are lowercased, so `Sam` and `sam` are one person with one level.
    pub async fn a_name_is_one_person_whatever_its_case(store: &dyn Store) {
        let (tenant, _, max) = ladder(store, "case").await;
        store.change(&tenant, &max, &name("Sam"), Level::Vetted).await.expect("promote");
        assert_eq!(store.level(&tenant, &name("sam")).await.expect("level"), Level::Vetted);
        let demoted = store.change(&tenant, &max, &name("SAM"), Level::Stranger).await.expect("demote");
        assert_eq!(demoted.action.target, target(&tenant, &name("sam")));
        assert_eq!(store.level(&tenant, &name("Sam")).await.expect("level"), Level::Stranger);
        assert!(store.members(&tenant).await.expect("members").iter().all(|(w, _)| w.as_str() != "sam"));
    }
}

#[cfg(test)]
#[expect(clippy::arithmetic_side_effects, reason = "test code: small counts")]
mod tests {
    use super::*;
    use mek_core::clock::Fake;

    fn name(n: &str) -> Name {
        Name::new(n).expect("a name")
    }

    fn stores() -> (MemStore, Arc<action::MemStore>) {
        let actions = Arc::new(action::MemStore::new(Arc::new(Fake::default())));
        (MemStore::new(actions.clone()), actions)
    }

    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        let (store, actions) = stores();
        conformance::run(&store, actions.as_ref()).await;
    }

    #[tokio::test]
    async fn trust_entries_are_written_only_by_the_trust_store() {
        let (store, actions) = stores();
        conformance::trust_entries_are_the_trust_stores_alone(&store, actions.as_ref()).await;
    }

    #[tokio::test]
    async fn an_undo_overtaken_back_to_the_same_level_is_refused() {
        conformance::an_undo_overtaken_back_to_the_same_level_is_refused(&stores().0).await;
    }

    #[tokio::test]
    async fn an_owner_makes_another_owner_and_nobody_lowers_one() {
        let (store, actions) = stores();
        conformance::an_owner_makes_another_owner_and_nobody_lowers_one(&store, actions.as_ref()).await;
    }

    #[tokio::test]
    async fn nobody_changes_their_own_level() {
        conformance::nobody_changes_their_own_level(&stores().0).await;
    }

    #[tokio::test]
    async fn an_agent_stays_below_owner_and_an_undo_keeps_it_below_its_person() {
        conformance::an_agent_stays_below_owner_and_an_undo_keeps_it_below_its_person(&stores().0).await;
    }

    #[tokio::test]
    async fn agents_have_levels_never_above_their_person() {
        let (store, actions) = stores();
        conformance::agents_have_levels_never_above_their_person(&store, actions.as_ref()).await;
    }

    /// The rule on its own, for every pair of levels and each kind of actor: above both ends, one
    /// step up, never one's own, and the owner's one exception.
    #[test]
    fn the_rule_for_every_pair_of_levels() {
        let (olive, sam) = (name("olive"), name("sam"));
        let person = |n: &Name| Principal::person(n.clone());
        for by in Level::ALL {
            for from in Level::ALL {
                for to in Level::ALL.iter().filter(|t| *t != from) {
                    let got = check(&person(&olive), *by, &sam, *from, *to, false);
                    let one_step = to < from || from.up() == Some(*to);
                    let above = from != &Level::Owner && by > from && by > to;
                    let owner_makes_owner = *to == Level::Owner && *by == Level::Owner;
                    let allowed = one_step && (above || owner_makes_owner);
                    assert_eq!(got.is_ok(), allowed, "{by} moving {from} to {to}: {got:?}");
                    // An agent's name is not another person: no exception, even for its owner's.
                    let agent = name("waaagh@olive");
                    let for_agent = check(&person(&name("max")), *by, &agent, *from, *to, false);
                    assert_eq!(for_agent.is_ok(), one_step && above, "{by} moving the agent {from} to {to}: {for_agent:?}");
                    // Never one's own, whatever the levels.
                    assert_eq!(check(&person(&olive), *by, &olive, *from, *to, false), Err(Refused::OwnLevel));
                    // Never an agent, whatever the levels, its person's included.
                    let bot = Principal::agent(name("waaagh"), olive.clone(), name("g1"));
                    assert_eq!(check(&bot, *by, &sam, *from, *to, false), Err(Refused::NotAPerson));
                }
            }
        }
    }

    #[tokio::test]
    async fn sam_and_lowercase_sam_are_one_person() {
        conformance::a_name_is_one_person_whatever_its_case(&stores().0).await;
    }

    /// A level a newer mek stored grants nothing, is not a rung, and its holder isn't changed or undone
    /// here (the Postgres store reads one: e2e `trust_level_from_a_newer_mek_on_test_backend`).
    #[test]
    fn an_unknown_level_is_not_a_stranger() {
        assert_eq!(Level::stored("architect"), Level::Unknown);
        assert_eq!(Level::stored("vetted"), Level::Vetted);
        assert_eq!(Level::named(Level::Unknown.name()), None);
        assert!(Level::Unknown < Level::Stranger && Level::Unknown.up().is_none());
        assert!(!Level::Unknown.may(Ability::Request));
        let (tenant, sam) = (name("acme"), name("sam"));
        let olive = Principal::person(name("olive"));
        let change = plan_change(&tenant, &olive, Level::Owner, &sam, Level::Unknown, Level::Vetted, None).map(|p| p.to);
        assert_eq!(change, Err(Refused::UnknownLevel { who: sam.clone() }.into()));
        let to_unknown = plan_change(&tenant, &olive, Level::Owner, &sam, Level::Vetted, Level::Unknown, None).map(|p| p.to);
        assert_eq!(to_unknown, Err(Refused::NotARung.into()));
        // An actor at an unknown level changes nobody.
        assert!(matches!(check(&olive, Level::Unknown, &sam, Level::Stranger, Level::Vetted, false), Err(Refused::NotAbove { .. })));
        let entry = Entry {
            id: 7,
            at_ms: 0,
            action: Action::done(olive.clone(), VERB, &target(&tenant, &sam), "from vetted to stranger").expect("ok"),
        };
        let undo = plan_undo(&tenant, &olive, &entry, None, None, |w| if *w == sam { Level::Unknown } else { Level::Owner }).map(|p| p.to);
        assert_eq!(undo, Err(Refused::UnknownLevel { who: sam }.into()));
    }

    #[test]
    fn each_level_may_what_the_ones_below_may() {
        use Ability::*;
        let first = |a| Level::ALL.iter().copied().find(|l| l.may(a)).expect("someone may");
        assert_eq!(first(Request), Level::Stranger);
        assert_eq!(first(FileIssue), Level::Vetted);
        assert_eq!(first(OpenChangeRequest), Level::Contributor);
        assert_eq!(first(Review), Level::Collaborator);
        assert_eq!(first(Merge), Level::Maintainer);
        assert_eq!(first(Moderate), Level::Maintainer);
        for a in [Request, FileIssue, OpenChangeRequest, Review, Merge, Moderate] {
            assert!(Level::ALL.windows(2).all(|w| !w[0].may(a) || w[1].may(a)), "{a:?}");
        }
        assert!(Level::ALL.windows(2).all(|w| w[0] < w[1] && w[0].up() == Some(w[1])));
        assert_eq!(Level::Owner.up(), None);
        for l in Level::ALL {
            assert_eq!(Level::named(l.name()), Some(*l));
        }
    }

    #[test]
    fn reversals_read_back_what_they_wrote() {
        for from in Level::ALL {
            for to in Level::ALL {
                let r = Reversal { from: *from, to: *to };
                assert_eq!(Reversal::parse(&r.text()), Some(r));
            }
        }
        for bad in ["", "from owner", "from owner to", "from owner to king", "from owner to stranger x", "to owner from stranger"] {
            assert_eq!(Reversal::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn targets_name_their_tenant() {
        let (acme, sam) = (name("acme"), name("sam"));
        assert_eq!(subject(&acme, &target(&acme, &sam)), Some(sam.clone()));
        assert_eq!(subject(&name("acm"), &target(&acme, &sam)), None);
        assert_eq!(subject(&acme, "acme/widgets"), None);
        assert_eq!(subject(&acme, "trust/acme/a/b"), None);
    }

    /// Random changes and undos, by people and an agent, against the memory store, checked against a
    /// model of the ladder written apart from [`check`]: no promotion skips a level, an agent never
    /// changes one, whoever changes a level is above both ends (an owner may make an owner; nobody lowers one or
    /// changes their own), an undo restores exactly the level
    /// before, once, and only while no later change of that person's level was accepted (even one back
    /// to the same level); the action log holds exactly what was
    /// accepted, and replaying it gives every level.
    mod model {
        use super::*;
        use crate::action::Store as _;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        const PEOPLE: [&str; 4] = ["p0", "p1", "p2", "p3"];

        #[derive(Clone, Debug)]
        enum Op {
            /// `by` 0 to 3 is a person, 4 an agent for person 0. `to` 0 to 5 is a level, 6 and up the
            /// one above `who`'s now, so climbs are common.
            Change {
                by: u8,
                who: u8,
                to: u8,
            },
            Undo {
                by: u8,
                pick: u8,
            },
        }

        fn ops() -> Gen<Vec<Op>> {
            // The owner acts more often than anyone else: most changes need someone high up.
            let by = || gens::frequency([(3, gens::constant(0)), (4, gens::u8_range(1..=4))]);
            let op = gens::frequency([
                (6, gens::tuple((by(), gens::u8_range(0..=3), gens::u8_range(0..=9))).map(|(by, who, to)| Op::Change { by, who, to })),
                (2, gens::tuple((by(), gens::u8_range(0..=u8::MAX))).map(|(by, pick)| Op::Undo { by, pick })),
            ]);
            gens::vec(op, 0..=80)
        }

        fn principal(by: u8) -> Principal {
            match by {
                4 => Principal::agent(name("waaagh"), name(PEOPLE[0]), name("g1")),
                n => Principal::person(name(PEOPLE[usize::from(n)])),
            }
        }

        fn rank(l: Level) -> usize {
            Level::ALL.iter().position(|x| *x == l).expect("a level")
        }

        /// The model's own rule: a person, not changing their own level, strictly above both ends and
        /// above no owner's; up by one unless restoring. The exception: an owner makes someone an owner.
        fn allowed(by: &Principal, by_level: Level, who: &Name, from: Level, to: Level, restoring: bool) -> bool {
            let person = matches!(by, Principal::Person { .. });
            let step = restoring || to <= from || rank(to) == rank(from) + 1;
            let above = from != Level::Owner && rank(by_level) > rank(from).max(rank(to));
            let makes_owner = !restoring && to == Level::Owner && by_level == Level::Owner;
            person && by.user() != who && from != to && step && (above || makes_owner)
        }

        #[test]
        fn the_ladder_is_climbed_one_step_and_undo_restores() {
            property(ops(), |cx, ops: Vec<Op>| {
                let (store, actions) = stores();
                let rt = tokio::runtime::Builder::new_current_thread().build().expect("rt");
                let tenant = name("acme");
                rt.block_on(store.found(&tenant, &name(PEOPLE[0]))).expect("found");
                // The model: each person's level, and each accepted change in order (entry, whose, from, to).
                let mut model: BTreeMap<Name, Level> = BTreeMap::from([(name(PEOPLE[0]), Level::Owner)]);
                let mut changes: Vec<(Entry, Name, Level, Level)> = Vec::new();
                let mut accepted = 0usize;
                let get = |m: &BTreeMap<Name, Level>, w: &Name| m.get(w).copied().unwrap_or(Level::Stranger);
                for op in &ops {
                    match op {
                        Op::Change { by, who, to } => {
                            let (by, who) = (principal(*by), name(PEOPLE[usize::from(*who)]));
                            let from = get(&model, &who);
                            let to = Level::ALL.get(usize::from(*to)).copied().unwrap_or_else(|| from.up().unwrap_or(from));
                            let expect = allowed(&by, get(&model, by.user()), &who, from, to, false);
                            match rt.block_on(store.change(&tenant, &by, &who, to)) {
                                Ok(entry) => {
                                    prop_assert!(expect, "accepted {by} moving {who} {from} to {to}");
                                    prop_assert!(to <= from || from.up() == Some(to), "skipped a level");
                                    model.insert(who.clone(), to);
                                    changes.push((entry, who, from, to));
                                    accepted += 1;
                                    cx.collect(if to > from { "promoted" } else { "demoted" });
                                }
                                Err(ChangeError::Refused(why)) => {
                                    prop_assert!(!expect, "refused {by} moving {who} {from} to {to}: {why}");
                                    cx.collect(match why {
                                        Refused::NotAPerson => "an agent refused",
                                        Refused::Skips { .. } => "a skip refused",
                                        _ => "refused",
                                    });
                                }
                                Err(e) => panic!("store: {e}"),
                            }
                        }
                        Op::Undo { by, pick } => {
                            if changes.is_empty() {
                                continue;
                            }
                            let i = usize::from(*pick) % changes.len();
                            let (entry, who, from, to) = changes[i].clone();
                            let by = principal(*by);
                            // The model's rule: undone only while it is the latest accepted change of
                            // that person's level (its own undo is a later one), whatever the level now.
                            let latest = changes[i + 1..].iter().all(|c| c.1 != who);
                            let now = get(&model, &who);
                            if latest {
                                prop_assert_eq!(now, to, "the latest change set the level");
                            }
                            let expect = latest && allowed(&by, get(&model, by.user()), &who, to, from, true);
                            match rt.block_on(store.undo(&tenant, &by, entry.id)) {
                                Ok(u) => {
                                    prop_assert!(expect, "accepted {by} undoing {entry:?}");
                                    prop_assert_eq!(rt.block_on(store.level(&tenant, &who)).expect("level"), from, "restored exactly");
                                    model.insert(who.clone(), from);
                                    changes.push((u, who, to, from));
                                    accepted += 1;
                                    cx.collect("undone");
                                }
                                Err(ChangeError::Refused(why)) => {
                                    prop_assert!(!expect, "refused {by} undoing {entry:?}: {why}");
                                    cx.collect(if !latest && now == to {
                                        "an undo overtaken back to its level refused"
                                    } else {
                                        "an undo refused"
                                    });
                                }
                                Err(e) => panic!("store: {e}"),
                            }
                        }
                    }
                    // Every level is the model's.
                    for p in PEOPLE {
                        let p = name(p);
                        prop_assert_eq!(rt.block_on(store.level(&tenant, &p)).expect("level"), get(&model, &p), "{p}");
                    }
                }
                // The action log holds the founding and every accepted change, each by a person, and
                // replaying the reversals it records gives every level.
                let mut replayed: BTreeMap<Name, Level> = BTreeMap::new();
                let mut total = 0usize;
                for p in PEOPLE {
                    let p = name(p);
                    let log = rt.block_on(actions.log(&target(&tenant, &p), action::MAX_LOG)).expect("log");
                    total += log.len();
                    for e in log.iter().rev() {
                        prop_assert!(matches!(e.action.principal, Principal::Person { .. }), "an agent in {e:?}");
                        let (Step::Done { undo } | Step::Undo { undo, .. }) = &e.action.step else { panic!("{e:?}") };
                        // An entry's reversal goes back from the level it set.
                        replayed.insert(p.clone(), Reversal::parse(undo.as_str()).expect("a reversal").from);
                    }
                    prop_assert_eq!(replayed.get(&p).copied().unwrap_or(Level::Stranger), get(&model, &p), "replayed {p}");
                }
                prop_assert_eq!(total, accepted + 1);
            })
            .cover("promoted", 30.0)
            // A demotion needs someone promoted first and a lower level drawn: rarer.
            .cover("demoted", 2.0)
            .cover("undone", 5.0)
            .cover("an agent refused", 5.0)
            .cover("a skip refused", 5.0)
            .check();
        }
    }
}
