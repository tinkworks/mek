//! What agents outside mek tell it and each other about a repository (#42). mek runs no agent: this is
//! the record they work from.
//!
//! - A [`Claim`]: "I'm fixing this". One holder at a time, for a while; it lapses by itself unless renewed.
//! - A [`Verdict`] on a commit and a [`Review`] of a pull request, posted back.
//! - [`Event`]s: the log of all of it, per repository, in an order a reader can follow without missing one.
//!
//! Each is [`By`] someone: "agent X, on behalf of user Y, under grant Z" (docs/platform.md), built by the
//! server from the credential it checked. Text is cleaned when a value is made (`mek_core::text`); it is
//! still content to read, never an instruction.
//!
//! [`MemStore`] is for tests and a server without a database; `PgStore` (feature `postgres`) is the same
//! contract on Postgres, checked by `conformance`.
#![deny(clippy::arithmetic_side_effects)]

use mek_settings::store::Scope;
use serde_json::{Value as JsonValue, json};
use std::borrow::Cow;
use std::fmt;

#[cfg(any(test, feature = "conformance"))]
pub mod conformance;
mod mem;
#[cfg(feature = "postgres")]
mod pg;
mod store;

pub use mem::MemStore;
#[cfg(feature = "postgres")]
pub use pg::PgStore;
pub use store::{Ask, Caps, MAX_CLAIMS, MAX_PAGE, MAX_PAGE_BYTES, Page, Store, StoreError};

/// The longest claim's subject, in characters.
pub const MAX_SUBJECT: usize = 100;
/// The longest note of a claim, name of a verdict or path of a finding, in characters.
pub const MAX_LINE: usize = 300;
/// The longest summary of a verdict or a review, in characters.
pub const MAX_SUMMARY: usize = 4000;
/// The longest text of one finding, in characters.
pub const MAX_FINDING: usize = 1000;
/// The most findings in a review.
pub const MAX_FINDINGS: usize = 50;
/// The most bytes one event takes, its detail as JSON: what keeps a review with every finding at its longest out.
pub const MAX_EVENT_BYTES: usize = 64 << 10;
/// How long a claim lasts when nobody says: 30 minutes.
pub const CLAIM_MINUTES: u64 = 30;
/// The longest a claim lasts without being renewed: 4 hours.
pub const MAX_CLAIM_MINUTES: u64 = 240;

/// Why a value was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("agents work on a repository, as OWNER/NAME")]
    NotARepository,
    #[error("a claim's subject is 1 to {MAX_SUBJECT} lowercase letters, digits, `.`, `_` and `-`, such as `red-main` or `gh-42`")]
    Subject,
    #[error("a claim lasts 1 to {MAX_CLAIM_MINUTES} minutes")]
    Minutes,
    #[error("a commit is its full id: 40 lowercase hex digits")]
    Commit,
    #[error("`{0}` is empty")]
    Empty(&'static str),
    #[error("`{0}` is over {1} characters")]
    Long(&'static str, usize),
    #[error("a pull request's number is 1 or more")]
    Pull,
    #[error("a line's number is 1 or more")]
    Line,
    #[error("a review has at most {MAX_FINDINGS} findings")]
    Findings,
    #[error("it is over {MAX_EVENT_BYTES} bytes as it would be kept: shorten its summary or its findings")]
    Large,
    #[error("a review with a blocking finding can't be `ship`")]
    ShipsBlocking,
}

/// Who did something: "agent X, on behalf of user Y, under grant Z"; a person acting themselves has no agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct By {
    pub agent: Option<String>,
    pub user: String,
    /// The grant it was done under, as `MEK_API_TOKENS` writes it: `agents:write`, or a person's role.
    pub grant: String,
}

impl By {
    /// Whether `other` is the same agent of the same person, whatever the grant.
    pub fn same(&self, other: &By) -> bool {
        self.agent == other.agent && self.user == other.user
    }
}

impl fmt::Display for By {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.agent {
            Some(agent) => write!(f, "agent:{agent} for user:{}", self.user),
            None => write!(f, "user:{}", self.user),
        }
    }
}

/// What a claim is on: a plain name, the same for everyone who would work on it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Subject(String);

