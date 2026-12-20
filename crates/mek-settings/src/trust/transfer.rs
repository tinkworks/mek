//! Transferring an org's ownership (docs/platform.md, "Transferring an org's ownership"; the owner's
//! decisions on mek#492): the rules every [`Store`](super::Store) applies, on the levels it read in the
//! step that uses them, under the tenant's lock.
//!
//! A tenant has at most one open [`Transfer`]: `from` the owner who started it, `to` the person named. Only
//! the owner starts or withdraws one; only `to` accepts, and `to` has to be a maintainer then, as when
//! named, with no change of their level in between; the old owner becomes a maintainer in the same step. An
//! agent does none of it, whoever it acts for. A transfer ends by accept, withdraw, a second start, or `to`
//! being lowered below maintainer.
//!
//! Each step is an entry of the action log on [`target`], by who did it, written with it in one step:
//! [`START`], [`WITHDRAW`], [`ACCEPT`] and [`END`] (`to` lowered). The swap is also the two changes of level
//! it is ([`super::VERB`]), by the new owner. Only the trust store writes these verbs.

use super::{ChangeError, Level, Refused, Reversal, Seen, VERB, split, target as level_target};
use crate::action::{self, Action, Entry, Name, Principal};

/// The action log's `what` for starting a transfer.
pub const START: &str = "trust.transfer.start";
/// ... for withdrawing it.
pub const WITHDRAW: &str = "trust.transfer.withdraw";
/// ... for accepting it.
pub const ACCEPT: &str = "trust.transfer.accept";
/// ... for the end of one because its new owner was lowered below maintainer.
pub const END: &str = "trust.transfer.end";

/// The action log's target for `tenant`'s transfers.
pub fn target(tenant: &Name) -> String {
    format!("transfer/{tenant}")
}

/// An open transfer: `from` is the owner who started it and `to` the person who may accept. `entry` is
/// the id of the entry that started it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub from: Name,
    pub to: Name,
    pub entry: u64,
}

/// What an accepted transfer wrote: its own entry and the two changes of level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Accepted {
    pub entry: Entry,
    /// The old owner, now a maintainer.
    pub demoted: Entry,
    /// The new owner.
    pub promoted: Entry,
}

fn action(by: &Principal, what: &str, target: &str, undo: &str) -> Result<Action, ChangeError> {
    Action::done(by.clone(), what, target, undo).map_err(action::Refused::from).map_err(Refused::from).map_err(Into::into)
}

/// The person `by` is: never an agent, nor a name that is an agent's.
fn person(by: &Principal) -> Result<&Name, Refused> {
    let Principal::Person { user } = by else { return Err(Refused::NotAPerson) };
    if split(user).is_some() { Err(Refused::NotAPersonName) } else { Ok(user) }
}

/// Starting a transfer to `to`, whose level is `to_level`, by `by`, whose level is `by_level`.
pub(super) fn plan_start(tenant: &Name, by: &Principal, by_level: Level, to: &Name, to_level: Level) -> Result<Action, ChangeError> {
    let from = person(by)?;
    if by_level != Level::Owner {
        return Err(Refused::NotTheOwner { by: from.clone() }.into());
    }
    if split(to).is_some() {
        return Err(Refused::NotAPersonName.into());
    }
    if from == to {
        return Err(Refused::ToYourself.into());
    }
    if to_level == Level::Unknown {
        return Err(Refused::UnknownLevel { who: to.clone() }.into());
    }
    if to_level < Level::Maintainer {
        return Err(Refused::NotKnown { who: to.clone(), level: to_level }.into());
    }
    action(by, START, &target(tenant), "withdraw it")
}

/// Withdrawing the open transfer, if there is one, by `by`.
pub(super) fn plan_withdraw(tenant: &Name, by: &Principal, by_level: Level, open: Option<&Transfer>) -> Result<Action, ChangeError> {
    let from = person(by)?;
    if by_level != Level::Owner {
        return Err(Refused::NotTheOwner { by: from.clone() }.into());
    }
    if open.is_none() {
        return Err(Refused::NoTransfer.into());
    }
    action(by, WITHDRAW, &target(tenant), "start it again")
}

/// What accepting writes: the three actions, and who is moved.
pub(super) struct Accept {
    pub entry: Action,
    pub demote: (Name, Action),
    pub promote: (Name, Action),
}

/// Accepting the open transfer by `by`, at `by_level`, when `owner` is the tenant's owner and `later` is the
/// first change of `by`'s level after the transfer's entry, if there is one. This version ends the transfer
/// when it lowers `to`, the version before migration 30 doesn't; both write the change to the log, so any
/// change there since the start refuses, also when `by` is a maintainer again.
pub(super) fn plan_accept(
    tenant: &Name,
    by: &Principal,
    by_level: Level,
    open: Option<&Transfer>,
    owner: Option<&Name>,
    later: Option<u64>,
) -> Result<Accept, ChangeError> {
    let to = person(by)?;
    // No transfer and one for somebody else are the same answer: a stranger learns nothing.
    let Some(open) = open.filter(|t| t.to == *to) else { return Err(Refused::NotTheNewOwner.into()) };
    if owner != Some(&open.from) {
        return Err(Refused::StaleTransfer { from: open.from.clone() }.into());
    }
    if by_level != Level::Maintainer {
        return Err(Refused::NotKnown { who: to.clone(), level: by_level }.into());
    }
    if let Some(by) = later {
        return Err(Refused::OutlivedTransfer { who: to.clone(), by }.into());
    }
    let moved = |who: &Name, from: Level, to: Level| action(by, VERB, &level_target(tenant, who), &Reversal { from: to, to: from }.text());
    Ok(Accept {
        entry: action(by, ACCEPT, &target(tenant), "the new owner starts a transfer back")?,
        demote: (open.from.clone(), moved(&open.from, Level::Owner, Level::Maintainer)?),
        promote: (to.clone(), moved(to, Level::Maintainer, Level::Owner)?),
    })
}

/// The entry that ends the open transfer when `who` is set to `to`: its new owner, lowered below
/// maintainer. `by` is whoever changed the level.
pub(super) fn ends(tenant: &Name, by: &Principal, seen: &Seen, who: &Name, to: Level) -> Result<Option<Action>, ChangeError> {
    match &seen.transfer {
        Some(open) if open.to == *who && to < Level::Maintainer => Ok(Some(action(by, END, &target(tenant), "start it again")?)),
        _ => Ok(None),
    }
}
