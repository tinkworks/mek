//! A repository's milestones and the issues in one, from GitHub as they are asked, kept nowhere but in memory.
//!
//! Spared as every read for the app, with the token that may read issues and nothing else.

use super::issues::{ISSUE_PERMISSIONS, Reader, issue_row};
use super::{KEPT_FOR, Key, MAX_BODY, MAX_LINE, MAX_LIST, MAX_PAGE, PullReads, Refused, Value, cut, ms, refused};
use crate::api::MAX_ANSWER;
use mek_issues::{Entry, Issue};
use mek_ux::wire;
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::sync::Arc;

/// The milestones in a page.
const MILESTONES_PAGE: usize = 50;
/// The issues and pull requests of a milestone GitHub is asked for at once.
const ISSUES_PAGE: usize = 50;

#[derive(Deserialize)]
struct Listed {
    number: u64,
    #[serde(default)]
    title: String,
    description: Option<String>,
    state: String,
    #[serde(default)]
    open_issues: u64,
    #[serde(default)]
    closed_issues: u64,
    due_on: Option<String>,
}

fn milestone(listed: Listed) -> wire::Milestone {
    wire::Milestone {
        number: listed.number,
        title: cut(&listed.title, MAX_LINE),
        description: cut(&listed.description.unwrap_or_default(), MAX_BODY),
        state: cut(&listed.state, MAX_LINE),
        open: listed.open_issues,
        closed: listed.closed_issues,
        due_ms: ms(listed.due_on.as_ref()),
    }
}

fn state(open: bool) -> &'static str {
    if open { "open" } else { "closed" }
}

fn next(listed: usize, size: usize, page: u32) -> Option<String> {
    (listed >= size && page < MAX_PAGE).then(|| page.saturating_add(1).to_string())
}

impl PullReads {
    /// Page `page` (from 1) of the open or the closed milestones of `repository`, the least done first.
    pub async fn milestones(&self, repository: &str, open: bool, page: u32) -> Result<Arc<wire::Milestones>, Refused> {
        let repository = self.repository(repository)?;
        let page = page.clamp(1, MAX_PAGE);
        let key = Key::Milestones(repository.to_string(), open, page);
        if let Some(Value::Milestones(milestones)) = self.kept(&key) {
            return Ok(milestones);
        }
        let api = self.api_for(repository, ISSUE_PERMISSIONS).await?;
        let path = format!("/milestones?state={}&sort=completeness&direction=asc&per_page={MILESTONES_PAGE}&page={page}", state(open));
        let listed: Vec<Listed> = api.get_keeping(&self.etags, "listing the milestones", &path, MAX_LIST).await.map_err(refused)?;
        let next = next(listed.len(), MILESTONES_PAGE, page);
        let milestones = Arc::new(wire::Milestones { milestones: listed.into_iter().map(milestone).collect(), next });
        self.keep(key, Value::Milestones(milestones.clone()), KEPT_FOR);
        Ok(milestones)
    }

    /// Milestone `number` of `repository`, and page `page` (from 1) of its open or its closed issues, the newest first.
    /// It is as a person may read it: an agent is told [`wire::MilestoneDetail::for_agent`]. What a maintainer accepted isn't
    /// looked up, so an accepted issue is still marked as outside.
    pub async fn milestone(&self, repository: &str, number: u64, open: bool, page: u32) -> Result<Arc<wire::MilestoneDetail>, Refused> {
        #[derive(Deserialize)]
        struct One {
            #[serde(flatten)]
            issue: Issue,
            /// GitHub lists pull requests as issues, with this.
            pull_request: Option<IgnoredAny>,
        }
        let repository = self.repository(repository)?;
        let page = page.clamp(1, MAX_PAGE);
        let key = Key::Milestone(repository.to_string(), number, open, page);
        if let Some(Value::Milestone(detail)) = self.kept(&key) {
            return Ok(detail);
        }
        let api = self.api_for(repository, ISSUE_PERMISSIONS).await?;
        let path = format!("/milestones/{number}");
        let found: Listed = api.get_keeping(&self.etags, "reading the milestone", &path, MAX_ANSWER).await.map_err(refused)?;
        // The second call: the budget may have run low since the first.
        self.spare(repository)?;
        let path =
            format!("/issues?milestone={number}&state={}&sort=created&direction=desc&per_page={ISSUES_PAGE}&page={page}", state(open));
        let listed: Vec<One> = api.get_keeping(&self.etags, "listing the milestone's issues", &path, MAX_LIST).await.map_err(refused)?;
        let next = next(listed.len(), ISSUES_PAGE, page);
        let issues = listed.into_iter().filter(|one| one.pull_request.is_none());
        let issues = issues.map(|one| issue_row(&Entry { issue: one.issue, ..Entry::default() }, Reader::Person)).collect();
        let detail = Arc::new(wire::MilestoneDetail { milestone: milestone(found), issues, next });
        self.keep(key, Value::Milestone(detail.clone()), KEPT_FOR);
        Ok(detail)
    }
}
