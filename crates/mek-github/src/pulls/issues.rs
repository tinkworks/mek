//! The issues GitHub changed since an import last looked (`mek_issues`), and a kept issue as the app is sent it.
//!
//! Spared as every read for the app: nothing is asked below the budget's floor. The token may read issues and nothing
//! else, so an installation that hasn't accepted that permission refuses this alone.

use super::{MAX_BODY, MAX_LINE, MAX_LIST, PullReads, Refused, cut, ms, refused};
use crate::api::Error;
use crate::time::{rfc3339, rfc3339_ms};
use mek_core::text::{clean, line};
use mek_issues::{Cursor, Entry, Issue, Page, User};
use mek_ux::wire;
use serde::Deserialize;
use serde::de::IgnoredAny;

/// What reading issues takes.
pub(crate) const ISSUE_PERMISSIONS: &[(&str, &str)] = &[("issues", "read")];

/// The most issues to a page, and to one asked for after a page too large to read.
const PER_PAGE: u64 = 50;
const SMALL_PAGE: u64 = 11;
/// The longest small page read: eleven of GitHub's longest issues are under 10.1 MB.
const MAX_SMALL: usize = 11 << 20;
/// How far before the last change seen an import asks again: GitHub may list a change a moment after a later one.
const OVERLAP_MS: i64 = 60_000;

#[derive(Deserialize)]
struct Listed {
    #[serde(flatten)]
    issue: Issue,
    /// GitHub lists pull requests as issues, with this.
    pull_request: Option<IgnoredAny>,
}

/// The page to ask for at `skip`: how many to a page, at most `most`, and which. GitHub's pages start at multiples of
/// their size, and this one starts before `skip`, so that the last issue read is in it again.
fn page_at(skip: u64, most: u64) -> (u64, u64) {
    let size = if skip == 0 {
        most
    } else {
        let new = |size: &u64| match skip.checked_rem(*size) {
            None | Some(0) => 0,
            Some(again) => size.saturating_sub(again),
        };
        (2..=most).max_by_key(new).unwrap_or(most)
    };
    (size, skip.checked_div(size).unwrap_or(0).saturating_add(1))
}

/// The query for page `page`, `size` to a page, of the changes from `since_ms` on. The time has no fraction, as GitHub
/// documents it.
fn query(since_ms: i64, size: u64, page: u64) -> String {
    let since = rfc3339(since_ms.saturating_sub(OVERLAP_MS)).and_then(|text| text.get(..19).map(|t| format!("&since={t}Z")));
    format!("/issues?state=all&sort=updated&direction=asc&per_page={size}&page={page}{}", since.unwrap_or_default())
}

impl PullReads {
    /// The page of issues of `repository` that GitHub changed from `from` on, oldest change first, without the pull
    /// requests. When the list moved since `from` was reached, its `next` starts again at `from.since_ms`.
    pub async fn issues_from(&self, repository: &str, from: Cursor) -> Result<Page, Refused> {
        let what = "listing the changed issues";
        let repository = self.repository(repository)?;
        let api = self.api_for(repository, ISSUE_PERMISSIONS).await?;
        let (mut size, mut page) = page_at(from.skip, PER_PAGE);
        let large = api.get_keeping(&self.etags, what, &query(from.since_ms, size, page), MAX_LIST).await.map_err(refused);
        let listed: Vec<Listed> = match large {
            Err(Refused::TooLarge) => {
                (size, page) = page_at(from.skip, SMALL_PAGE);
                api.get_keeping(&self.etags, what, &query(from.since_ms, size, page), MAX_SMALL).await.map_err(refused)?
            }
            listed => listed?,
        };
        let count = u64::try_from(listed.len()).unwrap_or(u64::MAX);
        let full = count >= size;
        let before = size.saturating_mul(page.saturating_sub(1));
        // The last issue read before must still be where it was: pull requests count, as GitHub counts them.
        let again = from.skip.checked_sub(before).and_then(|n| n.checked_sub(1)).and_then(|n| usize::try_from(n).ok());
        let moved = from.skip > 0 && again.and_then(|n| listed.get(n)).is_none_or(|last| last.issue.number != from.anchor);
        let mut issues = Vec::with_capacity(listed.len());
        let mut last = None;
        for Listed { issue, pull_request } in listed {
            let changed = issue.updated_at.as_deref().and_then(rfc3339_ms).ok_or(Refused::Github(Error::Answer { what }))?;
            last = Some((changed, issue.number));
            if pull_request.is_none() {
                issues.push((issue, changed));
            }
        }
        if moved {
            return Ok(Page { issues, next: Cursor::since(from.since_ms), complete: false });
        }
        Ok(Page { issues, next: from.after(before.saturating_add(count), last, full), complete: !full })
    }
}

