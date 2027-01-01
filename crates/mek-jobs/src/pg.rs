//! Postgres [`Store`]: claims with `FOR UPDATE SKIP LOCKED`, and supports enqueueing inside the
//! caller's transaction.
//!
//! A job added through this store wakes this process's runner in memory. Jobs from other processes
//! arrive by `LISTEN/NOTIFY` (delivered only on commit), but only while the runner has work: it
//! calls [`Store::listen`] when it gets some and [`Store::unlisten`] when it is done, so an idle
//! process holds no connection and Neon can suspend (docs/hosting.md).

use crate::{Counts, JobError, JobId, NEVER, NewJob, RawJob, Store};
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use mek_db::pg::tokio_postgres::{AsyncMessage, GenericClient};
use mek_db::pg::{Pool, PooledClient};
use std::sync::Mutex;
use std::time::Duration;

const CHANNEL: &str = "mek_job";

/// How long [`Store::listen`] spends connecting and subscribing before it gives up, so a database
/// that doesn't answer can't hold the runner (shutdown included) for the operating system's much
/// longer connect timeout. Well under Fly's 30 s kill timeout. A failed listen is logged, and the
/// runner tries again at its next busy spell.
pub const LISTEN_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The `LISTEN` connection: the client, and the task that reads its notifications.
struct Listener {
    client: mek_db::pg::tokio_postgres::Client,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct PgStore {
    pool: Pool,
    listen_url: Option<String>,
    wake: tokio::sync::watch::Sender<u64>,
    listener: Mutex<Option<Listener>>,
    /// Serializes [`Store::listen`], so two callers don't open two connections.
    connecting: tokio::sync::Mutex<()>,
}

fn err(e: impl std::fmt::Display) -> JobError {
    JobError::Store(e.to_string())
}

const INSERT: &str = "INSERT INTO mek_job (kind, queue, args, priority, max_attempts, scheduled_at, unique_key, unique_keep)
     VALUES ($1, $2, $3, $4, $5, coalesce($6, now()), $7, $8)
     ON CONFLICT (unique_key) WHERE unique_key IS NOT NULL DO NOTHING
     RETURNING id";

impl PgStore {
    /// A store on `pool`. With `listen_url` (a direct URL: a transaction pooler breaks `LISTEN`),
    /// [`Store::listen`] opens a connection there that hears other processes' jobs. Nothing
    /// connects here.
    pub fn new(pool: Pool, listen_url: Option<&str>) -> Self {
        PgStore {
            pool,
            listen_url: listen_url.map(str::to_owned),
            wake: tokio::sync::watch::channel(0).0,
            listener: Mutex::new(None),
            connecting: tokio::sync::Mutex::new(()),
        }
    }

    async fn client(&self) -> Result<PooledClient, JobError> {
        mek_db::pg::client(&self.pool).await.map_err(err)
    }

    /// Whether the `LISTEN` connection is open.
    pub fn is_listening(&self) -> bool {
        lock(&self.listener).as_ref().is_some_and(|l| !l.task.is_finished())
    }

    /// Enqueues inside an open transaction: the job exists, and other processes' runners hear of
    /// it, only if the transaction commits. This process's runner doesn't: after the commit, call
    /// [`Store::wake`] on the store it runs on.
    ///
    /// ```ignore
    /// let tx = client.transaction().await?;
    /// PgStore::insert_in(&tx, &job).await?;
    /// tx.commit().await?;
    /// store.wake();
    /// ```
    pub async fn insert_in(tx: &impl GenericClient, job: &NewJob) -> Result<Option<JobId>, JobError> {
        let row = tx
            .query_opt(
                INSERT,
                &[&job.kind, &job.queue, &job.args, &job.priority, &job.max_attempts, &job.scheduled_at, &job.unique_key, &job.keep_unique],
            )
            .await
            .map_err(err)?;
        if row.is_some() {
            tx.execute("SELECT pg_notify($1, $2)", &[&CHANNEL, &job.queue]).await.map_err(err)?;
        }
        Ok(row.map(|r| r.get(0)))
    }
}

/// Seconds as a `Duration`; a negative wait (already due) is zero.
fn wait(secs: Option<f64>) -> Option<Duration> {
    secs.map(|s| Duration::try_from_secs_f64(s.max(0.0)).unwrap_or(NEVER))
}

/// Seconds for `make_interval`, clamped to [`NEVER`]: `Duration::MAX` is out of an interval's range.
fn secs(d: Duration) -> f64 {
    d.min(NEVER).as_secs_f64()
}

impl Store for PgStore {
    fn insert(&self, job: NewJob) -> BoxFut<'_, Result<Option<JobId>, JobError>> {
        Box::pin(async move {
            let c = self.client().await?;
            // Outside a transaction: committed when it returns.
            let id = PgStore::insert_in(&**c, &job).await?;
            if id.is_some() {
                self.wake();
            }
            Ok(id)
        })
    }

