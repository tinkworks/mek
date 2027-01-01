//! What is kept of a box run so that the next mek goes on with it (#387), and its developer can read it again: the
//! request, the log as the mek before left it, the machine's report, and its end.
//!
//! A run's log lives in memory while its machine sends it. A mek that stops hands it over here ([`BoxRuns::hand_over`]);
//! one that crashes can't, and then the run goes on with its log lost so far, which [`Left::lost`] counts. A report is
//! kept before the machine is told it was taken, so no result is lost either way.
//!
//! The log itself is in object storage (`mek_github::logs`), and a store has only its key. Without object storage, or
//! when that doesn't take it, the store has the bytes ([`Kept`]).
//!
//! What looks like a secret is masked before any of it gets here ([`super::BoxApi`]): a store keeps what it is given.
//!
//! Nothing is dropped on a timer (docs/hosting.md): an ended run goes once its time is over, when the next run is added
//! or the next mek takes over. Until then [`BoxRuns::find`] doesn't give it.

use std::collections::BTreeMap;
use std::sync::Mutex;

use mek_core::cache::BoxFut;
use mek_core::clock::lock;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("box runs store: {0}")]
pub struct StoreError(pub String);

/// A developer: who a box token signs in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Developer {
    /// GitHub's login, to show and to ask GitHub with.
    pub login: String,
    /// GitHub's numeric id, which says who it is. `None` with a token from before tokens had it.
    pub id: Option<u64>,
}

/// A run as it starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRun {
    pub run: String,
    /// Its job's id on the machine, which is its booking's.
    pub job: String,
    /// The developer who started it; `None` for the operator.
    pub who: Option<Developer>,
    /// What was asked for, as text only `boxes` reads.
    pub request: String,
    pub started_ms: u64,
}

/// Where a run's log is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kept {
    /// With the run.
    Here(Vec<u8>),
    /// In object storage, under this key.
    At(String),
}

/// A run an earlier mek left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Left {
    pub new: NewRun,
    /// Until when a token without an id may follow it: set by the first [`BoxRuns::take`] that finds it going on, and only
    /// for a developer's run without an id.
    pub without_id_until_ms: Option<u64>,
    /// How many times its log was lost: the developer's command line then reads the log from its start again.
    pub lost: u32,
    /// Its log so far; empty after a loss.
    pub log: Kept,
    /// How masking goes on after a log that was handed over, as text only `boxes` reads.
    pub masking: Option<String>,
    /// The machine's report, when one was taken.
    pub report: Option<String>,
    /// How it ended, when a mek got as far as saying so.
    pub ended: Option<String>,
}

/// How long an ended run is kept whose output is in the store itself, in milliseconds.
pub const HERE_MS: u64 = 60 * 60 * 1000;

/// How long any ended run is kept, in milliseconds: as long as object storage has its log.
pub const KEPT_MS: u64 = 7 * 24 * HERE_MS;

/// How long a run whose developer has no id is still followed once a mek took it over, in milliseconds.
pub const WITHOUT_ID_MS: u64 = 24 * HERE_MS;

/// Whether the time of a run that ended at `ended_ms`, with `here` bytes of output in the store, is over at `now_ms`.
fn over(ended_ms: u64, here: usize, now_ms: u64) -> bool {
    now_ms.saturating_sub(ended_ms) > if here > 0 { HERE_MS } else { KEPT_MS }
}

/// Where box runs are kept.
pub trait BoxRuns: Send + Sync {
    /// Keeps `run`, and drops the ended runs whose time is over at `now_ms`.
    fn add<'a>(&'a self, run: &'a NewRun, now_ms: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// Keeps the report of job `job` with its whole log. The first counts.
    fn reported<'a>(&'a self, job: &'a str, report: &'a str, log: &'a Kept) -> BoxFut<'a, Result<(), StoreError>>;

    /// Keeps how `run` ended; what was asked for is dropped.
    fn ended<'a>(&'a self, run: &'a str, ended: &'a str, log: &'a Kept, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// Keeps the log of `run` so far, and how `masking` goes on after it, for the next mek, unless its report or its end is kept already.
    fn hand_over<'a>(&'a self, run: &'a str, log: &'a Kept, masking: &'a str) -> BoxFut<'a, Result<(), StoreError>>;

    /// Counts a loss of `run`'s log: what [`BoxRuns::take`] gave couldn't be read.
    fn lose<'a>(&'a self, run: &'a str) -> BoxFut<'a, Result<(), StoreError>>;

    /// Every run that hasn't ended, for the mek that takes over, by start; drops the ended ones whose time is over at
    /// `now_ms`. Sets [`Left::without_id_until_ms`] to [`WITHOUT_ID_MS`] from now where it isn't set. A log handed over is given once: a mek that crashes after this leaves none.
    fn take(&self, now_ms: u64) -> BoxFut<'_, Result<Vec<Left>, StoreError>>;

    /// `run`, if it has ended and its time isn't over at `now_ms`.
    fn find<'a>(&'a self, run: &'a str, now_ms: u64) -> BoxFut<'a, Result<Option<Left>, StoreError>>;
}