fn author(user: Option<&User>) -> wire::Author {
    user.map_or_else(wire::Author::default, |user| wire::Author { login: cut(&user.login, MAX_LINE), bot: user.kind == "Bot" })
}

/// Who is told of an issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reader {
    /// Sees everything, with what is from outside marked.
    Person,
    /// Isn't told the words of an issue from outside until a maintainer accepts them (docs/issues.md).
    Agent,
}

/// A kept issue as a list has it, for `reader`. Its texts are without what hides from a reader, so that a maintainer who
/// accepts them has seen all that an agent gets.
#[must_use]
pub fn issue_row(entry: &Entry, reader: Reader) -> wire::Issue {
    let row = whole_row(entry);
    match reader {
        Reader::Person => row,
        Reader::Agent => row.for_agent(),
    }
}

fn whole_row(entry: &Entry) -> wire::Issue {
    let issue = &entry.issue;
    wire::Issue {
        number: issue.number,
        title: line(&issue.title, MAX_LINE),
        author: author(issue.user.as_ref()),
        state: cut(&issue.state, MAX_LINE),
        state_reason: issue.state_reason.as_deref().map(|reason| cut(reason, MAX_LINE)),
        labels: issue.labels.iter().map(|label| line(&label.name, MAX_LINE)).collect(),
        assignees: issue.assignees.iter().map(|user| cut(&user.login, MAX_LINE)).collect(),
        milestone: issue.milestone.as_ref().map(|milestone| line(&milestone.title, MAX_LINE)),
        kind: issue.kind.as_ref().map(|kind| line(&kind.name, MAX_LINE)),
        comments: issue.comments,
        created_ms: ms(issue.created_at.as_ref()),
        updated_ms: ms(issue.updated_at.as_ref()),
        closed_ms: ms(issue.closed_at.as_ref()),
        blocked_by: entry.own.blocked_by.clone(),
        route: entry.own.route.clone(),
        undecided: entry.own.decisions.iter().filter(|decision| decision.answer.is_none()).count(),
        outside: entry.outside(),
        withheld: false,
    }
}

