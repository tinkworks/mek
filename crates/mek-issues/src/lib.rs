//! A repository's issues as mek keeps them (#52): GitHub's fields in GitHub's shape ([`Issue`]), and mek's own beside
//! them ([`Own`]), which GitHub has no place for.
//!
//! An import writes only GitHub's side, a page at a time, in the order GitHub changed them ([`Cursor`]); mek's own
//! fields are changed only by [`Store::set_own`] and [`Store::undo_own`], each with its entry in the action log
//! ([`VERB`]) in one step. So an import never loses them. A repository that stopped following
//! GitHub's issues ([`Store::set_follows_github`]) is imported into no more. [`MemStore`] is for tests and a server
//! without a database; [`PgStore`] (feature `postgres`) is the same contract on Postgres, checked by [`conformance`].
//!
//! An issue's words are outside until a maintainer accepts them, unless its author is an owner, member or collaborator
//! on GitHub ([`Entry::outside`]), judged at each read. [`Store::accept`] keeps the [`digest`] of the text that was
//! accepted, so a changed text is outside again.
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
use mek_settings::action::{self, Action, AppendError, Principal, Step};
pub use mek_settings::store::Scope;
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The most issues one read returns.
pub const MAX_PAGE: usize = 100;
/// The most blockers, and the most decisions, of one issue.
pub const MAX_OWN: usize = 100;
/// The longest route, blocker, question or answer, in bytes.
pub const MAX_OWN_TEXT: usize = 4096;

/// The action log's verb for a change of mek's own fields; its target is `owner/name#gh-12`.
pub const VERB: &str = "issue.fields";
/// The action log's verb for accepting an issue's text, with the same target.
pub const ACCEPT: &str = "issue.accept";

/// What GitHub says of an author whose words agents may read (`author_association`). Anything else is outside, one
/// that is missing or that GitHub adds later too.
const INSIDE: &[&str] = &["COLLABORATOR", "MEMBER", "OWNER"];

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

