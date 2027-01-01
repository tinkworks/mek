//! The trust ladder (docs/platform.md, issue #75): each person's [`Level`] in a tenant, and its
//! changes, each one an entry in the [action log](crate::action) that can be undone.
//!
//! stranger (requests) → vetted (issues) → contributor (change requests) → collaborator (review) →
//! maintainer (merge, moderate) → owner. Someone with no level stored is a stranger. Each level may
//! do what the ones below it may ([`Level::may`]).
//!
//! The rules ([`check`]), the same on every store, as the owner decided them on 2026-12-20 (issue #75)
//! and on mek#482 (one owner):
//! - Only a person changes a level, never an agent, not even for its person (nor its own, nor another
//!   agent's of the same person).
//! - Nobody changes their own level, by any path: a change, an undo, or two at once (changes in a
//!   tenant are serialized, and each reads the levels as they are at its turn).
//! - A level is changed only by a maintainer or the owner who is above both the level it was and the
//!   level it becomes: a maintainer promotes up to collaborator and demotes a collaborator or lower.
//!   The one exception (mek#482): a person sets the level of their own agent, up to their own level.
//! - A promotion goes up one step: no level is skipped. A demotion may go down any number.
//! - A tenant has exactly one owner, and the org's owner is the owner of its repositories. No change
//!   or undo sets anyone to owner, and nobody changes the owner's level: there is no exception to the
//!   rule above, since nobody is above the owner. Moving ownership to someone else is a transfer
//!   ([`Store::start_transfer`]).
//! - A tenant's first owner is recorded once, by [`AccountStore::found`], before anyone else has a level:
//!   whoever installs the App. A second `found`, at once or later, is refused ([`Refused::Founded`]).
//! - Each agent has a level of its own, kept under [`agent_subject`] (`agent@person`) and changed by
//!   the same rules. It is never above its person's: not when set, and not after the person's level is
//!   lowered, which lowers the stored level of each of their agents with it, in the same step; it stays
//!   there until someone raises it, and [`Store::level`] still reads the lower of the two.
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
//! An org's ownership moves by a transfer (`transfer.rs`, docs/platform.md): the owner starts one to a
//! maintainer, who accepts it, and then the old owner is a maintainer and the new one the owner, in one step
//! under the same lock, so the tenant never has two owners or none. The rules of [`check`] stand: no change
//! or undo sets an owner.
//!
//! **GitHub's ids (mek#509, owner's decision of 2026-12-21: store the id, refuse on mismatch).** The
//! store keys on lowercased logins, which GitHub lets an account rename and, after a rename or a
//! deletion, lets another account take. So beside a login a row may hold its account's numeric id
//! ([`GithubId`]), and the tenant's: [`AccountStore::found`] writes both on the first owner's row, from the
//! `installation` delivery. A read that comes with ids, [`AccountStore::level_of_account`] (a delivery's), is
//! refused when a stored id is another account's ([`Refused::OtherTenant`], [`Refused::OtherAccount`]),
//! and when a level above stranger has no id stored ([`Refused::Unbound`]): a row written before the ids
//! were, by the version before, or by a change of level that named a login only. Such a row is never
//! bound to the first account that comes with its login, since that may be the next holder. What binds it
//! (mek#540): a grant that names the account ([`Store::change_as`], [`Store::accept_transfer_as`]), with the
//! level in one step, and for an owner from before the ids an operator's [`Store::bind_owner`]. A refusal
//! writes nothing, to the levels or to the action log. [`Store::level`], which the routes read for a token's
//! holder (`MEK_API_TOKENS` names a login, no id, on purpose: docs/platform.md), is the login's level as before. A renamed account is
//! a stranger under its new login: nothing is moved to it, and its old login's row keeps its id, so the
//! next holder of the old login gets nothing from it.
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
mod transfer;
/// The first key of the tenant's advisory lock that every change of level takes, which the vouch store
/// takes too to read a level in the step that uses it.
#[cfg(feature = "postgres")]
pub(crate) use pg::LOCK as TENANT_LOCK;
#[cfg(feature = "postgres")]
pub use pg::PgStore;
pub use transfer::{ACCEPT, Accepted, END, START, Transfer, WITHDRAW, target as transfer_target};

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

/// GitHub's numeric id of an account, a person's or an organization's: it stays with the account through a
/// rename and is never another account's, unlike its login (mek#509).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GithubId(i64);

impl GithubId {
    /// The id a delivery carries; `None` for 0, or one above what Postgres' `bigint` holds, which GitHub doesn't make.
    pub fn new(id: u64) -> Option<GithubId> {
        i64::try_from(id).ok().and_then(GithubId::stored)
    }

    /// An id as a store holds it; `None` for one that isn't an id.
    pub fn stored(id: i64) -> Option<GithubId> {
        (id > 0).then_some(GithubId(id))
    }

    pub fn get(self) -> i64 {
        self.0
    }
}

impl fmt::Display for GithubId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A GitHub account as a delivery names it: the login the store keys on, and the id that stays with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub login: Name,
    pub id: GithubId,
}

impl Account {
    pub fn new(login: Name, id: GithubId) -> Self {
        Account { login, id }
    }
}

/// The accounts a grant is for, as GitHub names them when it is made: the ids behind the tenant's login and
/// the person's (mek#540).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bind {
    pub tenant: GithubId,
    pub who: GithubId,
}

/// A tenant's rows as they are stored, for the operator's backfill of ids (mek#540).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ladder {
    pub tenant: Name,
    /// The tenant's ids on any of its rows: one id, unless the rows were edited by hand.
    pub tenant_ids: Vec<GithubId>,
    /// Every person with a row, by name, with the id stored for them. No agents: they have no account.
    pub people: Vec<(Name, Level, Option<GithubId>)>,
}

impl Ladder {
    fn new(tenant: Name) -> Self {
        Ladder { tenant, tenant_ids: Vec::new(), people: Vec::new() }
    }

    fn add(&mut self, who: Name, level: Level, id: Option<GithubId>, tenant_id: Option<GithubId>) {
        self.tenant_ids.extend(tenant_id.filter(|id| !self.tenant_ids.contains(id)));
        if split(&who).is_none() {
            self.people.push((who, level, id));
        }
    }

    /// The tenant's owner and the id stored for them.
    pub fn owner(&self) -> Option<(&Name, Option<GithubId>)> {
        self.people.iter().find(|(_, level, _)| *level == Level::Owner).map(|(who, _, id)| (who, *id))
    }

    /// Whether [`Store::bind_owner`] may write these two accounts' ids: `owner` is the owner now, and no other
    /// id is stored for either.
    pub fn may_bind_owner(&self, tenant: &Account, owner: &Account) -> Result<(), Refused> {
        if self.tenant_ids.iter().any(|id| *id != tenant.id) {
            return Err(Refused::OtherTenant(tenant.login.clone()));
        }
        match self.owner() {
            Some((who, id)) if *who == owner.login => match id {
                Some(id) if id != owner.id => Err(Refused::OtherAccount(owner.login.clone())),
                _ => Ok(()),
            },
            _ => Err(Refused::NotTheOwner { by: owner.login.clone() }),
        }
    }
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
    #[error("the owner's level is changed by nobody; moving ownership is a transfer")]
    OwnerStays,
    #[error("a tenant has one owner, and no change of level makes another; moving ownership is a transfer")]
    OneOwner,
    #[error("{agent}'s level can't be {to}: its person {person} is {above}")]
    AboveItsPerson { agent: Name, person: Name, to: Level, above: Level },
    #[error("{by} is {level}: only a maintainer or the owner changes a level, and a person their own agent's")]
    NotAMaintainer { by: Name, level: Level },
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
    #[error("{by} is not the owner: only the owner starts or withdraws a transfer")]
    NotTheOwner { by: Name },
    #[error("this transfer is not for you, or there is none")]
    NotTheNewOwner,
    #[error("{who} is {level}: a transfer goes to someone who is a maintainer already")]
    NotKnown { who: Name, level: Level },
    #[error("the owner can't transfer to themself")]
    ToYourself,
    #[error("there is no transfer to withdraw")]
    NoTransfer,
    #[error("the transfer was started by {from}, who is no longer the owner")]
    StaleTransfer { from: Name },
    #[error("{who}'s level changed in action {by}, after this transfer was started: the owner has to start it again")]
    OutlivedTransfer { who: Name, by: u64 },
    #[error("action {0} is not a change of level in this tenant")]
    NotAChange(u64),
    #[error("tenant {0} has an owner already")]
    Founded(Name),
    #[error("tenant {0} is another GitHub account's: a renamed or reused login founds nothing and has no level there")]
    OtherTenant(Name),
    #[error(
        "{0}'s level is another GitHub account's: a renamed or reused login has no level until this one is lowered to stranger and granted again"
    )]
    OtherAccount(Name),
    #[error(
        "{0}'s level has no GitHub account stored, so it counts for nothing that names one: it is never given to whoever holds the login now"
    )]
    Unbound(Name),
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
    // One owner per tenant, made by `found` or an accepted transfer: no change or undo sets anyone to owner, an agent
    // (`waaagh@olive`) included, and nobody is above the owner to change theirs.
    if to == Level::Owner {
        return Err(Refused::OneOwner);
    }
    if !undo && to > from && from.up() != Some(to) {
        return Err(Refused::Skips { from, to });
    }
    if from == Level::Owner {
        return Err(Refused::OwnerStays);
    }
    // The exception to the rules below (owner, mek#482): a person sets the level of their own agent, up
    // to their own level and as any change a step at a time. Never an agent for itself (an agent
    // doesn't act here) or another agent of the same person, nobody else's, and no person's level.
    if split(who).is_some_and(|(_, person)| person == user.as_str()) && to <= level {
        return Ok(());
    }
    let needs = from.max(to);
    if level <= needs {
        return Err(Refused::NotAbove { by: user.clone(), level, from, to, needs });
    }
    if level < Level::Maintainer {
        return Err(Refused::NotAMaintainer { by: user.clone(), level });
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
    /// The stored levels of the person's agents that this change lowers with it, each an entry of its
    /// own in the same transaction (owner, mek#482): they stay lowered until someone raises them.
    lowered: Vec<Lowered>,
    /// The open transfer this change ends, because it lowers its new owner below maintainer.
    ended: Option<Action>,
}

/// One of a person's agents, lowered to the person's new level.
struct Lowered {
    who: Name,
    action: Action,
    to: Level,
}

/// What a change reads around its subject: for an agent's name, its person's level; for a person's, the
/// stored levels of their agents.
#[derive(Default)]
struct Seen {
    person: Option<Level>,
    agents: Vec<(Name, Level)>,
    /// The tenant's open transfer, read for a person's name: lowering its new owner ends it.
    transfer: Option<Transfer>,
}