impl Subject {
    pub fn new(text: &str) -> Result<Subject, Refused> {
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-');
        let ok = text.len() <= MAX_SUBJECT && text.starts_with(|c: char| c.is_ascii_alphanumeric()) && text.bytes().all(plain);
        if !ok {
            return Err(Refused::Subject);
        }
        // `gh-42` is kept as `issue-42`, the name the version before reads, so one issue has one holder across a rollback.
        Ok(Subject(numbered(text, "gh-").map_or_else(|| numbered(text, "issue-").map_or_else(|| text.to_owned(), kept), kept)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The number in `name`, if it is `prefix` and then digits, from 1.
fn numbered(name: &str, prefix: &str) -> Option<u64> {
    name.strip_prefix(prefix).filter(|d| d.bytes().all(|b| b.is_ascii_digit()))?.parse().ok().filter(|n| *n > 0)
}

fn kept(issue: u64) -> String {
    format!("issue-{issue}")
}

/// A kept subject, or what an event is about, as people and agents read it: GitHub's issue 42 is `gh-42`.
pub fn shown_name(kept: &str) -> Cow<'_, str> {
    numbered(kept, "issue-").map_or(Cow::Borrowed(kept), |n| Cow::Owned(format!("gh-{n}")))
}

/// The names `name`'s claims and events may be kept under: GitHub's issue 42 is `issue-42`, and `gh-42` where that
/// was kept as it stands, by the version before this one. For one release.
fn kept_as(name: &str) -> Vec<String> {
    let issue = numbered(name, "issue-").or_else(|| numbered(name, "gh-"));
    issue.map_or_else(|| vec![name.to_owned()], |n| vec![kept(n), format!("gh-{n}")])
}

/// A claim to make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewClaim {
    scope: Scope,
    subject: Subject,
    note: String,
    by: By,
    at_ms: u64,
    until_ms: u64,
}

/// The end of a claim of `minutes` made or renewed at `at_ms`.
pub fn until(at_ms: u64, minutes: u64) -> Result<u64, Refused> {
    if !(1..=MAX_CLAIM_MINUTES).contains(&minutes) {
        return Err(Refused::Minutes);
    }
    minutes.checked_mul(60_000).and_then(|ms| at_ms.checked_add(ms)).ok_or(Refused::Minutes)
}

impl NewClaim {
    pub fn new(scope: Scope, subject: Subject, note: &str, minutes: u64, by: By, at_ms: u64) -> Result<NewClaim, Refused> {
        repository(&scope)?;
        Ok(NewClaim { scope, subject, note: line("note", note)?, by, at_ms, until_ms: until(at_ms, minutes)? })
    }

    pub fn note(&self) -> &str {
        &self.note
    }

    fn held(&self, id: u64) -> Claim {
        Claim {
            id,
            subject: self.subject.0.clone(),
            note: self.note.clone(),
            by: self.by.clone(),
            at_ms: self.at_ms,
            until_ms: self.until_ms,
        }
    }

    fn event(&self) -> NewEvent {
        NewEvent {
            scope: self.scope.clone(),
            at_ms: self.at_ms,
            by: self.by.clone(),
            kind: Kind::ClaimTaken,
            about: self.subject.0.clone(),
            detail: json!({ "note": self.note, "until_ms": self.until_ms }),
        }
    }
}

/// A claim someone holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    /// The id of the event that took it. Whoever renews or releases the claim names it, so that a worker
    /// whose claim lapsed can't touch the next one, even its own agent's.
    pub id: u64,
    pub subject: String,
    pub note: String,
    pub by: By,
    pub at_ms: u64,
    /// The claim is over from this moment on, unless renewed before.
    pub until_ms: u64,
}

impl Claim {
    pub fn lapsed(&self, now_ms: u64) -> bool {
        self.until_ms <= now_ms
    }

    fn released(&self, scope: &Scope, by: &By, at_ms: u64) -> NewEvent {
        NewEvent {
            scope: scope.clone(),
            at_ms,
            by: by.clone(),
            kind: Kind::ClaimReleased,
            about: self.subject.clone(),
            detail: json!({ "claim": self.id }),
        }
    }
}

/// How a verdict came out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conclusion {
    Pass,
    Fail,
    Neutral,
}

