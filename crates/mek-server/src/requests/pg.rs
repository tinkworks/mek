//! Postgres [`Requests`], over `mek-db`'s pool (migrations `000012_stranger_requests` and
//! `000052_requests_deleted` and `000053_requests_removed`). Everything that changes a request or counts them against the [`Caps`] first takes
//! an advisory lock for its tenant, so each happens as one; a deletion and its undo write their entry in the action log
//! in the same transaction. Removing a row is skipped unless its transaction asks for it (migration
//! `000050_requests_kept`), which only the completion of a removal does.

use super::delete::{self, Counted, Deleted, Done, Hide, Which, Who};
use super::remove::{self, Removal, RemovalStep};
use super::{Caps, NewRequest, Page, Request, Requests, Room, StoreError, clock_ms, failed};
use mek_core::cache::BoxFut;
use mek_core::clock::SharedClock;
use mek_db::pg::tokio_postgres::{self, GenericClient, IsolationLevel, Row, Transaction};
use mek_db::pg::{Pool, PooledClient};
use mek_settings::action::{self, Exception, Name};
use mek_settings::store::Scope;

/// The lock's first half: every change of requests in this database. The second is the tenant's hash.
const LOCK: i32 = 1_505_733_263;

pub struct PgRequests {
    pool: Pool,
    clock: SharedClock,
    caps: Caps,
}

impl PgRequests {
    /// A store at the server's caps ([`Caps::SERVER`]).
    pub fn new(pool: Pool, clock: SharedClock) -> Self {
        PgRequests::with_caps(pool, clock, Caps::SERVER)
    }

    pub fn with_caps(pool: Pool, clock: SharedClock, caps: Caps) -> Self {
        PgRequests { pool, clock, caps }
    }

    async fn append(
        &self,
        tx: &impl GenericClient,
        action: Result<action::Action, action::InvalidAction>,
    ) -> Result<action::Entry, StoreError> {
        action::append_request_in(tx, self.clock.as_ref(), &action.map_err(failed)?).await.map_err(remove::refused)
    }

    /// Under the tenant's lock, the state of what `entry` hid or restored, if `who` may undo it, and how many requests
    /// that is. One query, so that an entry they may not see takes as long as one that isn't there.
    async fn open(&self, tx: &impl GenericClient, scope: &Scope, entry: u64, who: &Who) -> Result<(Hide, u64), StoreError> {
        let (tenant, repository) = names(scope);
        let Ok(key) = i64::try_from(entry) else { return Err(StoreError::NoDeletion) };
        // Every row that names an entry was changed by it, so they all say the same.
        let row = tx
            .query_opt(
                "SELECT r.hidden, r.hidden_ms, r.hidden_until_ms, a.person, count(*) AS n \
                 FROM mek_stranger_request r JOIN mek_action a ON a.id = r.hidden_action \
                 WHERE r.hidden_action = $1 AND r.tenant = $2 AND r.repository = $3 \
                 GROUP BY r.hidden, r.hidden_ms, r.hidden_until_ms, a.person",
                &[&key, &tenant, &repository],
            )
            .await
            .map_err(failed)?;
        let Some(row) = row else { return Err(StoreError::NoDeletion) };
        let hide = Hide { entry, at_ms: number(&row, "hidden_ms")?, until_ms: number(&row, "hidden_until_ms")?, hidden: row.get("hidden") };
        let by = Name::new(row.get("person")).map_err(failed)?;
        if !hide.open_to(&by, who, clock_ms(self.clock.as_ref())) {
            return Err(StoreError::NoDeletion);
        }
        Ok((hide, number(&row, "n")?))
    }
}

fn names(scope: &Scope) -> (&str, &str) {
    (scope.tenant_name(), scope.repository_name().unwrap_or_default())
}

fn number(row: &Row, column: &str) -> Result<u64, StoreError> {
    u64::try_from(row.get::<_, i64>(column)).map_err(failed)
}

/// A bound that Postgres's `bigint` may not hold: past it, its largest, which no id or time reaches.
fn bound(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn request(row: &Row, scope: &Scope) -> Result<Request, StoreError> {
    Ok(Request {
        id: number(row, "id")?,
        at_ms: number(row, "at_ms")?,
        scope: scope.clone(),
        title: row.get("title"),
        body: row.get("body"),
    })
}

/// A transaction that holds the lock of `tenant`. READ COMMITTED, so that what it reads next includes what the
/// holder before it committed.
async fn locked<'c>(client: &'c mut PooledClient, tenant: &str) -> Result<Transaction<'c>, StoreError> {
    let client: &'c mut tokio_postgres::Client = client;
    let tx = client.build_transaction().isolation_level(IsolationLevel::ReadCommitted).start().await.map_err(failed)?;
    tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &tenant]).await.map_err(failed)?;
    Ok(tx)
}