/// The agents of a person whose stored level is above `to`, lowered to it by `by`, as entries of the log.
fn lower_agents(tenant: &Name, by: &Principal, to: Level, seen: &Seen) -> Result<Vec<Lowered>, ChangeError> {
    let mut out = Vec::new();
    for (agent, stored) in &seen.agents {
        if *stored == Level::Unknown || *stored <= to {
            continue;
        }
        let undo = Reversal { from: to, to: *stored }.text();
        let action = Action::done(by.clone(), VERB, &target(tenant, agent), &undo).map_err(action::Refused::from).map_err(Refused::from)?;
        out.push(Lowered { who: agent.clone(), action, to });
    }
    Ok(out)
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

/// A change of `who` to `to`, read from the levels as they are (`seen`).
fn plan_change(
    tenant: &Name,
    by: &Principal,
    by_level: Level,
    who: &Name,
    from: Level,
    to: Level,
    seen: &Seen,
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
    above_its_person(who, to, seen.person)?;
    let undo = Reversal { from: to, to: from }.text();
    let action = Action::done(by.clone(), VERB, &target(tenant, who), &undo).map_err(action::Refused::from).map_err(Refused::from)?;
    let lowered = lower_agents(tenant, by, to, seen)?;
    let ended = transfer::ends(tenant, by, seen, who, to)?;
    Ok(Plan { who: who.clone(), action, to, lowered, ended })
}

/// The change that reverses `entry`, given the subject's level now and the actor's, and `later`: the
/// first change of the subject's level after `entry` (its undo included), if there is one. A change is
/// undone only while nothing has changed that level since, even back to the same level. `person` is the
/// level of the person an agent's name belongs to (in `seen`), as for [`plan_change`]: restoring an agent's
/// level above it is refused, as setting it would be.
fn plan_undo(
    tenant: &Name,
    by: &Principal,
    entry: &Entry,
    later: Option<u64>,
    seen: &Seen,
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
    above_its_person(&who, back.to, seen.person)?;
    let redo = Reversal { from: back.to, to: back.from }.text();
    let action = Action::undo(by.clone(), entry, &redo).map_err(action::Refused::from).map_err(Refused::from)?;
    // An undo that lowers a person lowers their agents too; one that raises them raises nobody's.
    let lowered = lower_agents(tenant, by, back.to, seen)?;
    let ended = transfer::ends(tenant, by, seen, &who, back.to)?;
    Ok(Plan { who, action, to: back.to, lowered, ended })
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
    Ok(Plan { who: owner.clone(), action, to: Level::Owner, lowered: Vec::new(), ended: None })
}

/// The rows of a tenant as a read with ids sees them: whether there are any, the tenant ids they hold, and
/// `who`'s stored level and id, if `who` has a row.
struct Rows {
    any: bool,
    tenant_ids: Vec<GithubId>,
    who: Option<(Level, Option<GithubId>)>,
}

/// `who`'s level in `tenant` for a read that names both accounts ([`AccountStore::level_of_account`]), from the rows.
fn judge_account(tenant: &Account, who: &Account, rows: &Rows) -> Result<Level, Refused> {
    if split(&who.login).is_some() {
        return Err(Refused::NotAPersonName);
    }
    // A tenant nobody founded: nobody has a level, whoever asks.
    if !rows.any {
        return Ok(Level::Stranger);
    }
    if rows.tenant_ids.iter().any(|id| *id != tenant.id) {
        return Err(Refused::OtherTenant(tenant.login.clone()));
    }
    let Some((level, id)) = rows.who else { return Ok(Level::Stranger) };
    match id {
        Some(id) if id != who.id => Err(Refused::OtherAccount(who.login.clone())),
        // Bound to this account, in a tenant bound to this one.
        Some(_) if !rows.tenant_ids.is_empty() => Ok(level),
        // A stranger's row, or an unknown level, grants nothing to inherit.
        _ if level <= Level::Stranger => Ok(level),
        Some(_) => Err(Refused::Unbound(tenant.login.clone())),
        None => Err(Refused::Unbound(who.login.clone())),
    }
}

/// Whether a grant to `who` may store `ids` beside the level: not when the tenant is another account's, nor over
/// another account's level, which would be a step up from a level this one was never given. A stranger's row
/// gives nothing, so a new holder of the login can be granted one. A level with no id is bound: whoever grants
/// names the level it becomes.
fn judge_bind(tenant: &Name, who: &Name, rows: &Rows, ids: Bind) -> Result<(), Refused> {
    if split(who).is_some() {
        return Err(Refused::NotAPersonName);
    }
    if rows.tenant_ids.iter().any(|id| *id != ids.tenant) {
        return Err(Refused::OtherTenant(tenant.clone()));
    }
    match rows.who {
        Some((level, Some(id))) if id != ids.who && level > Level::Stranger => Err(Refused::OtherAccount(who.clone())),
        _ => Ok(()),
    }
}

/// What a webhook delivery may do with the ladder: every call names GitHub accounts, by login and id, so a login
/// that another account holds now never gets the level of the one before (mek#540). The receiver of deliveries is
/// given this and not [`Store`], whose reads by login alone it then can't make.
pub trait AccountStore: Send + Sync {
    /// `who`'s level in `tenant`, for a caller that names both GitHub accounts (a webhook delivery): as
    /// [`Store::level`], but refused, with nothing written, when a stored id is another account's
    /// ([`Refused::OtherTenant`], [`Refused::OtherAccount`]) or a level above stranger has none
    /// ([`Refused::Unbound`]). A person's name only, never `agent@person`.
    fn level_of_account<'a>(&'a self, tenant: &'a Account, who: &'a Account) -> BoxFut<'a, Result<Level, ChangeError>>;

    /// Records `owner` as the tenant's first owner, when nobody in it has a level stored yet, known or
    /// not (an install), with both accounts' ids. A tenant that has levels is [`Refused::Founded`], or
    /// [`Refused::OtherTenant`] when its stored id is another account's.
    fn found<'a>(&'a self, tenant: &'a Account, owner: &'a Account) -> BoxFut<'a, Result<Entry, ChangeError>>;
}

/// Where each person's level in a tenant lives. Every change also appends to the action log, which
/// is where its history is read ([`action::Store::log`] on [`target`]).
pub trait Store: AccountStore {
    /// `who`'s level in `tenant`: [`Level::Stranger`] if none is stored. By login alone, whichever account holds it
    /// now: for a token's holder and for showing the ladder, never for a caller that knows the account.
    fn level<'a>(&'a self, tenant: &'a Name, who: &'a Name) -> BoxFut<'a, Result<Level, StoreError>>;

    /// Everyone in `tenant` at a level other than stranger, by name: [`Level::Unknown`] included.
    fn members<'a>(&'a self, tenant: &'a Name) -> BoxFut<'a, Result<Vec<(Name, Level)>, StoreError>>;

    /// `by` moves `who` to `to` ([`check`]), and the action log records it with its undo.
    /// Names a login only: a stored id stays, and none is written.
    fn change<'a>(&'a self, tenant: &'a Name, by: &'a Principal, who: &'a Name, to: Level) -> BoxFut<'a, Result<Entry, ChangeError>> {
        self.change_as(tenant, by, who, to, None)
    }

    /// [`Store::change`], and when it raises `who`, a person, and `ids` says which accounts the two logins are
    /// now, `who`'s id is stored in the same step. Refused, with nothing written, when the tenant is another
    /// account's ([`Refused::OtherTenant`]) or the level to raise is ([`Refused::OtherAccount`]: lower it to
    /// stranger first). The tenant's own id is not written: only `found` and [`Store::bind_owner`] do. A
    /// change that lowers ignores `ids`.
    fn change_as<'a>(
        &'a self,
        tenant: &'a Name,
        by: &'a Principal,
        who: &'a Name,
        to: Level,
        ids: Option<Bind>,
    ) -> BoxFut<'a, Result<Entry, ChangeError>>;

    /// `by` reverses the change (or the undo) in entry `id`, restoring the level before it.
    fn undo<'a>(&'a self, tenant: &'a Name, by: &'a Principal, id: u64) -> BoxFut<'a, Result<Entry, ChangeError>>;

    /// The tenant's open transfer, if any. Who may be told is the caller's to judge.
    fn transfer<'a>(&'a self, tenant: &'a Name) -> BoxFut<'a, Result<Option<Transfer>, StoreError>>;

    /// `by`, the tenant's owner, starts a transfer to `to`, a maintainer (replacing an open one). The
    /// owner is read in this step, not taken from the caller.
    fn start_transfer<'a>(&'a self, tenant: &'a Name, by: &'a Principal, to: &'a Name) -> BoxFut<'a, Result<Entry, ChangeError>>;

    /// `by`, the tenant's owner, withdraws the open transfer.
    fn withdraw_transfer<'a>(&'a self, tenant: &'a Name, by: &'a Principal) -> BoxFut<'a, Result<Entry, ChangeError>>;

    /// `by`, the person the open transfer names, accepts it: the old owner becomes a maintainer and `by` the
    /// owner, in one step, and the action log has the transfer's entry and the two changes of level.
    fn accept_transfer<'a>(&'a self, tenant: &'a Name, by: &'a Principal) -> BoxFut<'a, Result<Accepted, ChangeError>> {
        self.accept_transfer_as(tenant, by, None)
    }

    /// [`Store::accept_transfer`], which stores the new owner's id with the level, as [`Store::change_as`] does.
    fn accept_transfer_as<'a>(
        &'a self,
        tenant: &'a Name,
        by: &'a Principal,
        ids: Option<Bind>,
    ) -> BoxFut<'a, Result<Accepted, ChangeError>>;

    /// Every tenant's rows, by name: for the operator's backfill, never for a request.
    fn ladders(&self) -> BoxFut<'_, Result<Vec<Ladder>, StoreError>>;

    /// Stores both accounts' ids on the row of the tenant's owner, for an operator who had GitHub confirm
    /// them (mek#540): a row from before the ids. Changes no level, and writes nothing when
    /// [`Ladder::may_bind_owner`] refuses. Again with the same accounts, it changes nothing.
    fn bind_owner<'a>(&'a self, tenant: &'a Account, owner: &'a Account) -> BoxFut<'a, Result<(), ChangeError>>;
}

/// [`Store`] in memory, writing to an [`action::MemStore`]: lost at a restart.
pub struct MemStore {
    actions: Arc<action::MemStore>,
    levels: Mutex<BTreeMap<(Name, Name), Level>>,
    /// The open transfers by tenant. Locked after `levels` when both are, so a step reads them together.
    transfers: Mutex<BTreeMap<Name, Transfer>>,
    /// The GitHub ids stored beside a level, as Postgres' `github_id` and `tenant_github_id`: the subject's
    /// and the tenant's. Locked after `levels`.
    ids: Mutex<BTreeMap<(Name, Name), Ids>>,
}

/// The ids stored on one row: the subject's account and the tenant's.
#[derive(Clone, Copy, Default)]
struct Ids {
    subject: Option<GithubId>,
    tenant: Option<GithubId>,
}

impl MemStore {
    pub fn new(actions: Arc<action::MemStore>) -> Self {
        MemStore { actions, levels: Mutex::new(BTreeMap::new()), transfers: Mutex::new(BTreeMap::new()), ids: Mutex::new(BTreeMap::new()) }
    }