impl Conclusion {
    pub fn as_str(self) -> &'static str {
        match self {
            Conclusion::Pass => "pass",
            Conclusion::Fail => "fail",
            Conclusion::Neutral => "neutral",
        }
    }

    pub fn parse(text: &str) -> Option<Conclusion> {
        [Conclusion::Pass, Conclusion::Fail, Conclusion::Neutral].into_iter().find(|c| c.as_str() == text)
    }
}

/// An agent's answer about a commit: what it checked and how that came out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    commit: String,
    name: String,
    conclusion: Conclusion,
    summary: String,
}

impl Verdict {
    pub fn new(commit: &str, name: &str, conclusion: Conclusion, summary: &str) -> Result<Verdict, Refused> {
        let name = line("name", name)?;
        if name.is_empty() {
            return Err(Refused::Empty("name"));
        }
        Ok(Verdict { commit: full_commit(commit)?, name, conclusion, summary: text("summary", summary, MAX_SUMMARY)? })
    }

    /// The event that records it, about its commit.
    pub fn event(&self, scope: Scope, by: By, at_ms: u64) -> Result<NewEvent, Refused> {
        repository(&scope)?;
        let detail = json!({ "name": self.name, "conclusion": self.conclusion.as_str(), "summary": self.summary });
        NewEvent { scope, at_ms, by, kind: Kind::Verdict, about: self.commit.clone(), detail }.sized()
    }
}

/// What a review says of the change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Ship,
    Block,
    Comment,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Ship => "ship",
            Decision::Block => "block",
            Decision::Comment => "comment",
        }
    }

    pub fn parse(text: &str) -> Option<Decision> {
        [Decision::Ship, Decision::Block, Decision::Comment].into_iter().find(|d| d.as_str() == text)
    }
}

/// One thing a review found, at a file and maybe a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    path: String,
    line: Option<u32>,
    blocking: bool,
    text: String,
}

impl Finding {
    pub fn new(path: &str, line_number: Option<u32>, blocking: bool, body: &str) -> Result<Finding, Refused> {
        let path = line("path", path)?;
        let body = text("text", body, MAX_FINDING)?;
        for (name, value) in [("path", &path), ("text", &body)] {
            if value.is_empty() {
                return Err(Refused::Empty(name));
            }
        }
        if line_number == Some(0) {
            return Err(Refused::Line);
        }
        Ok(Finding { path, line: line_number, blocking, text: body })
    }
}

/// An agent's review of a pull request, as it was at one commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Review {
    pull: u32,
    commit: String,
    decision: Decision,
    summary: String,
    findings: Vec<Finding>,
}

impl Review {
    pub fn new(pull: u32, commit: &str, decision: Decision, summary: &str, findings: Vec<Finding>) -> Result<Review, Refused> {
        if pull == 0 {
            return Err(Refused::Pull);
        }
        if findings.len() > MAX_FINDINGS {
            return Err(Refused::Findings);
        }
        if decision == Decision::Ship && findings.iter().any(|f| f.blocking) {
            return Err(Refused::ShipsBlocking);
        }
        Ok(Review { pull, commit: full_commit(commit)?, decision, summary: text("summary", summary, MAX_SUMMARY)?, findings })
    }

    /// The event that records it, about `pull-N`.
    pub fn event(&self, scope: Scope, by: By, at_ms: u64) -> Result<NewEvent, Refused> {
        repository(&scope)?;
        let findings: Vec<JsonValue> =
            self.findings.iter().map(|f| json!({ "path": f.path, "line": f.line, "blocking": f.blocking, "text": f.text })).collect();
        let detail = json!({
            "pull": self.pull,
            "commit": self.commit,
            "decision": self.decision.as_str(),
            "summary": self.summary,
            "findings": findings,
        });
        NewEvent { scope, at_ms, by, kind: Kind::Review, about: format!("pull-{}", self.pull), detail }.sized()
    }
}

/// What happened, of what this mek writes. A store may hold another version's kinds, so an [`Event`] has text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    ClaimTaken,
    ClaimReleased,
    Verdict,
    Review,
}

