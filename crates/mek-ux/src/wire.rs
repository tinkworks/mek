//! What mek's server answers the app: the read routes under `/api/app/`, for an admin only. The server writes
//! these and the app reads them, so the two can't drift.
//!
//! Under a repository's path are its code routes, read from mek's mirror of it: [`refs`], [`tree`], [`file()`] and
//! [`commits`]. A `ref` is a branch's or a tag's full name (`refs/heads/main`) or short one (`main`, a branch before
//! a tag), never a commit id; left out, it is the default. While mek has no mirror to read they answer 503 with the
//! code [`MIRROR_UNREADY`].
//!
//! Its pull request routes are read from GitHub as they are asked: [`pulls`], [`pull`], [`pull_checks`] and
//! [`pull_conversation`]. [`pull_files`] and [`pull_patch`] are read from the mirror where it has the commits, and
//! from GitHub where it hasn't, as for a fork. They
//! answer 503 with the code [`GITHUB_BUDGET_LOW`] while GitHub's hourly budget is kept for runs.
//!
//! A conclusion is `success`, `failure`, `neutral` or `running`. Times are milliseconds since the Unix epoch.

use serde::{Deserialize, Serialize};

/// `GET`: every repository mek has a run of, the one that ran last first.
pub const REPOSITORIES: &str = "/api/app/repositories";
/// `GET`: runs, newest first; `?repo=owner/name`, `?before=<run id>` and `?limit=<n>`.
pub const RUNS: &str = "/api/app/runs";

/// `GET`: whether mek's git mirror of each repository it serves is there and current.
pub const MIRRORS: &str = "/api/app/mirrors";

/// `GET`: the signed-in account (docs/accounts.md), by the browser's cookie; 401 without one.
pub const ACCOUNT: &str = "/api/account";
/// `POST` a [`Pick`]: what the signed-in person calls a proposed change.
pub const ACCOUNT_TERM: &str = "/api/account/term";
/// `GET`: [`Windows`], the account's kept windows, newest first; `POST` a [`Window`] under it by [`window`].
pub const ACCOUNT_WINDOWS: &str = "/api/account/app-sessions";

/// `POST` a [`Window`]: keeps the window `id` (`session::plain_id`).
pub fn window(id: &str) -> String {
    format!("{ACCOUNT_WINDOWS}/{id}")
}

/// What the app reads of the account.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Account {
    /// [`crate::term::Term::id`]; `None` until the person picks.
    pub term: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pick {
    pub term: String,
}

/// A window to keep: `web` or `desktop`, and `session`'s text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub client: String,
    pub session: String,
}

/// A kept window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeptWindow {
    pub id: String,
    pub client: String,
    /// When it was last kept.
    pub updated_at: i64,
    pub session: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Windows {
    pub sessions: Vec<KeptWindow>,
}

/// The runs in a page when `limit` isn't given.
pub const PAGE: usize = 20;

/// `GET`: one run with its jobs.
pub fn run(run: i64) -> String {
    format!("{RUNS}/{run}")
}

/// `GET`: what one job said, with the end of its log.
pub fn log(run: i64, job: i64) -> String {
    format!("{RUNS}/{run}/jobs/{job}/log")
}

/// A page of runs: of `repository` (`owner/name`) or of every one, older than `before`.
pub fn runs(repository: Option<&str>, before: Option<i64>) -> String {
    let query: Vec<String> =
        [repository.map(|r| format!("repo={r}")), before.map(|b| format!("before={b}"))].into_iter().flatten().collect();
    if query.is_empty() { RUNS.to_owned() } else { format!("{RUNS}?{}", query.join("&")) }
}

/// The error code while a repository's mirror is missing or still filling: ask again later.
pub const MIRROR_UNREADY: &str = "mirror_unready";

/// `GET`: a repository's branches and tags, by full name; `?after=<full name>` and `?limit=<n>`.
pub fn refs(repository: &str, after: Option<&str>) -> String {
    code(repository, "refs", &[("after", after)])
}

/// `GET`: one directory of a tree, directories first and then by name; `?ref=`, `?path=` (from the top, none for the top), `?after=<name>` and
/// `?limit=<n>`.
pub fn tree(repository: &str, reference: Option<&str>, path: &str, after: Option<&str>) -> String {
    code(repository, "tree", &[("ref", reference), ("path", Some(path).filter(|p| !p.is_empty())), ("after", after)])
}

