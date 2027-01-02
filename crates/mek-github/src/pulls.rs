//! Pull requests and their checks for the app, read from GitHub when asked and kept nowhere but in memory.
//!
//! The installation's hourly budget is the runs' too, so a read is spared: an answer is handed out again for
//! `KEPT_FOR`, GitHub is asked again with the `ETag` it gave (its 304 costs nothing), and below
//! `APP_FLOOR` calls left, or while GitHub asks to be left alone, only what is kept is answered.
//! Nothing runs on a timer.

mod as_github;
mod conversation;
mod files;
mod issues;
mod milestones;
mod stack;

pub use as_github::{Answered, Ask};
pub use files::{FILE_PAGES, FILES_PAGE, MAX_PATCH, MAX_PATCH_LINES};
#[cfg(any(test, feature = "fake"))]
pub(crate) use issues::ISSUE_PERMISSIONS;
pub use issues::{Reader, issue_detail, issue_row};
pub use stack::Stack;

use crate::READ_PERMISSIONS;
use crate::api::{Answers, Error, Github, InstallationApi, MAX_ANSWER};
use crate::settings::Repository;
use crate::time::rfc3339_ms;
use http::StatusCode;
use mek_core::clock::lock;
use mek_ux::wire;
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The pull requests in a page.
pub const PAGE: usize = 20;
/// The last page read: GitHub numbers pages, and mek reads no further back than this.
pub const MAX_PAGE: u32 = 500;
/// How long an answer is handed out again.
const KEPT_FOR: Duration = Duration::from_secs(20);
/// The same for an open pull request whose merge GitHub hasn't worked out yet.
const PENDING_FOR: Duration = Duration::from_secs(3);
/// The most answers kept.
const KEPT: usize = 64;
/// The longest answer read: a page of pull requests or checks can pass [`MAX_ANSWER`], each with its text.
const MAX_LIST: usize = MAX_ANSWER.saturating_mul(4);
/// Check runs to a page, and the most pages read.
const CHECKS_PER_PAGE: usize = 50;
const CHECK_PAGES: usize = 4;
/// The longest title, name or address sent, and the longest description, in characters.
const MAX_LINE: usize = 500;
const MAX_BODY: usize = 65_536;

/// Why there is no answer.
#[derive(Debug, thiserror::Error)]
pub enum Refused {
    /// Not one of mek's repositories.
    #[error("mek doesn't serve this repository")]
    Repository,
    #[error("GitHub has no such pull request")]
    Missing,
    #[error("the pull request doesn't change that file")]
    NoFile,
    /// The budget is kept for runs, or GitHub asked to be left alone, for this long.
    #[error("GitHub's budget is low for {0:?}")]
    Held(Duration),
    #[error("GitHub's answer is too large")]
    TooLarge,
    #[error(transparent)]
    Github(Error),
}

/// A check run of the head, and whether mek's App posted it.
#[derive(Clone, Debug)]
pub struct Posted {
    pub check: wire::Check,
    pub own: bool,
    /// The App that posted it.
    pub app: Option<u64>,
}

/// The check runs on a pull request's head.
#[derive(Clone, Debug)]
pub struct Checks {
    pub head: String,
    pub checks: Vec<Posted>,
    pub truncated: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    List(String, bool, u32),
    One(String, u64),
    Checks(String, String),
    MergeBase(String, String, String),
    Files(String, u64, String, u32),
    Conversation(String, u64),
    Stack(String, u64),
    Milestones(String, bool, u32),
    Milestone(String, u64, bool, u32),
}

impl Key {
    fn repository(&self) -> &str {
        match self {
            Key::List(of, ..)
            | Key::One(of, _)
            | Key::Checks(of, _)
            | Key::MergeBase(of, ..)
            | Key::Files(of, ..)
            | Key::Conversation(of, _)
            | Key::Stack(of, _)
            | Key::Milestones(of, ..)
            | Key::Milestone(of, ..) => of,
        }
    }
}

