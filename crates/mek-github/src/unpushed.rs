//! Work that isn't pushed (#45, docs/design.md "Work that isn't pushed"): the files a worktree's daemon sent, run
//! through the repository's pipeline before the push, so that the push finds their answers.
//!
//! - **Nothing of it reaches GitHub.** A run of it has GitHub as [`ReadOnly`] gives it: no writes, and no request that
//!   names one of its commits. So a read that the overlay fails is an error there. GitHub would say of such a commit
//!   that it has no files, and an answer about no files would wait for the push.
//! - **Only what the push can take runs** ([`waits_for_push`]).

use crate::api::{Github, Http};
use crate::queue::{Job, Kind};
use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method};
use mek_client::Response;
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use ring::digest::{SHA256, digest};
use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex};

/// The contents of a change's files.
pub trait Blobs: Send + Sync {
    /// The content with this SHA-256, in hex; `None` when it is gone.
    fn blob<'a>(&'a self, sha256: &'a str) -> BoxFut<'a, Result<Option<Vec<u8>>, String>>;
}

/// The files of a worktree that aren't pushed.
pub struct Unpushed {
    /// `owner/name`.
    pub repository: String,
    /// The commit they are changes to, which GitHub should have.
    pub base: String,
    /// The branch, or `HEAD` without one.
    pub branch: String,
    /// The worktree's id: letters and digits.
    pub worktree: String,
    /// Each changed path, with its mode and its content's SHA-256, or `None` for a deletion.
    pub files: Vec<(String, Option<(&'static str, String)>)>,
    pub blobs: Arc<dyn Blobs>,
}

/// A worktree's newest files, waiting for the worker.
#[derive(Clone)]
pub(crate) struct UnpushedJob {
    pub(crate) worktree: String,
    pub(crate) change: Arc<Unpushed>,
}

/// Without the paths: they are the author's.
impl fmt::Debug for UnpushedJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UnpushedJob({}, {} files)", self.worktree, self.change.files.len())
    }
}

impl Unpushed {
    /// The number that stands for the branch in a run's scope. A detached worktree has no branch: it counts as its own.
    pub(crate) fn scope(&self) -> mek_runs::Scope {
        let of = if self.branch == "HEAD" { format!("HEAD {}", self.worktree) } else { self.branch.clone() };
        let digest = digest(&SHA256, of.as_bytes());
        mek_runs::Scope::Unpushed(digest.as_ref().iter().take(8).fold(0, |number, byte| (number << 8) | u64::from(*byte)))
    }
}

impl crate::Receiver {
    /// Queues a run of the pipeline on `change`, in place of one still waiting for the same worktree; false for a
    /// repository mek doesn't act on, or when the queue is full.
    #[must_use]
    pub fn check_unpushed(&self, change: Unpushed) -> bool {
        let Some(repository) = self.repositories.iter().find(|r| r.is(&change.repository)).cloned() else { return false };
        let kind = Kind::Unpushed(UnpushedJob { worktree: change.worktree.clone(), change: Arc::new(change) });
        // No delivery named the installation: the worker asks for it.
        self.queue.push(Job { repository, kind, installation: 0 })
    }
}

/// Whether `function` does nothing for files that aren't pushed. A machine and a workflow fetch the commit from GitHub,
/// which doesn't have it, and `provenance`'s answer names no inputs, so no push could take it.
pub(crate) fn waits_for_push(function: &str) -> bool {
    crate::commands::is_machine(function) || matches!(function, "actions" | "provenance")
}

/// GitHub as the runs of unpushed work have it: see the module's text.
pub(crate) struct ReadOnly {
    pub(crate) github: Github,
    hidden: Arc<Mutex<BTreeSet<String>>>,
}

impl ReadOnly {
    /// `github` with its own tokens and answers, over the same client.
    pub(crate) fn new(github: &Github) -> ReadOnly {
        let hidden = Arc::default();
        let http = Arc::new(Guarded { http: github.http.clone(), hidden: Arc::clone(&hidden) });
        ReadOnly { github: Github::new(http, github.api.clone(), github.app_id, github.key.clone(), github.clock.clone()), hidden }
    }

    /// Refuses every request that names one of `commits`, until the answer is dropped.
    pub(crate) fn hide(&self, commits: [&str; 2]) -> Hidden {
        let commits = commits.map(str::to_owned);
        lock(&self.hidden).extend(commits.iter().cloned());
        Hidden { commits, hidden: self.hidden.clone() }
    }
}

/// Commits that no request may name.
pub(crate) struct Hidden {
    commits: [String; 2],
    hidden: Arc<Mutex<BTreeSet<String>>>,
}

impl Drop for Hidden {
    fn drop(&mut self) {
        let mut hidden = lock(&self.hidden);
        for commit in &self.commits {
            hidden.remove(commit);
        }
    }
}

struct Guarded {
    http: Arc<dyn Http>,
    hidden: Arc<Mutex<BTreeSet<String>>>,
}

impl Http for Guarded {
    fn send<'a>(
        &'a self,
        method: Method,
        url: &'a str,
        headers: &'a [(HeaderName, HeaderValue)],
        body: Option<Bytes>,
    ) -> BoxFut<'a, Result<Response, mek_client::Error>> {
        // The one write there is: asking for a token.
        let token = method == Method::POST && url.ends_with("/access_tokens");
        if !(token || method == Method::GET) || lock(&self.hidden).iter().any(|commit| url.contains(commit.as_str())) {
            let why = std::io::Error::other("work that isn't pushed stays in mek");
            return Box::pin(std::future::ready(Err(mek_client::Error::Io(why))));
        }
        self.http.send(method, url, headers, body)
    }
}