/// `GET`: one file; `?ref=` and `?path=`.
pub fn file(repository: &str, reference: Option<&str>, path: &str) -> String {
    code(repository, "file", &[("ref", reference), ("path", Some(path))])
}

/// `GET`: a ref's commits, newest first; `?ref=`, `?before=<commit id>` for those after it and `?limit=<n>`.
pub fn commits(repository: &str, reference: Option<&str>, before: Option<&str>) -> String {
    code(repository, "commits", &[("ref", reference), ("before", before)])
}

/// The error code while GitHub's budget is too low to read for the app: ask again after `Retry-After`.
pub const GITHUB_BUDGET_LOW: &str = "github_budget_low";

/// `GET`: a repository's pull requests, newest first; `?state=open` (the default) or `closed`, and `?after=<next>`.
pub fn pulls(repository: &str, state: Option<&str>, after: Option<&str>) -> String {
    code(repository, "pulls", &[("state", state), ("after", after)])
}

/// `GET`: one pull request.
pub fn pull(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/gh-{number}")
}

/// `GET`: the checks on a pull request's head.
pub fn pull_checks(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/gh-{number}/checks")
}

/// `GET`: the files a pull request changes, a page of them; `?after=<next>`.
pub fn pull_files(repository: &str, number: u64, after: Option<&str>) -> String {
    code(repository, &format!("pulls/gh-{number}/files"), &[("after", after)])
}

/// `GET`: one changed file's hunks; `?path=` and `?page=`, the [`PullFiles::page`] that listed it.
pub fn pull_patch(repository: &str, number: u64, path: &str, page: u32) -> String {
    code(repository, &format!("pulls/gh-{number}/patch"), &[("path", Some(path)), ("page", Some(&page.to_string()))])
}

/// `GET`: a pull request's comments, reviews and review threads.
pub fn pull_conversation(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/gh-{number}/conversation")
}

/// `GET`: the stack a pull request is in, each layer judged for the branch it lands on; [`PullStack`].
pub fn pull_stack(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/gh-{number}/stack")
}

/// `GET`: the issues mek keeps of a repository, the highest number first; `?state=open` (the default), `closed` or
/// `all`, and `?before=<next>`.
pub fn issues(repository: &str, state: Option<&str>, before: Option<u64>) -> String {
    code(repository, "issues", &[("state", state), ("before", before.map(|n| n.to_string()).as_deref())])
}

/// `GET`: one issue, with its text and mek's own fields.
pub fn issue(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/issues/gh-{number}")
}

/// `POST`: a maintainer accepts an issue's text, so that agents may read it: `{"digest"}`, the one [`IssueDetail`] came
/// with; [`IssueAccepted`].
pub fn issue_accept(repository: &str, number: u64) -> String {
    format!("{}/accept", issue(repository, number))
}

/// A number of GitHub's issue, pull request or milestone, as a route, an address or a command names it: `gh-12`,
/// or the bare `12` of before, which still means GitHub's (docs/issues.md, "Numbers"). From 1, in digits alone.
pub fn github_number(text: &str) -> Option<u64> {
    let digits = text.strip_prefix("gh-").unwrap_or(text);
    Some(digits).filter(|d| d.bytes().all(|b| b.is_ascii_digit()))?.parse().ok().filter(|n| *n > 0)
}

/// `GET`: a repository's milestones from GitHub, the least done first; `?state=open` (the default) or `closed`, and
/// `?after=<next>`.
pub fn milestones(repository: &str, state: Option<&str>, after: Option<&str>) -> String {
    code(repository, "milestones", &[("state", state), ("after", after)])
}

/// `GET`: one milestone and a page of its issues from GitHub; `?state=open` (the default) or `closed`, of the issues,
/// and `?after=<next>`.
pub fn milestone(repository: &str, number: u64, state: Option<&str>, after: Option<&str>) -> String {
    code(repository, &format!("milestones/gh-{number}"), &[("state", state), ("after", after)])
}

/// [`IssueSync::problem`], and the milestones' error code, while the GitHub App may not read the repository's issues.
pub const ISSUES_REFUSED: &str = "issues_refused";
/// [`IssueSync::problem`] when GitHub couldn't be read; mek's log says why.
pub const GITHUB_UNREAD: &str = "github_unread";