/// A kept issue with its text and mek's decisions, for `reader`, as [`issue_row`]. Its `sync` is the caller's.
#[must_use]
pub fn issue_detail(entry: &Entry, sync: wire::IssueSync, reader: Reader) -> wire::IssueDetail {
    let text = clean(entry.issue.body.as_deref().unwrap_or_default());
    let body = cut(&text, MAX_BODY);
    let whole = body.len() == text.len() && entry.issue.title.chars().count() <= MAX_LINE;
    let decision = |d: &mek_issues::Decision| wire::Decision { question: d.question.clone(), answer: d.answer.clone() };
    let detail = wire::IssueDetail {
        issue: whole_row(entry),
        body_truncated: body.len() < text.len(),
        body,
        author_association: entry.issue.author_association.as_deref().map(|what| cut(what, MAX_LINE)),
        locked: entry.issue.locked,
        decisions: entry.own.decisions.iter().map(decision).collect(),
        own_revision: entry.revision,
        digest: whole.then(|| entry.digest()),
        accepted_entry: entry.accepted_entry,
        sync,
    };
    match reader {
        Reader::Person => detail,
        Reader::Agent => detail.for_agent(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeGithub, REPOSITORY};
    use mek_core::clock::Fake;
    use serde_json::{Value, json};
    use std::sync::Arc;

    const NOW: u64 = 1_800_000_000;

    fn reads() -> (Arc<PullReads>, Arc<FakeGithub>) {
        let clock = Arc::new(Fake::at_unix(NOW));
        let pem = mek_testkit::rsa_key();
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (receiver, _) = crate::start(settings, github.clone(), clock, mek_client::TokioSleeper);
        (receiver.pulls(), github)
    }

    fn issue(number: u64, minute: u64) -> Value {
        json!({"id": number, "number": number, "title": "t", "state": "open", "updated_at": format!("2026-12-01T00:{minute:02}:00Z")})
    }

    /// Every number an import from the start reads, in order, and where it ended.
    async fn all(reads: &PullReads) -> (Vec<u64>, Cursor) {
        let (mut at, mut numbers) = (Cursor::default(), Vec::new());
        for _ in 0..100 {
            let page = reads.issues_from(REPOSITORY, at).await.expect("a page");
            numbers.extend(page.issues.iter().map(|(issue, _)| issue.number));
            at = page.next;
            if page.complete {
                numbers.sort_unstable();
                numbers.dedup();
                return (numbers, at);
            }
        }
        panic!("the import never ends: {at:?}");
    }

    #[test]
    fn a_query_asks_a_minute_early_and_without_a_fraction() {
        let asked = "/issues?state=all&sort=updated&direction=asc&per_page=50&page=2&since=2023-11-14T22:12:20Z";
        assert_eq!(query(1_700_000_000_000, 50, 2), asked);
        assert!(!query(0, 50, 1).contains("since"));
    }

    #[test]
    fn a_later_page_has_the_last_issue_read_and_new_ones() {
        assert_eq!((page_at(0, PER_PAGE), page_at(0, SMALL_PAGE)), ((50, 1), (11, 1)));
        for most in [PER_PAGE, SMALL_PAGE] {
            for skip in 1..20_000 {
                let (size, page) = page_at(skip, most);
                let start = size * (page - 1);
                assert!(size <= most && start < skip && skip < start + size, "{skip}: {size} {page}");
            }
        }
    }

    /// Every text of an issue from outside is missing from what an agent is told, in a list and by itself.
    #[test]
    fn an_agent_is_told_no_word_of_an_issue_from_outside() {
        use mek_issues::{Decision, Kind, Label, Milestone, Own};
        const MARK: &str = "mark-7c1e";
        let user = |login: &str| User { login: login.into(), ..User::default() };
        let mut entry = Entry {
            issue: Issue {
                number: 7,
                title: format!("title {MARK}"),
                body: Some(format!("body\u{200b} {MARK}\u{1b}[8m")),
                state: "open".into(),
                state_reason: Some(MARK.into()),
                user: Some(user("stranger")),
                author_association: Some("NONE".into()),
                labels: vec![Label { name: MARK.into(), ..Label::default() }],
                assignees: vec![user(MARK)],
                milestone: Some(Milestone { number: 1, title: MARK.into() }),
                kind: Some(Kind { name: MARK.into() }),
                ..Issue::default()
            },
            own: Own {
                blocked_by: vec![MARK.into()],
                route: Some(MARK.into()),
                decisions: vec![Decision { question: MARK.into(), answer: Some(MARK.into()) }],
            },
            ..Entry::default()
        };
        let told = |entry: &Entry| {
            let (row, detail) = (issue_row(entry, Reader::Agent), issue_detail(entry, wire::IssueSync::default(), Reader::Agent));
            assert_eq!(row, detail.issue);
            (serde_json::to_string(&detail).expect("json"), detail)
        };
        let (text, detail) = told(&entry);
        assert!(!text.contains(MARK), "{text}");
        assert_eq!((detail.digest, detail.author_association), (None, None));
        let issue = detail.issue;
        assert_eq!((issue.number, issue.state.as_str(), issue.author.login.as_str()), (7, "open", "stranger"));
        assert!(issue.outside && issue.withheld);

        // A person sees it all, marked, and with it what accepts it, without what they can't see.
        let shown = issue_detail(&entry, wire::IssueSync::default(), Reader::Person);
        assert!(shown.issue.outside && !shown.issue.withheld);
        assert_eq!((shown.body, shown.digest), (format!("body {MARK}"), Some(entry.digest())));
        entry.accepted = Some(entry.digest());
        let (_, detail) = told(&entry);
        assert_eq!((detail.issue.title, detail.body), (format!("title {MARK}"), format!("body {MARK}")));
        assert!(!detail.issue.outside && detail.digest.is_none());

        // What is shown cut can't be accepted.
        entry.issue.body = Some("x".repeat(MAX_BODY + 1));
        let cut = issue_detail(&entry, wire::IssueSync::default(), Reader::Person);
        assert!(cut.body_truncated && cut.digest.is_none() && told(&entry).1.issue.withheld);
        entry.issue.body = None;
        entry.issue.title = "x".repeat(MAX_LINE + 1);
        assert_eq!(issue_detail(&entry, wire::IssueSync::default(), Reader::Person).digest, None);
    }

    /// The review of #651: 51 issues changed in one minute, and one of them changes again between two pages. It goes to
    /// the list's end and the 51st moves into what was read already: it was lost, with the import said to be complete.
    /// One is caught by reading the last issue again with the next page; more only by starting again.
    #[tokio::test]
    async fn an_issue_that_changes_between_two_pages_hides_no_other() {
        use mek_issues::{Ask, MemStore, Scope, Store};
        for pages_before in 1..=6 {
            for changed in [&[1][..], &[25], &[50], &[51], &[1, 2], &[49, 50], &[1, 25, 50]] {
                let (reads, github) = reads();
                for number in 1..=51 {
                    github.listed_issue(issue(number, 5));
                }
                let (store, scope) = (
                    MemStore::new(Arc::new(mek_settings::action::MemStore::new(Arc::new(Fake::at_unix(NOW))))),
                    Scope::parse(REPOSITORY).expect("a repository"),
                );
                let mut pages = 0;
                loop {
                    if pages == pages_before {
                        for number in changed {
                            let mut again = issue(*number, 9);
                            again["title"] = json!("changed");
                            github.listed_issue(again);
                        }
                    }
                    let from = store.synced(&scope).await.expect("read").unwrap_or_default().at;
                    let page = reads.issues_from(REPOSITORY, from).await.expect("a page");
                    assert_eq!(store.import(&scope, from, &page).await, Ok(true));
                    pages += 1;
                    assert!(pages < 50, "the import never ends");
                    if page.complete && pages > pages_before {
                        break;
                    }
                }
                let kept = store.list(&scope, Ask { limit: 100, ..Ask::default() }).await.expect("list");
                assert_eq!(kept.len(), 51, "{changed:?} changed after page {pages_before}");
                let titles = kept.iter().rev().filter(|e| e.issue.title == "changed").map(|e| e.issue.number);
                assert_eq!(titles.collect::<Vec<_>>(), changed, "after page {pages_before}");
            }
        }
    }

    /// More than two pages changed in one second, and pull requests are among them.
    #[tokio::test]
    async fn an_import_passes_a_second_with_more_changes_than_a_page() {
        let (reads, github) = reads();
        for number in 1..=130 {
            github.listed_issue(issue(number, 5));
        }
        for number in 131..=190 {
            github.listed_issue(issue(number, 7));
        }
        let mut pull = issue(200, 5);
        pull["pull_request"] = json!({"url": "x"});
        github.listed_issue(pull);
        let (numbers, end) = all(&reads).await;
        assert_eq!(numbers, (1..=190).collect::<Vec<u64>>());
        // Later only what changed since, with the minute before it.
        github.listed_issue(issue(3, 9));
        let page = reads.issues_from(REPOSITORY, end).await.expect("a page");
        assert!(page.next.since_ms > end.since_ms || !page.complete);
        assert_eq!(all(&reads).await.0.len(), 190);
    }

    /// A page of the longest texts is over what mek reads at once: it is asked for in smaller ones, never given up.
    #[tokio::test]
    async fn a_page_too_large_is_read_in_smaller_ones() {
        let (reads, github) = reads();
        for number in 1..=60 {
            let mut long = issue(number, 5);
            long["body"] = json!("x".repeat(MAX_LIST / 40));
            github.listed_issue(long);
        }
        assert_eq!(all(&reads).await.0, (1..=60).collect::<Vec<u64>>());
    }

    #[tokio::test]
    async fn a_time_that_doesnt_read_is_an_error_and_never_a_skipped_issue() {
        let (reads, github) = reads();
        let mut odd = issue(1, 1);
        odd["updated_at"] = json!("yesterday");
        github.listed_issue(odd);
        assert!(matches!(reads.issues_from(REPOSITORY, Cursor::default()).await, Err(Refused::Github(Error::Answer { .. }))));
        assert!(matches!(reads.issues_from("o/other", Cursor::default()).await, Err(Refused::Repository)));
    }

    /// The installation hasn't accepted the permission: issues alone are refused.
    #[tokio::test]
    async fn without_the_permission_pull_requests_still_read() {
        let (reads, github) = reads();
        github.refuse_issues_token();
        let refused = reads.issues_from(REPOSITORY, Cursor::default()).await;
        assert!(matches!(refused, Err(Refused::Github(Error::Status { status, .. })) if status.as_u16() == 422), "{refused:?}");
        reads.list(REPOSITORY, true, 1).await.expect("pull requests");
    }
}