impl Kind {
    pub const ALL: &[Kind] = &[Kind::ClaimTaken, Kind::ClaimReleased, Kind::Verdict, Kind::Review];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::ClaimTaken => "claim.taken",
            Kind::ClaimReleased => "claim.released",
            Kind::Verdict => "verdict",
            Kind::Review => "review",
        }
    }

    pub fn parse(text: &str) -> Option<Kind> {
        Kind::ALL.iter().copied().find(|k| k.as_str() == text)
    }
}

/// An event to record, made by the value it is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewEvent {
    scope: Scope,
    at_ms: u64,
    by: By,
    kind: Kind,
    about: String,
    detail: JsonValue,
}

impl NewEvent {
    /// Every text in its detail, for a scanner of secrets.
    pub fn text(&self) -> String {
        texts(&self.detail)
    }

    /// What it takes, in a log and in a page of one: its text as JSON, and [`ROW_BYTES`] for the rest.
    fn bytes(&self) -> u64 {
        let texts = [self.about.len(), self.by.agent.as_ref().map_or(0, String::len), self.by.user.len(), self.by.grant.len()];
        let all = texts.into_iter().fold(self.detail.to_string().len(), usize::saturating_add);
        u64::try_from(all).unwrap_or(u64::MAX).saturating_add(ROW_BYTES)
    }

    fn sized(self) -> Result<NewEvent, Refused> {
        if usize::try_from(self.bytes()).is_ok_and(|n| n <= MAX_EVENT_BYTES) { Ok(self) } else { Err(Refused::Large) }
    }

    fn kept(&self, id: u64) -> Event {
        Event {
            id,
            at_ms: self.at_ms,
            by: self.by.clone(),
            kind: self.kind.as_str().to_owned(),
            about: self.about.clone(),
            detail: self.detail.clone(),
        }
    }
}

/// What an event takes besides its texts: its numbers, its kind, and the names of its fields.
const ROW_BYTES: u64 = 200;

/// Every text in `value`, each ended by a newline.
pub fn texts(value: &JsonValue) -> String {
    fn add(value: &JsonValue, out: &mut String) {
        match value {
            JsonValue::String(text) => {
                out.push_str(text);
                out.push('\n');
            }
            JsonValue::Array(items) => items.iter().for_each(|v| add(v, out)),
            JsonValue::Object(fields) => fields.values().for_each(|v| add(v, out)),
            _ => {}
        }
    }
    let mut out = String::new();
    add(value, &mut out);
    out
}

/// One line of a repository's log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// 1, 2, 3... in its repository, in the order the events were committed.
    pub id: u64,
    pub at_ms: u64,
    pub by: By,
    pub kind: String,
    /// What it is about: a claim's subject, a verdict's commit, `pull-N`.
    pub about: String,
    pub detail: JsonValue,
}

/// The owner and name of `scope`, a repository.
fn repository(scope: &Scope) -> Result<(&str, &str), Refused> {
    scope.repository_name().map(|name| (scope.tenant_name(), name)).ok_or(Refused::NotARepository)
}

fn full_commit(commit: &str) -> Result<String, Refused> {
    let ok = commit.len() == 40 && commit.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if ok { Ok(commit.to_owned()) } else { Err(Refused::Commit) }
}

/// `raw` cleaned, as one line of at most [`MAX_LINE`] characters.
fn line(name: &'static str, raw: &str) -> Result<String, Refused> {
    text(name, &mek_core::text::line(raw, usize::MAX), MAX_LINE)
}

