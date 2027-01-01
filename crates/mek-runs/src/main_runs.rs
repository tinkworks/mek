//! The runs of main's Actions that mek watches, and the merges each covers (docs/design.md, red main).
//!
//! Before mek runs main's CI itself, it records GitHub's `workflow_run` deliveries for a repository's
//! default branch. A run covers the merges after the previous recorded run's head, through its own head —
//! the newest commit main had when GitHub queued it. Main's runs never cancel, and a waiting (`requested`)
//! run replaces older waiting ones, so a run is the answer for a whole group of merges. This store keeps
//! the boundary (each run's head, and the previous run's head as recorded at that moment); the bisect (#40)
//! and the red-main issue (#41) read it.
//!
//! [`MemMainRuns`] is the store for tests, and [`PgMainRuns`] (feature `postgres`) the real one. Nothing
//! here asks the database until a delivery arrives: the worker touches the store only on a run event.

use crate::{Commit, Error, MAX_NAME, Repository};
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// GitHub's `workflow_run` actions that mek records. The others — `rerequested` and the rest — are
/// ignored by the webhook.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RunStatus {
    Requested,
    InProgress,
    Completed,
}

impl RunStatus {
    pub const ALL: &[RunStatus] = &[RunStatus::Requested, RunStatus::InProgress, RunStatus::Completed];

    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Requested => "requested",
            RunStatus::InProgress => "in_progress",
            RunStatus::Completed => "completed",
        }
    }

    /// The status of the action's name; `None` for an action mek ignores.
    pub fn parse(text: &str) -> Option<RunStatus> {
        RunStatus::ALL.iter().copied().find(|status| status.as_str() == text)
    }

    /// Whether the run is waiting to start: only a waiting run is replaced by a newer one, while a run
    /// already going (`in_progress`) never cancels (`.github/workflows/ci.yml`'s concurrency group).
    pub fn is_waiting(self) -> bool {
        matches!(self, RunStatus::Requested)
    }
}

/// How GitHub's run ended. `None` until it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunConclusion {
    Success,
    Failure,
    Neutral,
    Cancelled,
    Skipped,
    TimedOut,
    ActionRequired,
}

impl RunConclusion {
    pub const ALL: &[RunConclusion] = &[
        RunConclusion::Success,
        RunConclusion::Failure,
        RunConclusion::Neutral,
        RunConclusion::Cancelled,
        RunConclusion::Skipped,
        RunConclusion::TimedOut,
        RunConclusion::ActionRequired,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RunConclusion::Success => "success",
            RunConclusion::Failure => "failure",
            RunConclusion::Neutral => "neutral",
            RunConclusion::Cancelled => "cancelled",
            RunConclusion::Skipped => "skipped",
            RunConclusion::TimedOut => "timed_out",
            RunConclusion::ActionRequired => "action_required",
        }
    }

    /// The conclusion of its name; `None` for one mek doesn't know.
    pub fn parse(text: &str) -> Option<RunConclusion> {
        RunConclusion::ALL.iter().copied().find(|conclusion| conclusion.as_str() == text)
    }
}

/// One run of a repository's default branch, as mek records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MainRun {
    pub repository: Repository,
    /// GitHub's id for the run.
    pub run: u64,
    /// The newest commit the default branch had when GitHub queued the run.
    pub head_sha: Commit,
    pub status: RunStatus,
    /// `None` until the run has completed.
    pub conclusion: Option<RunConclusion>,
    /// GitHub's `run_attempt`.
    pub attempt: i32,
}

impl MainRun {
    fn check(&self) -> Result<(), Error> {
        self.repository.number()?;
        i64::try_from(self.run).map_err(|_| Error::Refused(format!("{} is not a run's number", self.run)))?;
        let name = &self.repository.name;
        if !name.is_empty() && name.len() <= MAX_NAME && !name.contains(char::is_control) && self.attempt >= 1 {
            return Ok(());
        }
        Err(Error::Refused(format!("{name:.200?}, attempt {}, is not a main run", self.attempt)))
    }
}

/// A run's coverage boundary: `(previous, head]`, where `previous` is the head of the run before it,
/// `None` for the first.
pub type Coverage = (Option<Commit>, Commit);