#[derive(Clone)]
struct Row {
    new: NewRun,
    without_id_until_ms: Option<u64>,
    lost: u32,
    log: Option<Kept>,
    masking: Option<String>,
    report: Option<String>,
    ended: Option<(String, u64)>,
}

impl Row {
    fn open(&self) -> bool {
        self.report.is_none() && self.ended.is_none()
    }

    fn over(&self, now_ms: u64) -> bool {
        let here = if let Some(Kept::Here(log)) = &self.log { log.len() } else { 0 };
        self.ended.as_ref().is_some_and(|(_, at)| over(*at, here, now_ms))
    }

    fn left(&self) -> Left {
        Left {
            new: self.new.clone(),
            without_id_until_ms: self.without_id_until_ms,
            lost: self.lost,
            log: self.log.clone().unwrap_or(Kept::Here(Vec::new())),
            masking: self.masking.clone(),
            report: self.report.clone(),
            ended: self.ended.as_ref().map(|(ended, _)| ended.clone()),
        }
    }
}

/// [`BoxRuns`] in memory, for tests.
#[derive(Default)]
pub struct MemBoxRuns {
    rows: Mutex<BTreeMap<String, Row>>,
}

impl MemBoxRuns {
    /// Every run as it is kept, without taking it.
    #[cfg(test)]
    pub(super) fn all(&self) -> Vec<Left> {
        lock(&self.rows).values().map(Row::left).collect()
    }

    /// Says that `login` started `run`, with a token without an id.
    #[cfg(test)]
    pub(super) fn without_id(&self, run: &str, login: &str) {
        let who = Developer { login: login.to_owned(), id: None };
        lock(&self.rows).get_mut(run).expect("a run").new.who = Some(who);
    }

    /// Changes `run`'s row, if it is kept.
    fn change(&self, run: &str, change: impl FnOnce(&mut Row)) -> BoxFut<'_, Result<(), StoreError>> {
        if let Some(row) = lock(&self.rows).get_mut(run) {
            change(row);
        }
        Box::pin(std::future::ready(Ok(())))
    }
}

impl BoxRuns for MemBoxRuns {
    fn add<'a>(&'a self, run: &'a NewRun, now_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        let mut rows = lock(&self.rows);
        rows.retain(|_, row| !row.over(now_ms));
        rows.insert(
            run.run.clone(),
            Row { new: run.clone(), without_id_until_ms: None, lost: 0, log: None, masking: None, report: None, ended: None },
        );
        Box::pin(std::future::ready(Ok(())))
    }

    fn reported<'a>(&'a self, job: &'a str, report: &'a str, log: &'a Kept) -> BoxFut<'a, Result<(), StoreError>> {
        for row in lock(&self.rows).values_mut().filter(|row| row.new.job == job && row.open()) {
            (row.report, row.log) = (Some(report.to_owned()), Some(log.clone()));
        }
        Box::pin(std::future::ready(Ok(())))
    }

    fn ended<'a>(&'a self, run: &'a str, ended: &'a str, log: &'a Kept, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        self.change(run, |row| {
            (row.ended, row.log) = (Some((ended.to_owned(), at_ms)), Some(log.clone()));
            row.new.request.clear();
        })
    }

    fn hand_over<'a>(&'a self, run: &'a str, log: &'a Kept, masking: &'a str) -> BoxFut<'a, Result<(), StoreError>> {
        self.change(run, |row| {
            if row.open() {
                (row.log, row.masking) = (Some(log.clone()), Some(masking.to_owned()));
            }
        })
    }

    fn lose<'a>(&'a self, run: &'a str) -> BoxFut<'a, Result<(), StoreError>> {
        self.change(run, |row| row.lost = row.lost.saturating_add(1))
    }

    fn take(&self, now_ms: u64) -> BoxFut<'_, Result<Vec<Left>, StoreError>> {
        let mut rows = lock(&self.rows);
        rows.retain(|_, row| !row.over(now_ms));
        let mut left: Vec<Left> = rows
            .values_mut()
            .filter(|row| row.ended.is_none())
            .map(|row| {
                if row.new.who.as_ref().is_some_and(|who| who.id.is_none()) {
                    row.without_id_until_ms.get_or_insert(now_ms.saturating_add(WITHOUT_ID_MS));
                }
                if row.open() && row.log.is_none() {
                    row.lost = row.lost.saturating_add(1);
                }
                let left = row.left();
                if row.open() {
                    (row.log, row.masking) = (None, None);
                }
                left
            })
            .collect();
        drop(rows);
        left.sort_by_key(|left| left.new.started_ms);
        Box::pin(std::future::ready(Ok(left)))
    }

    fn find<'a>(&'a self, run: &'a str, now_ms: u64) -> BoxFut<'a, Result<Option<Left>, StoreError>> {
        let found = lock(&self.rows).get(run).filter(|row| row.ended.is_some() && !row.over(now_ms)).map(Row::left);
        Box::pin(std::future::ready(Ok(found)))
    }
}

