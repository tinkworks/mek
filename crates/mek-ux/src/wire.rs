//! What mek's server answers the app: the read routes under `/api/app/`, for an admin only. The server writes
//! these and the app reads them, so the two can't drift.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_name_what_they_read() {
        assert_eq!(run(7), "/api/app/runs/7");
        assert_eq!(log(7, 9), "/api/app/runs/7/jobs/9/log");
        assert_eq!(runs(None, None), RUNS);
        assert_eq!(runs(Some("o/r"), Some(5)), "/api/app/runs?repo=o/r&before=5");
    }
}