/// Where main's runs and their coverage are. Each call happens whole or not at all; a delivery that
/// comes twice, late or out of order changes nothing more.
pub trait MainRuns: Send + Sync {
    /// Records a run of a repository's default branch. A `requested` run replaces the repository's
    /// waiting run (if that is an older one), so a group of merges collapses to its newest waiting run;
    /// a run already `in_progress` never cancels and is kept, and a completed run is kept. A run's
    /// status only moves `requested` → `in_progress` → `completed`; a replay changes nothing.
    fn record<'a>(&'a self, run: &'a MainRun) -> BoxFut<'a, Result<(), Error>>;

    /// The two shas that bound a run's coverage: `(previous, head]`, where `previous` is the head of
    /// the recorded run before it, as recorded at that moment, and `None` for the first run (it covers
    /// from the default branch's beginning). `None` when no such run is recorded.
    fn coverage(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<Coverage>, Error>>;

    /// A run as recorded; `None` when no such run is recorded.
    fn run(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<MainRun>, Error>>;

    /// The head of the newest run before `run` that passed: where a bisect of a red `run` starts (#40).
    /// `None` when none before it passed.
    fn last_green(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<Commit>, Error>>;
}

/// In-memory [`MainRuns`], for tests: the same rules as Postgres, and nothing left after a restart.
#[derive(Default)]
pub struct MemMainRuns {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// `(repository id, run id)` → row, in the order of repository then run.
    runs: BTreeMap<(u64, u64), Row>,
}

struct Row {
    about: MainRun,
    previous: Option<Commit>,
}

impl Inner {
    fn record(&mut self, run: &MainRun) -> Result<(), Error> {
        run.check()?;
        let (repository, id) = (run.repository.id, run.run);
        let key = (repository, id);
        if let Some(row) = self.runs.get_mut(&key) {
            merge(row, run);
            return Ok(());
        }
        // A run id below one already recorded was superseded before it ran: keep nothing of it.
        if self.runs.range((repository, 0)..=(repository, u64::MAX)).any(|(_, row)| row.about.run > id) {
            return Ok(());
        }
        // A waiting run before this one was superseded by it; a run already going never cancels, and a
        // completed run is kept.
        self.runs.retain(|&(repo, _), row| repo != repository || !row.about.status.is_waiting());
        let previous = self.runs.range((repository, 0)..=(repository, u64::MAX)).next_back().map(|(_, row)| row.about.head_sha.clone());
        self.runs.insert(key, Row { about: run.clone(), previous });
        Ok(())
    }

    fn coverage(&self, repository: u64, id: u64) -> Option<Coverage> {
        self.runs.get(&(repository, id)).map(|row| (row.previous.clone(), row.about.head_sha.clone()))
    }

    fn last_green(&self, repository: u64, id: u64) -> Option<Commit> {
        let before = self.runs.range((repository, 0)..(repository, id)).rev();
        before.map(|(_, row)| &row.about).find(|run| run.conclusion == Some(RunConclusion::Success)).map(|run| run.head_sha.clone())
    }
}

/// A run that is already recorded only moves forward: a conclusion only arrives once per attempt, and an
/// earlier attempt's conclusion, delivered late, never replaces a later attempt's.
fn merge(row: &mut Row, run: &MainRun) {
    row.about.status = row.about.status.max(run.status);
    if let Some(conclusion) = run.conclusion.filter(|_| run.attempt >= row.about.attempt) {
        row.about.conclusion = Some(conclusion);
    }
    row.about.attempt = row.about.attempt.max(run.attempt);
}

fn ready<'a, T: Send + 'a>(value: T) -> BoxFut<'a, T> {
    Box::pin(std::future::ready(value))
}

impl MainRuns for MemMainRuns {
    fn record<'a>(&'a self, run: &'a MainRun) -> BoxFut<'a, Result<(), Error>> {
        ready(lock(&self.inner).record(run))
    }

    fn coverage(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<Coverage>, Error>> {
        ready(Ok(lock(&self.inner).coverage(repository, run)))
    }

    fn run(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<MainRun>, Error>> {
        ready(Ok(lock(&self.inner).runs.get(&(repository, run)).map(|row| row.about.clone())))
    }

    fn last_green(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<Commit>, Error>> {
        ready(Ok(lock(&self.inner).last_green(repository, run)))
    }
}

impl MemMainRuns {
    /// The rows in run order, for the model test.
    #[cfg(test)]
    fn snapshot(&self) -> Vec<(u64, MainRun, Option<Commit>)> {
        lock(&self.inner).runs.values().map(|row| (row.about.run, row.about.clone(), row.previous.clone())).collect()
    }
}

#[cfg(feature = "postgres")]
mod pg {
    use super::{Coverage, MainRun, MainRuns, RunConclusion, RunStatus};
    use crate::{Commit, Error, Repository};
    use mek_core::cache::BoxFut;
    use mek_db::pg::tokio_postgres::Row;
    use mek_db::pg::{Pool, PooledClient};

    /// Postgres [`MainRuns`].
    pub struct PgMainRuns {
        pool: Pool,
    }

    fn err(e: impl std::fmt::Display) -> Error {
        Error::Store(e.to_string())
    }

    fn unknown(what: &str, value: &str) -> Error {
        Error::Store(format!("this mek doesn't know the {what} {value:?}"))
    }

    fn commit(id: &str) -> Result<Commit, Error> {
        Commit::new(id).ok_or_else(|| unknown("commit", id))
    }

    fn status(row: &Row) -> Result<RunStatus, Error> {
        let text: &str = row.get("status");
        RunStatus::parse(text).ok_or_else(|| unknown("status", text))
    }

    fn conclusion(row: &Row) -> Result<Option<RunConclusion>, Error> {
        let Some(text) = row.get::<_, Option<&str>>("conclusion") else { return Ok(None) };
        RunConclusion::parse(text).map(Some).ok_or_else(|| unknown("conclusion", text))
    }

    impl PgMainRuns {
        pub fn new(pool: Pool) -> Self {
            PgMainRuns { pool }
        }

        async fn client(&self) -> Result<PooledClient, Error> {
            mek_db::pg::client(&self.pool).await.map_err(err)
        }

        async fn record_run(&self, run: &MainRun) -> Result<(), Error> {
            run.check()?;
            let mut c = self.client().await?;
            let tx = c.transaction().await.map_err(err)?;
            // One record at a time per repository, so two meks can't keep two queued runs.
            let repository = run.repository.number()?;
            tx.execute("SELECT pg_advisory_xact_lock($1)", &[&repository]).await.map_err(err)?;
            let rows = tx
                .query(
                    "SELECT run, head_sha, status, conclusion, attempt FROM mek_main_run WHERE repository = $1 ORDER BY run",
                    &[&repository],
                )
                .await
                .map_err(err)?;
            let id = i64::try_from(run.run).map_err(err)?;
            if let Some(row) = rows.iter().find(|row| row.get::<_, i64>(0) == id) {
                let current = status(row)?;
                // An earlier attempt's conclusion, delivered late, never replaces a later attempt's.
                let update = "UPDATE mek_main_run SET status = $3, \
                     conclusion = CASE WHEN $5 >= attempt THEN COALESCE($4, conclusion) ELSE conclusion END, \
                     attempt = GREATEST(attempt, $5) WHERE repository = $1 AND run = $2";
                tx.execute(
                    update,
                    &[&repository, &id, &run.status.max(current).as_str(), &run.conclusion.map(RunConclusion::as_str), &run.attempt],
                )
                .await
                .map_err(err)?;
            } else if rows.iter().any(|row| row.get::<_, i64>(0) > id) {
                // Superseded before it ran: keep nothing of it.
            } else {
                // Only the waiting run is superseded; a run already going never cancels, and a completed
                // run is kept.
                let previous = rows
                    .iter()
                    .rev()
                    .find(|row| status(row).is_ok_and(|status| !status.is_waiting()))
                    .map(|row| row.get::<_, &str>("head_sha").to_owned());
                tx.execute("DELETE FROM mek_main_run WHERE repository = $1 AND status = 'requested'", &[&repository]).await.map_err(err)?;
                let (head_sha, status, conclusion, previous) =
                    (run.head_sha.as_str(), run.status.as_str(), run.conclusion.map(RunConclusion::as_str), previous.as_deref());
                let columns = "(repository, name, run, head_sha, status, conclusion, attempt, previous)";
                let params: [&(dyn mek_db::pg::tokio_postgres::types::ToSql + Sync); 8] =
                    [&repository, &run.repository.name, &id, &head_sha, &status, &conclusion, &run.attempt, &previous];
                tx.execute(&format!("INSERT INTO mek_main_run {columns} VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"), &params)
                    .await
                    .map_err(err)?;
            }
            tx.commit().await.map_err(err)
        }

        async fn coverage_run(&self, repository: u64, id: u64) -> Result<Option<Coverage>, Error> {
            let (repository, id) = (i64::try_from(repository).map_err(err)?, i64::try_from(id).map_err(err)?);
            let c = self.client().await?;
            let row = c
                .query_opt("SELECT previous, head_sha FROM mek_main_run WHERE repository = $1 AND run = $2", &[&repository, &id])
                .await
                .map_err(err)?;
            let Some(row) = row else { return Ok(None) };
            let previous = row.get::<_, Option<&str>>("previous").map(commit).transpose()?;
            Ok(Some((previous, commit(row.get("head_sha"))?)))
        }

        async fn read_run(&self, repository: u64, id: u64) -> Result<Option<MainRun>, Error> {
            let (number, run) = (i64::try_from(repository).map_err(err)?, i64::try_from(id).map_err(err)?);
            let c = self.client().await?;
            let row = c
                .query_opt(
                    "SELECT name, head_sha, status, conclusion, attempt FROM mek_main_run WHERE repository = $1 AND run = $2",
                    &[&number, &run],
                )
                .await
                .map_err(err)?;
            let Some(row) = row else { return Ok(None) };
            Ok(Some(MainRun {
                repository: Repository { id: repository, name: row.get("name") },
                run: id,
                head_sha: commit(row.get("head_sha"))?,
                status: status(&row)?,
                conclusion: conclusion(&row)?,
                attempt: row.get("attempt"),
            }))
        }

        async fn last_green_run(&self, repository: u64, id: u64) -> Result<Option<Commit>, Error> {
            let (repository, id) = (i64::try_from(repository).map_err(err)?, i64::try_from(id).map_err(err)?);
            let c = self.client().await?;
            let row = c
                .query_opt(
                    "SELECT head_sha FROM mek_main_run WHERE repository = $1 AND run < $2 AND conclusion = 'success' ORDER BY run DESC LIMIT 1",
                    &[&repository, &id],
                )
                .await
                .map_err(err)?;
            row.map(|row| commit(row.get("head_sha"))).transpose()
        }
    }

    impl MainRuns for PgMainRuns {
        fn record<'a>(&'a self, run: &'a MainRun) -> BoxFut<'a, Result<(), Error>> {
            Box::pin(self.record_run(run))
        }

        fn coverage(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<Coverage>, Error>> {
            Box::pin(self.coverage_run(repository, run))
        }

        fn run(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<MainRun>, Error>> {
            Box::pin(self.read_run(repository, run))
        }

        fn last_green(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<Commit>, Error>> {
            Box::pin(self.last_green_run(repository, run))
        }
    }
}

#[cfg(feature = "postgres")]
pub use pg::PgMainRuns;

#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    //! The [`MainRuns`] contract as a suite any store runs: here on [`MemMainRuns`](super::MemMainRuns),
    //! in the e2e suite on [`PgMainRuns`](super::PgMainRuns) too.

    use super::{MainRun, MainRuns, RunConclusion, RunStatus};
    use crate::{Commit, Repository};
    use std::sync::Arc;

    fn commit(n: u8) -> Commit {
        Commit::new(&format!("{n:02x}").repeat(20)).expect("40 hex digits")
    }

    /// Each name has a number of its own.
    fn repository(name: &str) -> Repository {
        let digest = crate::digest([name]);
        let id = digest.iter().take(7).fold(0, |id, b| id << 8 | u64::from(*b));
        Repository { id, name: name.to_owned() }
    }

    fn run(name: &str, run: u64, head: u8, status: RunStatus) -> MainRun {
        MainRun { repository: repository(name), run, head_sha: commit(head), status, conclusion: None, attempt: 1 }
    }

    fn completed(mut run: MainRun, conclusion: RunConclusion) -> MainRun {
        run.status = RunStatus::Completed;
        run.conclusion = Some(conclusion);
        run
    }

    /// Every check, on one store: each has a repository of its own.
    pub async fn run_all(s: Arc<dyn MainRuns>) {
        tokio::join!(
            a_run_is_recorded_once(&*s),
            a_replayed_delivery_changes_nothing(&*s),
            a_run_covers_the_merges_after_the_run_before(&*s),
            a_superseded_queued_run_is_replaced_by_its_newer_one(&*s),
            an_in_progress_run_is_not_replaced_by_a_newer_requested_one(&*s),
            a_run_with_no_earlier_one_covers_from_the_beginning(&*s),
            a_run_only_moves_forward(&*s),
            a_run_reads_back_as_recorded(&*s),
            a_red_run_starts_from_the_last_green_run_before_it(&*s),
            a_late_earlier_attempt_never_replaces_a_later_conclusion(&*s),
        );
    }

    /// A rerun's attempt 2 passed; attempt 1's failure, delivered after it, changes nothing.
    pub async fn a_late_earlier_attempt_never_replaces_a_later_conclusion(s: &dyn MainRuns) {
        let first = completed(run("main_runs/attempts", 3, 1, RunStatus::Requested), RunConclusion::Failure);
        let second = MainRun { attempt: 2, ..completed(first.clone(), RunConclusion::Success) };
        s.record(&second).await.expect("record");
        s.record(&first).await.expect("record");
        assert_eq!(s.run(first.repository.id, 3).await, Ok(Some(second.clone())));
        let later = MainRun { attempt: 3, ..completed(first.clone(), RunConclusion::Failure) };
        s.record(&later).await.expect("record");
        assert_eq!(s.run(first.repository.id, 3).await, Ok(Some(later)), "a later attempt's conclusion replaces it");
    }

    pub async fn a_run_reads_back_as_recorded(s: &dyn MainRuns) {
        let requested = run("main_runs/read", 2, 4, RunStatus::Requested);
        assert_eq!(s.run(requested.repository.id, 2).await, Ok(None));
        s.record(&requested).await.expect("record");
        assert_eq!(s.run(requested.repository.id, 2).await, Ok(Some(requested.clone())));
        let done = MainRun { attempt: 2, ..completed(requested.clone(), RunConclusion::Failure) };
        s.record(&done).await.expect("record");
        assert_eq!(s.run(requested.repository.id, 2).await, Ok(Some(done)));
    }

    /// The newest run before the red one that passed, skipping red runs between them and ignoring runs
    /// after it.
    pub async fn a_red_run_starts_from_the_last_green_run_before_it(s: &dyn MainRuns) {
        let name = "main_runs/last_green";
        for (id, head, conclusion) in [
            (1, 1, RunConclusion::Success),
            (2, 2, RunConclusion::Success),
            (3, 3, RunConclusion::Failure),
            (4, 4, RunConclusion::Cancelled),
            (5, 5, RunConclusion::Failure),
            (6, 6, RunConclusion::Success),
        ] {
            let requested = run(name, id, head, RunStatus::Requested);
            s.record(&requested).await.expect("record");
            s.record(&completed(requested, conclusion)).await.expect("record");
        }
        let repository = repository(name).id;
        assert_eq!(s.last_green(repository, 5).await, Ok(Some(commit(2))));
        assert_eq!(s.last_green(repository, 3).await, Ok(Some(commit(2))));
        assert_eq!(s.last_green(repository, 2).await, Ok(Some(commit(1))));
        assert_eq!(s.last_green(repository, 1).await, Ok(None), "none before the first");
        assert_eq!(s.last_green(repository, 9).await, Ok(Some(commit(6))));
    }

    pub async fn a_run_is_recorded_once(s: &dyn MainRuns) {
        let requested = run("main_runs/once", 7, 1, RunStatus::Requested);
        s.record(&requested).await.expect("record");
        assert_eq!(s.coverage(requested.repository.id, 7).await, Ok(Some((None, commit(1)))));
        s.record(&completed(requested.clone(), RunConclusion::Success)).await.expect("record");
        assert_eq!(s.coverage(requested.repository.id, 7).await, Ok(Some((None, commit(1)))));
        assert_eq!(s.coverage(requested.repository.id, 8).await, Ok(None), "no such run");
    }

    pub async fn a_replayed_delivery_changes_nothing(s: &dyn MainRuns) {
        let requested = run("main_runs/replay", 3, 1, RunStatus::Requested);
        let done = completed(requested.clone(), RunConclusion::Failure);
        for step in [&requested, &requested, &done, &done] {
            s.record(step).await.expect("record");
        }
        assert_eq!(s.coverage(requested.repository.id, 3).await, Ok(Some((None, commit(1)))));
    }

    pub async fn a_run_covers_the_merges_after_the_run_before(s: &dyn MainRuns) {
        let first = run("main_runs/boundary", 1, 1, RunStatus::Requested);
        let second = run("main_runs/boundary", 2, 2, RunStatus::Requested);
        s.record(&first).await.expect("record");
        s.record(&completed(first.clone(), RunConclusion::Success)).await.expect("record");
        s.record(&second).await.expect("record");
        s.record(&completed(second.clone(), RunConclusion::Success)).await.expect("record");
        // R2 after R1 covers (R1.head, R2.head].
        assert_eq!(s.coverage(second.repository.id, 1).await, Ok(Some((None, commit(1)))));
        assert_eq!(s.coverage(second.repository.id, 2).await, Ok(Some((Some(commit(1)), commit(2)))));
    }

    pub async fn a_superseded_queued_run_is_replaced_by_its_newer_one(s: &dyn MainRuns) {
        let older = run("main_runs/superseded", 1, 1, RunStatus::Requested);
        let newer = run("main_runs/superseded", 2, 2, RunStatus::Requested);
        s.record(&older).await.expect("record");
        s.record(&newer).await.expect("record");
        // The older queued run is gone, not kept: the group is the newest `requested` head.
        assert_eq!(s.coverage(older.repository.id, 1).await, Ok(None));
        assert_eq!(s.coverage(older.repository.id, 2).await, Ok(Some((None, commit(2)))));
    }

    /// A run already going (`in_progress`) never cancels: a newer waiting run does not replace it, its
    /// coverage stays, and only the older waiting run (if any) is replaced.
    pub async fn an_in_progress_run_is_not_replaced_by_a_newer_requested_one(s: &dyn MainRuns) {
        let going = run("main_runs/running", 1, 1, RunStatus::InProgress);
        let waiting = run("main_runs/running", 2, 2, RunStatus::Requested);
        s.record(&going).await.expect("record");
        s.record(&waiting).await.expect("record");
        assert_eq!(s.coverage(going.repository.id, 1).await, Ok(Some((None, commit(1)))), "the run going is kept");
        assert_eq!(s.coverage(going.repository.id, 2).await, Ok(Some((Some(commit(1)), commit(2)))));

        let third = run("main_runs/running", 3, 3, RunStatus::Requested);
        s.record(&third).await.expect("record");
        assert_eq!(s.coverage(going.repository.id, 2).await, Ok(None), "the waiting run is replaced");
        assert_eq!(s.coverage(going.repository.id, 1).await, Ok(Some((None, commit(1)))), "the run going is still kept");
        assert_eq!(s.coverage(going.repository.id, 3).await, Ok(Some((Some(commit(1)), commit(3)))));
    }

    pub async fn a_run_with_no_earlier_one_covers_from_the_beginning(s: &dyn MainRuns) {
        let first = run("main_runs/beginning", 5, 3, RunStatus::Requested);
        s.record(&first).await.expect("record");
        s.record(&completed(first.clone(), RunConclusion::Success)).await.expect("record");
        assert_eq!(s.coverage(first.repository.id, 5).await, Ok(Some((None, commit(3)))));
    }

    pub async fn a_run_only_moves_forward(s: &dyn MainRuns) {
        let requested = run("main_runs/forward", 4, 1, RunStatus::Requested);
        s.record(&requested).await.expect("record");
        s.record(&completed(requested.clone(), RunConclusion::Success)).await.expect("record");
        // A replayed `requested` after `completed` doesn't take the run back: the next run's boundary
        // still points at its head, which it wouldn't if the run were queued again.
        s.record(&requested).await.expect("record");
        let next = run("main_runs/forward", 6, 2, RunStatus::Requested);
        s.record(&next).await.expect("record");
        assert_eq!(s.coverage(next.repository.id, 6).await, Ok(Some((Some(commit(1)), commit(2)))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tear_pbt::prelude::*;
    use tear_pbt::property;

    #[test]
    fn names_have_one_spelling() {
        for status in RunStatus::ALL {
            assert_eq!(RunStatus::parse(status.as_str()), Some(*status));
        }
        for conclusion in RunConclusion::ALL {
            assert_eq!(RunConclusion::parse(conclusion.as_str()), Some(*conclusion));
        }
        for bad in ["", "Requested", "completed ", "rerequested"] {
            assert_eq!(RunStatus::parse(bad), None, "{bad}");
        }
        for bad in ["", "passed", "success ", "in_progress"] {
            assert_eq!(RunConclusion::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn what_a_store_cant_keep_is_refused() {
        let store = MemMainRuns::default();
        let good = MainRun {
            repository: Repository { id: 1, name: "a/b".to_owned() },
            run: 1,
            head_sha: Commit::new(&"a".repeat(40)).expect("a commit"),
            status: RunStatus::Requested,
            conclusion: None,
            attempt: 1,
        };
        assert!(lock(&store.inner).record(&good).is_ok());
        for bad in [
            MainRun { run: u64::MAX, ..good.clone() },
            MainRun { attempt: 0, ..good.clone() },
            MainRun { repository: Repository { id: u64::MAX, ..good.repository.clone() }, ..good.clone() },
            MainRun { repository: Repository { name: String::new(), ..good.repository.clone() }, ..good.clone() },
        ] {
            assert!(lock(&store.inner).record(&bad).is_err(), "{bad:?}");
        }
    }

    /// Model (tear-pbt): whatever the order of the deliveries, the store matches a reference that
    /// replaces waiting runs with the newest, keeps a run already going, and moves each run only forward.
    mod model {
        use super::*;
        use mek_core::clock::lock;

        #[derive(Clone, Debug, PartialEq, Eq)]
        struct Reference {
            run: u64,
            head: Commit,
            status: RunStatus,
            conclusion: Option<RunConclusion>,
            attempt: i32,
            previous: Option<Commit>,
        }

        fn apply(state: &mut Vec<Reference>, run: &MainRun) {
            if let Some(row) = state.iter_mut().find(|row| row.run == run.run) {
                row.status = row.status.max(run.status);
                if let Some(conclusion) = run.conclusion.filter(|_| run.attempt >= row.attempt) {
                    row.conclusion = Some(conclusion);
                }
                row.attempt = row.attempt.max(run.attempt);
                return;
            }
            if state.iter().any(|row| row.run > run.run) {
                return;
            }
            state.retain(|row| !row.status.is_waiting());
            let previous = state.iter().max_by_key(|row| row.run).map(|row| row.head.clone());
            state.push(Reference {
                run: run.run,
                head: run.head_sha.clone(),
                status: run.status,
                conclusion: run.conclusion,
                attempt: run.attempt,
                previous,
            });
            state.sort_by_key(|row| row.run);
        }

        #[test]
        fn the_store_matches_the_reference_model() {
            let repository = Repository { id: 7, name: "main_runs/model".to_owned() };
            let step = gens::tuple((gens::u64_range(0..=4), gens::u64_range(0..=2), gens::u64_range(0..=6), gens::u64_range(1..=2)));
            property(gens::vec(step, 0..=160), move |_cx, steps: Vec<(u64, u64, u64, u64)>| {
                let store = MemMainRuns::default();
                let mut model: Vec<Reference> = Vec::new();
                for (run, status, conclusion, attempt) in steps {
                    let status = RunStatus::ALL[usize::try_from(status).expect("0..=2")];
                    let conclusion =
                        (status == RunStatus::Completed).then(|| RunConclusion::ALL[usize::try_from(conclusion).expect("0..=6")]);
                    let attempt = i32::try_from(attempt).expect("1..=2");
                    let about = MainRun {
                        repository: repository.clone(),
                        run,
                        head_sha: Commit::new(&format!("{run:040x}")).expect("a commit"),
                        status,
                        conclusion,
                        attempt,
                    };
                    lock(&store.inner).record(&about).expect("record");
                    apply(&mut model, &about);
                    let expected: Vec<(u64, MainRun, Option<Commit>)> = model
                        .iter()
                        .map(|row| {
                            let about = MainRun {
                                repository: repository.clone(),
                                run: row.run,
                                head_sha: row.head.clone(),
                                status: row.status,
                                conclusion: row.conclusion,
                                attempt: row.attempt,
                            };
                            (row.run, about, row.previous.clone())
                        })
                        .collect();
                    prop_assert_eq!(store.snapshot(), expected);
                    for (run, _, previous) in &expected {
                        let head = Commit::new(&format!("{run:040x}")).expect("a commit");
                        prop_assert_eq!(lock(&store.inner).coverage(repository.id, *run), Some((previous.clone(), head)));
                    }
                    for run in 0..=5 {
                        let green = model.iter().rev().find(|row| row.run < run && row.conclusion == Some(RunConclusion::Success));
                        prop_assert_eq!(lock(&store.inner).last_green(repository.id, run), green.map(|row| row.head.clone()));
                    }
                }
            })
            .check();
        }
    }
}