/// The [`BoxRuns`] contract, for the e2e suite to run on memory and on Postgres. It expects an empty store.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{BoxRuns, Developer, HERE_MS, KEPT_MS, Kept, Left, NewRun, WITHOUT_ID_MS};

    fn new(run: &str, started_ms: u64) -> NewRun {
        // The operator's, one from before runs had an id, and the others.
        let who = (run != "a").then(|| Developer { login: "olive".into(), id: (!run.starts_with('b')).then_some(2) });
        NewRun { run: run.into(), job: format!("job{run}"), who, request: "{}".into(), started_ms }
    }

    fn here(log: &[u8]) -> Kept {
        Kept::Here(log.to_vec())
    }

    pub async fn run(store: &dyn BoxRuns) {
        assert_eq!(store.take(0).await, Ok(Vec::new()));
        for (run, at) in [("a", 1), ("b", 2), ("c", 3), ("d", 4)] {
            store.add(&new(run, at), 0).await.expect("add");
        }
        // `a` and `d` handed their logs over, `b` was lost in a crash, `c` has a report, which the handover leaves alone.
        let at = |key: &str| Kept::At(key.to_owned());
        store.hand_over("a", &here(b"so far \0\xff"), "how").await.expect("hand over");
        store.hand_over("d", &at("logs/1/d"), "how else").await.expect("hand over");
        store.reported("jobc", "first", &at("logs/1/c")).await.expect("report");
        store.reported("jobc", "second", &here(b"none")).await.expect("report again");
        store.hand_over("c", &here(b""), "").await.expect("hand over");
        store.reported("no such job", "x", &here(b"")).await.expect("nobody's");
        let left = |run: &str, at, lost, log: Kept| Left {
            new: new(run, at),
            without_id_until_ms: (run == "b").then_some(WITHOUT_ID_MS),
            lost,
            log,
            masking: None,
            report: None,
            ended: None,
        };
        let a = Left { masking: Some("how".into()), ..left("a", 1, 0, here(b"so far \0\xff")) };
        let c = Left { report: Some("first".into()), ..left("c", 3, 0, at("logs/1/c")) };
        let d = Left { masking: Some("how else".into()), ..left("d", 4, 0, at("logs/1/d")) };
        assert_eq!(store.take(0).await, Ok(vec![a, left("b", 2, 1, here(b"")), c.clone(), d]));
        // `d`'s couldn't be read.
        store.lose("d").await.expect("lose");
        // This mek crashed: what it had been handed is gone, and the report isn't.
        let (a, b, d) = (left("a", 1, 1, here(b"")), left("b", 2, 2, here(b"")), left("d", 4, 2, here(b"")));
        assert_eq!(store.take(0).await, Ok(vec![a, b, c, d]));

        // An ended run isn't taken over but found, and only until its time is over: an hour with its output in the store.
        assert_eq!(store.find("a", 50).await, Ok(None), "it goes on");
        store.ended("a", "passed", &here(b"log of a"), 50).await.expect("end");
        store.ended("c", "failed", &at("logs/2/c"), 50).await.expect("end");
        store.hand_over("a", &here(b"late"), "").await.expect("hand over");
        let ended = |mut left: Left, how: &str| {
            left.new.request.clear();
            Some(Left { ended: Some(how.into()), ..left })
        };
        let a = ended(left("a", 1, 1, here(b"log of a")), "passed");
        let c = ended(Left { report: Some("first".into()), ..left("c", 3, 0, at("logs/2/c")) }, "failed");
        assert_eq!(store.find("a", 50 + HERE_MS).await, Ok(a));
        assert_eq!(store.find("a", 51 + HERE_MS).await, Ok(None));
        assert_eq!(store.find("c", 50 + KEPT_MS).await, Ok(c.clone()));
        assert_eq!(store.find("c", 51 + KEPT_MS).await, Ok(None));
        assert_eq!(store.find("nobody's", 50).await, Ok(None));

        // The next run drops what is over, and so does a take; neither drops what goes on.
        store.add(&new("e", 5), 51 + HERE_MS).await.expect("add");
        assert_eq!((store.find("a", 50).await, store.find("c", 50).await), (Ok(None), Ok(c)));
        let runs: Vec<String> = store.take(51 + KEPT_MS).await.expect("take").into_iter().map(|left| left.new.run).collect();
        assert_eq!(runs, ["b", "d", "e"]);
        assert_eq!(store.find("c", 50).await, Ok(None));

        // A later take moves no end, and a run that ended before its first take gets none.
        let now = 52 + KEPT_MS;
        store.add(&new("b2", 6), now).await.expect("add");
        store.ended("b2", "passed", &at("logs/2/b2"), now).await.expect("end");
        let b = store.take(now).await.expect("take").into_iter().find(|left| left.new.run == "b").expect("b");
        assert_eq!(b.without_id_until_ms, Some(WITHOUT_ID_MS));
        let b2 = store.find("b2", now).await.expect("find").expect("b2");
        assert_eq!((b2.new.who.and_then(|who| who.id), b2.without_id_until_ms), (None, None));
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        super::conformance::run(&super::MemBoxRuns::default()).await;
    }
}
