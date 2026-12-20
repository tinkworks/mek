//! Whose pull requests a merge-queue group holds, from GitHub's data and mek's own runs, and what that lets the
//! group take (docs/design.md, "Who may write the cache"; docs/hosting.md, the merge queue).
//!
//! # The rule
//!
//! **Naming.** The queue's branch name says which pull request a group is for, and a name is anyone's to write: it is
//! only the pull request to ask GitHub about. A group is that pull request's alone, a *member*, when all of this holds:
//!
//! - the group's commit is the one commit after the queue's base (a group of several is not named yet);
//! - GitHub says the pull request is open and for the default branch, and gives its newest commit, its head;
//! - mek's newest finished run of that head, of that pull request, passed, and its files are GitHub's merge of exactly
//!   that head (the files commit's second parent is the head) and have the tree of the group's commit. A commit's id fixes
//!   its tree, so the run's record is the proof: nothing GitHub says *now* about the merge counts, and a pull request that
//!   was pushed to has no passed run of its new head with the group's tree.
//!
//! Anything else (several pull requests, a pull request closed or pushed to meanwhile, one GitHub or mek has nothing
//! for, other code than the one that passed) leaves the members unknown, and a group with an unknown member gets no
//! machine. GitHub failing in a way that trying again may mend is retried; another failure leaves them unknown.
//!
//! **Rights.** A group of one is its member's: a machine starts for it only if the pull request is the repository's
//! own, never a fork's, as alone. Several or unknown: none.
//!
//! **Whose answers a group may take.**
//!
//! - What needs no machine: anyone's, as for every run.
//! - A machine's answer from main, for the same inputs, as every run.
//! - A machine's answer from a run of the same group scope ([`Scope::Group`]), for the same inputs: a retry of the
//!   same group.
//! - From the proof run only, and only for a group that is a member's: each passed answer that run's machine made
//!   itself (an answer the run took from another run is not taken again: the group looks for it by its inputs as
//!   any run does), for the same call, with the same inputs, and none where the run had none. It is the owner's decision of
//!   2026-12-20 that the same code as the pull request passed with is reused and instant. What can't be: a workflow
//!   run (`actions()`: it names the merge commit, which differs, and GitHub's runner runs on the group's commit), a job
//!   that reads git (`shellTest`: it sees the commit id and its history) and anything that names the commit or the base
//!   in its inputs (`repoRules`, `plan`, `lockRules`: they cost no machine).
//! - Never another pull request's, a fork's, or another group's machine answers.
//!
//! **What a group's own answers are for.** Its machine answers are the group's alone, in a scope of their own that no
//! run of another scope reads, main's included: the group may never land, and what its machine made says nothing of
//! main. They are not shared with the pull request either, whose own level is its own. What needs no machine is
//! shared as always. The cache for fetches: a group reads main's level and writes nothing. Not yet true for `lint`,
//! `docs` and `check` for Windows: `spec()` still gives every run, a group's too, the shared level with a `put` for what
//! cargo-xwin downloads, until mek#517 lands after this.

use crate::api::{Error, InstallationApi, Sha};
use http::StatusCode;
use mek_runs::{Commit, Outcome, RunId, Scope, Store};

/// A pull request of a group, as GitHub says now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Member {
    pub(crate) number: u64,
    /// Whether its commits come from another repository.
    pub(crate) fork: bool,
    /// The run of the pull request's head that passed with the group's code: the group's proof.
    pub(crate) proof: RunId,
}

/// The pull requests of a group, or why they are not known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Members {
    Known(Vec<Member>),
    Unknown(&'static str),
}

impl Members {
    /// Whether every member is the repository's own, as a pull request alone must be for a job to get a machine.
    /// A group with a member that isn't known, or no member, is not.
    pub(crate) fn own(&self) -> bool {
        matches!(self, Members::Known(members) if !members.is_empty() && members.iter().all(|m| !m.fork))
    }

    /// The member whose run's machine answers the group may take: the one, if it is the repository's own.
    pub(crate) fn alone(&self) -> Option<&Member> {
        match self {
            Members::Known(members) => match members.as_slice() {
                [one] if !one.fork => Some(one),
                _ => None,
            },
            Members::Unknown(_) => None,
        }
    }

    /// The scope of the group's run: its member's, or `Group(0)`, which no pull request has.
    pub(crate) fn scope(&self) -> Scope {
        match self {
            Members::Known(members) => match members.as_slice() {
                [one] => Scope::Group(one.number),
                _ => Scope::Group(0),
            },
            Members::Unknown(_) => Scope::Group(0),
        }
    }

    /// For the check's summary. Numbers only: nothing an author wrote.
    pub(crate) fn summary(&self) -> String {
        match self {
            Members::Known(members) => {
                let list: Vec<String> =
                    members.iter().map(|m| format!("#{}{}", m.number, if m.fork { " (a fork's)" } else { "" })).collect();
                format!("Pull requests in this group: {}.", list.join(", "))
            }
            Members::Unknown(why) => format!("Pull requests in this group: not known ({why}), so no job gets a machine."),
        }
    }
}

