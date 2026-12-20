//! Postgres [`Requests`], over `mek-db`'s pool (migration `000012_stranger_requests`). An add takes an
//! advisory lock for its tenant, so dropping the tenant's expired requests, the counts against
//! its [`Caps`] and the insert happen as one.

use super::{Caps, MAX_LIST, NewRequest, Request, Requests, StoreError, kept_since};
use mek_core::cache::BoxFut;
use mek_db::pg::Pool;
use mek_settings::store::Scope;

/// The lock's first half: every request added in this database. The second is the tenant's hash.
const LOCK: i32 = 1_505_733_263;

pub struct PgRequests {
    pool: Pool,
    caps: Caps,
}

fn store(e: impl std::fmt::Display) -> StoreError {
    StoreError::Store(e.to_string())
}

impl PgRequests {
    /// A store at the server's caps ([`Caps::SERVER`]).
    pub fn new(pool: Pool) -> Self {
        PgRequests::with_caps(pool, Caps::SERVER)
    }

    pub fn with_caps(pool: Pool, caps: Caps) -> Self {
        PgRequests { pool, caps }
    }
}

fn names(scope: &Scope) -> (&str, &str) {
    (scope.tenant_name(), scope.repository_name().unwrap_or_default())
}

impl Requests for PgRequests {
    fn add<'a>(&'a self, request: &'a NewRequest) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            let (tenant, repository) = names(&request.scope);
            let at_ms = i64::try_from(request.at_ms).map_err(store)?;
            let since = i64::try_from(kept_since(request.at_ms)).map_err(store)?;
            let per_repository = i64::try_from(self.caps.per_repository).map_err(store)?;
            let per_tenant = i64::try_from(self.caps.per_tenant).map_err(store)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &tenant]).await.map_err(store)?;
            // Expired requests go when the tenant's next one is kept: never on a timer (docs/hosting.md).
            tx.execute("DELETE FROM mek_stranger_request WHERE tenant = $1 AND at_ms < $2", &[&tenant, &since]).await.map_err(store)?;
            let row = tx
                .query_one(
                    "SELECT count(*), count(*) FILTER (WHERE repository = $2) FROM mek_stranger_request WHERE tenant = $1",
                    &[&tenant, &repository],
                )
                .await
                .map_err(store)?;
            let (in_tenant, in_repository): (i64, i64) = (row.get(0), row.get(1));
            if in_repository >= per_repository || in_tenant >= per_tenant {
                return Err(StoreError::Full);
            }
            let row = tx
                .query_one(
                    "INSERT INTO mek_stranger_request (at_ms, tenant, repository, title, body) VALUES ($1, $2, $3, $4, $5) RETURNING id",
                    &[&at_ms, &tenant, &repository, &request.title, &request.body],
                )
                .await
                .map_err(store)?;
            let id = u64::try_from(row.get::<_, i64>(0)).map_err(store)?;
            tx.commit().await.map_err(store)?;
            Ok(id)
        })
    }

    fn caps(&self) -> Caps {
        self.caps
    }

    fn list<'a>(&'a self, scope: &'a Scope, limit: usize, now_ms: u64) -> BoxFut<'a, Result<Vec<Request>, StoreError>> {
        Box::pin(async move {
            let (tenant, repository) = names(scope);
            let limit = i64::try_from(limit.min(MAX_LIST)).map_err(store)?;
            let since = i64::try_from(kept_since(now_ms)).map_err(store)?;
            let client = self.pool.get().await.map_err(store)?;
            let rows = client
                .query(
                    "SELECT id, at_ms, title, body FROM mek_stranger_request WHERE tenant = $1 AND repository = $2 AND at_ms >= $3 \
                     ORDER BY id DESC LIMIT $4",
                    &[&tenant, &repository, &since, &limit],
                )
                .await
                .map_err(store)?;
            rows.iter()
                .map(|row| {
                    Ok(Request {
                        id: u64::try_from(row.get::<_, i64>("id")).map_err(store)?,
                        at_ms: u64::try_from(row.get::<_, i64>("at_ms")).map_err(store)?,
                        scope: scope.clone(),
                        title: row.get("title"),
                        body: row.get("body"),
                    })
                })
                .collect()
        })
    }
}
