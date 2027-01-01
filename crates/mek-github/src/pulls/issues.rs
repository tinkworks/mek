//! The issues GitHub changed since an import last looked (`mek_issues`), and a kept issue as the app is sent it.
//!
//! Spared as every read for the app: nothing is asked below the budget's floor. The token may read issues and nothing
//! else, so an installation that hasn't accepted that permission refuses this alone.

use super::{MAX_BODY, MAX_LINE, MAX_LIST, PullReads, Refused, cut, ms, refused};
use crate::api::Error;
use crate::time::{rfc3339, rfc3339_ms};
use mek_issues::{Cursor, Entry, Issue, Page, User};
use mek_ux::wire;
use serde::Deserialize;
use serde::de::IgnoredAny;

/// What reading issues takes.
pub(crate) const ISSUE_PERMISSIONS: &[(&str, &str)] = &[("issues", "read")];

/// Issues to a page, and to one asked for after a page too large to read: five of GitHub's longest are under 5 MB.
const PER_PAGE: u64 = 50;
const SMALL_PAGE: u64 = 5;
/// How far before the last change seen an import asks again: GitHub may list a change a moment after a later one.
const OVERLAP_MS: i64 = 60_000;

#[derive(Deserialize)]
struct Listed {
    #[serde(flatten)]
    issue: Issue,
    /// GitHub lists pull requests as issues, with this.
    pull_request: Option<IgnoredAny>,
}

/// The query for `size` changes at `from`. The time has no fraction, as GitHub documents it.
fn query(from: Cursor, size: u64) -> String {
    let page = from.skip.checked_div(size).unwrap_or(0).saturating_add(1);
    let since = rfc3339(from.since_ms.saturating_sub(OVERLAP_MS)).and_then(|text| text.get(..19).map(|t| format!("&since={t}Z")));
    format!("/issues?state=all&sort=updated&direction=asc&per_page={size}&page={page}{}", since.unwrap_or_default())
}

impl PullReads {
    /// The page of issues of `repository` that GitHub changed from `from` on, oldest change first, without the pull
    /// requests.
    pub async fn issues_from(&self, repository: &str, from: Cursor) -> Result<Page, Refused> {
        let what = "listing the changed issues";
        let repository = self.repository(repository)?;
        let api = self.api_for(repository, ISSUE_PERMISSIONS).await?;
        // After a small page the next ones are small too, until the two line up again.
        let mut size = if from.skip.is_multiple_of(PER_PAGE) { PER_PAGE } else { SMALL_PAGE };
        let listed: Vec<Listed> = loop {
            match api.get_keeping(&self.etags, what, &query(from, size), MAX_LIST).await.map_err(refused) {
                Err(Refused::TooLarge) if size > SMALL_PAGE => size = SMALL_PAGE,
                answer => break answer?,
            }
        };
        let count = u64::try_from(listed.len()).unwrap_or(u64::MAX);
        let full = count >= size;
        let mut issues = Vec::with_capacity(listed.len());
        let mut last = None;
        for Listed { issue, pull_request } in listed {
            let changed = issue.updated_at.as_deref().and_then(rfc3339_ms).ok_or(Refused::Github(Error::Answer { what }))?;
            last = last.max(Some(changed));
            if pull_request.is_none() {
                issues.push((issue, changed));
            }
        }
        Ok(Page { issues, next: from.after(count, last, full), complete: !full })
    }
}

fn author(user: Option<&User>) -> wire::Author {
    user.map_or_else(wire::Author::default, |user| wire::Author { login: cut(&user.login, MAX_LINE), bot: user.kind == "Bot" })
}

/// A kept issue as a list has it.
#[must_use]
pub fn issue_row(entry: &Entry) -> wire::Issue {
    let issue = &entry.issue;
    wire::Issue {
        number: issue.number,
        title: cut(&issue.title, MAX_LINE),
        author: author(issue.user.as_ref()),
        state: cut(&issue.state, MAX_LINE),
        state_reason: issue.state_reason.as_deref().map(|reason| cut(reason, MAX_LINE)),
        labels: issue.labels.iter().map(|label| cut(&label.name, MAX_LINE)).collect(),
        assignees: issue.assignees.iter().map(|user| cut(&user.login, MAX_LINE)).collect(),
        milestone: issue.milestone.as_ref().map(|milestone| cut(&milestone.title, MAX_LINE)),
        kind: issue.kind.as_ref().map(|kind| cut(&kind.name, MAX_LINE)),
        comments: issue.comments,
        created_ms: ms(issue.created_at.as_ref()),
        updated_ms: ms(issue.updated_at.as_ref()),
        closed_ms: ms(issue.closed_at.as_ref()),
        blocked_by: entry.own.blocked_by.clone(),
        route: entry.own.route.clone(),
        undecided: entry.own.decisions.iter().filter(|decision| decision.answer.is_none()).count(),
    }
}

/// A kept issue with its text and mek's decisions. Its `sync` is the caller's.
#[must_use]
pub fn issue_detail(entry: &Entry, sync: wire::IssueSync) -> wire::IssueDetail {
    let text = entry.issue.body.as_deref().unwrap_or_default();
    let body = cut(text, MAX_BODY);
    let decision = |d: &mek_issues::Decision| wire::Decision { question: d.question.clone(), answer: d.answer.clone() };
    wire::IssueDetail {
        issue: issue_row(entry),
        body_truncated: body.len() < text.len(),
        body,
        author_association: entry.issue.author_association.as_deref().map(|what| cut(what, MAX_LINE)),
        locked: entry.issue.locked,
        decisions: entry.own.decisions.iter().map(decision).collect(),
        sync,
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
        let at = Cursor { since_ms: 1_700_000_000_000, skip: 50 };
        let asked = "/issues?state=all&sort=updated&direction=asc&per_page=50&page=2&since=2023-11-14T22:12:20Z";
        assert_eq!(query(at, PER_PAGE), asked);
        assert!(!query(Cursor::default(), PER_PAGE).contains("since"));
        assert!(query(Cursor { skip: 55, ..at }, SMALL_PAGE).contains("per_page=5&page=12&"));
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