    fn transfers(&self) -> std::sync::MutexGuard<'_, BTreeMap<Name, Transfer>> {
        mek_core::clock::lock(&self.transfers)
    }

    /// `who`'s level in `tenant` as it is now, for a store that judges in the same step as it records
    /// (the vouch store). A person's own, or for an agent's name the lower of it and its person's.
    pub(crate) fn level_now(&self, tenant: &Name, who: &Name) -> Level {
        effective_in(&self.levels(), tenant, who)
    }

    fn levels(&self) -> std::sync::MutexGuard<'_, BTreeMap<(Name, Name), Level>> {
        mek_core::clock::lock(&self.levels)
    }

    fn ids(&self) -> std::sync::MutexGuard<'_, BTreeMap<(Name, Name), Ids>> {
        mek_core::clock::lock(&self.ids)
    }

    /// The tenant ids stored on `tenant`'s rows.
    fn tenant_ids(&self, tenant: &Name) -> Vec<GithubId> {
        self.ids().iter().filter(|((t, _), _)| t == tenant).filter_map(|(_, ids)| ids.tenant).collect()
    }

    /// What a read or a grant with ids sees of `tenant` and `who`.
    fn rows(&self, levels: &BTreeMap<(Name, Name), Level>, tenant: &Name, who: &Name) -> Rows {
        let key = (tenant.clone(), who.clone());
        let id = self.ids().get(&key).and_then(|i| i.subject);
        Rows {
            any: levels.keys().any(|(t, _)| t == tenant),
            tenant_ids: self.tenant_ids(tenant),
            who: levels.get(&key).map(|level| (*level, id)),
        }
    }

    /// Stores `id` as `who`'s account; the tenant's id on the row stays.
    fn bind(&self, tenant: &Name, who: &Name, id: GithubId) {
        self.ids().entry((tenant.clone(), who.clone())).or_default().subject = Some(id);
    }

    /// The rows of every tenant, as [`Store::ladders`] gives them.
    fn ladders_in(&self, levels: &BTreeMap<(Name, Name), Level>) -> Vec<Ladder> {
        let ids = self.ids();
        let mut out: Vec<Ladder> = Vec::new();
        for (key, level) in levels {
            let (tenant, who) = key;
            let held = ids.get(key).copied().unwrap_or_default();
            if out.last().is_none_or(|l| l.tenant != *tenant) {
                out.push(Ladder::new(tenant.clone()));
            }
            if let Some(ladder) = out.last_mut() {
                ladder.add(who.clone(), *level, held.subject, held.tenant);
            }
        }
        out
    }

    /// The first owner's entry, written as `found` writes it; with `ids`, which the version before doesn't write.
    fn found_as(&self, tenant: &Name, owner: &Name, ids: Option<(GithubId, GithubId)>) -> Result<Entry, ChangeError> {
        let mut levels = self.levels();
        if levels.keys().any(|(t, _)| t == tenant) {
            if let Some((tenant_id, _)) = ids
                && self.tenant_ids(tenant).iter().any(|id| *id != tenant_id)
            {
                return Err(Refused::OtherTenant(tenant.clone()).into());
            }
            return Err(Refused::Founded(tenant.clone()).into());
        }
        let plan = plan_found(tenant, owner)?;
        let entry = self.apply(&mut levels, tenant, plan)?;
        if let Some((tenant_id, owner_id)) = ids {
            self.ids().insert((tenant.clone(), owner.clone()), Ids { subject: Some(owner_id), tenant: Some(tenant_id) });
        }
        Ok(entry)
    }

    /// Appends the plan's entry and sets the level, and lowers its agents the same way, under the lock
    /// the plan was read under.
    fn apply(&self, levels: &mut BTreeMap<(Name, Name), Level>, tenant: &Name, plan: Plan) -> Result<Entry, ChangeError> {
        let entry = self.actions.append_now(&plan.action)?;
        levels.insert((tenant.clone(), plan.who), plan.to);
        for agent in plan.lowered {
            self.actions.append_now(&agent.action)?;
            levels.insert((tenant.clone(), agent.who), agent.to);
        }
        if let Some(ended) = plan.ended {
            self.actions.append_now(&ended)?;
            self.transfers().remove(tenant);
        }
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

/// What a change of `who` reads: its person's level for an agent's name, else its agents' stored levels.
fn seen_in(levels: &BTreeMap<(Name, Name), Level>, tenant: &Name, who: &Name, open: Option<Transfer>) -> Seen {
    let (agents, transfer) = match split(who) {
        Some(_) => (Vec::new(), None),
        None => (agents_of(levels.iter().filter(|((t, _), _)| t == tenant).map(|((_, w), l)| (w, *l)), who), open),
    };
    Seen { person: person_in(levels, tenant, who), agents, transfer }
}

/// The agents among `subjects` that belong to `person`, with the levels stored for them.
fn agents_of<'a>(subjects: impl Iterator<Item = (&'a Name, Level)>, person: &Name) -> Vec<(Name, Level)> {
    subjects.filter(|(w, _)| split(w).is_some_and(|(_, p)| p == person.as_str())).map(|(w, l)| (w.clone(), l)).collect()
}

/// What `who` may do: the stored level, and for an agent no more than its person's.
fn effective_in(levels: &BTreeMap<(Name, Name), Level>, tenant: &Name, who: &Name) -> Level {
    let stored = level_in(levels, tenant, who);
    person_in(levels, tenant, who).map_or(stored, |person| capped(stored, person))
}

impl AccountStore for MemStore {
    fn level_of_account<'a>(&'a self, tenant: &'a Account, who: &'a Account) -> BoxFut<'a, Result<Level, ChangeError>> {
        Box::pin(async move {
            let levels = self.levels();
            Ok(judge_account(tenant, who, &self.rows(&levels, &tenant.login, &who.login))?)
        })
    }

    fn found<'a>(&'a self, tenant: &'a Account, owner: &'a Account) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(async move { self.found_as(&tenant.login, &owner.login, Some((tenant.id, owner.id))) })
    }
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

    fn change_as<'a>(
        &'a self,
        tenant: &'a Name,
        by: &'a Principal,
        who: &'a Name,
        to: Level,
        ids: Option<Bind>,
    ) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(async move {
            let mut levels = self.levels();
            let by_level = level_in(&levels, tenant, by.user());
            let ids = ids.filter(|_| to > level_in(&levels, tenant, who));
            let plan = plan_change(
                tenant,
                by,
                by_level,
                who,
                level_in(&levels, tenant, who),
                to,
                &seen_in(&levels, tenant, who, self.transfers().get(tenant).cloned()),
            )?;
            if let Some(ids) = ids {
                judge_bind(tenant, who, &self.rows(&levels, tenant, who), ids)?;
            }
            let entry = self.apply(&mut levels, tenant, plan)?;
            if let Some(ids) = ids {
                self.bind(tenant, who, ids.who);
            }
            Ok(entry)
        })
    }

    fn undo<'a>(&'a self, tenant: &'a Name, by: &'a Principal, id: u64) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(async move {
            let mut levels = self.levels();
            let entry = self.actions.get_now(id).ok_or(Refused::NotAChange(id))?;
            let later = self.actions.later_now(VERB, &entry.action.target, entry.id);
            let seen = subject(tenant, &entry.action.target)
                .map_or_else(Seen::default, |who| seen_in(&levels, tenant, &who, self.transfers().get(tenant).cloned()));
            let plan = plan_undo(tenant, by, &entry, later, &seen, |w| level_in(&levels, tenant, w))?;
            self.apply(&mut levels, tenant, plan)
        })
    }

    fn transfer<'a>(&'a self, tenant: &'a Name) -> BoxFut<'a, Result<Option<Transfer>, StoreError>> {
        Box::pin(async move { Ok(self.transfers().get(tenant).cloned()) })
    }

    fn start_transfer<'a>(&'a self, tenant: &'a Name, by: &'a Principal, to: &'a Name) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(async move {
            let levels = self.levels();
            let by_level = level_in(&levels, tenant, by.user());
            let action = transfer::plan_start(tenant, by, by_level, to, level_in(&levels, tenant, to))?;
            let entry = self.actions.append_now(&action)?;
            self.transfers().insert(tenant.clone(), Transfer { from: by.user().clone(), to: to.clone(), entry: entry.id });
            Ok(entry)
        })
    }

    fn withdraw_transfer<'a>(&'a self, tenant: &'a Name, by: &'a Principal) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(async move {
            let levels = self.levels();
            let open = self.transfers().get(tenant).cloned();
            let action = transfer::plan_withdraw(tenant, by, level_in(&levels, tenant, by.user()), open.as_ref())?;
            let entry = self.actions.append_now(&action)?;
            self.transfers().remove(tenant);
            Ok(entry)
        })
    }

    fn accept_transfer_as<'a>(
        &'a self,
        tenant: &'a Name,
        by: &'a Principal,
        ids: Option<Bind>,
    ) -> BoxFut<'a, Result<Accepted, ChangeError>> {
        Box::pin(async move {
            let mut levels = self.levels();
            let open = self.transfers().get(tenant).cloned();
            let owner = levels.iter().find(|((t, _), l)| t == tenant && **l == Level::Owner).map(|((_, w), _)| w.clone());
            let by_level = level_in(&levels, tenant, by.user());
            let later = open.as_ref().and_then(|t| self.actions.later_now(VERB, &target(tenant, by.user()), t.entry));
            let plan = transfer::plan_accept(tenant, by, by_level, open.as_ref(), owner.as_ref(), later)?;
            if let Some(ids) = ids {
                judge_bind(tenant, by.user(), &self.rows(&levels, tenant, by.user()), ids)?;
            }
            let entry = self.actions.append_now(&plan.entry)?;
            let demoted = self.actions.append_now(&plan.demote.1)?;
            let promoted = self.actions.append_now(&plan.promote.1)?;
            levels.insert((tenant.clone(), plan.demote.0), Level::Maintainer);
            levels.insert((tenant.clone(), plan.promote.0), Level::Owner);
            if let Some(ids) = ids {
                self.bind(tenant, by.user(), ids.who);
            }
            self.transfers().remove(tenant);
            Ok(Accepted { entry, demoted, promoted })
        })
    }

    fn ladders(&self) -> BoxFut<'_, Result<Vec<Ladder>, StoreError>> {
        Box::pin(async move { Ok(self.ladders_in(&self.levels())) })
    }

    fn bind_owner<'a>(&'a self, tenant: &'a Account, owner: &'a Account) -> BoxFut<'a, Result<(), ChangeError>> {
        Box::pin(async move {
            let levels = self.levels();
            let ladder = self.ladders_in(&levels).into_iter().find(|l| l.tenant == tenant.login);
            ladder.unwrap_or_else(|| Ladder::new(tenant.login.clone())).may_bind_owner(tenant, owner)?;
            let ids = Ids { subject: Some(owner.id), tenant: Some(tenant.id) };
            self.ids().insert((tenant.login.clone(), owner.login.clone()), ids);
            Ok(())
        })
    }
}

#[cfg(any(test, feature = "conformance"))]
impl conformance::VersionBefore for MemStore {
    fn found_before<'a>(&'a self, tenant: &'a Name, owner: &'a Name) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(async move { self.found_as(tenant, owner, None) })
    }

    fn change_before<'a>(
        &'a self,
        tenant: &'a Name,
        by: &'a Principal,
        who: &'a Name,
        to: Level,
    ) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(async move {
            let mut levels = self.levels();
            let by_level = level_in(&levels, tenant, by.user());
            let seen = seen_in(&levels, tenant, who, None);
            let plan = plan_change(tenant, by, by_level, who, level_in(&levels, tenant, who), to, &seen)?;
            self.apply(&mut levels, tenant, plan)
        })
    }
}