#[derive(Clone)]
enum Value {
    List(Arc<wire::Pulls>),
    One(Arc<wire::PullDetail>),
    Checks(Arc<Checks>),
    MergeBase(Arc<str>),
    Files(Arc<wire::PullFiles>),
    Conversation(Arc<wire::Conversation>),
    Stack(Arc<Stack>),
    Milestones(Arc<wire::Milestones>),
    Milestone(Arc<wire::MilestoneDetail>),
}

#[derive(Default)]
struct Cache {
    by_key: HashMap<Key, (Instant, Value)>,
    order: VecDeque<Key>,
}

/// The app's reads of the pull requests of mek's repositories.
pub struct PullReads {
    github: Arc<Github>,
    repositories: Vec<Repository>,
    /// Each repository's installation, asked once.
    installations: Mutex<HashMap<String, u64>>,
    etags: Answers,
    cache: Mutex<Cache>,
}

#[derive(Deserialize)]
struct User {
    #[serde(default)]
    login: String,
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Deserialize)]
struct Name {
    full_name: String,
}

#[derive(Deserialize)]
struct End {
    #[serde(rename = "ref", default)]
    branch: String,
    sha: String,
    repo: Option<Name>,
}

#[derive(Deserialize)]
struct Listed {
    number: u64,
    state: String,
    #[serde(default)]
    title: String,
    user: Option<User>,
    #[serde(default)]
    draft: bool,
    base: End,
    head: End,
    created_at: Option<String>,
    updated_at: Option<String>,
    merged_at: Option<String>,
}

#[derive(Deserialize)]
struct One {
    #[serde(flatten)]
    listed: Listed,
    body: Option<String>,
    mergeable: Option<bool>,
    closed_at: Option<String>,
    #[serde(default)]
    commits: u64,
    #[serde(default)]
    changed_files: u64,
    #[serde(default)]
    additions: u64,
    #[serde(default)]
    deletions: u64,
    #[serde(default)]
    comments: u64,
    #[serde(default)]
    review_comments: u64,
}

fn cut(text: &str, most: usize) -> String {
    text.chars().take(most).collect()
}

fn ms(text: Option<&String>) -> Option<i64> {
    text.and_then(|text| rfc3339_ms(text))
}

fn branch(end: End) -> wire::Branch {
    wire::Branch {
        branch: cut(&end.branch, MAX_LINE),
        commit: cut(&end.sha, 64),
        repository: end.repo.map(|r| cut(&r.full_name, MAX_LINE)),
    }
}

fn author(user: Option<User>) -> wire::Author {
    user.map_or_else(wire::Author::default, |user| wire::Author { login: cut(&user.login, MAX_LINE), bot: user.kind == "Bot" })
}

fn row(pull: Listed) -> wire::Pull {
    let author = author(pull.user);
    let state = match (pull.state.as_str(), &pull.merged_at) {
        (_, Some(_)) => "merged",
        ("open", None) => "open",
        _ => "closed",
    };
    wire::Pull {
        number: pull.number,
        title: cut(&pull.title, MAX_LINE),
        author,
        state: state.to_owned(),
        draft: pull.draft,
        base: branch(pull.base),
        head: branch(pull.head),
        created_ms: ms(pull.created_at.as_ref()),
        updated_ms: ms(pull.updated_at.as_ref()),
    }
}

fn detail(pull: One) -> wire::PullDetail {
    let text = pull.body.unwrap_or_default();
    let body = cut(&text, MAX_BODY);
    let open = pull.listed.state == "open";
    wire::PullDetail {
        merged_ms: ms(pull.listed.merged_at.as_ref()),
        closed_ms: ms(pull.closed_at.as_ref()),
        pull: row(pull.listed),
        body_truncated: body.len() < text.len(),
        body,
        mergeable: pull.mergeable.filter(|_| open),
        commits: pull.commits,
        changed_files: pull.changed_files,
        additions: pull.additions,
        deletions: pull.deletions,
        comments: pull.comments,
        review_comments: pull.review_comments,
    }
}

/// What GitHub's error means to the app.
fn refused(error: Error) -> Refused {
    match error {
        Error::Status { status: StatusCode::NOT_FOUND, .. } => Refused::Missing,
        Error::RateLimited { wait, .. } => Refused::Held(wait),
        Error::Transport { source: mek_client::Error::TooLarge(_), .. } => Refused::TooLarge,
        error => Refused::Github(error),
    }
}