async fn room_in(c: &impl GenericClient, scope: &Scope) -> Result<Room, StoreError> {
    let (tenant, repository) = names(scope);
    let row = c
        .query_one(
            "SELECT count(*) FILTER (WHERE NOT hidden AND repository = $2) AS kept, \
                    count(*) FILTER (WHERE hidden AND repository = $2) AS deleted, \
                    count(*) FILTER (WHERE NOT hidden) AS tenant_kept, \
                    count(*) FILTER (WHERE hidden) AS tenant_deleted \
             FROM mek_stranger_request WHERE tenant = $1",
            &[&tenant, &repository],
        )
        .await
        .map_err(failed)?;
    let n = |column| number(&row, column).and_then(|n| usize::try_from(n).map_err(failed));
    Ok(Room { kept: n("kept")?, deleted: n("deleted")?, tenant_kept: n("tenant_kept")?, tenant_deleted: n("tenant_deleted")? })
}

/// The ids `which` names up to `through` that aren't deleted, in order.
async fn chosen(c: &impl GenericClient, scope: &Scope, which: &Which, through: u64) -> Result<Vec<u64>, StoreError> {
    const WHERE: &str = "SELECT id FROM mek_stranger_request WHERE tenant = $1 AND repository = $2 AND NOT hidden AND id <= $3";
    let (tenant, repository) = names(scope);
    let through = bound(through);
    let rows = match which {
        Which::All => c.query(&format!("{WHERE} ORDER BY id"), &[&tenant, &repository, &through]).await,
        Which::Before(ms) => c.query(&format!("{WHERE} AND at_ms < $4 ORDER BY id"), &[&tenant, &repository, &through, &bound(*ms)]).await,
        Which::Ids(ids) => {
            let ids: Vec<i64> = ids.iter().filter_map(|id| i64::try_from(*id).ok()).collect();
            c.query(&format!("{WHERE} AND id = ANY($4) ORDER BY id"), &[&tenant, &repository, &through, &ids]).await
        }
    };
    rows.map_err(failed)?.iter().map(|row| number(row, "id")).collect()
}

/// Whether request `id` of `scope` is kept, hidden or not.
async fn there(c: &impl GenericClient, scope: &Scope, id: u64) -> Result<bool, StoreError> {
    let (tenant, repository) = names(scope);
    let row = c
        .query_opt(
            "SELECT id FROM mek_stranger_request WHERE id = $1 AND tenant = $2 AND repository = $3",
            &[&bound(id), &tenant, &repository],
        )
        .await
        .map_err(failed)?;
    Ok(row.is_some())
}

/// The page of `scope`'s hidden requests that `who` may see.
async fn hidden_in(c: &impl GenericClient, scope: &Scope, who: &Who, now_ms: u64, page: Page) -> Result<Vec<Deleted>, StoreError> {
    let (tenant, repository) = names(scope);
    let limit = i64::try_from(page.limit()).map_err(failed)?;
    let before = bound(page.before.unwrap_or(u64::MAX));
    let now_ms = bound(now_ms);
    // The same rule as `Hide::open_to`, for hidden ones.
    let rows = c
        .query(
            "SELECT r.id, r.at_ms, r.title, r.body, r.hidden_action, r.hidden_ms, r.hidden_until_ms, a.person \
             FROM mek_stranger_request r JOIN mek_action a ON a.id = r.hidden_action \
             WHERE r.tenant = $1 AND r.repository = $2 AND r.hidden AND r.id < $3 \
               AND ($5 OR (a.person = $6 AND $7 < r.hidden_until_ms)) \
             ORDER BY r.id DESC LIMIT $4",
            &[&tenant, &repository, &before, &limit, &who.admin, &who.name.as_str(), &now_ms],
        )
        .await
        .map_err(failed)?;
    rows.iter()
        .map(|row| {
            Ok(Deleted {
                request: request(row, scope)?,
                entry: number(row, "hidden_action")?,
                by: Name::new(row.get("person")).map_err(failed)?,
                at_ms: number(row, "hidden_ms")?,
                until_ms: number(row, "hidden_until_ms")?,
            })
        })
        .collect()
}

