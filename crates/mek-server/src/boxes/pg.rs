//! Postgres [`BoxRuns`], over `mek-db`'s pool (migrations `000039_box_runs`, `000042_log_keys` and `000046_box_run_who_id`).

use super::runs::{BoxRuns, Developer, HERE_MS, KEPT_MS, Kept, Left, NewRun, StoreError, WITHOUT_ID_MS};
use mek_core::cache::BoxFut;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::Row;
use mek_db::pg::tokio_postgres::types::ToSql;

pub struct PgBoxRuns {
    pool: Pool,
}

fn store(e: impl std::fmt::Display) -> StoreError {
    StoreError(e.to_string())
}

/// The ended runs whose time is over (`runs::over`), by [`over`]'s two moments.
const OVER: &str = "(ended_ms < $1 OR (ended_ms < $2 AND octet_length(log) > 0))";

const COLUMNS: &str =
    "run, job, who, who_id, without_id_until_ms, request, started_ms, lost, log, masking, log_key, log_masking, report, ended";

/// A run that ended before the first is over at `now_ms`, and one with its output here that ended before the second.
fn over(now_ms: u64) -> Result<(i64, i64), StoreError> {
    let before = |life: u64| i64::try_from(now_ms.saturating_sub(life)).map_err(store);
    Ok((before(KEPT_MS)?, before(HERE_MS)?))
}

/// `log` for the columns `log` and `log_key`.
fn columns(log: &Kept) -> (Option<&[u8]>, Option<&str>) {
    match log {
        Kept::Here(log) => (Some(log), None),
        Kept::At(key) => (None, Some(key)),
    }
}

fn left(row: &Row) -> Result<Left, StoreError> {
    // Bytes win over a key: the version before, which writes no key, had the run after the key was written.
    let (log, masking) = match (row.get::<_, Option<Vec<u8>>>("log"), row.get::<_, Option<String>>("log_key")) {
        (Some(log), _) => (Kept::Here(log), row.get("masking")),
        (None, Some(key)) => (Kept::At(key), row.get("log_masking")),
        (None, None) => (Kept::Here(Vec::new()), None),
    };
    let id = row.get::<_, Option<i64>>("who_id").map(u64::try_from).transpose().map_err(store)?;
    Ok(Left {
        new: NewRun {
            run: row.get("run"),
            job: row.get("job"),
            who: row.get::<_, Option<String>>("who").map(|login| Developer { login, id }),
            request: row.get("request"),
            started_ms: u64::try_from(row.get::<_, i64>("started_ms")).map_err(store)?,
        },
        without_id_until_ms: row.get::<_, Option<i64>>("without_id_until_ms").map(u64::try_from).transpose().map_err(store)?,
        lost: u32::try_from(row.get::<_, i32>("lost")).map_err(store)?,
        log,
        masking,
        report: row.get("report"),
        ended: row.get("ended"),
    })
}

impl PgBoxRuns {
    pub fn new(pool: Pool) -> Self {
        PgBoxRuns { pool }
    }

    async fn write(&self, statement: &str, params: &[&(dyn ToSql + Sync)]) -> Result<(), StoreError> {
        let client = self.pool.get().await.map_err(store)?;
        client.execute(statement, params).await.map_err(store).map(drop)
    }
}

