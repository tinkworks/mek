//! What is kept of a box run so that the next mek goes on with it (#387): the request, the log as the mek before
//! left it, the machine's report, and its end.
//!
//! A run's log lives in memory while its machine sends it. A mek that stops hands it over here ([`BoxRuns::hand_over`]);
//! one that crashes can't, and then the run goes on with its log lost so far, which [`Left::lost`] counts. A report is
//! kept before the machine is told it was taken, so no result is lost either way.
//!
//! Nothing is dropped on a timer (docs/hosting.md): an ended run goes [`super::KEEP`] after its end, when the next run is
//! added or the next mek takes over.

use std::collections::BTreeMap;
use std::sync::Mutex;

use mek_core::cache::BoxFut;
use mek_core::clock::lock;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("box runs store: {0}")]
pub struct StoreError(pub String);

/// A run as it starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRun {
    pub run: String,
    /// Its job's id on the machine, which is its booking's.
    pub job: String,
    /// The developer who started it; `None` for the operator.
    pub who: Option<String>,
    /// What was asked for, as text only `boxes` reads.
    pub request: String,
    pub started_ms: u64,
}

/// A run an earlier mek left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Left {
    pub new: NewRun,
    /// How many times its log was lost: the developer's command line then reads the log from its start again.
    pub lost: u32,
    /// Its log so far; empty after a loss.
    pub log: Vec<u8>,
    /// The machine's report, when one was taken.
    pub report: Option<String>,
    /// How it ended, when a mek got as far as saying so.
    pub ended: Option<String>,
}

/// Where box runs are kept.
pub trait BoxRuns: Send + Sync {
    /// Keeps `run`, and drops the runs that ended before `forget_ms`.
    fn add<'a>(&'a self, run: &'a NewRun, forget_ms: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// Keeps the report of job `job` with its whole log. The first counts.
    fn reported<'a>(&'a self, job: &'a str, report: &'a str, log: &'a [u8]) -> BoxFut<'a, Result<(), StoreError>>;

    /// Keeps how `run` ended; what was asked for is dropped.
    fn ended<'a>(&'a self, run: &'a str, ended: &'a str, log: &'a [u8], at_ms: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// Keeps the log of `run` so far for the next mek, unless its report or its end is kept already.
    fn hand_over<'a>(&'a self, run: &'a str, log: &'a [u8]) -> BoxFut<'a, Result<(), StoreError>>;

    /// Every run kept, for the mek that takes over, by start; drops those that ended before `forget_ms`. A log handed
    /// over is given once: a mek that crashes after this leaves none.
    fn take(&self, forget_ms: u64) -> BoxFut<'_, Result<Vec<Left>, StoreError>>;
}

#[derive(Clone)]
struct Row {
    new: NewRun,
    lost: u32,
    log: Option<Vec<u8>>,
    report: Option<String>,
    ended: Option<(String, u64)>,
}

impl Row {
    fn open(&self) -> bool {
        self.report.is_none() && self.ended.is_none()
    }
}

/// [`BoxRuns`] in memory, for tests.
#[derive(Default)]
pub struct MemBoxRuns {
    rows: Mutex<BTreeMap<String, Row>>,
}

impl MemBoxRuns {
    /// Changes `run`'s row, if it is kept.
    fn change(&self, run: &str, change: impl FnOnce(&mut Row)) -> BoxFut<'_, Result<(), StoreError>> {
        if let Some(row) = lock(&self.rows).get_mut(run) {
            change(row);
        }
        Box::pin(std::future::ready(Ok(())))
    }
}

fn kept(row: &Row, forget_ms: u64) -> bool {
    row.ended.as_ref().is_none_or(|(_, at)| *at >= forget_ms)
}