/// The digest of an issue's whole title and body, each hashed as a field of its own, in hex: what a maintainer accepts
/// ([`Store::accept`]). No body is an empty one, as both are shown the same.
#[must_use]
pub fn digest(title: &str, body: Option<&str>) -> String {
    let mut both = Context::new(&SHA256);
    for field in [title, body.unwrap_or_default()] {
        both.update(ring::digest::digest(&SHA256, field.as_bytes()).as_ref());
    }
    both.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The repository (`None`: the same one) and number that `#12` or `owner/name#12` names.
fn named_issue(text: &str) -> Option<(Option<Scope>, u64)> {
    let (repository, number) = text.split_once('#')?;
    let digits = !number.starts_with('0') && number.bytes().all(|b| b.is_ascii_digit());
    // At most what a database holds.
    let number = number.parse::<i64>().ok().filter(|_| digits)?.unsigned_abs();
    let repository = match repository {
        "" => None,
        named => Some(Scope::parse(named).ok().filter(|scope| scope.repository_name().is_some())?),
    };
    Some((repository, number))
}

impl Own {
    fn check(&self) -> Result<(), StoreError> {
        let fits = |text: &str| !text.trim().is_empty() && text.len() <= MAX_OWN_TEXT;
        if self.blocked_by.len() > MAX_OWN || !self.blocked_by.iter().all(|b| fits(b) && named_issue(b).is_some()) {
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

    /// These fields as they are kept for issue `number` of `scope`: checked, each blocker once, and one of the same
    /// repository as `#12`. A blocker is an issue of the same tenant, and not the issue itself.
    fn kept(&self, scope: &Scope, number: u64) -> Result<Own, StoreError> {
        self.check()?;
        let mut blocked_by: Vec<String> = Vec::new();
        for text in &self.blocked_by {
            let Some((repository, other)) = named_issue(text) else { continue };
            let repository = repository.filter(|named| named != scope);
            if repository.as_ref().is_some_and(|named| named.owner() != scope.owner()) {
                return Err(StoreError::Refused("a blocker is an issue of the same owner"));
            }
            if repository.is_none() && other == number {
                return Err(StoreError::Refused("an issue doesn't wait on itself"));
            }
            let text = repository.map_or_else(|| format!("#{other}"), |named| format!("{named}#{other}"));
            if !blocked_by.contains(&text) {
                blocked_by.push(text);
            }
        }
        Ok(Own { blocked_by, ..self.clone() })
    }

    /// The repository's name and the number of each blocker, for the links' table; `here` is the issue's repository.
    #[cfg(feature = "postgres")]
    fn links<'a>(&'a self, here: &'a str) -> impl Iterator<Item = (String, u64)> + 'a {
        self.blocked_by.iter().filter_map(move |text| {
            let (repository, number) = named_issue(text)?;
            let name = repository.as_ref().and_then(Scope::repository_name).unwrap_or(here);
            Some((name.to_owned(), number))
        })
    }
}

/// What the action log calls issue `number` of `scope`, one of GitHub's.
fn target(scope: &Scope, number: u64) -> String {
    format!("{scope}#gh-{number}")
}

/// An undo's data: the revision of the fields that were replaced.
fn replaced(revision: u64) -> String {
    format!("own:{revision}")
}

/// The revision that `entry` replaced, if it is a change of `target`'s fields.
fn replaced_by(entry: &action::Entry, target: &str) -> Option<u64> {
    let (Step::Done { undo } | Step::Undo { undo, .. }) = &entry.action.step else { return None };
    let ours = entry.action.what == VERB && entry.action.target == target;
    undo.strip_prefix("own:").filter(|_| ours)?.parse().ok()
}

/// The entry of a change of issue `number`'s fields by `who`, which replaced `revision`.
fn changed(who: &Principal, scope: &Scope, number: u64, revision: u64) -> Result<Action, StoreError> {
    Action::done(who.clone(), VERB, &target(scope, number), &replaced(revision)).map_err(|e| StoreError::Store(e.to_string()))
}

/// An undo's data for a change of what is accepted: the digest it was before and the one it is now, `-` for none.
fn acceptance(was: Option<&str>, now: Option<&str>) -> String {
    format!("accepted:{}:{}", was.unwrap_or("-"), now.unwrap_or("-"))
}

/// What was accepted before `entry`, which has to be a change of what is accepted of `target`.
fn accepted_before(entry: &action::Entry, target: &str) -> Result<Option<String>, StoreError> {
    let (Step::Done { undo } | Step::Undo { undo, .. }) = &entry.action.step else { return Err(StoreError::NoChange) };
    let ours = entry.action.what == ACCEPT && entry.action.target == target;
    let (was, _) = undo.strip_prefix("accepted:").filter(|_| ours).and_then(|undo| undo.split_once(':')).ok_or(StoreError::NoChange)?;
    Ok(Some(was).filter(|was| *was != "-").map(str::to_owned))
}

/// The entry of `who` accepting `text`, a digest, of issue `number`, where `was` was accepted.
fn accepting(who: &Principal, scope: &Scope, number: u64, was: Option<&str>, text: &str) -> Result<Action, StoreError> {
    let undo = acceptance(was, Some(text));
    Action::done(who.clone(), ACCEPT, &target(scope, number), &undo).map_err(|e| StoreError::Store(e.to_string()))
}

/// Only a person says which words an agent may read, or takes that back.
fn person(who: &Principal) -> Result<(), StoreError> {
    match who {
        Principal::Person { .. } => Ok(()),
        Principal::Agent { .. } => Err(StoreError::Refused("only a person accepts an issue's text")),
    }
}

fn logged(error: AppendError) -> StoreError {
    StoreError::Store(error.to_string())
}

/// A change of mek's fields that was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Written {
    /// The fields' revision now.
    pub revision: u64,
    /// Its entry in the action log, which [`Store::undo_own`] is asked with.
    pub entry: u64,
}

/// An issue as mek keeps it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub issue: Issue,
    pub own: Own,
    /// Goes up with every change of `own`: what [`Store::set_own`] is asked with.
    pub revision: u64,
    /// The [`digest`] of the text a maintainer accepted, which may be an older one: [`Entry::outside`] compares it.
    pub accepted: Option<String>,
    /// The action log's entry that last changed `accepted`: what [`Store::undo_accept`] is asked with.
    pub accepted_entry: Option<u64>,
}

impl Entry {
    /// The [`digest`] of its text now.
    #[must_use]
    pub fn digest(&self) -> String {
        digest(&self.issue.title, self.issue.body.as_deref())
    }

    /// Whether its words are an outsider's that no maintainer accepted as they are now: no agent gets its title, body
    /// or labels. Who wrote it is judged by what GitHub last said, kept with the text.
    #[must_use]
    pub fn outside(&self) -> bool {
        let inside = self.issue.author_association.as_deref().is_some_and(|what| INSIDE.contains(&what));
        !inside && self.accepted.as_ref().is_none_or(|accepted| *accepted != self.digest())
    }

    /// Whether `who` may accept the text that has the digest `text`.
    fn may_accept(&self, text: &str, who: &Principal) -> Result<(), StoreError> {
        person(who)?;
        if self.digest() != text {
            return Err(StoreError::TextChanged);
        }
        if self.outside() { Ok(()) } else { Err(StoreError::Refused("agents may read this issue's text already")) }
    }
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
    /// The action log has no such change of this issue.
    #[error("no such change of this issue")]
    NoChange,
    /// Someone changed it first: read it again.
    #[error("the issue changed since it was read")]
    Moved,
    /// The title or the body isn't the one that was read: read the issue again.
    #[error("the issue's text changed since it was read")]
    TextChanged,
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

    /// Replaces mek's fields of an issue, if they are still at `revision`, and logs it as `who`'s, as one. Its
    /// blockers are also kept as links mek set; the links GitHub set stay. Who may ask is the caller's to decide.
    fn set_own<'a>(
        &'a self,
        scope: &'a Scope,
        number: u64,
        revision: u64,
        own: &'a Own,
        who: &'a Principal,
    ) -> BoxFut<'a, Result<Written, StoreError>>;

    /// Puts back what the change `entry` of this issue replaced, and logs that as the undo of it, as one: only while
    /// nothing changed the fields since, [`StoreError::Moved`] otherwise. An undo is undone the same way.
    fn undo_own<'a>(&'a self, scope: &'a Scope, number: u64, entry: u64, who: &'a Principal) -> BoxFut<'a, Result<Written, StoreError>>;

    /// Accepts the title and body of an issue from outside, whose [`digest`] is `text`, so that agents may read them, and
    /// logs it as `who`'s, as one; the log's entry. [`StoreError::TextChanged`] when they are others by now. Only a
    /// person accepts, and whether they may is the caller's to decide.
    fn accept<'a>(&'a self, scope: &'a Scope, number: u64, text: &'a str, who: &'a Principal) -> BoxFut<'a, Result<u64, StoreError>>;

    /// Puts back what was accepted before the change `entry`, an acceptance or its undo, and logs that as the undo of it,
    /// as one: only while nothing changed it since, [`StoreError::Moved`] otherwise. The log's entry, undone the same way.
    fn undo_accept<'a>(&'a self, scope: &'a Scope, number: u64, entry: u64, who: &'a Principal) -> BoxFut<'a, Result<u64, StoreError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        let clock = std::sync::Arc::new(mek_core::clock::Fake::at_unix(1_800_000_000));
        let actions = std::sync::Arc::new(action::MemStore::new(clock));
        conformance::run(&MemStore::new(actions.clone()), &*actions).await;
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
    fn a_digest_is_of_both_texts_each_by_itself() {
        let one = digest("ab", Some("c"));
        assert_eq!(one, digest("ab", Some("c")));
        assert!(one.len() == 64 && one.bytes().all(|b| b.is_ascii_hexdigit()));
        for other in
            [digest("a", Some("bc")), digest("abc", None), digest("", Some("abc")), digest("ab", Some("c\0")), digest("c", Some("ab"))]
        {
            assert_ne!(one, other);
        }
        assert_eq!(digest("a", None), digest("a", Some("")));
    }

    /// Only what GitHub says by exactly these words is inside.
    #[test]
    fn an_author_mek_doesnt_know_is_outside() {
        let by = |what: Option<&str>| {
            let issue = Issue { author_association: what.map(str::to_owned), ..Issue::default() };
            Entry { issue, ..Entry::default() }.outside()
        };
        for inside in ["OWNER", "MEMBER", "COLLABORATOR"] {
            assert!(!by(Some(inside)), "{inside}");
        }
        let others = ["NONE", "CONTRIBUTOR", "FIRST_TIMER", "FIRST_TIME_CONTRIBUTOR", "MANNEQUIN", "", "owner", " OWNER", "OWNERS"];
        for outside in others.into_iter().map(Some).chain([None]) {
            assert!(by(outside), "{outside:?}");
        }
    }

    #[test]
    fn a_blocker_names_an_issue() {
        for good in ["#1", "acme/site#12"] {
            assert!(named_issue(good).is_some(), "{good}");
        }
        for bad in ["", "1", "#", "#0", "#+1", "#1x", "acme#1", "a b/c#1", "acme/site#1#2", "#99999999999999999999"] {
            assert!(named_issue(bad).is_none(), "{bad}");
        }
    }
}