/// `GET`, as a page to go to: signs the admin in to GitHub and comes back to the app.
pub const GITHUB_SIGN_IN: &str = "/auth/github/start";
/// `GET`: [`GithubSession`]. A 404 while signing in is off.
pub const GITHUB_SESSION: &str = "/api/app/github";
/// `POST`: ends the sign-in; [`SignedOut`].
pub const GITHUB_SIGN_OUT: &str = "/api/app/github/signout";

/// The header every `POST` under `/api/app/` must carry, with [`ACTION_HEADER_VALUE`], beside
/// `Content-Type: application/json` and the `Origin` a browser adds.
pub const ACTION_HEADER: &str = "x-mek-action";
pub const ACTION_HEADER_VALUE: &str = "1";

/// Whether the admin is signed in to GitHub, and as whom.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubSession {
    pub signed_in: bool,
    pub login: Option<String>,
    /// When the sign-in ends.
    pub expires_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedOut {
    /// Whether GitHub ended the token too. `false` leaves it working until it expires, though mek no longer has it.
    pub ended_at_github: bool,
}

/// The longest comment or review taken, in characters: GitHub's own limit.
pub const MAX_COMMENT: usize = 65_536;

/// The error codes of the writes. A `401`: sign in to GitHub ([`GITHUB_SIGN_IN`]).
pub const GITHUB_SIGNED_OUT: &str = "github_signed_out";
/// GitHub said no; `message` is its own.
pub const GITHUB_REFUSED: &str = "github_refused";
/// GitHub asks the person to wait, for `Retry-After`.
pub const GITHUB_RATE_LIMITED: &str = "github_rate_limited";
/// The pull request's head is no longer the one the request named.
pub const HEAD_MOVED: &str = "head_moved";
/// The pull request is no longer into the branch the merge named.
pub const BASE_MOVED: &str = "base_moved";
/// The repository doesn't allow that way of merging.
pub const MERGE_METHOD_REFUSED: &str = "merge_method_refused";
/// The stack isn't the one the request named: another head, another layer or another branch.
pub const STACK_MOVED: &str = "stack_moved";
/// A layer of the stack may not land.
pub const STACK_HELD: &str = "stack_held";
/// mek is still landing a stack of the repository.
pub const STACK_LANDING: &str = "stack_landing";
/// The write was sent and no answer came: it may or may not have happened. Don't send it again before looking.
pub const OUTCOME_UNKNOWN: &str = "outcome_unknown";

/// `POST` [`NewComment`]: a comment under the description; [`Written`].
pub fn pull_comments(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/gh-{number}/comments")
}

/// `POST` [`NewReview`]: a review of the head; [`Written`].
pub fn pull_reviews(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/gh-{number}/reviews")
}

/// `POST` [`NewReply`]: a reply in the thread whose first comment is `comment`; [`Written`].
pub fn thread_replies(repository: &str, number: u64, comment: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/gh-{number}/threads/{comment}/replies")
}

/// `POST` [`NewLineComment`]: a new thread on a line of the diff; [`Written`].
pub fn pull_line_comments(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/gh-{number}/line-comments")
}

/// `POST` [`MergePull`]; [`Merged`].
pub fn pull_merge(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/gh-{number}/merge")
}

/// `POST` [`LandStack`]: lands the stack up to this pull request, bottom first; [`Landed`].
pub fn pull_land(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/gh-{number}/land")
}

