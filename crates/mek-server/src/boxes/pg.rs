//! Postgres [`BoxRuns`], over `mek-db`'s pool (migration `000039_box_runs`).

use super::runs::{BoxRuns, Left, NewRun, StoreError, fitting};
use mek_core::cache::BoxFut;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::types::ToSql;

pub struct PgBoxRuns {
    pool: Pool,
}

fn store(e: impl std::fmt::Display) -> StoreError {
    StoreError(e.to_string())
}

const FORGET: &str = "DELETE FROM mek_box_run WHERE ended_ms < $1";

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
    fn add<'a>(&'a self, run: &'a NewRun, forget_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let (started, forget) = (i64::try_from(run.started_ms).map_err(store)?, i64::try_from(forget_ms).map_err(store)?);
            self.write(FORGET, &[&forget]).await?;
            let insert = "INSERT INTO mek_box_run (run, job, who, request, started_ms) VALUES ($1, $2, $3, $4, $5)";
            self.write(insert, &[&run.run, &run.job, &run.who, &run.request, &started]).await
        })
    }

    fn reported<'a>(&'a self, job: &'a str, report: &'a str, log: &'a [u8]) -> BoxFut<'a, Result<(), StoreError>> {
        let update = "UPDATE mek_box_run SET report = $2, log = $3 WHERE job = $1 AND report IS NULL AND ended IS NULL";
        Box::pin(async move { self.write(update, &[&job, &report, &log]).await })
    }

    fn ended<'a>(&'a self, run: &'a str, ended: &'a str, log: &'a [u8], at_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        let update = "UPDATE mek_box_run SET ended = $2, log = $3, ended_ms = $4, request = '' WHERE run = $1";
        Box::pin(async move {
            let at = i64::try_from(at_ms).map_err(store)?;
            self.write(update, &[&run, &ended, &log, &at]).await
        })
    }

    fn hand_over<'a>(&'a self, run: &'a str, log: &'a [u8], masking: &'a str) -> BoxFut<'a, Result<(), StoreError>> {
        let update = "UPDATE mek_box_run SET log = $2, masking = $3 WHERE run = $1 AND report IS NULL AND ended IS NULL";
        Box::pin(async move { self.write(update, &[&run, &log, &masking]).await })
    }

    fn take(&self, forget_ms: u64, ended_bytes: usize) -> BoxFut<'_, Result<Vec<Left>, StoreError>> {
        Box::pin(async move {
            let forget = i64::try_from(forget_ms).map_err(store)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            tx.execute(FORGET, &[&forget]).await.map_err(store)?;
            let lost = "UPDATE mek_box_run SET lost = lost + 1 WHERE report IS NULL AND ended IS NULL AND log IS NULL";
            tx.execute(lost, &[]).await.map_err(store)?;
            let sizes = "SELECT run, ended_ms, COALESCE(octet_length(log), 0) AS bytes FROM mek_box_run";
            let sizes = tx.query(sizes, &[]).await.map_err(store)?;
            let sizes: Result<Vec<_>, StoreError> = sizes
                .iter()
                .map(|row| {
                    let ended = row.get::<_, Option<i64>>("ended_ms").map(u64::try_from).transpose().map_err(store)?;
                    Ok((row.get("run"), ended, usize::try_from(row.get::<_, i32>("bytes")).map_err(store)?))
                })
                .collect();
            let runs = fitting(sizes?, ended_bytes);
            let read = "SELECT run, job, who, request, started_ms, lost, log, masking, report, ended FROM mek_box_run \
                        WHERE run = ANY($1) ORDER BY started_ms, run";
            let rows = tx.query(read, &[&runs]).await.map_err(store)?;
            let taken = "UPDATE mek_box_run SET log = NULL, masking = NULL WHERE report IS NULL AND ended IS NULL AND log IS NOT NULL";
            tx.execute(taken, &[]).await.map_err(store)?;
            tx.commit().await.map_err(store)?;
            rows.iter()
                .map(|row| {
                    Ok(Left {
                        new: NewRun {
                            run: row.get("run"),
                            job: row.get("job"),
                            who: row.get("who"),
                            request: row.get("request"),
                            started_ms: u64::try_from(row.get::<_, i64>("started_ms")).map_err(store)?,
                        },
                        lost: u32::try_from(row.get::<_, i32>("lost")).map_err(store)?,
                        log: row.get::<_, Option<Vec<u8>>>("log").unwrap_or_default(),
                        masking: row.get("masking"),
                        report: row.get("report"),
                        ended: row.get("ended"),
                    })
                })
                .collect()
        })
    }
}