impl PullReads {
    pub(crate) fn new(github: Arc<Github>, repositories: Vec<Repository>) -> PullReads {
        PullReads { github, repositories, installations: Mutex::default(), etags: Answers::default(), cache: Mutex::default() }
    }

    /// The configured repository that is spelled exactly `name`.
    fn repository(&self, name: &str) -> Result<&Repository, Refused> {
        self.repositories.iter().find(|r| r.to_string() == name).ok_or(Refused::Repository)
    }

    /// The configured repository that is spelled exactly `name`: the only ones anything is done to.
    pub fn served(&self, name: &str) -> Option<Repository> {
        self.repository(name).ok().cloned()
    }

    /// Drops what is kept of `repository`, after something was done to it.
    pub fn forget(&self, repository: &Repository) {
        let of = repository.to_string();
        let mut cache = lock(&self.cache);
        let cache = &mut *cache;
        cache.by_key.retain(|key, _| key.repository() != of);
        cache.order.retain(|key| key.repository() != of);
    }

    fn kept(&self, key: &Key) -> Option<Value> {
        let cache = lock(&self.cache);
        let (until, value) = cache.by_key.get(key)?;
        (self.github.clock.now() < *until).then(|| value.clone())
    }

    fn keep(&self, key: Key, value: Value, lasting: Duration) {
        let now = self.github.clock.now();
        let until = now.checked_add(lasting).unwrap_or(now);
        let mut cache = lock(&self.cache);
        if cache.by_key.insert(key.clone(), (until, value)).is_none() {
            cache.order.push_back(key);
        }
        while cache.order.len() > KEPT {
            let Some(oldest) = cache.order.pop_front() else { break };
            cache.by_key.remove(&oldest);
        }
    }

    /// Refuses while the budget of `repository`'s installation is for runs alone.
    fn spare(&self, repository: &Repository) -> Result<(), Refused> {
        let name = repository.to_string();
        let owner = name.split_once('/').map_or("", |(owner, _)| owner);
        self.github.budget.held(owner, self.github.clock.unix()).map_or(Ok(()), |wait| Err(Refused::Held(wait)))
    }

    /// GitHub for `repository`, with a token that only reads.
    async fn api<'a>(&'a self, repository: &'a Repository) -> Result<InstallationApi<'a>, Refused> {
        self.api_for(repository, READ_PERMISSIONS).await
    }

    /// GitHub for `repository`, with a token that may do exactly `permissions`.
    async fn api_for<'a>(&'a self, repository: &'a Repository, permissions: &[(&str, &str)]) -> Result<InstallationApi<'a>, Refused> {
        self.spare(repository)?;
        let name = repository.to_string();
        let known = lock(&self.installations).get(&name).copied();
        let id = if let Some(id) = known {
            id
        } else {
            let id = self.github.installation_of(repository).await.map_err(Refused::Github)?;
            lock(&self.installations).insert(name.clone(), id);
            id
        };
        self.github.installation_with(id, repository, permissions).await.map_err(|error| {
            // The App may have been installed again, under another number.
            lock(&self.installations).remove(&name);
            Refused::Github(error)
        })
    }

    /// Page `page` (from 1) of the open or the closed pull requests of `repository`, the newest first.
    pub async fn list(&self, repository: &str, open: bool, page: u32) -> Result<Arc<wire::Pulls>, Refused> {
        let repository = self.repository(repository)?;
        let page = page.clamp(1, MAX_PAGE);
        let key = Key::List(repository.to_string(), open, page);
        if let Some(Value::List(pulls)) = self.kept(&key) {
            return Ok(pulls);
        }
        let api = self.api(repository).await?;
        let state = if open { "open" } else { "closed" };
        let path = format!("/pulls?state={state}&sort=created&direction=desc&per_page={PAGE}&page={page}");
        let listed: Vec<Listed> = api.get_keeping(&self.etags, "listing the pull requests", &path, MAX_LIST).await.map_err(refused)?;
        let next = (listed.len() >= PAGE && page < MAX_PAGE).then(|| page.saturating_add(1).to_string());
        let pulls = Arc::new(wire::Pulls { pulls: listed.into_iter().take(PAGE).map(row).collect(), next });
        self.keep(key, Value::List(pulls.clone()), KEPT_FOR);
        Ok(pulls)
    }