/// `POST` [`SetPullState`]: closes or reopens; [`PullState`].
pub fn pull_state(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/gh-{number}/state")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewComment {
    pub body: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewEvent {
    Approve,
    RequestChanges,
    Comment,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewReview {
    /// The head commit the person looked at.
    pub head: String,
    pub event: ReviewEvent,
    /// May be empty for an approval.
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewReply {
    pub body: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// A line of the file at the merge base.
    Left,
    /// A line of the file at the head.
    Right,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewLineComment {
    /// The head commit the person looked at.
    pub head: String,
    pub path: String,
    /// The last line commented on.
    pub line: u64,
    /// The first, when there are several.
    pub start_line: Option<u64>,
    pub side: Side,
    pub body: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    Merge,
    #[default]
    Squash,
    Rebase,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergePull {
    /// The head commit the person looked at: GitHub merges that or nothing.
    pub head: String,
    /// The branch the person saw it would be merged into, such as `main`: refused if it was retargeted since.
    pub base: String,
    #[serde(default)]
    pub method: MergeMethod,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetPullState {
    /// `true` reopens, `false` closes.
    pub open: bool,
}

/// What GitHub made.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Written {
    pub id: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Merged {
    /// The commit the merge made.
    pub commit: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullState {
    pub open: bool,
}

/// A repository's code route; `repository` is `owner/name`.
fn code(repository: &str, what: &str, query: &[(&str, Option<&str>)]) -> String {
    let query: Vec<String> = query.iter().filter_map(|(key, value)| value.map(|v| format!("{key}={}", encoded(v)))).collect();
    let path = format!("{REPOSITORIES}/{repository}/{what}");
    if query.is_empty() { path } else { format!("{path}?{}", query.join("&")) }
}

/// `text` as a query's value: every byte but letters, digits, `-`, `.`, `_`, `~` and `/` as `%XX`.
pub fn encoded(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refs {
    /// The ref read when none is asked for, by full name: `main`, else `master`, else the first branch. `None`
    /// when there is no branch.
    pub default: Option<String>,
    pub refs: Vec<Ref>,
    /// What to pass as `after` for the refs after these; `None` when these are the last.
    pub next: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ref {
    /// The full name, such as `refs/heads/main`.
    pub name: String,
    /// `branch` or `tag`.
    pub kind: String,
    /// The object it names: a commit, or an annotated tag's own id.
    pub object: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree {
    /// The ref read, by full name.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The commit it was on.
    pub commit: String,
    /// The directory, from the top; empty for the top.
    pub path: String,
    /// Directories first, then everything else, each by name, byte by byte.
    pub entries: Vec<TreeEntry>,
    /// What to pass as `after` for the entries after these; `None` when these are the last.
    pub next: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    pub name: String,
    /// `directory`, `file`, `executable`, `symlink` or `submodule`.
    pub kind: String,
    /// A file's or a symlink's bytes.
    pub size: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    /// The ref read, by full name.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The commit it was on.
    pub commit: String,
    pub path: String,
    /// `file`, `executable` or `symlink` (whose text is where it points).
    pub kind: String,
    pub size: u64,
    /// The text; `None` when it isn't sent.
    pub text: Option<String>,
    /// Why it isn't: `binary` (a zero byte, or not UTF-8) or `too_large`.
    pub omitted: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commits {
    /// The ref read, by full name.
    #[serde(rename = "ref")]
    pub reference: String,
    /// Newest first.
    pub commits: Vec<Commit>,
    /// What to pass as `before` for the commits before these; `None` when these are the last.
    pub next: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub id: String,
    pub parents: Vec<String>,
    /// The author's name.
    pub author: String,
    pub committed_ms: i64,
    pub subject: String,
}

/// The git mirrors, in the order mek's settings name the repositories.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mirrors {
    pub mirrors: Vec<Mirror>,
    /// The disk they are on, when it can be told.
    pub disk: Option<Disk>,
}

/// What mek knows of one mirror since it started.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mirror {
    /// `owner/name`.
    pub repository: String,
    /// `current`, `behind` (a push hasn't been fetched, or the fetch failed), `missing` (no branch or tag), or
    /// `unknown` (there, but neither fetched nor pushed to since mek started).
    pub state: String,
    /// Its files' bytes.
    pub size: u64,
    /// The newest push mek was told of.
    pub delivered: Option<MirrorPush>,
    /// The newest try at a fetch.
    pub fetched: Option<MirrorFetch>,
    /// Fetches given up on, their retries included, since the last try that didn't fail.
    pub failed_in_a_row: u32,
    /// Whether that is so many that the mirror is failing.
    #[serde(default)]
    pub failing: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorPush {
    pub at_ms: i64,
    /// The ref's full name.
    pub r#ref: String,
    /// The commit it moved to.
    pub after: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorFetch {
    /// When it ended.
    pub at_ms: i64,
    pub total_ms: u64,
    /// Why it failed; `None` when it didn't.
    pub error: Option<String>,
}

/// In bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disk {
    pub total: u64,
    pub used: u64,
}

/// `GET /api/repos/{owner}/{repo}`, which `mek repo view` shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryView {
    /// `owner/name`, as mek's settings have it.
    pub name: String,
    /// mek's git mirror of it. `fetched.error` says that a fetch failed, not why.
    pub mirror: Mirror,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repositories {
    pub repositories: Vec<Repository>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repository {
    /// `owner/name`.
    pub name: String,
    /// Its newest run.
    pub latest: Run,
    /// mek's git mirror of it; `None` when mek keeps none of it or couldn't look.
    #[serde(default)]
    pub mirror: Option<Mirror>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Runs {
    pub runs: Vec<Run>,
    /// What to pass as `before` for the runs before these; `None` when these are the last.
    pub next: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: i64,
    pub repository: String,
    /// `main`, `main, cache only`, `#12`, `merge group` or `merge group of #12`.
    pub what: String,
    /// The commit that got the checks, or else the one with the files.
    pub commit: String,
    pub conclusion: String,
    pub title: String,
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
    pub push_to_verdict_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDetail {
    pub run: Run,
    /// What the run itself said, such as a pipeline's error, as its check has it.
    pub summary: String,
    pub jobs: Vec<Job>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: i64,
    /// Its check's name without the `mek / ` before it.
    pub name: String,
    pub conclusion: String,
    pub title: String,
    /// Where the answer came from: `mek`, `reused` or `local`.
    pub source: String,
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
    /// Where a machine job's time went, as its check says it.
    pub time: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Log {
    pub run: i64,
    pub job: Job,
    /// The job's check, masked as mek posts it: what it said and the end of its log. `None` while it runs.
    pub text: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pulls {
    pub pulls: Vec<Pull>,
    /// What to pass as `after` for the next page; `None` when this one is the last.
    pub next: Option<String>,
}

/// How far mek's issues of a repository are in step with GitHub's.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueSync {
    /// Whether every issue has been imported once. `false`: some are missing, and asking again reads more of them.
    pub complete: bool,
    /// Why what is here may be behind GitHub: [`GITHUB_BUDGET_LOW`], [`ISSUES_REFUSED`] or [`GITHUB_UNREAD`].
    pub problem: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issues {
    pub issues: Vec<Issue>,
    /// What to pass as `before` for the next page; `None` when this one is the last.
    pub next: Option<u64>,
    pub sync: IssueSync,
}

/// Nobody said that an issue isn't from outside.
fn unsaid() -> bool {
    true
}

/// An issue as a list has it: GitHub's fields, then mek's own.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub author: Author,
    /// `open` or `closed`.
    pub state: String,
    /// `completed`, `not_planned`, `duplicate` or `reopened`.
    pub state_reason: Option<String>,
    pub labels: Vec<String>,
    /// Logins.
    pub assignees: Vec<String>,
    /// Its title.
    pub milestone: Option<String>,
    /// The organization's type for it, such as `Bug`.
    pub kind: Option<String>,
    pub comments: u64,
    pub created_ms: Option<i64>,
    pub updated_ms: Option<i64>,
    pub closed_ms: Option<i64>,
    /// What it waits on: `#12`, or `owner/name#12`.
    pub blocked_by: Vec<String>,
    /// Who or what should take it next.
    pub route: Option<String>,
    /// How many of its decisions have no answer.
    pub undecided: usize,
    /// Whether its words are an outsider's that no maintainer accepted. In a milestone, which is read from GitHub and not
    /// from mek's copy, also where one did. Missing, as from a server that doesn't say, is outside.
    #[serde(default = "unsaid")]
    pub outside: bool,
    /// Whether an agent asked and was therefore told only its number, state, author and that it is `outside`: every
    /// other field is empty.
    #[serde(default)]
    pub withheld: bool,
}

impl Issue {
    /// What an agent is told of it: all of it, or of one from outside that it is there and who opened it.
    #[must_use]
    pub fn for_agent(self) -> Issue {
        if !self.outside {
            return self;
        }
        Issue { number: self.number, state: self.state, author: self.author, outside: true, withheld: true, ..Issue::default() }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueDetail {
    pub issue: Issue,
    /// The text as its author wrote it (Markdown), to be shown as text, never as HTML.
    pub body: String,
    /// Whether only its beginning is here.
    pub body_truncated: bool,
    /// What the author is to the repository, as GitHub says it: `OWNER`, `MEMBER`, `NONE` and so on.
    pub author_association: Option<String>,
    pub locked: bool,
    pub decisions: Vec<Decision>,
    pub sync: IssueSync,
    /// The revision of mek's own fields (`blocked_by`, `route`, `decisions`): what a write of them is sent with.
    #[serde(default)]
    pub own_revision: u64,
    /// The digest of the whole title and body, to accept them with ([`issue_accept`]); `None` for an agent, and when one
    /// of them is shown cut. Only who was shown both, as they are here, can accept them.
    #[serde(default)]
    pub digest: Option<String>,
    /// The action log's entry that last accepted its text, or took that back: what undoes it.
    #[serde(default)]
    pub accepted_entry: Option<u64>,
}

impl IssueDetail {
    /// What an agent is told of it: [`Issue::for_agent`], and nothing of the rest when that withholds.
    #[must_use]
    pub fn for_agent(self) -> IssueDetail {
        let issue = self.issue.for_agent();
        if issue.withheld {
            return IssueDetail { issue, sync: self.sync, ..IssueDetail::default() };
        }
        IssueDetail { issue, digest: None, accepted_entry: None, ..self }
    }
}

/// What accepting an issue's text, or an undo of that, answers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueAccepted {
    /// The action log's entry, which undoes it.
    pub entry: u64,
}

/// What a write or an undo of an issue's own fields answers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueWritten {
    /// The fields' revision now.
    pub revision: u64,
    /// The action log's entry, which undoes it.
    pub entry: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Milestones {
    pub milestones: Vec<Milestone>,
    /// What to pass as `after` for the next page; `None` when this one is the last.
    pub next: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Milestone {
    pub number: u64,
    pub title: String,
    /// As its author wrote it (Markdown), to be shown as text, never as HTML.
    pub description: String,
    /// `open` or `closed`.
    pub state: String,
    /// Its open and its closed issues as GitHub counts them: pull requests are among them.
    pub open: u64,
    pub closed: u64,
    pub due_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneDetail {
    pub milestone: Milestone,
    /// Issues alone, the newest first. mek's own fields aren't read here: [`issue`] has them.
    pub issues: Vec<Issue>,
    /// What to pass as `after` for the next page; `None` when this one is the last. A page can be short, or empty,
    /// with more after it: GitHub's has the milestone's pull requests too.
    pub next: Option<String>,
}

impl MilestoneDetail {
    /// What an agent is told of it: each issue as [`Issue::for_agent`].
    #[must_use]
    pub fn for_agent(self) -> MilestoneDetail {
        MilestoneDetail { issues: self.issues.into_iter().map(Issue::for_agent).collect(), ..self }
    }
}

/// A question someone has to decide.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub question: String,
    pub answer: Option<String>,
}

/// A pull request as a list has it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pull {
    pub number: u64,
    pub title: String,
    pub author: Author,
    /// `open`, `closed` or `merged`.
    pub state: String,
    pub draft: bool,
    pub base: Branch,
    pub head: Branch,
    pub created_ms: Option<i64>,
    pub updated_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    /// Empty when GitHub no longer has the account.
    pub login: String,
    pub bot: bool,
}

/// One end of a pull request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
    pub branch: String,
    pub commit: String,
    /// `owner/name`; `None` for a fork that is gone.
    pub repository: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullDetail {
    pub pull: Pull,
    /// The description as its author wrote it (Markdown), to be shown as text, never as HTML.
    pub body: String,
    /// Whether only its beginning is here.
    pub body_truncated: bool,
    /// `None` while GitHub hasn't worked it out, or when the pull request is closed.
    pub mergeable: Option<bool>,
    pub merged_ms: Option<i64>,
    pub closed_ms: Option<i64>,
    pub commits: u64,
    pub changed_files: u64,
    pub additions: u64,
    pub deletions: u64,
    pub comments: u64,
    pub review_comments: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullChecks {
    /// The head commit these are of.
    pub head: String,
    /// mek's runs of this pull request on that commit, newest first.
    pub runs: Vec<RunDetail>,
    /// The other check runs GitHub has on it, the newest of each name. mek's own are left out while `runs` has any,
    /// but for its `mek` check when that says other than the newest run.
    pub checks: Vec<Check>,
    /// Whether GitHub has more than are here.
    pub truncated: bool,
}

/// The stack a pull request is in (docs/stacks.md).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullStack {
    /// The branch it lands on: the repository's default branch.
    pub into: String,
    /// Bottom first.
    pub layers: Vec<StackLayer>,
    /// More than one pull request is on the top layer's branch, so mek stopped there.
    pub forks_above: bool,
    /// Why none of it may land, whatever its layers say.
    pub hold: Option<String>,
    /// What mek couldn't read, so that the layers' verdicts don't cover it.
    pub unknown: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackLayer {
    pub number: u64,
    pub title: String,
    /// Its newest commit.
    pub head: String,
    /// The branch it is on now: the layer below's, or the one the stack lands on.
    pub base: String,
    /// Of its checks, with those the branch the stack lands on requires: `green`, `red`, `pending` or `none`.
    pub verdict: String,
    /// Why it may not land, if it may not.
    pub hold: Option<String>,
    /// The jobs of mek's newest run on its head, and how many took an earlier answer.
    pub jobs: u64,
    pub reused: u64,
}

/// Lands a stack's layers as the person saw them, every one up to the pull request asked for, or none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LandStack {
    /// The branch they land on.
    pub into: String,
    /// Bottom first.
    pub layers: Vec<SeenLayer>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeenLayer {
    pub number: u64,
    pub head: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landed {
    /// The layers that landed, bottom first.
    pub layers: Vec<LandedLayer>,
    /// Why the rest didn't, if any didn't.
    pub stopped: Option<String>,
    /// mek still lands them: reading the stack again says how far it is.
    pub going: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandedLayer {
    pub number: u64,
    /// The commit its landing made.
    pub commit: String,
}

/// A check run that GitHub has.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    /// The name of the App that posted it.
    pub app: String,
    /// `running`, or GitHub's conclusion: `success`, `failure`, `neutral`, `cancelled`, `skipped`, `timed_out`,
    /// `action_required`, `stale` or `startup_failure`.
    pub conclusion: String,
    pub title: String,
    /// Its page, an `https://` address.
    pub url: Option<String>,
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
}

/// A page of the files a pull request changes, since it and its base branch met.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullFiles {
    /// The head commit these are of.
    pub head: String,
    /// The commit they are compared with, when the mirror answered; `None` from GitHub's list.
    pub merge_base: Option<String>,
    /// How many files the pull request changes, as GitHub counts them.
    pub total: u64,
    /// This page's number, from 1: [`pull_patch`] takes it.
    pub page: u32,
    pub files: Vec<PullFile>,
    /// What to pass as `after` for the files after these; `None` when these are the last.
    pub next: Option<String>,
    /// Whether there are more files than any page lists.
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullFile {
    pub path: String,
    /// The earlier name of a renamed or copied file.
    pub previous_path: Option<String>,
    /// `added`, `removed`, `modified`, `renamed`, `copied` or `changed` (a file that became a link, and the like).
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    /// No lines to count: a binary file. GitHub's list says the same of an empty file and of a change of mode alone.
    pub binary: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullPatch {
    /// The head commit this is of.
    pub head: String,
    pub file: PullFile,
    /// The hunks, from the first `@@`, empty when no line changed; `None` when they aren't sent. Text, never HTML.
    pub patch: Option<String>,
    /// Why they aren't: `binary` or `too_large`.
    pub omitted: Option<String>,
}

/// What was said on a pull request. Bodies are Markdown as written, to be shown as text, never as HTML.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    /// The comments under the description, oldest first.
    pub comments: Vec<Comment>,
    /// Oldest first.
    pub reviews: Vec<Review>,
    /// The comments on the diff, by thread, the oldest thread first.
    pub threads: Vec<Thread>,
    /// Whether GitHub has more than are here.
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub id: u64,
    pub author: Author,
    pub body: String,
    /// Whether only its beginning is here.
    pub body_truncated: bool,
    pub created_ms: Option<i64>,
    pub updated_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub id: u64,
    pub author: Author,
    /// `approved`, `changes_requested`, `commented` or `dismissed`.
    pub state: String,
    pub body: String,
    pub body_truncated: bool,
    /// The head it was made on.
    pub commit: String,
    pub submitted_ms: Option<i64>,
}

/// A thread of comments on one place in the diff. Whether it is resolved is not read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    pub path: String,
    /// The last line it is on, in the file at the head (`side` `right`) or at the merge base (`left`); `None` for a
    /// thread on a whole file, and once the diff no longer has the line.
    pub line: Option<u64>,
    /// The first line, when it is on more than one.
    pub start_line: Option<u64>,
    /// The same two as they were in `commit`.
    pub original_line: Option<u64>,
    pub original_start_line: Option<u64>,
    /// `left` or `right`.
    pub side: String,
    /// Whether it is on the file and not on a line.
    pub on_file: bool,
    /// Whether the diff no longer has its line.
    pub outdated: bool,
    /// The commit it was written on.
    pub commit: String,
    /// The first comment and its replies.
    pub comments: Vec<Comment>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that doesn't say whether an issue is from outside gets no word of it to an agent.
    #[test]
    fn an_issue_is_outside_unless_it_says_otherwise() {
        let mut sent = serde_json::to_value(Issue { title: "a title".into(), ..Issue::default() }).expect("json");
        let read = |sent: &serde_json::Value| serde_json::from_value::<Issue>(sent.clone()).expect("an issue");
        assert!(!read(&sent).outside);
        assert_eq!(read(&sent).for_agent().title, "a title");
        sent.as_object_mut().expect("an object").remove("outside");
        assert!(read(&sent).outside);
        let told = read(&sent).for_agent();
        assert!(told.withheld && told.title.is_empty());
    }

    #[test]
    fn paths_name_what_they_read() {
        assert_eq!(run(7), "/api/app/runs/7");
        assert_eq!(log(7, 9), "/api/app/runs/7/jobs/9/log");
        assert_eq!(runs(None, None), RUNS);
        assert_eq!(runs(Some("o/r"), Some(5)), "/api/app/runs?repo=o/r&before=5");
        assert_eq!((github_number("gh-12"), github_number("12")), (Some(12), Some(12)));
        for bad in ["", "gh-", "gh-0", "0", "+1", "gh-+1", "GH-1", "gh-gh-1", "mek-1", "99999999999999999999"] {
            assert_eq!(github_number(bad), None, "{bad}");
        }
        assert_eq!(pulls("o/r", None, None), "/api/app/repositories/o/r/pulls");
        assert_eq!(pulls("o/r", Some("closed"), Some("2")), "/api/app/repositories/o/r/pulls?state=closed&after=2");
        assert_eq!(pull("o/r", 7), "/api/app/repositories/o/r/pulls/gh-7");
        assert_eq!(pull_checks("o/r", 7), "/api/app/repositories/o/r/pulls/gh-7/checks");
        assert_eq!(pull_files("o/r", 7, Some("2")), "/api/app/repositories/o/r/pulls/gh-7/files?after=2");
        assert_eq!(pull_patch("o/r", 7, "a b&c", 1), "/api/app/repositories/o/r/pulls/gh-7/patch?path=a%20b%26c&page=1");
        assert_eq!(pull_conversation("o/r", 7), "/api/app/repositories/o/r/pulls/gh-7/conversation");
        assert_eq!(pull_comments("o/r", 7), "/api/app/repositories/o/r/pulls/gh-7/comments");
        assert_eq!(pull_reviews("o/r", 7), "/api/app/repositories/o/r/pulls/gh-7/reviews");
        assert_eq!(thread_replies("o/r", 7, 3), "/api/app/repositories/o/r/pulls/gh-7/threads/3/replies");
        assert_eq!(pull_line_comments("o/r", 7), "/api/app/repositories/o/r/pulls/gh-7/line-comments");
        assert_eq!(pull_merge("o/r", 7), "/api/app/repositories/o/r/pulls/gh-7/merge");
        assert_eq!(pull_state("o/r", 7), "/api/app/repositories/o/r/pulls/gh-7/state");
        assert_eq!(milestones("o/r", Some("closed"), Some("2")), "/api/app/repositories/o/r/milestones?state=closed&after=2");
        assert_eq!(milestone("o/r", 7, None, None), "/api/app/repositories/o/r/milestones/gh-7");
        assert_eq!(refs("o/r", None), "/api/app/repositories/o/r/refs");
        assert_eq!(tree("o/r", None, "", None), "/api/app/repositories/o/r/tree");
        assert_eq!(file("o/r", Some("a&b"), "d/x y+%.é"), "/api/app/repositories/o/r/file?ref=a%26b&path=d/x%20y%2B%25.%C3%A9");
        assert_eq!(commits("o/r", Some("main"), Some("abc")), "/api/app/repositories/o/r/commits?ref=main&before=abc");
    }
}
