//! Postgres [`Store`], over `mek-db`'s pool (migration `000009_settings`). A write takes an advisory lock
//! for its tenant, reads the value before, changes it and appends the log entry in one transaction, so
//! two writers never log the same `old` value and a value never changes without its entry.

use super::{Entry, MAX_LOG, Scope, Store, StoreError, Write, stored_from};
use mek_core::cache::BoxFut;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::Row;
use mek_db::pg::tokio_postgres::error::SqlState;

/// The lock's first half: every settings write in this database. The second is the tenant's hash.
const LOCK: i32 = 1_505_733_262;

pub struct PgStore {
    pool: Pool,
}

fn store(e: impl std::fmt::Display) -> StoreError {
    StoreError::Store(e.to_string())
}

impl PgStore {
    pub fn new(pool: Pool) -> Self {
        PgStore { pool }
    }
}

fn entry(row: &Row) -> Result<Entry, StoreError> {
    let tenant: String = row.get("tenant");
    let repository: String = row.get("repository");
    let scope = if repository.is_empty() { Scope::tenant(&tenant) } else { Scope::repository(&tenant, &repository) };
    Ok(Entry {
        id: u64::try_from(row.get::<_, i64>("id")).map_err(store)?,
        at_ms: u64::try_from(row.get::<_, i64>("at_ms")).map_err(store)?,
        actor: row.get("actor"),
        scope: scope.map_err(store)?,
        key: row.get("key"),
        old: row.get("old_value"),
        new: row.get("new_value"),
    })
}

impl Store for PgStore {
    fn stored<'a>(&'a self, scope: &'a Scope) -> BoxFut<'a, Result<super::Stored, StoreError>> {
        Box::pin(async move {
            let client = mek_db::pg::client(&self.pool).await.map_err(store)?;
            let repository = scope.repository.clone().unwrap_or_default();
            let rows = client
                .query(
                    "SELECT repository, key, value FROM mek_setting WHERE tenant = $1 AND repository IN ('', $2) ORDER BY key",
                    &[&scope.tenant, &repository],
                )
                .await
                .map_err(store)?;
            let (mut tenant, mut own) = (Vec::new(), Vec::new());
            for row in &rows {
                let at: String = row.get(0);
                let pair = (row.get::<_, String>(1), row.get::<_, String>(2));
                if at.is_empty() { tenant.push(pair) } else { own.push(pair) }
            }
            Ok(stored_from(tenant, own))
        })
    }

    fn write<'a>(&'a self, write: &'a Write) -> BoxFut<'a, Result<Option<Entry>, StoreError>> {
        Box::pin(async move {
            let tenant = &write.scope.tenant;
            let repository = write.scope.repository.clone().unwrap_or_default();
            let key = write.key.name();
            let new = write.value.as_ref().map(crate::Value::as_str);
            let at_ms = i64::try_from(write.at_ms).map_err(store)?;
            let mut client = mek_db::pg::client(&self.pool).await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, tenant]).await.map_err(store)?;
            let old: Option<String> = tx
                .query_opt("SELECT value FROM mek_setting WHERE tenant = $1 AND repository = $2 AND key = $3", &[tenant, &repository, &key])
                .await
                .map_err(store)?
                .map(|row| row.get(0));
            if old.as_deref() == new {
                return Ok(None);
            }
            if write.key.unique_across_tenants() {
                // Two tenants' writes take different tenant locks, so a second lock, taken after the tenant's
                // in every write, serializes the writes of a key whose values are unique across tenants.
                tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &format!("unique:{key}")]).await.map_err(store)?;
                // A value once held stays its tenant's, also one that has no owner's row (see below).
                if let Some(old) = &old {
                    let keep = "INSERT INTO mek_setting_owner (key, value, tenant) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING";
                    tx.execute(keep, &[&key, old, tenant]).await.map_err(store)?;
                }
            }
            if let Some(value) = new.filter(|_| write.key.unique_across_tenants()) {
                let owner: Option<String> = tx
                    .query_opt("SELECT tenant FROM mek_setting_owner WHERE key = $1 AND value = $2", &[&key, &value])
                    .await
                    .map_err(store)?
                    .map(|row| row.get(0));
                match owner {
                    Some(owner) if owner != *tenant => return Err(StoreError::Taken),
                    Some(_) => {}
                    None => {
                        // Stored by hand, or kept when the owners' table was dropped and made again (#489): a tenant
                        // that has the value without a row here is not to lose it to the first one that asks.
                        let held = "SELECT 1 FROM mek_setting WHERE key = $1 AND value = $2 AND tenant <> $3 LIMIT 1";
                        if tx.query_opt(held, &[&key, &value, tenant]).await.map_err(store)?.is_some() {
                            return Err(StoreError::Taken);
                        }
                        // The primary key is the last word on who owns a value, whatever the locks did.
                        let claim = tx
                            .execute("INSERT INTO mek_setting_owner (key, value, tenant) VALUES ($1, $2, $3)", &[&key, &value, tenant])
                            .await;
                        if let Err(e) = claim {
                            return Err(if e.code() == Some(&SqlState::UNIQUE_VIOLATION) { StoreError::Taken } else { store(e) });
                        }
                    }
                }
            }
            if let Some(value) = new {
                tx.execute(
                    "INSERT INTO mek_setting (tenant, repository, key, value) VALUES ($1, $2, $3, $4) \
                     ON CONFLICT (tenant, repository, key) DO UPDATE SET value = EXCLUDED.value",
                    &[tenant, &repository, &key, &value],
                )
                .await
                .map_err(store)?;
            } else {
                tx.execute("DELETE FROM mek_setting WHERE tenant = $1 AND repository = $2 AND key = $3", &[tenant, &repository, &key])
                    .await
                    .map_err(store)?;
            }
            let row = tx
                .query_one(
                    "INSERT INTO mek_setting_audit (at_ms, actor, tenant, repository, key, old_value, new_value) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
                    &[&at_ms, &write.actor.as_str(), tenant, &repository, &key, &old, &new],
                )
                .await
                .map_err(store)?;
            let id = u64::try_from(row.get::<_, i64>(0)).map_err(store)?;
            tx.commit().await.map_err(store)?;
            Ok(Some(write.entry(id, old)))
        })
    }

    fn log<'a>(&'a self, scope: &'a Scope, limit: usize) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let client = mek_db::pg::client(&self.pool).await.map_err(store)?;
            let limit = i64::try_from(limit.min(MAX_LOG)).map_err(store)?;
            let columns = "id, at_ms, actor, tenant, repository, key, old_value, new_value";
            let rows = match &scope.repository {
                None => {
                    let sql = format!("SELECT {columns} FROM mek_setting_audit WHERE tenant = $1 ORDER BY id DESC LIMIT $2");
                    client.query(&sql, &[&scope.tenant, &limit]).await
                }
                Some(repository) => {
                    let sql =
                        format!("SELECT {columns} FROM mek_setting_audit WHERE tenant = $1 AND repository = $2 ORDER BY id DESC LIMIT $3");
                    client.query(&sql, &[&scope.tenant, repository, &limit]).await
                }
            }
            .map_err(store)?;
            rows.iter().map(entry).collect()
        })
    }
}