impl Requests for PgRequests {
    fn add<'a>(&'a self, request: &'a NewRequest) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            let (tenant, repository) = names(&request.scope);
            let at_ms = i64::try_from(request.at_ms).map_err(failed)?;
            let mut client = self.pool.get().await.map_err(failed)?;
            let tx = locked(&mut client, tenant).await?;
            if room_in(&tx, &request.scope).await?.full(self.caps) {
                return Err(StoreError::Full);
            }
            let row = tx
                .query_one(
                    "INSERT INTO mek_stranger_request (at_ms, tenant, repository, title, body) VALUES ($1, $2, $3, $4, $5) RETURNING id",
                    &[&at_ms, &tenant, &repository, &request.title, &request.body],
                )
                .await
                .map_err(failed)?;
            let id = number(&row, "id")?;
            tx.commit().await.map_err(failed)?;
            Ok(id)
        })
    }

    fn caps(&self) -> Caps {
        self.caps
    }

    fn list<'a>(&'a self, scope: &'a Scope, page: Page) -> BoxFut<'a, Result<Vec<Request>, StoreError>> {
        Box::pin(async move {
            let (tenant, repository) = names(scope);
            let limit = i64::try_from(page.limit()).map_err(failed)?;
            let before = bound(page.before.unwrap_or(u64::MAX));
            let client = self.pool.get().await.map_err(failed)?;
            let rows = client
                .query(
                    "SELECT id, at_ms, title, body FROM mek_stranger_request \
                     WHERE tenant = $1 AND repository = $2 AND NOT hidden AND id < $3 ORDER BY id DESC LIMIT $4",
                    &[&tenant, &repository, &before, &limit],
                )
                .await
                .map_err(failed)?;
            rows.iter().map(|row| request(row, scope)).collect()
        })
    }

    fn room<'a>(&'a self, scope: &'a Scope) -> BoxFut<'a, Result<Room, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(failed)?;
            room_in(&**client, scope).await
        })
    }

    fn count<'a>(&'a self, scope: &'a Scope, which: &'a Which) -> BoxFut<'a, Result<Counted, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(failed)?;
            Ok(Counted::of(&chosen(&**client, scope, which, u64::MAX).await?))
        })
    }

    fn delete<'a>(
        &'a self,
        scope: &'a Scope,
        which: &'a Which,
        counted: &'a Counted,
        who: &'a Who,
        wait_ms: u64,
    ) -> BoxFut<'a, Result<Done, StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(failed)?;
            let tx = locked(&mut client, scope.tenant_name()).await?;
            let ids = chosen(&tx, scope, which, counted.through).await?;
            if ids.is_empty() || Counted::of(&ids) != *counted {
                return Err(StoreError::Changed);
            }
            let entry = self.append(&tx, delete::deletion(scope, who, counted.count)).await?;
            let until_ms = entry.at_ms.saturating_add(wait_ms);
            let ids: Vec<i64> = ids.into_iter().map(bound).collect();
            tx.execute(
                "UPDATE mek_stranger_request SET hidden = true, hidden_action = $2, hidden_ms = $3, hidden_until_ms = $4 WHERE id = ANY($1)",
                &[&ids, &bound(entry.id), &bound(entry.at_ms), &bound(until_ms)],
            )
            .await
            .map_err(failed)?;
            tx.commit().await.map_err(failed)?;
            Ok(Done { entry: entry.id, count: counted.count, hidden: true, until_ms })
        })
    }

    fn deleted<'a>(&'a self, scope: &'a Scope, who: &'a Who, page: Page) -> BoxFut<'a, Result<Vec<Deleted>, StoreError>> {
        Box::pin(async move {
            let now_ms = clock_ms(self.clock.as_ref());
            let client = self.pool.get().await.map_err(failed)?;
            hidden_in(&**client, scope, who, now_ms, page).await
        })
    }

    fn look<'a>(&'a self, scope: &'a Scope, who: &'a Who, page: Page) -> BoxFut<'a, Result<Vec<Deleted>, StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(failed)?;
            let tx = locked(&mut client, scope.tenant_name()).await?;
            let found = hidden_in(&tx, scope, who, clock_ms(self.clock.as_ref()), page).await?;
            self.append(&tx, delete::looking(scope, who, found.len())).await?;
            tx.commit().await.map_err(failed)?;
            Ok(found)
        })
    }

    fn ask_removal<'a>(
        &'a self,
        scope: &'a Scope,
        id: u64,
        who: &'a Who,
        exception: Exception,
        wait_ms: u64,
    ) -> BoxFut<'a, Result<Removal, StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(failed)?;
            let tx = locked(&mut client, scope.tenant_name()).await?;
            if !there(&tx, scope, id).await? {
                return Err(StoreError::NoRemoval);
            }
            let entry = self.append(&tx, remove::asking(scope, id, who, exception, wait_ms)).await?;
            tx.commit().await.map_err(failed)?;
            Ok(Removal { entry: entry.id, request: id, exception, until_ms: None })
        })
    }

    fn step_removal<'a>(
        &'a self,
        scope: &'a Scope,
        entry: u64,
        who: &'a Who,
        step: RemovalStep,
    ) -> BoxFut<'a, Result<Removal, StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(failed)?;
            let tx = locked(&mut client, scope.tenant_name()).await?;
            // No entry has a number Postgres can't hold.
            if i64::try_from(entry).is_err() {
                return Err(StoreError::NoRemoval);
            }
            let thread = action::get_request_in(&tx, entry).await.map_err(failed)?.ok_or(StoreError::NoRemoval)?;
            let removal = remove::of(scope, &thread).ok_or(StoreError::NoRemoval)?;
            // Removed already, by this removal or another: nothing is left to complete, whatever the log says of it.
            if step == RemovalStep::Complete && !there(&tx, scope, removal.request).await? {
                return Err(StoreError::NoRemoval);
            }
            let done = self.append(&tx, Ok(step.action(who, &thread))).await?;
            if step == RemovalStep::Complete {
                // Without this the trigger of migration 50 skips the deletion.
                tx.query_one("SELECT set_config('mek.delete_requests', 'on', true)", &[]).await.map_err(failed)?;
                let (tenant, repository) = names(scope);
                let gone = tx
                    .execute(
                        "DELETE FROM mek_stranger_request WHERE id = $1 AND tenant = $2 AND repository = $3",
                        &[&bound(removal.request), &tenant, &repository],
                    )
                    .await
                    .map_err(failed)?;
                // The row was there under this lock, so anything else means the trigger skipped it.
                if gone != 1 {
                    return Err(failed("the removal took no row"));
                }
                tx.execute(
                    "INSERT INTO mek_request_deleted (id, removed_ms, removal) VALUES ($1, $2, $3)",
                    &[&bound(removal.request), &bound(done.at_ms), &bound(removal.entry)],
                )
                .await
                .map_err(failed)?;
            }
            tx.commit().await.map_err(failed)?;
            Ok(remove::after(removal, &thread, step, &done))
        })
    }

    fn undo<'a>(&'a self, scope: &'a Scope, entry: u64, who: &'a Who, wait_ms: u64) -> BoxFut<'a, Result<Done, StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(failed)?;
            let tx = locked(&mut client, scope.tenant_name()).await?;
            let (was, count) = self.open(&tx, scope, entry, who).await?;
            let new = self.append(&tx, delete::undoing(scope, entry, who, was.hidden, count)).await?;
            let until_ms = if was.hidden { was.until_ms } else { new.at_ms.saturating_add(wait_ms) };
            let hidden = !was.hidden;
            tx.execute(
                "UPDATE mek_stranger_request SET hidden = $2, hidden_action = $3, hidden_ms = $4, hidden_until_ms = $5 WHERE hidden_action = $1",
                &[&bound(entry), &hidden, &bound(new.id), &bound(new.at_ms), &bound(until_ms)],
            )
            .await
            .map_err(failed)?;
            tx.commit().await.map_err(failed)?;
            Ok(Done { entry: new.id, count, hidden, until_ms })
        })
    }

    fn skip<'a>(&'a self, scope: &'a Scope, entry: u64, who: &'a Who) -> BoxFut<'a, Result<Done, StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(failed)?;
            let tx = locked(&mut client, scope.tenant_name()).await?;
            let (hide, count) = self.open(&tx, scope, entry, who).await?;
            if !who.admin || !hide.hidden {
                return Err(StoreError::NoDeletion);
            }
            if hide.until_ms <= clock_ms(self.clock.as_ref()) {
                return Ok(Done { entry, count, hidden: true, until_ms: hide.until_ms });
            }
            let until_ms = self.append(&tx, delete::skipping(scope, who, entry)).await?.at_ms;
            tx.execute("UPDATE mek_stranger_request SET hidden_until_ms = $2 WHERE hidden_action = $1", &[&bound(entry), &bound(until_ms)])
                .await
                .map_err(failed)?;
            tx.commit().await.map_err(failed)?;
            Ok(Done { entry, count, hidden: true, until_ms })
        })
    }
}