/// The number in the queue's branch name, `refs/heads/gh-readonly-queue/<base>/pr-<number>-<sha>`: a hint, never a
/// fact.
pub(crate) fn hint(head_ref: &str) -> Option<u64> {
    let last = head_ref.strip_prefix("refs/heads/gh-readonly-queue/")?.rsplit('/').next()?;
    let digits = last.strip_prefix("pr-")?.split('-').next()?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The group's pull requests. `merges` is the group's line of first parents after its base, oldest first. An error
/// only where trying again may help; whatever else GitHub can't say leaves them unknown.
pub(crate) async fn name(
    github: &InstallationApi<'_>,
    runs: &dyn Store,
    repository: &str,
    head: &Sha,
    head_ref: &str,
    merges: &[Sha],
) -> Result<Members, Error> {
    let [only] = merges else {
        return Ok(Members::Unknown(if merges.is_empty() {
            "the group has no commit of its own"
        } else {
            "a group of several pull requests isn't named yet"
        }));
    };
    if only != head {
        return Ok(Members::Unknown("the group's commit is not the end of its line"));
    }
    let Some(number) = hint(head_ref) else { return Ok(Members::Unknown("its branch names no pull request")) };
    let pull = match github.pull(number).await {
        Ok(pull) => pull,
        Err(error) if error.is_transient() => return Err(error),
        Err(Error::Status { status, .. }) if status == StatusCode::NOT_FOUND => {
            return Ok(Members::Unknown("GitHub has no such pull request"));
        }
        Err(Error::RateLimited { .. }) => return Ok(Members::Unknown("GitHub's rate limit stopped the question about the pull request")),
        Err(_) => return Ok(Members::Unknown("GitHub wouldn't answer about the pull request")),
    };
    if !pull.open || !pull.into_default {
        return Ok(Members::Unknown("the pull request is closed or not for the default branch"));
    }
    let group = match github.tree_of(head).await {
        Ok(tree) => tree,
        Err(error) if error.is_transient() => return Err(error),
        Err(_) => return Ok(Members::Unknown("GitHub can't say what the group's commit holds")),
    };
    let Some(proof) = proof(github, runs, repository, number, &pull.head, &group).await? else {
        return Ok(Members::Unknown("mek's newest finished run of this pull request's head didn't pass with the group's code"));
    };
    Ok(Members::Known(vec![Member { number, fork: pull.fork, proof }]))
}

/// The newest finished run of pull request `number`'s `head`, if it passed, on files that are GitHub's merge of `head`
/// and have `tree`. Only the newest counts: a head that passed and then failed when run again proves nothing. A run, its
/// files and their tree don't change, so this is the same whatever GitHub shows of the merge now.
async fn proof(
    github: &InstallationApi<'_>,
    runs: &dyn Store,
    repository: &str,
    number: u64,
    head: &Sha,
    tree: &str,
) -> Result<Option<RunId>, Error> {
    let Some(at) = Commit::new(head.as_str()) else { return Ok(None) };
    for listed in runs.at_head(repository, &at).await.map_err(Error::Runs)? {
        let run = listed.run;
        // An open run has no word yet.
        if run.about.scope != Scope::Pull(number) || run.outcome.is_none() {
            continue;
        }
        if run.outcome != Some(Outcome::Passed) {
            return Ok(None);
        }
        let files = Sha::of(&run.about.files);
        let merged = match github.parents(&files).await {
            Ok(parents) => matches!(parents.as_slice(), [_, of] if of == head),
            Err(error) if error.is_transient() => return Err(error),
            Err(_) => false,
        };
        if !merged {
            return Ok(None);
        }
        return match github.tree_of(&files).await {
            Ok(held) if held == tree => Ok(Some(run.id)),
            Err(error) if error.is_transient() => Err(error),
            Ok(_) | Err(_) => Ok(None),
        };
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hint_is_the_number_in_the_queues_branch_name_and_nothing_else() {
        let name = |n: &str| format!("refs/heads/gh-readonly-queue/main/{n}");
        assert_eq!(hint(&name("pr-12-0123abcd")), Some(12));
        assert_eq!(hint(&name("pr-12")), Some(12));
        for bad in ["pr--x", "pr-x-1", "pr-+1-x", "pr-1_2-x", "pull-1", "pr-99999999999999999999999-x", ""] {
            assert_eq!(hint(&name(bad)), None, "{bad}");
        }
        assert_eq!(hint("refs/heads/pr-12-x"), None, "not the queue's namespace");
        assert_eq!(hint("pr-12-x"), None);
    }

    #[test]
    fn only_a_known_group_of_the_repository_own_is_own() {
        let one = |fork| Member { number: 1, fork, proof: 1 };
        assert!(Members::Known(vec![one(false)]).own());
        assert!(!Members::Known(vec![one(false), one(true)]).own());
        assert!(!Members::Known(vec![one(true)]).own());
        assert!(!Members::Known(vec![]).own());
        assert!(!Members::Unknown("why").own());
    }

    #[test]
    fn a_group_has_a_scope_of_its_own_that_no_pull_request_has() {
        let one = |number, fork| Member { number, fork, proof: 1 };
        assert_eq!(Members::Known(vec![one(5, false)]).scope(), Scope::Group(5));
        assert_eq!(Members::Known(vec![one(5, true)]).scope(), Scope::Group(5), "a fork's group has its own, and no machine");
        assert_eq!(Members::Known(vec![one(5, false), one(6, false)]).scope(), Scope::Group(0));
        assert_eq!(Members::Unknown("why").scope(), Scope::Group(0));
        assert_eq!(Members::Known(vec![one(5, false)]).alone().map(|m| m.number), Some(5));
        assert!(Members::Known(vec![one(5, true)]).alone().is_none());
    }
}