impl BoxRuns for MemBoxRuns {
    fn add<'a>(&'a self, run: &'a NewRun, forget_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        let mut rows = lock(&self.rows);
        rows.retain(|_, row| kept(row, forget_ms));
        rows.insert(run.run.clone(), Row { new: run.clone(), lost: 0, log: None, report: None, ended: None });
        Box::pin(std::future::ready(Ok(())))
    }

    fn reported<'a>(&'a self, job: &'a str, report: &'a str, log: &'a [u8]) -> BoxFut<'a, Result<(), StoreError>> {
        for row in lock(&self.rows).values_mut().filter(|row| row.new.job == job && row.open()) {
            (row.report, row.log) = (Some(report.to_owned()), Some(log.to_vec()));
        }
        Box::pin(std::future::ready(Ok(())))
    }

    fn ended<'a>(&'a self, run: &'a str, ended: &'a str, log: &'a [u8], at_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        self.change(run, |row| {
            (row.ended, row.log) = (Some((ended.to_owned(), at_ms)), Some(log.to_vec()));
            row.new.request.clear();
        })
    }

    fn hand_over<'a>(&'a self, run: &'a str, log: &'a [u8]) -> BoxFut<'a, Result<(), StoreError>> {
        self.change(run, |row| {
            if row.open() {
                row.log = Some(log.to_vec());
            }
        })
    }

    fn take(&self, forget_ms: u64) -> BoxFut<'_, Result<Vec<Left>, StoreError>> {
        let mut rows = lock(&self.rows);
        rows.retain(|_, row| kept(row, forget_ms));
        let mut left: Vec<Left> = rows
            .values_mut()
            .map(|row| {
                let log = if row.open() { row.log.take() } else { row.log.clone() };
                if row.open() && log.is_none() {
                    row.lost = row.lost.saturating_add(1);
                }
                let ended = row.ended.as_ref().map(|(ended, _)| ended.clone());
                Left { new: row.new.clone(), lost: row.lost, log: log.unwrap_or_default(), report: row.report.clone(), ended }
            })
            .collect();
        drop(rows);
        left.sort_by_key(|left| left.new.started_ms);
        Box::pin(std::future::ready(Ok(left)))
    }
}

/// The [`BoxRuns`] contract, for the e2e suite to run on memory and on Postgres. It expects an empty store.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{BoxRuns, Left, NewRun};

    fn new(run: &str, started_ms: u64) -> NewRun {
        NewRun { run: run.into(), job: format!("job{run}"), who: (run != "a").then(|| "olive".into()), request: "{}".into(), started_ms }
    }

    pub async fn run(store: &dyn BoxRuns) {
        assert_eq!(store.take(0).await, Ok(Vec::new()));
        for (run, at) in [("a", 1), ("b", 2), ("c", 3)] {
            store.add(&new(run, at), 0).await.expect("add");
        }
        // `a` handed its log over, `b` was lost in a crash, `c` has a report, which the handover leaves alone.
        store.hand_over("a", b"so far \0\xff").await.expect("hand over");
        store.reported("jobc", "first", b"all").await.expect("report");
        store.reported("jobc", "second", b"none").await.expect("report again");
        store.hand_over("c", b"").await.expect("hand over");
        store.reported("no such job", "x", b"").await.expect("nobody's");
        let left = |run: &str, at, lost, log: &[u8], report: Option<&str>| Left {
            new: new(run, at),
            lost,
            log: log.to_vec(),
            report: report.map(Into::into),
            ended: None,
        };
        let a = left("a", 1, 0, b"so far \0\xff", None);
        let c = left("c", 3, 0, b"all", Some("first"));
        assert_eq!(store.take(0).await, Ok(vec![a, left("b", 2, 1, b"", None), c.clone()]));
        // This mek crashed: what it had been handed is gone, and the report isn't.
        assert_eq!(store.take(0).await, Ok(vec![left("a", 1, 1, b"", None), left("b", 2, 2, b"", None), c]));

        store.ended("a", "passed", b"log of a", 50).await.expect("end");
        store.hand_over("a", b"late").await.expect("hand over");
        let mut ended = left("a", 1, 1, b"log of a", None);
        ended.new.request = String::new();
        ended.ended = Some("passed".into());
        assert_eq!(store.take(50).await.expect("take").first(), Some(&ended), "kept until it is older");
        // The next run drops what ended long ago, and nothing that is open.
        store.add(&new("d", 4), 51).await.expect("add");
        let runs: Vec<String> = store.take(0).await.expect("take").into_iter().map(|left| left.new.run).collect();
        assert_eq!(runs, ["b", "c", "d"]);
        store.ended("b", "failed", b"", 60).await.expect("end");
        let runs: Vec<String> = store.take(61).await.expect("take").into_iter().map(|left| left.new.run).collect();
        assert_eq!(runs, ["c", "d"], "so does a take");
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        super::conformance::run(&super::MemBoxRuns::default()).await;
    }
}
