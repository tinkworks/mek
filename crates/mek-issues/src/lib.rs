//! A repository's issues as mek keeps them (#52): GitHub's fields in GitHub's shape ([`Issue`]), and mek's own beside
//! them ([`Own`]), which GitHub has no place for.
//!
//! An import writes only GitHub's side, a page at a time, in the order GitHub changed them ([`Cursor`]); mek's own
//! fields are changed only by [`Store::set_own`]. So an import never loses them. A repository that stopped following
//! GitHub's issues ([`Store::set_follows_github`]) is imported into no more. [`MemStore`] is for tests and a server
//! without a database; [`PgStore`] (feature `postgres`) is the same contract on Postgres, checked by [`conformance`].
//!
//! Anyone may write an issue of a public repository: its text is data, to be shown as text and never followed.
#![deny(clippy::arithmetic_side_effects)]

#[cfg(any(test, feature = "conformance"))]
pub mod conformance;
mod mem;
#[cfg(feature = "postgres")]
mod pg;

pub use mem::MemStore;
#[cfg(feature = "postgres")]
pub use pg::PgStore;

use mek_core::cache::BoxFut;
pub use mek_settings::store::Scope;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The most issues one read returns.
pub const MAX_PAGE: usize = 100;
/// The most blockers, and the most decisions, of one issue.
pub const MAX_OWN: usize = 100;
/// The longest route, blocker, question or answer, in bytes.
pub const MAX_OWN_TEXT: usize = 4096;

/// An issue, with the names and the shape GitHub's REST API gives it. What GitHub adds later is left out until it
/// has a field here.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    /// GitHub's id, which stays the same when the repository is renamed.
    #[serde(default)]
    pub id: u64,
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    /// `open` or `closed`.
    pub state: String,
    /// `completed`, `not_planned`, `duplicate` or `reopened`.
    #[serde(default)]
    pub state_reason: Option<String>,
    /// Who opened it; `None` when GitHub no longer has the account.
    #[serde(default)]
    pub user: Option<User>,
    /// What the author is to the repository, such as `OWNER` or `NONE`.
    #[serde(default)]
    pub author_association: Option<String>,
    #[serde(default)]
    pub labels: Vec<Label>,
    #[serde(default)]
    pub assignees: Vec<User>,
    #[serde(default)]
    pub milestone: Option<Milestone>,
    #[serde(rename = "type", default)]
    pub kind: Option<Kind>,
    #[serde(default)]
    pub locked: bool,
    /// How many comments it has; the comments aren't kept yet.
    #[serde(default)]
    pub comments: u64,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub closed_at: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    #[serde(default)]
    pub id: u64,
    pub login: String,
    /// `User`, `Bot` or `Organization`.
    #[serde(rename = "type", default)]
    pub kind: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Label {
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Milestone {
    pub number: u64,
    pub title: String,
}

/// An organization's issue type, such as `Bug`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kind {
    pub name: String,
}

/// mek's own fields of an issue. GitHub never sees them, and an import never changes them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Own {
    /// What it waits on: `#12`, or `owner/name#12` in another repository.
    #[serde(default)]
    pub blocked_by: Vec<String>,
    /// Who or what should take it next, in a few words.
    #[serde(default)]
    pub route: Option<String>,
    #[serde(default)]
    pub decisions: Vec<Decision>,
}

/// A question someone has to decide, and the answer once there is one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub question: String,
    #[serde(default)]
    pub answer: Option<String>,
}

/// Whether `text` is `#12` or `owner/name#12`.
fn names_an_issue(text: &str) -> bool {
    text.split_once('#').is_some_and(|(repository, number)| {
        let digits = !number.starts_with('0') && number.bytes().all(|b| b.is_ascii_digit()) && number.parse::<u64>().is_ok();
        digits && (repository.is_empty() || Scope::parse(repository).is_ok_and(|scope| scope.repository_name().is_some()))
    })
}

impl Own {
    fn check(&self) -> Result<(), StoreError> {
        let fits = |text: &str| !text.trim().is_empty() && text.len() <= MAX_OWN_TEXT;
        if self.blocked_by.len() > MAX_OWN || !self.blocked_by.iter().all(|b| fits(b) && names_an_issue(b)) {
            return Err(StoreError::Refused("a blocker is `#12` or `owner/name#12`, and there are at most 100"));
        }
        if !self.route.as_deref().is_none_or(fits) {
            return Err(StoreError::Refused("a route is 1 to 4096 bytes"));
        }
        let decided = |d: &Decision| fits(&d.question) && d.answer.as_deref().is_none_or(fits);
        if self.decisions.len() > MAX_OWN || !self.decisions.iter().all(decided) {
            return Err(StoreError::Refused("a question and its answer are 1 to 4096 bytes each, and there are at most 100"));
        }
        Ok(())
    }
}

/// An issue as mek keeps it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub issue: Issue,
    pub own: Own,
    /// Goes up with every change of `own`: what [`Store::set_own`] is asked with.
    pub revision: u64,
}

/// Where an import goes on: the issues GitHub changed at `since_ms` or later, without the first `skip` of them.
///
/// GitHub's list moves while it is read: an issue that changes goes to its end, and every one after it moves up. So a
/// cursor that skips also names the last one it skips, and when another is in its place the import starts again at
/// `since_ms`: going on would pass over an issue for good.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub since_ms: i64,
    pub skip: u64,
    /// The number of the last one skipped; 0 when `skip` is.
    pub anchor: u64,
}