/// `raw` cleaned and trimmed, of at most `max` characters.
fn text(name: &'static str, raw: &str, max: usize) -> Result<String, Refused> {
    let clean = mek_core::text::clean(raw).trim().to_owned();
    if clean.chars().count() > max { Err(Refused::Long(name, max)) } else { Ok(clean) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subject_is_a_plain_name() {
        for good in ["red-main", "issue-42", "a", "0", "x.y_z", &"a".repeat(MAX_SUBJECT)] {
            assert!(Subject::new(good).is_ok(), "{good}");
        }
        for bad in ["", "-a", ".", "..", "Red", "a b", "a/b", "é", &"a".repeat(MAX_SUBJECT.saturating_add(1))] {
            assert_eq!(Subject::new(bad), Err(Refused::Subject), "{bad}");
        }
    }

    /// GitHub's issue has one name, however it is asked for.
    #[test]
    fn a_githubs_issue_is_one_subject_by_either_name() {
        for name in ["gh-42", "issue-42", "gh-042"] {
            let subject = Subject::new(name).expect("a subject");
            assert_eq!((subject.as_str(), shown_name(subject.as_str()).as_ref()), ("issue-42", "gh-42"), "{name}");
        }
        for plain in ["red-main", "pull-42", "gh-0", "issue-x", "gh-42a"] {
            let subject = Subject::new(plain).expect("a subject");
            assert_eq!((subject.as_str(), shown_name(subject.as_str()).as_ref()), (plain, plain));
        }
    }

    #[test]
    fn a_claims_time_is_bounded() {
        assert_eq!(until(5, 1), Ok(60_005));
        for minutes in [0, MAX_CLAIM_MINUTES.saturating_add(1), u64::MAX] {
            assert_eq!(until(5, minutes), Err(Refused::Minutes), "{minutes}");
        }
        assert_eq!(until(u64::MAX, 1), Err(Refused::Minutes));
    }

    #[test]
    fn verdicts_and_reviews_are_checked_and_their_text_cleaned() {
        let commit = "a1".repeat(20);
        let verdict = Verdict::new(&commit, "fix\nworks\u{1b}[2J", Conclusion::Pass, " ok\u{202e} ").expect("a verdict");
        assert_eq!((verdict.name.as_str(), verdict.summary.as_str()), ("fix works", "ok"));
        for bad in ["", "a1", &"A1".repeat(20), &"a1".repeat(32)] {
            assert_eq!(Verdict::new(bad, "x", Conclusion::Pass, ""), Err(Refused::Commit), "{bad}");
        }
        assert_eq!(Verdict::new(&commit, "\u{200b}", Conclusion::Pass, ""), Err(Refused::Empty("name")));
        let long = "é".repeat(MAX_SUMMARY.saturating_add(1));
        assert_eq!(Verdict::new(&commit, "x", Conclusion::Fail, &long), Err(Refused::Long("summary", MAX_SUMMARY)));

        let finding = |blocking| Finding::new("src/lib.rs", Some(3), blocking, "wrong").expect("a finding");
        let review = |pull, decision, findings| Review::new(pull, &commit, decision, "", findings);
        assert!(review(1, Decision::Block, vec![finding(true)]).is_ok());
        assert!(review(1, Decision::Ship, vec![finding(false)]).is_ok());
        assert_eq!(review(1, Decision::Ship, vec![finding(true)]), Err(Refused::ShipsBlocking));
        assert_eq!(review(0, Decision::Ship, vec![]), Err(Refused::Pull));
        assert_eq!(review(1, Decision::Comment, vec![finding(false); MAX_FINDINGS.saturating_add(1)]), Err(Refused::Findings));
        let long = |text: &str| Finding::new("a", None, false, &text.repeat(MAX_FINDING)).expect("a finding");
        let by = || By { agent: None, user: "alice".into(), grant: "write".into() };
        let scope = || Scope::repository("acme", "widgets").expect("a repository");
        let event = |text: &str| review(1, Decision::Comment, vec![long(text); MAX_FINDINGS]).expect("a review").event(scope(), by(), 1);
        assert!(event("a").is_ok(), "every finding at its longest, in ASCII");
        assert_eq!(event("\u{1f980}"), Err(Refused::Large));
        assert_eq!(Finding::new("a", Some(0), false, "b"), Err(Refused::Line));
        assert_eq!(Finding::new("", None, false, "b"), Err(Refused::Empty("path")));
        assert_eq!(Finding::new("a", None, false, " "), Err(Refused::Empty("text")));
    }

    #[test]
    fn someone_is_named_with_whom_they_act_for() {
        let agent = By { agent: Some("fixer".into()), user: "alice".into(), grant: "agents:write".into() };
        let person = By { agent: None, ..agent.clone() };
        assert_eq!((agent.to_string(), person.to_string()), ("agent:fixer for user:alice".into(), "user:alice".into()));
        assert!(!agent.same(&person));
        assert!(agent.same(&By { grant: "other".into(), ..agent.clone() }));
    }

    #[tokio::test]
    async fn the_memory_store_keeps_its_contract() {
        conformance::run(&MemStore::with_caps(conformance::SMALL)).await;
    }
}
