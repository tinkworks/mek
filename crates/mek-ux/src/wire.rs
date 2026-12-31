//! What mek's server answers the app: the read routes under `/api/app/`, for an admin only. The server writes
//! these and the app reads them, so the two can't drift.
//!
//! Under a repository's path are its code routes, read from mek's mirror of it: [`refs`], [`tree`], [`file()`] and
//! [`commits`]. A `ref` is a branch's or a tag's full name (`refs/heads/main`) or short one (`main`, a branch before
//! a tag), never a commit id; left out, it is the default. While mek has no mirror to read they answer 503 with the
//! code [`MIRROR_UNREADY`].
//!
//! Its pull request routes are read from GitHub as they are asked: [`pulls`], [`pull`] and [`pull_checks`]. They
//! answer 503 with the code [`GITHUB_BUDGET_LOW`] while GitHub's hourly budget is kept for runs.
//!
//! A conclusion is `success`, `failure`, `neutral` or `running`. Times are milliseconds since the Unix epoch.

use serde::{Deserialize, Serialize};

/// `GET`: every repository mek has a run of, the one that ran last first.
pub const REPOSITORIES: &str = "/api/app/repositories";
/// `GET`: runs, newest first; `?repo=owner/name`, `?before=<run id>` and `?limit=<n>`.
pub const RUNS: &str = "/api/app/runs";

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
    format!("{REPOSITORIES}/{repository}/pulls/{number}")
}

/// `GET`: the checks on a pull request's head.
pub fn pull_checks(repository: &str, number: u64) -> String {
    format!("{REPOSITORIES}/{repository}/pulls/{number}/checks")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_name_what_they_read() {
        assert_eq!(run(7), "/api/app/runs/7");
        assert_eq!(log(7, 9), "/api/app/runs/7/jobs/9/log");
        assert_eq!(runs(None, None), RUNS);
        assert_eq!(runs(Some("o/r"), Some(5)), "/api/app/runs?repo=o/r&before=5");
        assert_eq!(pulls("o/r", None, None), "/api/app/repositories/o/r/pulls");
        assert_eq!(pulls("o/r", Some("closed"), Some("2")), "/api/app/repositories/o/r/pulls?state=closed&after=2");
        assert_eq!(pull("o/r", 7), "/api/app/repositories/o/r/pulls/7");
        assert_eq!(pull_checks("o/r", 7), "/api/app/repositories/o/r/pulls/7/checks");
        assert_eq!(refs("o/r", None), "/api/app/repositories/o/r/refs");
        assert_eq!(tree("o/r", None, "", None), "/api/app/repositories/o/r/tree");
        assert_eq!(file("o/r", Some("a&b"), "d/x y+%.é"), "/api/app/repositories/o/r/file?ref=a%26b&path=d/x%20y%2B%25.%C3%A9");
        assert_eq!(commits("o/r", Some("main"), Some("abc")), "/api/app/repositories/o/r/commits?ref=main&before=abc");
    }
}
