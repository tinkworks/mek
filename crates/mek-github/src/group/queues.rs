//! What mek asks of a merge queue, whichever it is. Plugins are mek's own code: a queue is a type here and a line in
//! [`queues`], never something a repository brings.
//!
//! A queue tests what it is about to land as a commit of its own, the *candidate*: GitHub's says so with a
//! `merge_group` event, others push a branch or open a pull request as their bot. mek judges the candidate the same way
//! for each ([`Worker::look_group`](crate::worker::Worker)); only what differs is behind [`MergeQueue`].

use super::Members;
use crate::api::{Error, InstallationApi, Sha};
use crate::lock::Verdict;
use futures_util::future::BoxFuture;
use mek_runs::{Commit, Store};
use std::sync::Arc;

/// A queue's candidate, as a delivery names it. All of it is a hint until [`MergeQueue::confirm`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    /// The commit to judge, which gets the checks: the queue's base with each pull request of the group merged.
    pub(crate) head: Commit,
    /// The queue's branch for it, as `refs/heads/<name>`. Anyone with push access can give a branch a name.
    pub(crate) head_ref: String,
    /// The commit it was made on, which can be several behind `head`; `None` when the delivery doesn't say.
    pub(crate) base: Option<Commit>,
    /// The branch the queue lands on, as `refs/heads/<name>`; empty when the delivery doesn't say.
    pub(crate) base_ref: String,
    /// When the queue made it, milliseconds since the Unix epoch, when the delivery says.
    pub(crate) made: Option<i64>,
}

/// A signed delivery that can be about a candidate.
#[derive(Debug)]
#[cfg_attr(not(test), expect(dead_code, reason = "GitHub's queue reads only `Group`; mek#425 and mek#426 read the others"))]
pub(crate) enum Event<'a> {
    /// A `merge_group` event that asks for checks.
    Group(Candidate),
    /// A push that moved a branch, not the default one, to a commit.
    Push {
        /// As `refs/heads/<name>`.
        branch: &'a str,
        after: &'a Commit,
        /// Who pushed: a login, a bot's with `[bot]` at its end.
        sender: Option<&'a str>,
        /// When `after` was committed, milliseconds since the Unix epoch.
        made: Option<i64>,
    },
    /// A pull request that a bot opened or pushed to, from a branch of the repository itself. A person's, or a fork's,
    /// is never offered to a queue.
    BotPull {
        /// The bot's login, with `[bot]` at its end.
        author: &'a str,
        head: &'a Commit,
        /// As `refs/heads/<name>`.
        head_ref: &'a str,
        /// As `refs/heads/<name>`.
        base_ref: &'a str,
        /// When the pull request changed, milliseconds since the Unix epoch.
        made: Option<i64>,
    },
}

/// What a plugin asks GitHub and mek's runs with.
pub(crate) struct Asked<'a> {
    pub(crate) github: &'a InstallationApi<'a>,
    pub(crate) runs: &'a dyn Store,
    pub(crate) repository: &'a str,
    /// The default branch's name, as GitHub says now.
    pub(crate) default_branch: &'a str,
}

/// What a candidate was made on, and of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Line {
    /// The commit whose pipeline judges the candidate.
    pub(crate) base: Sha,
    /// The candidate's line of first parents after `base`, oldest first.
    pub(crate) merges: Vec<Sha>,
}

/// An answer for the queue: one of mek's checks.
#[derive(Debug)]
pub(crate) struct Report<'a> {
    pub(crate) name: &'a str,
    /// The check's id, by which mek finds its own answer again.
    pub(crate) id: &'a str,
    pub(crate) verdict: &'a Verdict,
    /// When mek took the delivery.
    pub(crate) began: Option<i64>,
}

impl Report<'_> {
    /// Posts the check on the candidate's commit.
    pub(crate) async fn check(&self, github: &InstallationApi<'_>, at: &Sha) -> Result<(), Error> {
        github.post_check(at, self.name, self.id, self.verdict, self.began).await
    }
}

/// What came of asking a queue to take a pull request out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "mek#427 ejects"))]
pub(crate) enum Ejected {
    /// It is out, or wasn't in.
    Out,
    /// mek can't take one out of this queue.
    Unsupported,
}

/// A merge queue that mek judges the candidates of.
pub(crate) trait MergeQueue: std::fmt::Debug + Send + Sync {
    /// The candidate a delivery is about, if it is this queue's. Asks nobody. A queue that tells of one candidate with
    /// two events takes one of them, or the candidate is judged twice at once.
    fn recognize(&self, event: &Event<'_>) -> Option<Candidate>;

    /// What the candidate was made on, as GitHub says now; `None` when it isn't to land on the default branch, and then
    /// nothing is judged or posted. The pipeline that runs is `base`'s, so a plugin for a queue whose candidates anyone
    /// with push access can imitate must make sure that `base` is a commit of the default branch.
    fn confirm<'a>(&'a self, asked: &'a Asked<'a>, candidate: &'a Candidate) -> BoxFuture<'a, Result<Option<Line>, Error>>;

    /// Whose pull requests it holds, by the rule of [`crate::group`]: what the queue says is only which ones to ask
    /// about. The other half of confirming, apart because it costs more: asked only when a pipeline is about to run.
    fn members<'a>(&'a self, asked: &'a Asked<'a>, candidate: &'a Candidate, line: &'a Line) -> BoxFuture<'a, Result<Members, Error>>;

    /// The pull request whose commit the candidate itself is, where the delivery says so and nobody but the forge can have
    /// written that. Unlike a branch's name, this may name the pull request that broke a group ([`crate::split`]).
    fn newest(&self, _: &Candidate) -> Option<u64> {
        None
    }

    /// Posts an answer where the queue reads it. mek finds its own answers by the check on the candidate's commit and
    /// then says nothing again, so that check ([`Report::check`]) is always posted, and last: a queue that is told
    /// another way is told first. Repeated from the start after a failure, and a red answer for a group of several comes
    /// again once mek knows who broke it ([`crate::split`]).
    fn report<'a>(&'a self, github: &'a InstallationApi<'a>, at: &'a Sha, report: &'a Report<'a>) -> BoxFuture<'a, Result<(), Error>>;

    /// Takes pull request `number` out of the queue. `why` is for people.
    #[cfg_attr(not(test), expect(dead_code, reason = "mek#427 ejects"))]
    fn eject<'a>(&'a self, github: &'a InstallationApi<'a>, number: u64, why: &'a str) -> BoxFuture<'a, Result<Ejected, Error>>;
}

/// The queues mek knows. The first that recognizes a delivery has it.
pub(crate) fn queues() -> Vec<Arc<dyn MergeQueue>> {
    vec![Arc::new(super::github::GithubQueue)]
}
