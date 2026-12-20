//! The trust ladder (docs/platform.md, issue #75): each person's [`Level`] in a tenant, and its
//! changes, each one an entry in the [action log](crate::action) that can be undone.
//!
//! stranger (requests) → vetted (issues) → contributor (change requests) → collaborator (review) →
//! maintainer (merge, moderate) → owner. Someone with no level stored is a stranger. Each level may
//! do what the ones below it may ([`Level::may`]).
//!
//! The rules ([`check`]), the same on every store, until the owner decides otherwise:
//! - Only a person changes a level, never an agent, not even for its person.
//! - A promotion goes up one step: no level is skipped. A demotion may go down any number.
//! - Whoever changes a level is above both the level it was and the level it becomes: a maintainer
//!   promotes up to collaborator and demotes a collaborator; nobody promotes anyone to owner (moving
//!   ownership is an irreversible exception of the action log) nor demotes an owner. So no one
//!   changes their own level.
//! - A tenant's first owner is recorded once, by [`Store::found`], before anyone else has a level.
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

/// Whether `by`, at `level`, may move someone from `from` to `to`. `undo` restores a level an entry
/// left, so it may go up more than one step.
pub fn check(by: &Principal, level: Level, from: Level, to: Level, undo: bool) -> Result<(), Refused> {
    let Principal::Person { user } = by else { return Err(Refused::NotAPerson) };
    if !undo && to > from && from.up() != Some(to) {
        return Err(Refused::Skips { from, to });
    }
    let needs = from.max(to);
    if level <= needs {
        return Err(Refused::NotAbove { by: user.clone(), level, from, to, needs });
    }
    Ok(())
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

/// A change of `who` to `to`, read from the levels as they are.
fn plan_change(tenant: &Name, by: &Principal, by_level: Level, who: &Name, from: Level, to: Level) -> Result<Plan, ChangeError> {
    if to == Level::Unknown {
        return Err(Refused::NotARung.into());
    }
    if from == Level::Unknown {
        return Err(Refused::UnknownLevel { who: who.clone() }.into());
    }
    if from == to {
        return Err(Refused::Unchanged { who: who.clone(), level: to }.into());
    }
    check(by, by_level, from, to, false)?;
    let undo = Reversal { from: to, to: from }.text();
    let action = Action::done(by.clone(), VERB, &target(tenant, who), &undo).map_err(action::Refused::from).map_err(Refused::from)?;
    Ok(Plan { who: who.clone(), action, to })
}

/// The change that reverses `entry`, given the subject's level now and the actor's, and `later`: the
/// first change of the subject's level after `entry` (its undo included), if there is one. A change is
/// undone only while nothing has changed that level since, even back to the same level.
fn plan_undo(
    tenant: &Name,
    by: &Principal,
    entry: &Entry,
    later: Option<u64>,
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
    check(by, level_of(by.user()), back.from, back.to, true)?;
    let redo = Reversal { from: back.to, to: back.from }.text();
    let action = Action::undo(by.clone(), entry, &redo).map_err(action::Refused::from).map_err(Refused::from)?;
    Ok(Plan { who, action, to: back.to })
}

/// The first owner's entry.
fn plan_found(tenant: &Name, owner: &Name) -> Result<Plan, ChangeError> {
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

fn level_in(levels: &BTreeMap<(Name, Name), Level>, tenant: &Name, who: &Name) -> Level {
    levels.get(&(tenant.clone(), who.clone())).copied().unwrap_or(Level::Stranger)
}

impl Store for MemStore {
    fn level<'a>(&'a self, tenant: &'a Name, who: &'a Name) -> BoxFut<'a, Result<Level, StoreError>> {
        Box::pin(async move { Ok(level_in(&self.levels(), tenant, who)) })
    }

    fn members<'a>(&'a self, tenant: &'a Name) -> BoxFut<'a, Result<Vec<(Name, Level)>, StoreError>> {
        Box::pin(async move {
            let levels = self.levels();
            Ok(levels.iter().filter(|((t, _), l)| t == tenant && **l != Level::Stranger).map(|((_, w), l)| (w.clone(), *l)).collect())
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
            let plan = plan_change(tenant, by, level_in(&levels, tenant, by.user()), who, level_in(&levels, tenant, who), to)?;
            self.apply(&mut levels, tenant, plan)
        })
    }

    fn undo<'a>(&'a self, tenant: &'a Name, by: &'a Principal, id: u64) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(async move {
            let mut levels = self.levels();
            let entry = self.actions.get_now(id).ok_or(Refused::NotAChange(id))?;
            let later = self.actions.later_now(VERB, &entry.action.target, entry.id);
            let plan = plan_undo(tenant, by, &entry, later, |w| level_in(&levels, tenant, w))?;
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
        // The founding can't be undone: nobody is above an owner.
        assert!(matches!(refused(store.undo(&acme, &person(&owner), founded.id).await), Refused::NotAbove { .. }));

        // The owner climbs max up the ladder, one step at a time.
        let skip = store.change(&acme, &person(&owner), &maint, Level::Contributor).await;
        assert_eq!(refused(skip), Refused::Skips { from: Level::Stranger, to: Level::Contributor });
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&acme, &person(&owner), &maint, to).await.expect("one step");
        }
        assert_eq!(level(&maint).await, Level::Maintainer);
        assert!(matches!(refused(store.change(&acme, &person(&owner), &maint, Level::Owner).await), Refused::NotAbove { .. }));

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
        assert!(matches!(refused(store.change(&acme, &person(&sam), &sam, Level::Maintainer).await), Refused::NotAbove { .. }));
        assert!(matches!(refused(store.change(&acme, &person(&maint), &maint, Level::Stranger).await), Refused::NotAbove { .. }));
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
        let change = plan_change(&tenant, &olive, Level::Owner, &sam, Level::Unknown, Level::Vetted).map(|p| p.to);
        assert_eq!(change, Err(Refused::UnknownLevel { who: sam.clone() }.into()));
        let to_unknown = plan_change(&tenant, &olive, Level::Owner, &sam, Level::Vetted, Level::Unknown).map(|p| p.to);
        assert_eq!(to_unknown, Err(Refused::NotARung.into()));
        // An actor at an unknown level changes nobody.
        assert!(matches!(check(&olive, Level::Unknown, Level::Stranger, Level::Vetted, false), Err(Refused::NotAbove { .. })));
        let entry = Entry {
            id: 7,
            at_ms: 0,
            action: Action::done(olive.clone(), VERB, &target(&tenant, &sam), "from vetted to stranger").expect("ok"),
        };
        let undo = plan_undo(&tenant, &olive, &entry, None, |w| if *w == sam { Level::Unknown } else { Level::Owner }).map(|p| p.to);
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
    /// changes one, whoever changes a level is above both ends, an undo restores exactly the level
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

        /// The model's own rule: a person strictly above both ends; up by one unless restoring.
        fn allowed(by: &Principal, by_level: Level, from: Level, to: Level, restoring: bool) -> bool {
            let person = matches!(by, Principal::Person { .. });
            let step = restoring || to <= from || rank(to) == rank(from) + 1;
            person && from != to && step && rank(by_level) > rank(from).max(rank(to))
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
                            let expect = allowed(&by, get(&model, by.user()), from, to, false);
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
                            let expect = latest && allowed(&by, get(&model, by.user()), to, from, true);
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
