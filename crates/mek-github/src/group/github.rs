//! GitHub's own merge queue.

use super::queues::{Asked, Candidate, Ejected, Event, Line, MergeQueue, Report};
use super::{Members, name};
use crate::api::{Error, InstallationApi, Sha};
use futures_util::future::BoxFuture;

#[derive(Debug)]
pub(crate) struct GithubQueue;

impl MergeQueue for GithubQueue {
    fn recognize(&self, event: &Event<'_>) -> Option<Candidate> {
        match event {
            Event::Group(candidate) => Some(candidate.clone()),
            Event::Push { .. } | Event::BotPull { .. } => None,
        }
    }

    fn confirm<'a>(&'a self, asked: &'a Asked<'a>, candidate: &'a Candidate) -> BoxFuture<'a, Result<Option<Line>, Error>> {
        Box::pin(async move {
            let Some(base) = &candidate.base else { return Ok(None) };
            if candidate.base_ref != format!("refs/heads/{}", asked.default_branch) {
                return Ok(None);
            }
            let base = Sha::of(base);
            // Errs unless the base is on the head's line of first parents.
            let merges = asked.github.merges(&base, &Sha::of(&candidate.head)).await?;
            Ok(Some(Line { base, merges }))
        })
    }

    fn members<'a>(&'a self, asked: &'a Asked<'a>, candidate: &'a Candidate, line: &'a Line) -> BoxFuture<'a, Result<Members, Error>> {
        Box::pin(name(asked, &candidate.head, hint(&candidate.head_ref), &line.merges))
    }

    /// A `merge_group` event is GitHub's alone to send: a branch that someone gave such a name has none.
    fn newest(&self, candidate: &Candidate) -> Option<u64> {
        hint(&candidate.head_ref)
    }

    /// The queue reads the required checks on the group's commit.
    fn report<'a>(&'a self, github: &'a InstallationApi<'a>, at: &'a Sha, report: &'a Report<'a>) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(report.check(github, at))
    }

    /// Not yet (mek#427): it needs a permission the App doesn't have. GitHub itself takes out a group whose check is red.
    fn eject<'a>(&'a self, _: &'a InstallationApi<'a>, _: u64, _: &'a str) -> BoxFuture<'a, Result<Ejected, Error>> {
        Box::pin(async { Ok(Ejected::Unsupported) })
    }
}

/// The number in the queue's branch name, `refs/heads/gh-readonly-queue/<base>/pr-<number>-<sha>`: a hint, never a
/// fact.
fn hint(head_ref: &str) -> Option<u64> {
    let last = head_ref.strip_prefix("refs/heads/gh-readonly-queue/")?.rsplit('/').next()?;
    let digits = last.strip_prefix("pr-")?.split('-').next()?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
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
}
