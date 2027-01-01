//! What is kept of a box run so that the next mek goes on with it (#387): the request, the log as the mek before
//! left it, the machine's report, and its end.
//!
//! A run's log lives in memory while its machine sends it. A mek that stops hands it over here ([`BoxRuns::hand_over`]);
//! one that crashes can't, and then the run goes on with its log lost so far, which [`Left::lost`] counts. A report is
//! kept before the machine is told it was taken, so no result is lost either way.
//!
//! What looks like a secret is masked before any of it gets here ([`super::BoxApi`]): a store keeps what it is given.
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
    /// How masking goes on after a log that was handed over, as text only `boxes` reads.
    pub masking: Option<String>,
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

    /// Keeps the log of `run` so far, and how `masking` goes on after it, for the next mek, unless its report or its end is kept already.
    fn hand_over<'a>(&'a self, run: &'a str, log: &'a [u8], masking: &'a str) -> BoxFut<'a, Result<(), StoreError>>;

    /// Every run kept, for the mek that takes over, by start; drops those that ended before `forget_ms`. A log handed
    /// over is given once: a mek that crashes after this leaves none. Of the runs that ended it gives the latest whose
    /// logs fit in `ended_bytes` together, and reads no other log: a mek that boots has little memory.
    fn take(&self, forget_ms: u64, ended_bytes: usize) -> BoxFut<'_, Result<Vec<Left>, StoreError>>;
}

#[derive(Clone)]
struct Row {
    new: NewRun,
    lost: u32,
    log: Option<Vec<u8>>,
    masking: Option<String>,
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
    /// A store of its own with the same runs, to look at without taking them.
    #[cfg(test)]
    pub(super) fn clone_rows(&self) -> MemBoxRuns {
        MemBoxRuns { rows: Mutex::new(lock(&self.rows).clone()) }
    }

    /// Changes `run`'s row, if it is kept.
    fn change(&self, run: &str, change: impl FnOnce(&mut Row)) -> BoxFut<'_, Result<(), StoreError>> {
        if let Some(row) = lock(&self.rows).get_mut(run) {
            change(row);
        }
        Box::pin(std::future::ready(Ok(())))
    }
}

/// Which of `rows` (run, when it ended, its log's bytes) [`BoxRuns::take`] gives: every run that goes on, and the
/// latest that ended, until one's log doesn't fit in `ended_bytes` any more.
pub(super) fn fitting(mut rows: Vec<(String, Option<u64>, usize)>, ended_bytes: usize) -> Vec<String> {
    rows.sort_by_key(|(_, ended, _)| std::cmp::Reverse(ended.unwrap_or(u64::MAX)));
    let mut room = Some(ended_bytes);
    rows.retain(|(_, ended, bytes)| {
        if ended.is_some() {
            room = room.and_then(|room| room.checked_sub(*bytes));
        }
        ended.is_none() || room.is_some()
    });
    rows.into_iter().map(|(run, ..)| run).collect()
}

fn kept(row: &Row, forget_ms: u64) -> bool {
    row.ended.as_ref().is_none_or(|(_, at)| *at >= forget_ms)
}

impl BoxRuns for MemBoxRuns {
    fn add<'a>(&'a self, run: &'a NewRun, forget_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        let mut rows = lock(&self.rows);
        rows.retain(|_, row| kept(row, forget_ms));
        rows.insert(run.run.clone(), Row { new: run.clone(), lost: 0, log: None, masking: None, report: None, ended: None });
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

    fn hand_over<'a>(&'a self, run: &'a str, log: &'a [u8], masking: &'a str) -> BoxFut<'a, Result<(), StoreError>> {
        self.change(run, |row| {
            if row.open() {
                (row.log, row.masking) = (Some(log.to_vec()), Some(masking.to_owned()));
            }
        })
    }