/// The [`Store`] contract, for the e2e suite to run on memory and on Postgres. It expects empty
/// stores: `store` writing to `actions`.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{Account, ChangeError, GithubId, Level, Refused, Store, Transfer, VERB, target};
    use crate::action::{self, Entry, Name, Principal, State, Step};
    use mek_core::cache::BoxFut;

    /// A store that can also write as the version before migration 30 or 32 does, which a rollback brings back.
    pub trait VersionBefore: Store {
        /// [`found`](super::AccountStore::found) as the version before migration 32 makes it: the owner's level and its entry, no ids.
        fn found_before<'a>(&'a self, tenant: &'a Name, owner: &'a Name) -> BoxFut<'a, Result<Entry, ChangeError>>;

        /// [`Store::change`] as that version makes it: the level and its entry, with no look at the open
        /// transfer, which it doesn't know and so never ends.
        fn change_before<'a>(
            &'a self,
            tenant: &'a Name,
            by: &'a Principal,
            who: &'a Name,
            to: Level,
        ) -> BoxFut<'a, Result<Entry, ChangeError>>;
    }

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
        let founded = store.found(&account(&acme), &account(&owner)).await.expect("found");
        assert_eq!(founded.action.what, VERB);
        assert_eq!(founded.action.target, target(&acme, &owner));
        assert_eq!(level(&owner).await, Level::Owner);
        assert_eq!(refused(store.found(&account(&acme), &account(&sam)).await), Refused::Founded(acme.clone()));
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
        store.found(&account(&other), &account(&sam)).await.expect("found");
        assert_eq!(store.level(&other, &sam).await.expect("level"), Level::Owner);
        assert_eq!(level(&sam).await, Level::Stranger);

        // Unknown is not a level anyone is moved to.
        assert_eq!(refused(store.change(&acme, &person(&owner), &sam, Level::Unknown).await), Refused::NotARung);

        trust_entries_are_the_trust_stores_alone(store, actions).await;
        a_tenant_has_one_owner(store, actions).await;
        nobody_changes_their_own_level(store).await;
        agents_have_levels_never_above_their_person(store, actions).await;
        an_agent_stays_below_owner_and_an_undo_keeps_it_below_its_person(store).await;
        a_person_sets_their_own_agent_and_lowering_the_person_lowers_it(store, actions).await;
        an_undo_overtaken_back_to_the_same_level_is_refused(store).await;
        a_name_is_one_person_whatever_its_case(store).await;
        an_owner_transfers_the_org_to_a_maintainer_who_accepts(store, actions).await;
    }

    /// The tenant `name` founded by `olive`, with `max` a maintainer.
    async fn ladder(store: &dyn Store, tenant: &str) -> (Name, Principal, Principal) {
        let tenant = name(tenant);
        store.found(&account(&tenant), &account(&name("olive"))).await.expect("found");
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

    /// Decided on mek#482: a tenant has one owner, the one `found` made. Nobody is made an owner, not by
    /// the owner, a maintainer or an agent, by a change or an undo, and nobody changes the owner's
    /// level. A second `found` is refused. The rest of the ladder is as before.
    pub async fn a_tenant_has_one_owner(store: &dyn Store, actions: &dyn action::Store) {
        let (tenant, olive, max) = ladder(store, "owners").await;
        let (mia, sam) = (name("mia"), name("sam"));
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&tenant, &olive, &mia, to).await.expect("one step");
        }
        let owners = async || {
            let members = store.members(&tenant).await.expect("members");
            members.into_iter().filter(|(_, l)| *l == Level::Owner).map(|(w, _)| w).collect::<Vec<_>>()
        };
        assert_eq!(owners().await, vec![name("olive")]);
        // Nobody is made an owner: not a maintainer by the owner (the one step), nor from further down,
        // nor by a maintainer, nor by the owner for themself.
        for (by, who) in [(&olive, "max"), (&olive, "mia"), (&olive, "sam"), (&max, "mia"), (&max, "sam"), (&olive, "olive")] {
            let made = store.change(&tenant, by, &name(who), Level::Owner).await;
            let why = refused(made);
            assert!(matches!(why, Refused::OneOwner | Refused::OwnLevel | Refused::Unchanged { .. }), "{by} making {who} an owner: {why}");
        }
        // An agent neither: not alone, not for the owner, not an agent made one.
        let bot = Principal::agent(name("waaagh"), name("olive"), name("g1"));
        assert_eq!(refused(store.change(&tenant, &bot, &mia, Level::Owner).await), Refused::NotAPerson);
        // Nobody changes the owner's level: not a maintainer, not by an undo of the founding.
        for to in [Level::Maintainer, Level::Stranger, Level::Collaborator] {
            assert!(matches!(refused(store.change(&tenant, &max, &name("olive"), to).await), Refused::OwnerStays));
        }
        let founding = actions.log(&target(&tenant, &name("olive")), action::MAX_LOG).await.expect("log");
        assert_eq!(founding.len(), 1, "only the founding: nothing was written by a refusal");
        assert_eq!(refused(store.undo(&tenant, &max, founding[0].id).await), Refused::OwnerStays);
        assert_eq!(refused(store.undo(&tenant, &olive, founding[0].id).await), Refused::OwnLevel);
        // A second founding is refused, by the owner, by a maintainer and by a stranger.
        for who in ["olive", "max", "sam"] {
            assert_eq!(refused(store.found(&account(&tenant), &account(&name(who))).await), Refused::Founded(tenant.clone()));
        }
        // Another tenant has its own one owner.
        store.found(&account(&name("elsewhere")), &account(&sam)).await.expect("found");
        assert_eq!(owners().await, vec![name("olive")]);
        assert_eq!(store.level(&name("elsewhere"), &sam).await.expect("level"), Level::Owner);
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
        // Their own person lowers it, though they are no higher than it: the exception for one's own agent.
        let by_sam = store.change(&tenant, &Principal::person(sam.clone()), &kept, Level::Contributor).await;
        assert!(by_sam.is_ok(), "{by_sam:?}");
        // Its entry is in the action log under its own name, by whoever changed it.
        let log = actions.log(&target(&tenant, &kept), action::MAX_LOG).await.expect("log");
        assert_eq!(log.len(), 4);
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

    /// An agent is never made an owner, even the owner's own (`waaagh@olive`): a tenant has one owner. And an undo restores no agent level above its
    /// person's, as a change would not set one.
    pub async fn an_agent_stays_below_owner_and_an_undo_keeps_it_below_its_person(store: &dyn Store) {
        let (tenant, olive, _) = ladder(store, "agentcap").await;
        let (sam, bot) = (name("sam"), name("waaagh"));
        // Olive's own agent climbs to maintainer and no further, though its person is an owner.
        let mine = super::agent_subject(&bot, olive.user()).expect("a name");
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&tenant, &olive, &mine, to).await.expect("one step");
        }
        assert_eq!(refused(store.change(&tenant, &olive, &mine, Level::Owner).await), Refused::OneOwner);
        assert_eq!(store.level(&tenant, &mine).await.expect("level"), Level::Maintainer);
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

    /// Decided on mek#482: any person sets the level of their own agent, up to their own level, logged like
    /// any change; nobody else's, no person's, not an agent for itself. Lowering a person lowers the stored
    /// level of each of their agents to theirs, in the same step, and it stays there: raising the person
    /// again, by a change or an undo, raises no agent.
    pub async fn a_person_sets_their_own_agent_and_lowering_the_person_lowers_it(store: &dyn Store, actions: &dyn action::Store) {
        let (tenant, olive, max) = ladder(store, "ownagents").await;
        let (sam, bot, tim) = (name("sam"), name("waaagh"), name("tim"));
        let person = Principal::person(sam.clone());
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator] {
            store.change(&tenant, &olive, &sam, to).await.expect("one step");
        }
        // sam, a collaborator, sets their own agent's level a step at a time, up to their own.
        let kept = super::agent_subject(&bot, &sam).expect("a name");
        let first = store.change(&tenant, &person, &kept, Level::Vetted).await.expect("their own agent");
        assert_eq!(first.action.principal, person, "logged by who did it");
        assert_eq!(first.action.target, target(&tenant, &kept));
        assert_eq!(
            refused(store.change(&tenant, &person, &kept, Level::Collaborator).await),
            Refused::Skips { from: Level::Vetted, to: Level::Collaborator }
        );
        for to in [Level::Contributor, Level::Collaborator] {
            store.change(&tenant, &person, &kept, to).await.expect("up to their own level");
        }
        assert!(matches!(refused(store.change(&tenant, &person, &kept, Level::Maintainer).await), Refused::NotAbove { .. }));
        assert_eq!(actions.log(&target(&tenant, &kept), action::MAX_LOG).await.expect("log").len(), 3);
        // Not somebody else's agent, not a person's level, not their own, not through an agent.
        let theirs = super::agent_subject(&bot, max.user()).expect("a name");
        assert!(matches!(refused(store.change(&tenant, &person, &theirs, Level::Vetted).await), Refused::NotAMaintainer { .. }));
        assert!(matches!(refused(store.change(&tenant, &person, &tim, Level::Vetted).await), Refused::NotAMaintainer { .. }));
        assert_eq!(refused(store.change(&tenant, &person, &sam, Level::Maintainer).await), Refused::OwnLevel);
        let by_agent = Principal::agent(bot.clone(), sam.clone(), name("g1"));
        assert_eq!(refused(store.change(&tenant, &by_agent, &kept, Level::Vetted).await), Refused::NotAPerson);
        let other_agent = super::agent_subject(&name("grot"), &sam).expect("a name");
        assert_eq!(refused(store.change(&tenant, &by_agent, &other_agent, Level::Vetted).await), Refused::NotAPerson);
        // The owner's agent stops at maintainer: there is one owner.
        let owners = super::agent_subject(&bot, olive.user()).expect("a name");
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&tenant, &olive, &owners, to).await.expect("their own agent");
        }
        assert_eq!(refused(store.change(&tenant, &olive, &owners, Level::Owner).await), Refused::OneOwner);

        // A maintainer lowers sam: the agent goes down with them, as an entry of its own, by the same one.
        store.change(&tenant, &max, &sam, Level::Contributor).await.expect("lower sam");
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Contributor);
        let log = actions.log(&target(&tenant, &kept), action::MAX_LOG).await.expect("log");
        assert_eq!((log.len(), log[0].action.principal.clone()), (4, max.clone()));
        // Raising sam again, by a change, raises nobody's agent.
        let raised = store.change(&tenant, &olive, &sam, Level::Collaborator).await.expect("raise sam");
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Contributor);
        // Nor does an undo that raises sam: lower them again, then undo it.
        let lowered = store.change(&tenant, &max, &sam, Level::Vetted).await.expect("lower sam");
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Vetted);
        store.undo(&tenant, &olive, lowered.id).await.expect("undo raises sam");
        assert_eq!(store.level(&tenant, &sam).await.expect("level"), Level::Collaborator);
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Vetted, "stays where it was lowered to");
        let _ = raised;
        // Only someone raises it, and never above its person.
        store.change(&tenant, &person, &kept, Level::Contributor).await.expect("raised by sam");
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Contributor);
        // An undo of the agent's own lowering is refused when it would put it above its person.
        store.change(&tenant, &max, &sam, Level::Stranger).await.expect("lower sam to stranger");
        assert_eq!(store.level(&tenant, &kept).await.expect("level"), Level::Stranger);
        assert!(!store.members(&tenant).await.expect("members").iter().any(|(w, _)| *w == kept));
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

    /// Decided on mek#492: the owner moves the org to a maintainer who accepts; the old owner becomes a
    /// maintainer; it ends by accept, withdraw, a second start or the new owner being lowered; nobody else,
    /// no agent, starts, withdraws or accepts; every step is in the action log.
    pub async fn an_owner_transfers_the_org_to_a_maintainer_who_accepts(store: &dyn Store, actions: &dyn action::Store) {
        let (tenant, olive, max) = ladder(store, "transfer").await;
        let (mia, sam, bot) = (name("mia"), name("sam"), name("waaagh"));
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&tenant, &olive, &mia, to).await.expect("one step");
        }
        let person = |n: &str| Principal::person(name(n));
        let agent_of = |n: &str| Principal::agent(bot.clone(), name(n), name("g1"));
        let owners = async || {
            let members = store.members(&tenant).await.expect("members");
            members.into_iter().filter(|(_, l)| *l == Level::Owner).map(|(w, _)| w.as_str().to_owned()).collect::<Vec<_>>()
        };
        let open = async || store.transfer(&tenant).await.expect("transfer");
        let log = async || actions.log(&super::transfer_target(&tenant), action::MAX_LOG).await.expect("log");
        assert_eq!(open().await, None);

        // Only the owner starts one, never an agent, and only to a maintainer who isn't themself.
        assert_eq!(refused(store.start_transfer(&tenant, &max, &mia.clone()).await), Refused::NotTheOwner { by: name("max") });
        assert_eq!(refused(store.start_transfer(&tenant, &person("sam"), &mia).await), Refused::NotTheOwner { by: sam.clone() });
        for by in ["olive", "max", "sam"] {
            assert_eq!(refused(store.start_transfer(&tenant, &agent_of(by), &mia).await), Refused::NotAPerson, "an agent for {by}");
        }
        assert_eq!(refused(store.start_transfer(&tenant, &olive, &name("olive")).await), Refused::ToYourself);
        assert_eq!(
            refused(store.start_transfer(&tenant, &olive, &sam).await),
            Refused::NotKnown { who: sam.clone(), level: Level::Stranger }
        );
        store.change(&tenant, &olive, &sam, Level::Vetted).await.expect("vetted");
        let low = Refused::NotKnown { who: sam.clone(), level: Level::Vetted };
        assert_eq!(refused(store.start_transfer(&tenant, &olive, &sam).await), low, "a maintainer is the lowest who may be named");
        assert_eq!(refused(store.start_transfer(&tenant, &olive, &name("waaagh@max")).await), Refused::NotAPersonName);
        assert_eq!(open().await, None, "a refusal leaves nothing");
        assert_eq!(log().await.len(), 0);

        // Started: it names who, is in the log by who did it, and changes no level.
        let started = store.start_transfer(&tenant, &olive, &max.user().clone()).await.expect("start");
        assert_eq!((started.action.what.as_str(), started.action.target.clone()), (super::START, super::transfer_target(&tenant)));
        assert_eq!(started.action.principal, olive);
        assert_eq!(open().await, Some(Transfer { from: name("olive"), to: name("max"), entry: started.id }));
        assert_eq!(owners().await, ["olive"]);

        // Only the one named accepts: not the owner, not another maintainer, no agent, not a stranger.
        assert_eq!(refused(store.accept_transfer(&tenant, &olive).await), Refused::NotTheNewOwner);
        assert_eq!(refused(store.accept_transfer(&tenant, &person("mia")).await), Refused::NotTheNewOwner);
        assert_eq!(refused(store.accept_transfer(&tenant, &person("zed")).await), Refused::NotTheNewOwner);
        assert_eq!(refused(store.accept_transfer(&tenant, &agent_of("max")).await), Refused::NotAPerson);
        assert_eq!(refused(store.accept_transfer(&tenant, &agent_of("olive")).await), Refused::NotAPerson);
        // Only the owner withdraws.
        assert_eq!(refused(store.withdraw_transfer(&tenant, &max).await), Refused::NotTheOwner { by: name("max") });
        assert_eq!(refused(store.withdraw_transfer(&tenant, &agent_of("olive")).await), Refused::NotAPerson);
        assert_eq!(owners().await, ["olive"]);

        // Withdrawn: gone, and nobody accepts it.
        let withdrawn = store.withdraw_transfer(&tenant, &olive).await.expect("withdraw");
        assert_eq!((withdrawn.action.what.as_str(), withdrawn.action.principal.clone()), (super::WITHDRAW, olive.clone()));
        assert_eq!(open().await, None);
        assert_eq!(refused(store.withdraw_transfer(&tenant, &olive).await), Refused::NoTransfer);
        assert_eq!(refused(store.accept_transfer(&tenant, &max).await), Refused::NotTheNewOwner);

        // A second start replaces the first: its person no longer accepts.
        store.start_transfer(&tenant, &olive, max.user()).await.expect("start");
        let second = store.start_transfer(&tenant, &olive, &mia).await.expect("start again");
        assert_eq!(open().await.map(|t| (t.to, t.entry)), Some((mia.clone(), second.id)));
        assert_eq!(refused(store.accept_transfer(&tenant, &max).await), Refused::NotTheNewOwner);

        // Lowering the person named ends it, in the log, and raising them again doesn't bring it back.
        let lowered = store.change(&tenant, &olive, &mia, Level::Collaborator).await.expect("lower");
        assert_eq!(open().await, None);
        assert_eq!(
            log().await.first().map(|e| (e.action.what.clone(), e.action.principal.clone())),
            Some((super::END.to_owned(), olive.clone()))
        );
        store.change(&tenant, &olive, &mia, Level::Maintainer).await.expect("raise");
        assert_eq!(open().await, None, "an ended transfer stays ended");
        assert_eq!(refused(store.accept_transfer(&tenant, &person("mia")).await), Refused::NotTheNewOwner);
        // The same by an undo of the raise, and lowering anyone else ends nothing.
        store.start_transfer(&tenant, &olive, &mia).await.expect("start");
        store.change(&tenant, &olive, &sam, Level::Stranger).await.expect("lower another");
        assert!(open().await.is_some());
        let raised = store.change(&tenant, &olive, &mia, Level::Collaborator).await.expect("lower mia");
        assert_eq!(open().await, None);
        store.undo(&tenant, &olive, raised.id).await.expect("undo");
        assert_eq!(open().await, None, "undoing the change that ended it doesn't bring it back");
        let _ = lowered;

        let before = log().await.len();
        accepted_in_one_step(store, actions, &tenant, before).await;
    }

    /// The accepted transfer of the tenant `ladder` made, from olive to max, and what follows it.
    async fn accepted_in_one_step(store: &dyn Store, actions: &dyn action::Store, tenant: &Name, before: usize) {
        let (olive, max) = (Principal::person(name("olive")), Principal::person(name("max")));
        let (mia, bot) = (name("mia"), name("waaagh"));
        let tenant = tenant.clone();
        let person = |n: &str| Principal::person(name(n));
        let owners = async || {
            let members = store.members(&tenant).await.expect("members");
            members.into_iter().filter(|(_, l)| *l == Level::Owner).map(|(w, _)| w.as_str().to_owned()).collect::<Vec<_>>()
        };
        let open = async || store.transfer(&tenant).await.expect("transfer");
        let log = async || actions.log(&super::transfer_target(&tenant), action::MAX_LOG).await.expect("log");
        // Accepted: one step, the old owner a maintainer and the new one the owner, by the new one.
        store.start_transfer(&tenant, &olive, max.user()).await.expect("start");
        let done = store.accept_transfer(&tenant, &max).await.expect("accept");
        assert_eq!(open().await, None);
        assert_eq!(owners().await, ["max"]);
        assert_eq!(level(store, &tenant, "olive").await, Level::Maintainer);
        assert_eq!(level(store, &tenant, "max").await, Level::Owner);
        assert_eq!((done.entry.action.what.as_str(), done.entry.action.principal.clone()), (super::ACCEPT, max.clone()));
        for (entry, who, undo) in
            [(&done.demoted, "olive", "from maintainer to owner"), (&done.promoted, "max", "from owner to maintainer")]
        {
            assert_eq!((entry.action.what.as_str(), entry.action.principal.clone()), (VERB, max.clone()));
            assert_eq!(entry.action.target, target(&tenant, &name(who)));
            assert_eq!(entry.action.step, Step::Done { undo: undo.into() });
            let own = actions.log(&target(&tenant, &name(who)), action::MAX_LOG).await.expect("log");
            assert_eq!(own.first(), Some(entry), "{who}'s level log ends with the swap");
        }
        assert_eq!(log().await.len(), before.saturating_add(2), "the start and the accept");
        // Accepted once; the swap can't be undone, by the old owner, the new owner or anyone.
        assert_eq!(refused(store.accept_transfer(&tenant, &max).await), Refused::NotTheNewOwner);
        for by in [&olive, &max, &person("mia")] {
            assert!(matches!(store.undo(&tenant, by, done.demoted.id).await, Err(ChangeError::Refused(_))));
            assert!(matches!(store.undo(&tenant, by, done.promoted.id).await, Err(ChangeError::Refused(_))));
        }
        assert_eq!(owners().await, ["max"]);
        // The old owner is a maintainer: starts nothing, and changes nobody above collaborator or the owner.
        assert_eq!(refused(store.start_transfer(&tenant, &olive, &mia).await), Refused::NotTheOwner { by: name("olive") });
        assert_eq!(refused(store.change(&tenant, &olive, max.user(), Level::Maintainer).await), Refused::OwnerStays);
        // Agents: the old owner's stops at maintainer, and the new owner's agent is no owner either.
        let (old_agent, new_agent) =
            (super::agent_subject(&bot, &name("olive")).expect("a name"), super::agent_subject(&bot, max.user()).expect("a name"));
        assert!(level(store, &tenant, old_agent.as_str()).await <= Level::Maintainer);
        assert_eq!(refused(store.change(&tenant, &max, &new_agent, Level::Owner).await), Refused::OneOwner);
        assert_eq!(owners().await, ["max"]);
        // And it goes back the same way: the new owner names the old, who accepts.
        store.start_transfer(&tenant, &max, &olive.user().clone()).await.expect("back");
        store.accept_transfer(&tenant, &olive).await.expect("accept back");
        assert_eq!((owners().await, level(store, &tenant, "max").await), (vec!["olive".to_owned()], Level::Maintainer));
        // Another tenant's transfers are its own.
        let other = name("transfer-other");
        store.found(&account(&other), &account(&name("zed"))).await.expect("found");
        assert_eq!(store.transfer(&other).await.expect("transfer"), None);
        assert_eq!(refused(store.start_transfer(&other, &olive, &mia).await), Refused::NotTheOwner { by: name("olive") });
        assert_eq!(refused(store.accept_transfer(&other, &person("mia")).await), Refused::NotTheNewOwner);
    }

    /// A GitHub account for `login` in these tests, with an id derived from the login: one login is one account,
    /// unless a test gives another id ([`account_with`]).
    pub fn account(login: &Name) -> Account {
        let hash = login.as_str().bytes().fold(14_695_981_039_346_656_037_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(1_099_511_628_211));
        account_with(login, (hash >> 2).max(1))
    }

    /// The account `id` under `login`.
    pub fn account_with(login: &Name, id: u64) -> Account {
        Account::new(login.clone(), GithubId::new(id).expect("an id"))
    }

    /// Decided on mek#509 (2026-12-21: store the id, refuse on mismatch). `found` stores both accounts' ids; a
    /// read that names accounts gets a level only from a row bound to the same two. A reused login (same login,
    /// another id) gets nothing, a renamed person or org (same id, new login) is a stranger under the new login,
    /// a level granted by login alone or written by the version before has no id and counts for nothing that
    /// names one, and no later delivery binds it. A refusal writes nothing. The login's own read is as before.
    pub async fn a_login_is_its_account(store: &dyn VersionBefore, actions: &dyn action::Store) {
        let (acme, olive, max) = (name("ids"), name("olive"), name("max"));
        let (tenant, owner) = (account_with(&acme, 1), account_with(&olive, 2));
        let read = async |t: &Account, w: &Account| store.level_of_account(t, w).await;
        // Before the founding, nobody has a level, whichever account asks.
        assert_eq!(read(&tenant, &owner).await, Ok(Level::Stranger));
        store.found(&tenant, &owner).await.expect("found");
        assert_eq!(read(&tenant, &owner).await, Ok(Level::Owner));

        // Reuse: olive's login, given up and taken by account 7, has no level; nothing is written for it.
        let entries = actions.log(&target(&acme, &olive), action::MAX_LOG).await.expect("log").len();
        assert_eq!(refused(read(&tenant, &account_with(&olive, 7)).await), Refused::OtherAccount(olive.clone()));
        assert_eq!(actions.log(&target(&acme, &olive), action::MAX_LOG).await.expect("log").len(), entries, "a refusal writes nothing");
        assert_eq!(store.level(&acme, &olive).await.expect("level"), Level::Owner, "the login's own read is as before");
        // The org's login taken by account 8: none of its levels, and it founds nothing.
        let reused = account_with(&acme, 8);
        assert_eq!(refused(read(&reused, &owner).await), Refused::OtherTenant(acme.clone()));
        assert_eq!(refused(read(&reused, &account_with(&max, 3)).await), Refused::OtherTenant(acme.clone()));
        assert_eq!(refused(store.found(&reused, &account_with(&max, 3)).await), Refused::OtherTenant(acme.clone()));
        assert_eq!(refused(store.found(&tenant, &account_with(&max, 3)).await), Refused::Founded(acme.clone()));
        assert_eq!(store.members(&acme).await.expect("members"), [(olive.clone(), Level::Owner)]);

        // A person renamed: account 2 as `olivia` is a stranger there; nothing moves to the new login.
        assert_eq!(read(&tenant, &account_with(&name("olivia"), 2)).await, Ok(Level::Stranger));
        // The org renamed: account 1 as `ids-inc` is a tenant nobody founded, and its installer founds it.
        let renamed = account_with(&name("ids-inc"), 1);
        assert_eq!(read(&renamed, &owner).await, Ok(Level::Stranger));
        store.found(&renamed, &owner).await.expect("the renamed org is founded under its new login");
        assert_eq!(read(&renamed, &owner).await, Ok(Level::Owner));

        // A level granted by login alone (a route): no id, so it counts for nothing that names an account,
        // whichever; the login's read has it. Lowered to stranger, there is nothing to refuse.
        let olive_p = Principal::person(olive.clone());
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&acme, &olive_p, &max, to).await.expect("one step");
        }
        assert_eq!(store.level(&acme, &max).await.expect("level"), Level::Maintainer);
        assert_eq!(refused(read(&tenant, &account_with(&max, 3)).await), Refused::Unbound(max.clone()));
        store.change(&acme, &olive_p, &max, Level::Stranger).await.expect("lowered");
        assert_eq!(read(&tenant, &account_with(&max, 3)).await, Ok(Level::Stranger));
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&acme, &olive_p, &max, to).await.expect("one step");
        }
        // The owner's ids stay on their row through later writes of it: a transfer makes olive a maintainer.
        store.start_transfer(&acme, &olive_p, &max).await.expect("start");
        store.accept_transfer(&acme, &Principal::person(max.clone())).await.expect("accept");
        assert_eq!(read(&tenant, &owner).await, Ok(Level::Maintainer));
        assert_eq!(refused(read(&tenant, &account_with(&max, 3)).await), Refused::Unbound(max.clone()));
        // Only a person's name: an agent's level is read through its person.
        assert_eq!(refused(read(&tenant, &account_with(&name("waaagh@olive"), 2)).await), Refused::NotAPersonName);

        // A row the version before wrote (before migration 32, or after a rollback) has no ids: the owner it
        // founded counts for nothing that names an account, and a later delivery with the same login binds nothing.
        let legacy = name("ids-legacy");
        store.found_before(&legacy, &olive).await.expect("found by the version before");
        assert_eq!(store.level(&legacy, &olive).await.expect("level"), Level::Owner);
        let legacy_tenant = account_with(&legacy, 4);
        assert_eq!(refused(read(&legacy_tenant, &owner).await), Refused::Unbound(olive.clone()));
        assert_eq!(refused(store.found(&legacy_tenant, &owner).await), Refused::Founded(legacy.clone()));
        assert_eq!(refused(read(&legacy_tenant, &owner).await), Refused::Unbound(olive.clone()), "not bound by a later delivery");
        // Its levels by login alone work as they did, and the version before founds no tenant twice.
        assert_eq!(refused(store.found_before(&acme, &max).await), Refused::Founded(acme.clone()));
    }

    /// Decided on mek#509, built with mek#540: a grant that names the accounts binds the person's with the level, in
    /// one step, and from then on only that account has it. A reused login can't be raised from the old
    /// holder's level, only from stranger; lowering and undoing ask for no id and keep the one stored; a refusal
    /// writes nothing. Accepting a transfer binds the new owner the same way.
    pub async fn a_grant_binds_the_account(store: &dyn Store, actions: &dyn action::Store) {
        let (acme, olive, max, sam) = (name("grants"), name("olive"), name("max"), name("sam"));
        let (tenant, owner) = (account_with(&acme, 1), account_with(&olive, 2));
        let (olive_p, max_p) = (Principal::person(olive.clone()), Principal::person(max.clone()));
        let read = async |w: &Name, id: u64| store.level_of_account(&tenant, &account_with(w, id)).await;
        let bind = |who: u64| Some(super::Bind { tenant: tenant.id, who: GithubId::new(who).expect("an id") });
        store.found(&tenant, &owner).await.expect("found");

        let granted = store.change_as(&acme, &olive_p, &sam, Level::Vetted, bind(4)).await.expect("granted");
        assert_eq!(actions.log(&target(&acme, &sam), action::MAX_LOG).await.expect("log"), [granted], "one entry, as any change");
        assert_eq!(read(&sam, 4).await, Ok(Level::Vetted));
        assert_eq!(refused(read(&sam, 5).await), Refused::OtherAccount(sam.clone()), "a reused login");

        // Another account holds the login now: it isn't raised from a level it was never given.
        let up = store.change_as(&acme, &olive_p, &sam, Level::Contributor, bind(5)).await;
        assert_eq!(refused(up), Refused::OtherAccount(sam.clone()));
        // The tenant's login is another account's: nobody is granted anything there.
        let elsewhere = Some(super::Bind { tenant: GithubId::new(9).expect("an id"), who: GithubId::new(4).expect("an id") });
        let other = store.change_as(&acme, &olive_p, &sam, Level::Contributor, elsewhere).await;
        assert_eq!(refused(other), Refused::OtherTenant(acme.clone()));
        // The ladder's rules come first, and an agent has no account.
        let skips = store.change_as(&acme, &olive_p, &sam, Level::Maintainer, bind(4)).await;
        assert!(matches!(refused(skips), Refused::Skips { .. }));
        let bot = name("waaagh@sam");
        assert_eq!(refused(store.change_as(&acme, &olive_p, &bot, Level::Vetted, bind(4)).await), Refused::NotAPersonName);
        assert_eq!(read(&sam, 4).await, Ok(Level::Vetted));
        assert_eq!(actions.log(&target(&acme, &sam), action::MAX_LOG).await.expect("log").len(), 1, "a refusal writes nothing");

        // Lowering needs no id and ignores one; the id stays, so undoing it gives the level back to the same account.
        let lowered = store.change_as(&acme, &olive_p, &sam, Level::Stranger, bind(5)).await.expect("lowered");
        store.undo(&acme, &olive_p, lowered.id).await.expect("undone");
        assert_eq!(read(&sam, 4).await, Ok(Level::Vetted));
        // From stranger the login's new holder is granted a level of its own, and the old one has none.
        store.change(&acme, &olive_p, &sam, Level::Stranger).await.expect("lowered");
        store.change_as(&acme, &olive_p, &sam, Level::Vetted, bind(5)).await.expect("granted to the new holder");
        assert_eq!(read(&sam, 5).await, Ok(Level::Vetted));
        assert_eq!(refused(read(&sam, 4).await), Refused::OtherAccount(sam.clone()));

        // A level granted by login alone is bound by the next grant that names the account.
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator] {
            store.change(&acme, &olive_p, &max, to).await.expect("one step");
        }
        assert_eq!(refused(read(&max, 3).await), Refused::Unbound(max.clone()));
        store.change_as(&acme, &olive_p, &max, Level::Maintainer, bind(3)).await.expect("one step");
        assert_eq!(read(&max, 3).await, Ok(Level::Maintainer));

        // Accepting: refused for another holder of the login, with the offer left; then bound.
        store.start_transfer(&acme, &olive_p, &max).await.expect("start");
        assert_eq!(refused(store.accept_transfer_as(&acme, &max_p, bind(7)).await), Refused::OtherAccount(max.clone()));
        assert!(store.transfer(&acme).await.expect("transfer").is_some(), "the offer stands");
        assert_eq!(store.level(&acme, &olive).await, Ok(Level::Owner));
        store.accept_transfer_as(&acme, &max_p, bind(3)).await.expect("accept");
        assert_eq!((read(&max, 3).await, read(&olive, 2).await), (Ok(Level::Owner), Ok(Level::Maintainer)));

        // And it binds a maintainer who had no id.
        let (second, zed) = (name("grants-two"), name("zed"));
        let tenant = account_with(&second, 11);
        store.found(&tenant, &owner).await.expect("found");
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            store.change(&second, &olive_p, &zed, to).await.expect("one step");
        }
        store.start_transfer(&second, &olive_p, &zed).await.expect("start");
        let ids = super::Bind { tenant: tenant.id, who: GithubId::new(12).expect("an id") };
        store.accept_transfer_as(&second, &Principal::person(zed.clone()), Some(ids)).await.expect("accept");
        assert_eq!(store.level_of_account(&tenant, &account_with(&zed, 12)).await, Ok(Level::Owner));
    }

    /// The operator's backfill (mek#540) on the store: an owner from before the ids is bound once GitHub confirmed
    /// them, keeps Owner for a read that names accounts, and is never bound over another account's id, nor is
    /// anyone who isn't the owner. It changes no level and logs nothing, and running it again changes nothing.
    pub async fn an_owner_from_before_the_ids_is_bound(store: &dyn VersionBefore, actions: &dyn action::Store) {
        let (acme, olive, max) = (name("backfill"), name("olive"), name("max"));
        let (tenant, owner) = (account_with(&acme, 1), account_with(&olive, 2));
        store.found_before(&acme, &olive).await.expect("found by the version before");
        store.change(&acme, &Principal::person(olive.clone()), &max, Level::Vetted).await.expect("granted by login");
        store.change(&acme, &Principal::person(olive.clone()), &name("waaagh@olive"), Level::Vetted).await.expect("an agent");
        let ladder = async || {
            let all = store.ladders().await.expect("ladders");
            all.into_iter().find(|l| l.tenant == acme).expect("the tenant")
        };
        let before = ladder().await;
        assert_eq!(before.tenant_ids, []);
        assert_eq!(before.people, [(max.clone(), Level::Vetted, None), (olive.clone(), Level::Owner, None)], "people only, no agent");

        assert_eq!(refused(store.bind_owner(&tenant, &account_with(&max, 3)).await), Refused::NotTheOwner { by: max.clone() });
        let nowhere = account_with(&name("backfill-none"), 5);
        assert_eq!(refused(store.bind_owner(&nowhere, &owner).await), Refused::NotTheOwner { by: olive.clone() });
        assert_eq!(ladder().await, before, "a refusal writes nothing");
        assert_eq!(refused(store.level_of_account(&tenant, &owner).await), Refused::Unbound(olive.clone()));

        let entries = actions.log(&target(&acme, &olive), action::MAX_LOG).await.expect("log").len();
        for _ in 0..2 {
            store.bind_owner(&tenant, &owner).await.expect("bound, and again");
            assert_eq!(store.level_of_account(&tenant, &owner).await, Ok(Level::Owner));
        }
        assert_eq!(actions.log(&target(&acme, &olive), action::MAX_LOG).await.expect("log").len(), entries, "no change of level");
        let after = ladder().await;
        assert_eq!(after.tenant_ids, [tenant.id]);
        assert_eq!(after.people, [(max.clone(), Level::Vetted, None), (olive.clone(), Level::Owner, Some(owner.id))]);

        // Never over another account's id, the owner's or the tenant's.
        assert_eq!(refused(store.bind_owner(&tenant, &account_with(&olive, 7)).await), Refused::OtherAccount(olive.clone()));
        assert_eq!(refused(store.bind_owner(&account_with(&acme, 8), &owner).await), Refused::OtherTenant(acme.clone()));
        assert_eq!(refused(store.level_of_account(&tenant, &account_with(&olive, 7)).await), Refused::OtherAccount(olive.clone()));
        assert_eq!(ladder().await, after);
    }

    /// Review of mek#516: the version before doesn't end a transfer when it lowers the person named, so after
    /// a rollback the offer is still there. It is refused by the log, whoever raises them again and with
    /// whichever version; a new start is accepted. A change of anyone else, or in another tenant, by
    /// either version leaves the offer as it was.
    pub async fn an_offer_does_not_outlive_a_lowering_by_the_version_before(store: &dyn VersionBefore) {
        for (tenant, raised_before) in [("rollback-new", false), ("rollback-old", true)] {
            let (tenant, olive, max) = ladder(store, tenant).await;
            store.start_transfer(&tenant, &olive, max.user()).await.expect("start");
            let lowered = store.change_before(&tenant, &olive, max.user(), Level::Collaborator).await.expect("lowered");
            assert!(store.transfer(&tenant).await.expect("transfer").is_some(), "the version before leaves the offer");
            assert_eq!(
                refused(store.accept_transfer(&tenant, &max).await),
                Refused::NotKnown { who: name("max"), level: Level::Collaborator }
            );
            if raised_before {
                store.change_before(&tenant, &olive, max.user(), Level::Maintainer).await.expect("raised");
            } else {
                store.change(&tenant, &olive, max.user(), Level::Maintainer).await.expect("raised");
            }
            let outlived = Refused::OutlivedTransfer { who: name("max"), by: lowered.id };
            assert_eq!(refused(store.accept_transfer(&tenant, &max).await), outlived, "raised by the version before: {raised_before}");
            assert_eq!(level(store, &tenant, "olive").await, Level::Owner);
            assert_eq!(level(store, &tenant, "max").await, Level::Maintainer);
            store.start_transfer(&tenant, &olive, max.user()).await.expect("a new offer");
            store.accept_transfer(&tenant, &max).await.expect("the new offer is accepted");
            assert_eq!(level(store, &tenant, "max").await, Level::Owner);
        }

        // Changes of other people, and of a person of the same login elsewhere, are no reason to refuse.
        let (tenant, olive, max) = ladder(store, "rollback-others").await;
        let (elsewhere, ..) = ladder(store, "rollback-elsewhere").await;
        store.start_transfer(&tenant, &olive, max.user()).await.expect("start");
        store.change_before(&tenant, &olive, &name("sam"), Level::Vetted).await.expect("sam, by the version before");
        store.change(&tenant, &olive, &name("sam"), Level::Contributor).await.expect("sam, by this version");
        store.change_before(&elsewhere, &olive, max.user(), Level::Vetted).await.expect("max in another tenant");
        store.accept_transfer(&tenant, &max).await.expect("accept");
        assert_eq!(level(store, &tenant, "max").await, Level::Owner);
    }

    async fn level(store: &dyn Store, tenant: &Name, who: &str) -> Level {
        store.level(tenant, &name(who)).await.expect("level")
    }

    /// One step of the transfer model. `by` 0 to 3 is a person, 4 an agent of person 0; `who` and `to`
    /// are people 0 to 3; a `level` of 0 to 5 is a level, 6 and up the one above `who`'s now.
    #[derive(Clone, Copy, Debug)]
    pub enum TransferOp {
        Start { by: u8, to: u8 },
        Withdraw { by: u8 },
        Accept { by: u8 },
        Change { by: u8, who: u8, level: u8 },
    }

    /// What a run of [`transfer_model`] did, for a caller to see that it covered something.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct TransferStats {
        pub started: u32,
        pub withdrawn: u32,
        pub accepted: u32,
        pub ended: u32,
        pub refused: u32,
    }

    const PEOPLE: [&str; 4] = ["p0", "p1", "p2", "p3"];

    fn rank(l: Level) -> usize {
        Level::ALL.iter().position(|x| *x == l).expect("a level")
    }

    fn bump(n: &mut u32) {
        *n = n.saturating_add(1);
    }

    fn person(n: usize) -> Name {
        name(PEOPLE[n])
    }

    fn principal(by: u8) -> Principal {
        match by {
            4 => Principal::agent(name("waaagh"), person(0), name("g1")),
            n => Principal::person(person(usize::from(n))),
        }
    }

    /// The model of a tenant: each person's level, and the open transfer as (from, to).
    struct Model {
        levels: std::collections::BTreeMap<Name, Level>,
        open: Option<(Name, Name)>,
        stats: TransferStats,
    }

    impl Model {
        fn level(&self, who: &Name) -> Level {
            self.levels.get(who).copied().unwrap_or(Level::Stranger)
        }

        /// Whether the model accepts a change of `who` to `to` by `by`: the rules of [`check`], again.
        fn allows_change(&self, by: &Principal, who: &Name, to: Level) -> bool {
            let (from, by_level) = (self.level(who), self.level(by.user()));
            let step = to <= from || rank(to) == rank(from).saturating_add(1);
            let above = from != Level::Owner && rank(by_level) > rank(from).max(rank(to)) && by_level >= Level::Maintainer;
            matches!(by, Principal::Person { .. }) && by.user() != who && from != to && step && above && to != Level::Owner
        }

        /// One step on `store`, which must be accepted when the model accepts it and refused when it doesn't.
        async fn step(&mut self, store: &dyn Store, tenant: &Name, op: TransferOp) -> Result<(), String> {
            let at = format!("{op:?}");
            let (accepted, expect) = match op {
                TransferOp::Start { by, to } => {
                    let (me, to) = (principal(by), person(usize::from(to)));
                    let expect = matches!(me, Principal::Person { .. })
                        && self.level(me.user()) == Level::Owner
                        && *me.user() != to
                        && self.level(&to) >= Level::Maintainer;
                    let done = store.start_transfer(tenant, &me, &to).await.map(|_| ());
                    if expect && done.is_ok() {
                        self.open = Some((me.user().clone(), to));
                        bump(&mut self.stats.started);
                    }
                    (done, expect)
                }
                TransferOp::Withdraw { by } => {
                    let me = principal(by);
                    let expect = matches!(me, Principal::Person { .. }) && self.level(me.user()) == Level::Owner && self.open.is_some();
                    let done = store.withdraw_transfer(tenant, &me).await.map(|_| ());
                    if expect && done.is_ok() {
                        self.open = None;
                        bump(&mut self.stats.withdrawn);
                    }
                    (done, expect)
                }
                TransferOp::Accept { by } => {
                    let me = principal(by);
                    let named = self.open.as_ref().is_some_and(|(_, to)| to == me.user());
                    let expect = matches!(me, Principal::Person { .. }) && named && self.level(me.user()) == Level::Maintainer;
                    let done = store.accept_transfer(tenant, &me).await.map(|_| ());
                    if expect && done.is_ok() {
                        let (from, to) = self.open.take().ok_or("accepted, but the model has no transfer")?;
                        self.levels.insert(from, Level::Maintainer);
                        self.levels.insert(to, Level::Owner);
                        bump(&mut self.stats.accepted);
                    }
                    (done, expect)
                }
                TransferOp::Change { by, who, level } => {
                    let (me, who) = (principal(by), person(usize::from(who)));
                    let from = self.level(&who);
                    let to = Level::ALL.get(usize::from(level)).copied().unwrap_or_else(|| from.up().unwrap_or(from));
                    let expect = self.allows_change(&me, &who, to);
                    let done = store.change(tenant, &me, &who, to).await.map(|_| ());
                    if expect && done.is_ok() {
                        self.levels.insert(who.clone(), to);
                        if self.open.as_ref().is_some_and(|(_, t)| *t == who) && to < Level::Maintainer {
                            self.open = None;
                            bump(&mut self.stats.ended);
                        }
                    }
                    (done, expect)
                }
            };
            match accepted {
                Ok(()) if expect => Ok(()),
                Err(ChangeError::Refused(_)) if !expect => {
                    bump(&mut self.stats.refused);
                    Ok(())
                }
                other => Err(format!("{at}: expected accepted={expect}, got {other:?}")),
            }
        }

        /// Every level, the open transfer and the one owner are the model's.
        async fn agrees(&self, store: &dyn Store, tenant: &Name) -> Result<(), String> {
            for p in 0..PEOPLE.len() {
                let (got, want) = (store.level(tenant, &person(p)).await.map_err(|e| e.to_string())?, self.level(&person(p)));
                if got != want {
                    return Err(format!("{} is {got}, the model has {want}", person(p)));
                }
            }
            let got = store.transfer(tenant).await.map_err(|e| e.to_string())?.map(|t| (t.from, t.to));
            if got != self.open {
                return Err(format!("the transfer is {got:?}, the model has {:?}", self.open));
            }
            let members = store.members(tenant).await.map_err(|e| e.to_string())?;
            let owners: Vec<_> = members.into_iter().filter(|(_, l)| *l == Level::Owner).map(|(w, _)| w).collect();
            let want: Vec<_> = self.levels.iter().filter(|(_, l)| **l == Level::Owner).map(|(w, _)| w.clone()).collect();
            if owners != want || owners.len() != 1 {
                return Err(format!("owners are {owners:?}, the model has {want:?}"));
            }
            Ok(())
        }
    }

    /// Runs `ops` on `store` in a new tenant `tenant`, founded by `p0`, with `p1` and `p2` maintainers, and
    /// checks every answer against a model of the state machine in docs/platform.md: the owner starts to a
    /// maintainer, who accepts; withdraw and a second start end it; lowering the one named ends it; nothing else
    /// moves ownership, so there is one owner after every step and the log counts what was accepted.
    pub async fn transfer_model(
        store: &dyn Store,
        actions: &dyn action::Store,
        tenant: &str,
        ops: &[TransferOp],
    ) -> Result<TransferStats, String> {
        let tenant = name(tenant);
        let fail = |e: ChangeError| format!("store: {e}");
        store.found(&account(&tenant), &account(&person(0))).await.map_err(fail)?;
        let mut model = Model { levels: [(person(0), Level::Owner)].into(), open: None, stats: TransferStats::default() };
        for p in [1, 2] {
            for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
                store.change(&tenant, &principal(0), &person(p), to).await.map_err(fail)?;
            }
            model.levels.insert(person(p), Level::Maintainer);
        }
        for (n, op) in ops.iter().enumerate() {
            model.step(store, &tenant, *op).await.map_err(|e| format!("step {n} {e}"))?;
            model.agrees(store, &tenant).await.map_err(|e| format!("after step {n} {op:?}: {e}"))?;
        }
        // The log holds each accepted step once.
        let log = actions.log(&super::transfer_target(&tenant), action::MAX_LOG).await.map_err(|e| e.to_string())?;
        let count = |what: &str| u32::try_from(log.iter().filter(|e| e.action.what == what).count()).unwrap_or(u32::MAX);
        let (stats, counted) = (model.stats, (count(super::START), count(super::WITHDRAW), count(super::ACCEPT), count(super::END)));
        if counted != (stats.started, stats.withdrawn, stats.accepted, stats.ended) {
            return Err(format!("the log has {counted:?} of start, withdraw, accept and end; the model {stats:?}"));
        }
        Ok(stats)
    }
}

