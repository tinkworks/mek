//! Whose pull requests a merge-queue group holds, from GitHub's data, so that a group gets no more rights than
//! the pull requests in it have alone (docs/design.md, merge queue).
//!
//! The queue's branch name says which pull request a group is for, and a name is anyone's to write: it is only
//! the pull request to ask GitHub about. What makes a pull request a member is what GitHub says now: it is open,
//! into the default branch, and its merge, the commit that was tested, has the tree of the group's commit. A
//! group that holds the same code its pull request passed with is that pull request alone. Anything else, such
//! as a group of several, a pull request pushed to or closed meanwhile, or no pull request GitHub knows, is
//! unknown, and a group with an unknown member gets no machine.

use crate::api::{Error, InstallationApi, Sha};

/// A pull request of a group, as GitHub says now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Member {
    pub(crate) number: u64,
    /// Whether its commits come from another repository.
    pub(crate) fork: bool,
    /// Its newest commit, which was tested.
    pub(crate) head: Sha,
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

    /// The pull request whose runs the group may take machine answers from: the one member, if it is the
    /// repository's own. Its run tested the same files.
    pub(crate) fn alone(&self) -> Option<&Member> {
        match self {
            Members::Known(members) => match members.as_slice() {
                [one] if !one.fork => Some(one),
                _ => None,
            },
            Members::Unknown(_) => None,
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
pub(crate) async fn name(github: &InstallationApi<'_>, head: &Sha, head_ref: &str, merges: &[Sha]) -> Result<Members, Error> {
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
        Err(_) => return Ok(Members::Unknown("GitHub has no such pull request")),
    };
    if !pull.open || !pull.into_default {
        return Ok(Members::Unknown("the pull request is closed or not for the default branch"));
    }
    let Some(merge) = pull.merge else { return Ok(Members::Unknown("GitHub has no tested merge of the pull request")) };
    let (group, tested) = match (github.tree_of(head).await, github.tree_of(&merge).await) {
        (Ok(group), Ok(tested)) => (group, tested),
        (Err(error), _) | (_, Err(error)) if error.is_transient() => return Err(error),
        _ => return Ok(Members::Unknown("GitHub can't say what the commits hold")),
    };
    if group != tested {
        return Ok(Members::Unknown("the group holds other code than the pull request was tested with"));
    }
    Ok(Members::Known(vec![Member { number, fork: pull.fork, head: pull.head }]))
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
    fn only_a_known_group_of_the_repository's_own_is_own() {
        let one = |fork| Member { number: 1, fork, head: Sha::of(&mek_runs::Commit::new(&"a".repeat(40)).expect("a commit")) };
        assert!(Members::Known(vec![one(false)]).own());
        assert!(!Members::Known(vec![one(false), one(true)]).own());
        assert!(!Members::Known(vec![one(true)]).own());
        assert!(!Members::Known(vec![]).own());
        assert!(!Members::Unknown("why").own());
    }
}