impl BoxRuns for PgBoxRuns {
    fn add<'a>(&'a self, run: &'a NewRun, now_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let (started, (any, here)) = (i64::try_from(run.started_ms).map_err(store)?, over(now_ms)?);
            self.write(&format!("DELETE FROM mek_box_run WHERE {OVER}"), &[&any, &here]).await?;
            let insert = "INSERT INTO mek_box_run (run, job, who, who_id, request, started_ms) VALUES ($1, $2, $3, $4, $5, $6)";
            let login = run.who.as_ref().map(|who| &who.login);
            let id = run.who.as_ref().and_then(|who| who.id).map(i64::try_from).transpose().map_err(store)?;
            self.write(insert, &[&run.run, &run.job, &login, &id, &run.request, &started]).await
        })
    }

    fn reported<'a>(&'a self, job: &'a str, report: &'a str, log: &'a Kept) -> BoxFut<'a, Result<(), StoreError>> {
        let update = "UPDATE mek_box_run SET report = $2, log = $3, log_key = $4 WHERE job = $1 AND report IS NULL AND ended IS NULL";
        Box::pin(async move {
            let (log, key) = columns(log);
            self.write(update, &[&job, &report, &log, &key]).await
        })
    }

    fn ended<'a>(&'a self, run: &'a str, ended: &'a str, log: &'a Kept, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        let update = "UPDATE mek_box_run SET ended = $2, log = $3, log_key = $4, ended_ms = $5, request = '' WHERE run = $1";
        Box::pin(async move {
            let ((log, key), at) = (columns(log), i64::try_from(at_ms).map_err(store)?);
            self.write(update, &[&run, &ended, &log, &key, &at]).await
        })
    }

    fn hand_over<'a>(&'a self, run: &'a str, log: &'a Kept, masking: &'a str) -> BoxFut<'a, Result<(), StoreError>> {
        let update = "UPDATE mek_box_run SET log = $2, log_key = $3, masking = $4, log_masking = $5, log_lost = lost
                      WHERE run = $1 AND report IS NULL AND ended IS NULL";
        Box::pin(async move {
            let (log, key) = columns(log);
            let (here, there) = if key.is_some() { (None, Some(masking)) } else { (Some(masking), None) };
            self.write(update, &[&run, &log, &key, &here, &there]).await
        })
    }

    fn lose<'a>(&'a self, run: &'a str) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move { self.write("UPDATE mek_box_run SET lost = lost + 1 WHERE run = $1", &[&run]).await })
    }

    fn take(&self, now_ms: u64) -> BoxFut<'_, Result<Vec<Left>, StoreError>> {
        Box::pin(async move {
            let (any, here) = over(now_ms)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            tx.execute(&format!("DELETE FROM mek_box_run WHERE {OVER}"), &[&any, &here]).await.map_err(store)?;
            // A key from before the last loss is of an older log: the version before had the run in between.
            let lost = "UPDATE mek_box_run SET lost = lost + 1, log_key = NULL, log_masking = NULL
                        WHERE report IS NULL AND ended IS NULL AND log IS NULL AND (log_key IS NULL OR log_lost IS DISTINCT FROM lost)";
            tx.execute(lost, &[]).await.map_err(store)?;
            let until = i64::try_from(now_ms.saturating_add(WITHOUT_ID_MS)).map_err(store)?;
            let without_id = "UPDATE mek_box_run SET without_id_until_ms = $1
                              WHERE ended IS NULL AND who IS NOT NULL AND who_id IS NULL AND without_id_until_ms IS NULL";
            tx.execute(without_id, &[&until]).await.map_err(store)?;
            let read = format!("SELECT {COLUMNS} FROM mek_box_run WHERE ended IS NULL ORDER BY started_ms, run");
            let rows = tx.query(&read, &[]).await.map_err(store)?;
            let taken = "UPDATE mek_box_run SET log = NULL, masking = NULL, log_key = NULL, log_masking = NULL
                         WHERE report IS NULL AND ended IS NULL AND (log IS NOT NULL OR log_key IS NOT NULL)";
            tx.execute(taken, &[]).await.map_err(store)?;
            tx.commit().await.map_err(store)?;
            rows.iter().map(left).collect()
        })
    }

    fn find<'a>(&'a self, run: &'a str, now_ms: u64) -> BoxFut<'a, Result<Option<Left>, StoreError>> {
        Box::pin(async move {
            let (any, here) = over(now_ms)?;
            let find = format!("SELECT {COLUMNS} FROM mek_box_run WHERE run = $3 AND ended IS NOT NULL AND {OVER} IS NOT TRUE");
            let row = self.pool.get().await.map_err(store)?.query_opt(&find, &[&any, &here, &run]).await.map_err(store)?;
            row.as_ref().map(left).transpose()
        })
    }
}