    fn fetch<'a>(&'a self, queue: &'a str, limit: u32, worker: &'a str) -> BoxFut<'a, Result<Vec<RawJob>, JobError>> {
        Box::pin(async move {
            let c = self.client().await?;
            let rows = c
                .query(
                    "WITH next AS (
                         SELECT id FROM mek_job
                         WHERE state = 'available' AND queue = $1 AND scheduled_at <= now()
                         ORDER BY priority, scheduled_at, id
                         LIMIT $2
                         FOR UPDATE SKIP LOCKED
                     )
                     UPDATE mek_job j
                     SET state = 'running', attempt = j.attempt + 1, attempted_at = now(), attempted_by = $3
                     FROM next WHERE j.id = next.id
                     RETURNING j.id, j.kind, j.queue, j.args, j.attempt, j.max_attempts, j.unique_keep,
                         extract(epoch FROM now() - j.scheduled_at)::float8",
                    &[&queue, &i64::from(limit), &worker],
                )
                .await
                .map_err(err)?;
            Ok(rows
                .iter()
                .map(|r| RawJob {
                    id: r.get(0),
                    kind: r.get(1),
                    queue: r.get(2),
                    args: r.get(3),
                    attempt: r.get(4),
                    max_attempts: r.get(5),
                    keep_unique: r.get(6),
                    waited: wait(Some(r.get(7))).unwrap_or_default(),
                })
                .collect())
        })
    }

    fn complete(&self, job: &RawJob) -> BoxFut<'_, Result<(), JobError>> {
        let id = job.id;
        Box::pin(async move {
            let c = self.client().await?;
            // Args-only keys are released on finish; period keys stay so the window still dedups.
            c.execute(
                "UPDATE mek_job SET state = 'completed', finalized_at = now(),
                     unique_key = CASE WHEN unique_keep THEN unique_key END
                 WHERE id = $1 AND state = 'running'",
                &[&id],
            )
            .await
            .map_err(err)?;
            Ok(())
        })
    }

    fn fail<'a>(&'a self, job: &'a RawJob, error: &'a str, retry_in: Duration) -> BoxFut<'a, Result<(), JobError>> {
        Box::pin(async move {
            let c = self.client().await?;
            c.execute(
                "UPDATE mek_job SET
                     errors = errors || jsonb_build_object('attempt', attempt, 'at', now(), 'error', $2::text),
                     state = CASE WHEN attempt >= max_attempts THEN 'discarded' ELSE 'available' END,
                     scheduled_at = CASE WHEN attempt >= max_attempts THEN scheduled_at
                                         ELSE now() + make_interval(secs => $3) END,
                     finalized_at = CASE WHEN attempt >= max_attempts THEN now() END,
                     unique_key = CASE WHEN attempt >= max_attempts AND NOT unique_keep THEN NULL
                                       ELSE unique_key END
                 WHERE id = $1 AND state = 'running'",
                &[&job.id, &error, &secs(retry_in)],
            )
            .await
            .map_err(err)?;
            Ok(())
        })
    }

    fn snooze(&self, job: &RawJob, delay: Duration) -> BoxFut<'_, Result<(), JobError>> {
        let id = job.id;
        Box::pin(async move {
            let c = self.client().await?;
            c.execute(
                "UPDATE mek_job SET state = 'available', attempt = attempt - 1, scheduled_at = now() + make_interval(secs => $2)
                 WHERE id = $1 AND state = 'running'",
                &[&id, &secs(delay)],
            )
            .await
            .map_err(err)?;
            Ok(())
        })
    }

    fn release_worker<'a>(&'a self, worker: &'a str) -> BoxFut<'a, Result<u64, JobError>> {
        Box::pin(async move {
            let c = self.client().await?;
            // `attempted_by` is one worker id, and `fetch` raised `attempt` by one: undo that.
            c.execute(
                "UPDATE mek_job SET state = 'available', attempt = greatest(attempt - 1, 0), scheduled_at = now()
                 WHERE attempted_by = $1 AND state = 'running'",
                &[&worker],
            )
            .await
            .map_err(err)
        })
    }

    fn rescue(&self, older_than: Duration) -> BoxFut<'_, Result<u64, JobError>> {
        Box::pin(async move {
            let c = self.client().await?;
            c.execute(
                "UPDATE mek_job SET
                     errors = CASE WHEN attempt >= max_attempts
                                   THEN errors || jsonb_build_object('attempt', attempt, 'at', now(),
                                                                     'error', 'rescued: its worker stopped on the last attempt')
                                   ELSE errors END,
                     state = CASE WHEN attempt >= max_attempts THEN 'discarded' ELSE 'available' END,
                     scheduled_at = CASE WHEN attempt >= max_attempts THEN scheduled_at ELSE now() END,
                     finalized_at = CASE WHEN attempt >= max_attempts THEN now() END,
                     unique_key = CASE WHEN attempt >= max_attempts AND NOT unique_keep THEN NULL
                                       ELSE unique_key END
                 WHERE state = 'running' AND attempted_at < now() - make_interval(secs => $1)",
                &[&secs(older_than)],
            )
            .await
            .map_err(err)
        })
    }

    fn tick_periodic<'a>(&'a self, name: &'a str, every: Duration) -> BoxFut<'a, Result<bool, JobError>> {
        Box::pin(async move {
            let c = self.client().await?;
            // Insert-or-claim in one statement: exactly one node wins each tick.
            let row = c
                .query_opt(
                    "INSERT INTO mek_periodic (name, next_run_at) VALUES ($1, now() + make_interval(secs => $2))
                     ON CONFLICT (name) DO UPDATE SET next_run_at = EXCLUDED.next_run_at
                         WHERE mek_periodic.next_run_at <= now()
                     RETURNING name",
                    &[&name, &secs(every)],
                )
                .await
                .map_err(err)?;
            Ok(row.is_some())
        })
    }

    fn clean(&self, older_than: Duration) -> BoxFut<'_, Result<u64, JobError>> {
        Box::pin(async move {
            let c = self.client().await?;
            c.execute("DELETE FROM mek_job WHERE finalized_at < now() - make_interval(secs => $1)", &[&secs(older_than)]).await.map_err(err)
        })
    }

    fn counts(&self) -> BoxFut<'_, Result<Counts, JobError>> {
        Box::pin(async move {
            let c = self.client().await?;
            let rows = c.query("SELECT state, count(*) FROM mek_job GROUP BY state", &[]).await.map_err(err)?;
            let mut out = Counts::default();
            for r in rows {
                let n = u64::try_from(r.get::<_, i64>(1)).unwrap_or(0);
                match r.get::<_, &str>(0) {
                    "available" => out.available = n,
                    "running" => out.running = n,
                    "completed" => out.completed = n,
                    "discarded" => out.discarded = n,
                    "cancelled" => out.cancelled = n,
                    _ => {}
                }
            }
            Ok(out)
        })
    }

    fn next_due<'a>(&'a self, queue: &'a str) -> BoxFut<'a, Result<Option<Duration>, JobError>> {
        Box::pin(async move {
            let c = self.client().await?;
            let row = c
                .query_one(
                    "SELECT extract(epoch FROM min(scheduled_at) - now())::float8 FROM mek_job WHERE state = 'available' AND queue = $1",
                    &[&queue],
                )
                .await
                .map_err(err)?;
            Ok(wait(row.get::<_, Option<f64>>(0)))
        })
    }

    fn periodic_due<'a>(&'a self, name: &'a str) -> BoxFut<'a, Result<Option<Duration>, JobError>> {
        Box::pin(async move {
            let c = self.client().await?;
            let row = c
                .query_opt("SELECT extract(epoch FROM next_run_at - now())::float8 FROM mek_periodic WHERE name = $1", &[&name])
                .await
                .map_err(err)?;
            Ok(wait(row.map(|r| r.get::<_, f64>(0))))
        })
    }

    fn wakeups(&self) -> tokio::sync::watch::Receiver<u64> {
        self.wake.subscribe()
    }

    fn wake(&self) {
        self.wake.send_modify(|n| *n += 1);
    }

    fn listen(&self) -> BoxFut<'_, Result<(), JobError>> {
        Box::pin(async move {
            let Some(url) = &self.listen_url else { return Ok(()) };
            let _one = self.connecting.lock().await;
            if self.is_listening() {
                return Ok(());
            }
            let tx = self.wake.clone();
            let open = async {
                let (client, task) = mek_db::pg::connect(url, move |msg| {
                    if let AsyncMessage::Notification(_) = msg {
                        tx.send_modify(|n| *n += 1);
                    }
                })
                .await
                .map_err(err)?;
                // From here a failure or a timeout drops it, which closes the connection.
                let listener = Listener { client, task };
                listener.client.batch_execute(&format!("LISTEN {CHANNEL}")).await.map_err(err)?;
                Ok::<_, JobError>(listener)
            };
            let listener = tokio::time::timeout(LISTEN_CONNECT_TIMEOUT, open)
                .await
                .map_err(|_| err(format!("no LISTEN connection within {LISTEN_CONNECT_TIMEOUT:?}")))??;
            *lock(&self.listener) = Some(listener);
            // Jobs added while it connected were announced to nobody.
            self.wake();
            Ok(())
        })
    }

    fn unlisten(&self) {
        // Dropping the client and the task closes the connection.
        drop(lock(&self.listener).take());
    }
}