    fn take(&self, forget_ms: u64, ended_bytes: usize) -> BoxFut<'_, Result<Vec<Left>, StoreError>> {
        let mut rows = lock(&self.rows);
        rows.retain(|_, row| kept(row, forget_ms));
        let size = |row: &Row| row.log.as_ref().map_or(0, Vec::len);
        let fit =
            fitting(rows.iter().map(|(run, row)| (run.clone(), row.ended.as_ref().map(|(_, at)| *at), size(row))).collect(), ended_bytes);
        let mut left: Vec<Left> = rows
            .iter_mut()
            .filter(|(run, _)| fit.contains(run))
            .map(|(_, row)| {
                let log = if row.open() { row.log.take() } else { row.log.clone() };
                if row.open() && log.is_none() {
                    row.lost = row.lost.saturating_add(1);
                }
                let masking = if row.open() { row.masking.take() } else { row.masking.clone() };
                let ended = row.ended.as_ref().map(|(ended, _)| ended.clone());
                Left { new: row.new.clone(), lost: row.lost, log: log.unwrap_or_default(), masking, report: row.report.clone(), ended }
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

    const ALL: usize = usize::MAX;

    fn new(run: &str, started_ms: u64) -> NewRun {
        NewRun { run: run.into(), job: format!("job{run}"), who: (run != "a").then(|| "olive".into()), request: "{}".into(), started_ms }
    }

    pub async fn run(store: &dyn BoxRuns) {
        assert_eq!(store.take(0, ALL).await, Ok(Vec::new()));
        for (run, at) in [("a", 1), ("b", 2), ("c", 3)] {
            store.add(&new(run, at), 0).await.expect("add");
        }
        // `a` handed its log over, `b` was lost in a crash, `c` has a report, which the handover leaves alone.
        store.hand_over("a", b"so far \0\xff", "how").await.expect("hand over");
        store.reported("jobc", "first", b"all").await.expect("report");
        store.reported("jobc", "second", b"none").await.expect("report again");
        store.hand_over("c", b"", "").await.expect("hand over");
        store.reported("no such job", "x", b"").await.expect("nobody's");
        let left = |run: &str, at, lost, log: &[u8], report: Option<&str>| Left {
            new: new(run, at),
            lost,
            log: log.to_vec(),
            masking: None,
            report: report.map(Into::into),
            ended: None,
        };
        let a = Left { masking: Some("how".into()), ..left("a", 1, 0, b"so far \0\xff", None) };
        let c = left("c", 3, 0, b"all", Some("first"));
        assert_eq!(store.take(0, ALL).await, Ok(vec![a, left("b", 2, 1, b"", None), c.clone()]));
        // This mek crashed: what it had been handed is gone, and the report isn't.
        assert_eq!(store.take(0, ALL).await, Ok(vec![left("a", 1, 1, b"", None), left("b", 2, 2, b"", None), c]));

        store.ended("a", "passed", b"log of a", 50).await.expect("end");
        store.hand_over("a", b"late", "").await.expect("hand over");
        let mut ended = left("a", 1, 1, b"log of a", None);
        ended.new.request = String::new();
        ended.ended = Some("passed".into());
        assert_eq!(store.take(50, ALL).await.expect("take").first(), Some(&ended), "kept until it is older");
        // The next run drops what ended long ago, and nothing that is open.
        store.add(&new("d", 4), 51).await.expect("add");
        let runs: Vec<String> = store.take(0, ALL).await.expect("take").into_iter().map(|left| left.new.run).collect();
        assert_eq!(runs, ["b", "c", "d"]);
        store.ended("b", "failed", b"", 60).await.expect("end");
        let runs: Vec<String> = store.take(61, ALL).await.expect("take").into_iter().map(|left| left.new.run).collect();
        assert_eq!(runs, ["c", "d"], "so does a take");

        // The logs of ended runs are bounded, the latest first; those of runs that go on are not.
        for (run, log, at) in [("e", "12345", 70), ("f", "123", 80)] {
            store.add(&new(run, at), 0).await.expect("add");
            store.ended(run, "passed", log.as_bytes(), at).await.expect("end");
        }
        store.hand_over("d", b"much longer", "").await.expect("hand over");
        let taken = store.take(0, 7).await.expect("take");
        let logs: Vec<(&str, &[u8])> = taken.iter().map(|left| (left.new.run.as_str(), left.log.as_slice())).collect();
        assert_eq!(logs, [("c", b"all".as_slice()), ("d", b"much longer"), ("f", b"123")]);
        assert_eq!(store.take(0, 8).await.expect("take").len(), 4, "the other was only left where it is");
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        super::conformance::run(&super::MemBoxRuns::default()).await;
    }
}