    /// Pull request `number` of `repository`.
    pub async fn one(&self, repository: &str, number: u64) -> Result<Arc<wire::PullDetail>, Refused> {
        let repository = self.repository(repository)?;
        let key = Key::One(repository.to_string(), number);
        if let Some(Value::One(pull)) = self.kept(&key) {
            return Ok(pull);
        }
        let api = self.api(repository).await?;
        let pull: One =
            api.get_keeping(&self.etags, "reading the pull request", &format!("/pulls/{number}"), MAX_ANSWER).await.map_err(refused)?;
        let pull = Arc::new(detail(pull));
        let pending = pull.pull.state == "open" && pull.mergeable.is_none();
        self.keep(key, Value::One(pull.clone()), if pending { PENDING_FOR } else { KEPT_FOR });
        Ok(pull)
    }

    /// The newest check of each name on pull request `number`'s head, every App's.
    pub async fn checks(&self, repository: &str, number: u64) -> Result<Arc<Checks>, Refused> {
        let pull = self.one(repository, number).await?;
        self.checks_at(self.repository(repository)?, pull.pull.head.commit.clone()).await
    }

    /// The same on the commit `head`.
    async fn checks_at(&self, repository: &Repository, head: String) -> Result<Arc<Checks>, Refused> {
        #[derive(Deserialize)]
        struct App {
            id: u64,
            #[serde(default)]
            name: String,
        }
        #[derive(Deserialize)]
        struct Output {
            title: Option<String>,
        }
        #[derive(Deserialize)]
        struct Run {
            name: String,
            app: Option<App>,
            status: Option<String>,
            conclusion: Option<String>,
            output: Option<Output>,
            html_url: Option<String>,
            details_url: Option<String>,
            started_at: Option<String>,
            completed_at: Option<String>,
        }
        #[derive(Deserialize)]
        struct Answer {
            total_count: usize,
            check_runs: Vec<Run>,
        }
        // From GitHub, and it goes in a URL.
        if !matches!(head.len(), 40 | 64) || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Refused::Github(Error::Answer { what: "reading the pull request" }));
        }
        let key = Key::Checks(repository.to_string(), head.clone());
        if let Some(Value::Checks(checks)) = self.kept(&key) {
            return Ok(checks);
        }
        let api = self.api(repository).await?;
        let mut checks = Vec::new();
        let mut total = 0;
        for page in 1..=CHECK_PAGES {
            // Each page is a call: the budget may have run low since the last.
            self.spare(repository)?;
            let path = format!("/commits/{head}/check-runs?filter=latest&per_page={CHECKS_PER_PAGE}&page={page}");
            let answer: Answer = api.get_keeping(&self.etags, "listing the commit's checks", &path, MAX_LIST).await.map_err(refused)?;
            total = answer.total_count;
            let count = answer.check_runs.len();
            checks.extend(answer.check_runs.into_iter().map(|run| {
                let app = run.app.as_ref().map(|app| app.id);
                let own = run.app.as_ref().is_some_and(|app| app.id == self.github.app_id);
                let conclusion = match (run.status.as_deref(), run.conclusion) {
                    (Some("completed"), Some(conclusion)) => cut(&conclusion, MAX_LINE),
                    _ => "running".to_owned(),
                };
                // A page's address comes from whoever posted the check: only a web address is passed on.
                let url = run.html_url.or(run.details_url).filter(|url| url.starts_with("https://") && url.len() <= MAX_LINE);
                Posted {
                    own,
                    app,
                    check: wire::Check {
                        name: cut(&run.name, MAX_LINE),
                        app: cut(&run.app.map_or_default(|app| app.name), MAX_LINE),
                        conclusion,
                        title: cut(&run.output.and_then(|o| o.title).unwrap_or_default(), MAX_LINE),
                        url,
                        started_ms: ms(run.started_at.as_ref()),
                        ended_ms: ms(run.completed_at.as_ref()),
                    },
                }
            }));
            if count < CHECKS_PER_PAGE || checks.len() >= total {
                break;
            }
        }
        let truncated = total > checks.len();
        let checks = Arc::new(Checks { head, checks, truncated });
        self.keep(key, Value::Checks(checks.clone()), KEPT_FOR);
        Ok(checks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::APP_FLOOR;
    use crate::fake::{FakeGithub, REPOSITORY, Trouble, sha};
    use mek_core::clock::Fake;
    use serde_json::json;

    const NOW: u64 = 1_800_000_000;

    fn reads() -> (Arc<PullReads>, Arc<FakeGithub>, Arc<Fake>) {
        let clock = Arc::new(Fake::at_unix(NOW));
        let pem = mek_testkit::rsa_key();
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        github.pull(1, &sha(1), &sha(100), &sha(99));
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (receiver, _) = crate::start(settings, github.clone(), clock.clone(), mek_client::TokioSleeper);
        (receiver.pulls(), github, clock)
    }

    #[tokio::test]
    async fn an_answer_is_kept_for_a_while_and_then_asked_again() {
        let (reads, github, clock) = reads();
        reads.list(REPOSITORY, true, 1).await.expect("a list");
        let asked = github.requests();
        reads.list(REPOSITORY, true, 1).await.expect("kept");
        assert_eq!(github.requests(), asked);
        clock.advance(KEPT_FOR);
        reads.list(REPOSITORY, true, 1).await.expect("asked again");
        assert_eq!(github.requests(), asked.saturating_add(1), "the token and the installation are kept");
        // A merge GitHub is still working out is asked about sooner.
        assert_eq!(reads.one(REPOSITORY, 1).await.expect("a pull").mergeable, None);
        clock.advance(PENDING_FOR);
        github.merge(1, &sha(50));
        assert_eq!(reads.one(REPOSITORY, 1).await.expect("a pull").mergeable, Some(true));
    }

    #[tokio::test]
    async fn the_budget_is_held_until_its_hour_ends_or_githubs_wait_does() {
        let (reads, github, clock) = reads();
        github.remaining(APP_FLOOR - 1, NOW + 60);
        reads.list(REPOSITORY, true, 1).await.expect("the answer that says so");
        assert!(matches!(reads.one(REPOSITORY, 1).await, Err(Refused::Held(wait)) if wait == Duration::from_secs(60)));
        github.remaining(APP_FLOOR, NOW + 3660);
        clock.advance(Duration::from_secs(60));
        reads.one(REPOSITORY, 1).await.expect("a new hour");
        clock.advance(KEPT_FOR);
        github.trouble(Trouble::Limited(429, vec![("retry-after", 30)]));
        assert!(matches!(reads.one(REPOSITORY, 1).await, Err(Refused::Held(_))));
        let asked = github.requests();
        assert!(matches!(reads.list(REPOSITORY, false, 1).await, Err(Refused::Held(_))));
        assert_eq!(github.requests(), asked, "GitHub is left alone");
        clock.advance(Duration::from_secs(30));
        reads.list(REPOSITORY, false, 1).await.expect("the wait is over");
    }

    #[tokio::test]
    async fn checks_are_paged_and_say_when_there_are_more() {
        let (reads, github, _) = reads();
        for n in 0..=CHECKS_PER_PAGE * CHECK_PAGES {
            github.other_check(json!({"head_sha": sha(1), "name": format!("c{n}"), "status": "queued"}));
        }
        let checks = reads.checks(REPOSITORY, 1).await.expect("checks");
        assert_eq!((checks.checks.len(), checks.truncated), (CHECKS_PER_PAGE * CHECK_PAGES, true));
    }

    #[test]
    fn a_long_description_is_cut_and_says_so() {
        let one: One = serde_json::from_value(json!({
            "number": 1, "state": "closed", "mergeable": true, "body": "é".repeat(MAX_BODY + 1),
            "base": {"sha": sha(1), "repo": null}, "head": {"sha": sha(2), "repo": null}, "user": null,
        }))
        .expect("a pull");
        let detail = detail(one);
        assert_eq!((detail.body.chars().count(), detail.body_truncated, detail.mergeable), (MAX_BODY, true, None));
        assert_eq!(detail.pull.author, wire::Author::default());
    }
}