impl Cursor {
    /// The start of what changed at `since_ms` or later.
    #[must_use]
    pub fn since(since_ms: i64) -> Cursor {
        Cursor { since_ms, ..Cursor::default() }
    }

    /// Where to go on once the first `read` changes from `since_ms` on are read, when the last of them was `last` (when
    /// it changed, and its number); `full` when there may be more.
    ///
    /// A full page whose end is no later than where it began is skipped over, not asked for again: more issues than a
    /// page holds can change in one second (a label renamed, say).
    #[must_use]
    pub fn after(self, read: u64, last: Option<(i64, u64)>, full: bool) -> Cursor {
        match last {
            Some((last_ms, _)) if last_ms > self.since_ms => Cursor::since(last_ms),
            Some((_, anchor)) if full => Cursor { skip: read, anchor, ..self },
            _ => Cursor::since(self.since_ms),
        }
    }
}

/// A page of an import, oldest change first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// Each issue, and when it changed.
    pub issues: Vec<(Issue, i64)>,
    pub next: Cursor,
    /// Whether GitHub had nothing after it.
    pub complete: bool,
}

impl Page {
    /// The issues by number, the last of each.
    fn by_number(&self) -> BTreeMap<u64, &(Issue, i64)> {
        self.issues.iter().map(|issue| (issue.0.number, issue)).collect()
    }
}

/// How far a repository's import has come.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Synced {
    pub at: Cursor,
    /// Whether an import has reached the end once: until then issues are missing.
    pub complete: bool,
}

/// Which issues [`Store::list`] answers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ask {
    /// Only the open (`Some(true)`) or only the closed ones.
    pub open: Option<bool>,
    /// Only those numbered lower.
    pub before: Option<u64>,
    /// At most [`MAX_PAGE`].
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("issue store: {0}")]
    Store(String),
    #[error("no such issue")]
    Missing,
    /// Someone changed mek's fields first: read them again.
    #[error("the issue's fields changed since they were read")]
    Moved,
    #[error("{0}")]
    Refused(&'static str),
}

/// Where issues live. Every scope is a repository's.
pub trait Store: Send + Sync {
    /// How far the import of `scope` has come; `None` before its first page.
    fn synced<'a>(&'a self, scope: &'a Scope) -> BoxFut<'a, Result<Option<Synced>, StoreError>>;

    /// Whether `scope` still follows GitHub's issues: it does until [`Store::set_follows_github`] says otherwise.
    fn follows_github<'a>(&'a self, scope: &'a Scope) -> BoxFut<'a, Result<bool, StoreError>>;

    /// Stops `scope` following GitHub's issues, as of `stopped_ms`, or with `None` follows them again. It changes
    /// no issue and no cursor. No server calls it yet: every version that may run beside one that does has to skip
    /// a stopped repository first (docs/issues.md).
    fn set_follows_github<'a>(&'a self, scope: &'a Scope, stopped_ms: Option<i64>) -> BoxFut<'a, Result<(), StoreError>>;

    /// Keeps `page`, which was asked for at `from`, and moves the import on, as one. `false`, and nothing is kept,
    /// when another import has moved on from there first, or `scope` no longer follows GitHub. An issue that is kept with a later change stays as it is,
    /// and mek's own fields always do.
    fn import<'a>(&'a self, scope: &'a Scope, from: Cursor, page: &'a Page) -> BoxFut<'a, Result<bool, StoreError>>;

    /// A page of issues, the highest number first.
    fn list<'a>(&'a self, scope: &'a Scope, ask: Ask) -> BoxFut<'a, Result<Vec<Entry>, StoreError>>;

    fn one<'a>(&'a self, scope: &'a Scope, number: u64) -> BoxFut<'a, Result<Option<Entry>, StoreError>>;

    /// Replaces mek's fields of an issue, if they are still at `revision`; the new revision.
    fn set_own<'a>(&'a self, scope: &'a Scope, number: u64, revision: u64, own: &'a Own) -> BoxFut<'a, Result<u64, StoreError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        conformance::run(&MemStore::new()).await;
    }

    #[test]
    fn a_cursor_always_moves_on_from_a_full_page() {
        let at = Cursor::since(5);
        assert_eq!(at.after(50, Some((9, 7)), true), Cursor::since(9));
        let second = at.after(50, Some((5, 7)), true);
        assert_eq!(second, Cursor { since_ms: 5, skip: 50, anchor: 7 });
        // The overlap an import asks for can end before where it began.
        assert_eq!(second.after(55, Some((3, 8)), true), Cursor { since_ms: 5, skip: 55, anchor: 8 });
        assert_eq!(second.after(52, Some((5, 9)), false), at, "the end: from there again next time");
        assert_eq!(at.after(0, None, false), at);
    }

    #[test]
    fn a_blocker_names_an_issue() {
        for good in ["#1", "acme/site#12"] {
            assert!(names_an_issue(good), "{good}");
        }
        for bad in ["", "1", "#", "#0", "#+1", "#1x", "acme#1", "a b/c#1", "acme/site#1#2", "#99999999999999999999"] {
            assert!(!names_an_issue(bad), "{bad}");
        }
    }
}