#[cfg(test)]
#[expect(clippy::arithmetic_side_effects, reason = "test code: small counts")]
mod tests {
    use super::*;
    use conformance::account;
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
    async fn a_tenant_has_one_owner() {
        let (store, actions) = stores();
        conformance::a_tenant_has_one_owner(&store, actions.as_ref()).await;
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
    async fn a_person_sets_their_own_agent_and_lowering_the_person_lowers_it() {
        let (store, actions) = stores();
        conformance::a_person_sets_their_own_agent_and_lowering_the_person_lowers_it(&store, actions.as_ref()).await;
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
                    let above = from != &Level::Owner && by > from && by > to && by >= &Level::Maintainer;
                    let allowed = one_step && above;
                    assert_eq!(got.is_ok(), allowed, "{by} moving {from} to {to}: {got:?}");
                    // Someone else's agent is a level like any other, nobody is made an owner, an agent included.
                    let agent = name("waaagh@olive");
                    let for_agent = check(&person(&name("max")), *by, &agent, *from, *to, false);
                    assert_eq!(for_agent.is_ok(), allowed, "{by} moving the agent {from} to {to}: {for_agent:?}");
                    // Their own agent: up to their own level, one step up, never to or from owner.
                    let own = check(&person(&olive), *by, &agent, *from, *to, false);
                    let mine = one_step && to != &Level::Owner && from != &Level::Owner && to <= by;
                    assert_eq!(own.is_ok(), mine, "{by} moving their own agent {from} to {to}: {own:?}");
                    assert!(
                        *to != Level::Owner || got == Err(Refused::OneOwner) || got == Err(Refused::OwnLevel),
                        "{by} to owner: {got:?}"
                    );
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
        let change = plan_change(&tenant, &olive, Level::Owner, &sam, Level::Unknown, Level::Vetted, &Seen::default()).map(|p| p.to);
        assert_eq!(change, Err(Refused::UnknownLevel { who: sam.clone() }.into()));
        let to_unknown = plan_change(&tenant, &olive, Level::Owner, &sam, Level::Vetted, Level::Unknown, &Seen::default()).map(|p| p.to);
        assert_eq!(to_unknown, Err(Refused::NotARung.into()));
        // An actor at an unknown level changes nobody.
        assert!(matches!(check(&olive, Level::Unknown, &sam, Level::Stranger, Level::Vetted, false), Err(Refused::NotAbove { .. })));
        let entry = Entry {
            id: 7,
            at_ms: 0,
            action: Action::done(olive.clone(), VERB, &target(&tenant, &sam), "from vetted to stranger").expect("ok"),
        };
        let undo = plan_undo(&tenant, &olive, &entry, None, &Seen::default(), |w| if *w == sam { Level::Unknown } else { Level::Owner })
            .map(|p| p.to);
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
    /// changes one, whoever changes a level is above both ends (nobody is made an owner, nobody lowers the
    /// owner or changes their own), an undo restores exactly the level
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
        /// above no owner's; up by one unless restoring. Nobody is made an owner.
        fn allowed(by: &Principal, by_level: Level, who: &Name, from: Level, to: Level, restoring: bool) -> bool {
            let person = matches!(by, Principal::Person { .. });
            let step = restoring || to <= from || rank(to) == rank(from) + 1;
            let above = from != Level::Owner && rank(by_level) > rank(from).max(rank(to)) && by_level >= Level::Maintainer;
            person && by.user() != who && from != to && step && above && to != Level::Owner
        }

        #[test]
        fn the_ladder_is_climbed_one_step_and_undo_restores() {
            property(ops(), |cx, ops: Vec<Op>| {
                let (store, actions) = stores();
                let rt = tokio::runtime::Builder::new_current_thread().build().expect("rt");
                let tenant = name("acme");
                rt.block_on(store.found(&account(&tenant), &account(&name(PEOPLE[0])))).expect("found");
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
                    // Exactly one owner, the founder, whatever was asked.
                    let owners = rt.block_on(store.members(&tenant)).expect("members").into_iter().filter(|(_, l)| *l == Level::Owner);
                    prop_assert_eq!(owners.map(|(w, _)| w).collect::<Vec<_>>(), vec![name(PEOPLE[0])], "one owner");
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

    #[tokio::test]
    async fn a_login_is_its_account() {
        let (store, actions) = stores();
        conformance::a_login_is_its_account(&store, actions.as_ref()).await;
    }

    #[tokio::test]
    async fn a_grant_binds_the_account() {
        let (store, actions) = stores();
        conformance::a_grant_binds_the_account(&store, actions.as_ref()).await;
    }

    #[tokio::test]
    async fn an_owner_from_before_the_ids_is_bound() {
        let (store, actions) = stores();
        conformance::an_owner_from_before_the_ids_is_bound(&store, actions.as_ref()).await;
    }

    /// Random foundings, promotions and reads that name accounts, with two logins of tenants and people and two
    /// ids each, so that logins are reused and accounts renamed, against a model: a read gets a level above
    /// stranger only for the two accounts that `found` or a grant recorded under those logins; a level granted by
    /// login alone counts for no account; a grant never raises another account's level; a tenant founded by one account is never founded or read by another.
    mod ids_model {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        const LOGINS: [&str; 2] = ["a", "b"];

        #[derive(Clone, Debug)]
        enum Op {
            Found {
                tenant: u8,
                tenant_id: u8,
                who: u8,
                who_id: u8,
            },
            /// The tenant's owner (by login) promotes `who` a step, by login alone.
            Promote {
                tenant: u8,
                who: u8,
            },
            /// The same, naming the accounts.
            Grant {
                tenant: u8,
                tenant_id: u8,
                who: u8,
                who_id: u8,
            },
            /// The owner lowers `who` to stranger.
            Lower {
                tenant: u8,
                who: u8,
            },
            Read {
                tenant: u8,
                tenant_id: u8,
                who: u8,
                who_id: u8,
            },
        }

        fn ops() -> Gen<Vec<Op>> {
            let small = || gens::u8_range(0..=1);
            let quad = || gens::tuple((small(), small(), small(), small()));
            let op = gens::frequency([
                (2, quad().map(|(tenant, tenant_id, who, who_id)| Op::Found { tenant, tenant_id, who, who_id })),
                (6, gens::tuple((small(), small())).map(|(tenant, who)| Op::Promote { tenant, who })),
                (4, quad().map(|(tenant, tenant_id, who, who_id)| Op::Grant { tenant, tenant_id, who, who_id })),
                (1, gens::tuple((small(), small())).map(|(tenant, who)| Op::Lower { tenant, who })),
                (8, quad().map(|(tenant, tenant_id, who, who_id)| Op::Read { tenant, tenant_id, who, who_id })),
            ]);
            gens::vec(op, 0..=120)
        }

        fn acct(login: u8, id: u8, base: u64) -> Account {
            conformance::account_with(&name(LOGINS[usize::from(login)]), base + u64::from(id) + 1)
        }

        /// A founded tenant: its id, its owner's login, and each login's level and the account it is bound to.
        struct Tenant {
            id: GithubId,
            owner: Name,
            levels: BTreeMap<Name, (Level, Option<GithubId>)>,
        }

        #[test]
        fn only_the_accounts_found_recorded_get_a_level() {
            property(ops(), |cx, ops: Vec<Op>| {
                let (store, _) = stores();
                let rt = tokio::runtime::Builder::new_current_thread().build().expect("rt");
                let mut model: BTreeMap<Name, Tenant> = BTreeMap::new();
                for op in &ops {
                    match *op {
                        Op::Found { tenant, tenant_id, who, who_id } => {
                            let (t, w) = (acct(tenant, tenant_id, 10), acct(who, who_id, 20));
                            let got = rt.block_on(store.found(&t, &w)).map(|_| ());
                            let want = match model.get(&t.login) {
                                None => Ok(()),
                                Some(m) if m.id != t.id => Err(Refused::OtherTenant(t.login.clone()).into()),
                                Some(_) => Err(Refused::Founded(t.login.clone()).into()),
                            };
                            prop_assert_eq!(&got, &want, "{op:?}");
                            if got.is_ok() {
                                let levels = BTreeMap::from([(w.login.clone(), (Level::Owner, Some(w.id)))]);
                                model.insert(t.login.clone(), Tenant { id: t.id, owner: w.login, levels });
                                cx.collect("founded");
                            }
                        }
                        Op::Promote { tenant, who } => {
                            let (t, w) = (name(LOGINS[usize::from(tenant)]), name(LOGINS[usize::from(who)]));
                            let Some(m) = model.get_mut(&t) else { continue };
                            let (from, id) = m.levels.get(&w).copied().unwrap_or((Level::Stranger, None));
                            let Some(to) = from.up().filter(|to| *to <= Level::Maintainer && w != m.owner) else { continue };
                            rt.block_on(store.change(&t, &Principal::person(m.owner.clone()), &w, to)).expect("a promotion by the owner");
                            m.levels.insert(w, (to, id));
                        }
                        Op::Grant { tenant, tenant_id, who, who_id } => {
                            let (t, w) = (acct(tenant, tenant_id, 10), acct(who, who_id, 20));
                            let Some(m) = model.get_mut(&t.login) else { continue };
                            let (from, id) = m.levels.get(&w.login).copied().unwrap_or((Level::Stranger, None));
                            let Some(to) = from.up().filter(|to| *to <= Level::Maintainer && w.login != m.owner) else { continue };
                            let ids = Some(Bind { tenant: t.id, who: w.id });
                            let got =
                                rt.block_on(store.change_as(&t.login, &Principal::person(m.owner.clone()), &w.login, to, ids)).map(|_| ());
                            let want = if m.id != t.id {
                                Err(Refused::OtherTenant(t.login.clone()))
                            } else if from > Level::Stranger && id.is_some_and(|id| id != w.id) {
                                Err(Refused::OtherAccount(w.login.clone()))
                            } else {
                                m.levels.insert(w.login.clone(), (to, Some(w.id)));
                                Ok(())
                            };
                            cx.collect(if want.is_ok() { "granted to an account" } else { "a grant refused" });
                            prop_assert_eq!(got, want.map_err(ChangeError::from), "{op:?}");
                        }
                        Op::Lower { tenant, who } => {
                            let (t, w) = (name(LOGINS[usize::from(tenant)]), name(LOGINS[usize::from(who)]));
                            let Some(m) = model.get_mut(&t) else { continue };
                            let Some((level, _)) = m.levels.get_mut(&w).filter(|(l, _)| *l > Level::Stranger && w != m.owner) else {
                                continue;
                            };
                            rt.block_on(store.change(&t, &Principal::person(m.owner.clone()), &w, Level::Stranger)).expect("lowered");
                            *level = Level::Stranger;
                        }
                        Op::Read { tenant, tenant_id, who, who_id } => {
                            let (t, w) = (acct(tenant, tenant_id, 10), acct(who, who_id, 20));
                            let got = rt.block_on(store.level_of_account(&t, &w));
                            let want = match model.get(&t.login) {
                                None => Ok(Level::Stranger),
                                Some(m) if m.id != t.id => Err(Refused::OtherTenant(t.login.clone())),
                                Some(m) => match m.levels.get(&w.login).copied() {
                                    Some((_, Some(id))) if id != w.id => Err(Refused::OtherAccount(w.login.clone())),
                                    Some((level, Some(_))) => Ok(level),
                                    None | Some((Level::Stranger, None)) => Ok(Level::Stranger),
                                    Some((_, None)) => Err(Refused::Unbound(w.login.clone())),
                                },
                            };
                            cx.collect(match &want {
                                Ok(l) if *l > Level::Stranger => "a level",
                                Ok(_) => "a stranger",
                                Err(Refused::OtherTenant(_)) => "another tenant",
                                Err(Refused::OtherAccount(_)) => "another account",
                                Err(_) => "unbound",
                            });
                            prop_assert_eq!(got, want.map_err(ChangeError::from), "{op:?}");
                        }
                    }
                }
            })
            .cover("a level", 5.0)
            .cover("another tenant", 5.0)
            .cover("another account", 5.0)
            .cover("unbound", 2.0)
            .cover("granted to an account", 5.0)
            .cover("a grant refused", 5.0)
            .check();
        }
    }

    #[tokio::test]
    async fn an_owner_transfers_the_org_to_a_maintainer_who_accepts() {
        let (store, actions) = stores();
        conformance::an_owner_transfers_the_org_to_a_maintainer_who_accepts(&store, actions.as_ref()).await;
    }

    /// The transfer's state machine (docs/platform.md) against a model of it, on the store: start, withdraw
    /// and accept by anyone, an agent included, mixed with changes of level. After every step the levels,
    /// the open transfer and the one owner are the model's, and the log holds what was accepted. The same
    /// model runs on Postgres in the e2e suite (`transfer_model_on_test_backend`).
    mod transfer_model {
        use super::*;
        use conformance::{TransferOp, transfer_model};
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        fn ops() -> Gen<Vec<TransferOp>> {
            // The people who can win are likelier: whoever is owner starts, and the maintainers accept.
            let by = || gens::frequency([(6, gens::u8_range(0..=2)), (1, gens::u8_range(3..=4))]);
            let op = gens::frequency([
                (5, gens::tuple((by(), gens::u8_range(0..=2))).map(|(by, to)| TransferOp::Start { by, to })),
                (3, by().map(|by| TransferOp::Withdraw { by })),
                (6, by().map(|by| TransferOp::Accept { by })),
                (
                    5,
                    gens::tuple((by(), gens::u8_range(0..=2), gens::u8_range(0..=4))).map(|(by, who, level)| TransferOp::Change {
                        by,
                        who,
                        level,
                    }),
                ),
            ]);
            gens::vec(op, 0..=60)
        }

        #[test]
        fn ownership_moves_only_by_a_start_and_an_accept() {
            property(ops(), |cx, ops: Vec<TransferOp>| {
                let (store, actions) = stores();
                let rt = tokio::runtime::Builder::new_current_thread().build().expect("rt");
                match rt.block_on(transfer_model(&store, actions.as_ref(), "acme", &ops)) {
                    Ok(stats) => {
                        cx.collect(if stats.accepted > 0 { "accepted" } else { "none accepted" });
                        cx.collect(if stats.withdrawn > 0 { "withdrawn" } else { "none withdrawn" });
                        cx.collect(if stats.ended > 0 { "ended by a lowering" } else { "none ended" });
                    }
                    Err(why) => prop_assert!(false, "{why}"),
                }
            })
            .cover("accepted", 5.0)
            .cover("withdrawn", 2.0)
            .cover("ended by a lowering", 1.0)
            .check();
        }
    }
}
