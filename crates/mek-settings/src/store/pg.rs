//! Postgres [`Store`], over `mek-db`'s pool (migration `000009_settings`). A write takes an advisory lock
//! for its tenant, reads the value before, changes it and appends the log entry in one transaction, so
//! two writers never log the same `old` value and a value never changes without its entry.

use super::{Actor, Claim, Entry, Holder, MAX_LOG, Scope, Store, StoreError, Write, stored_from};
use mek_core::cache::BoxFut;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::{GenericClient, Row, Transaction};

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

/// Serializes `tenant`'s writes, until the transaction ends.
async fn lock_tenant(tx: &Transaction<'_>, tenant: &str) -> Result<(), StoreError> {
    tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &tenant]).await.map_err(store)?;
    Ok(())
}

/// Serializes what changes who has a value of `key`, whose values are unique across tenants: two tenants' writes
/// take different tenant locks. Always taken after the tenant's.
async fn lock_unique(tx: &Transaction<'_>, key: &str) -> Result<(), StoreError> {
    tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &format!("unique:{key}")]).await.map_err(store)?;
    Ok(())
}

async fn holder(client: &impl GenericClient, tenant: &str, key: &str, value: &str) -> Result<Holder, StoreError> {
    let owner = "SELECT tenant, claimed_at_ms FROM mek_setting_owner WHERE key = $1 AND value = $2";
    if let Some(row) = client.query_opt(owner, &[&key, &value]).await.map_err(store)? {
        if row.get::<_, String>(0) != tenant {
            return Ok(Holder::Another);
        }
        let claimed_at_ms = row.get::<_, Option<i64>>(1).map(u64::try_from).transpose().map_err(store)?;
        return Ok(Holder::Tenant { claimed_at_ms });
    }
    // Stored by hand, or kept when the owners' table was dropped and made again (#489): a tenant that has the
    // value without a row there is not to lose it to the first one that asks.
    let having = "SELECT DISTINCT tenant FROM mek_setting WHERE key = $1 AND value = $2";
    let having = client.query(having, &[&key, &value]).await.map_err(store)?;
    Ok(if having.is_empty() {
        Holder::Nobody
    } else if having.iter().all(|row| row.get::<_, String>(0) == tenant) {
        Holder::Tenant { claimed_at_ms: None }
    } else {
        Holder::Another
    })
}

/// Appends `write`'s entry to the audit log.
async fn append(tx: &Transaction<'_>, write: &Write, old: Option<String>) -> Result<Entry, StoreError> {
    let at_ms = i64::try_from(write.at_ms).map_err(store)?;
    let repository = write.scope.repository.clone().unwrap_or_default();
    let new = write.value.as_ref().map(crate::Value::as_str);
    let row = tx
        .query_one(
            "INSERT INTO mek_setting_audit (at_ms, actor, tenant, repository, key, old_value, new_value) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
            &[&at_ms, &write.actor.as_str(), &write.scope.tenant, &repository, &write.key.name(), &old, &new],
        )
        .await
        .map_err(store)?;
    Ok(write.entry(u64::try_from(row.get::<_, i64>(0)).map_err(store)?, old))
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
            let mut client = mek_db::pg::client(&self.pool).await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            lock_tenant(&tx, tenant).await?;
            let old: Option<String> = tx
                .query_opt("SELECT value FROM mek_setting WHERE tenant = $1 AND repository = $2 AND key = $3", &[tenant, &repository, &key])
                .await
                .map_err(store)?
                .map(|row| row.get(0));
            if old.as_deref() == new {
                return Ok(None);
            }
            if write.key.unique_across_tenants() {
                lock_unique(&tx, key).await?;
                if let Some(value) = new {
                    match holder(&*tx, tenant, key, value).await? {
                        Holder::Another => return Err(StoreError::Taken),
                        Holder::Tenant { claimed_at_ms: Some(_) } => {}
                        Holder::Nobody | Holder::Tenant { claimed_at_ms: None } => return Err(StoreError::NotClaimed),
                    }
                }
                // A value once held stays its tenant's, also one that has no owner's row.
                if let Some(old) = &old {
                    let keep = "INSERT INTO mek_setting_owner (key, value, tenant) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING";
                    tx.execute(keep, &[&key, old, tenant]).await.map_err(store)?;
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
            let entry = append(&tx, write, old).await?;
            tx.commit().await.map_err(store)?;
            Ok(Some(entry))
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

    fn holder<'a>(&'a self, claim: &'a Claim) -> BoxFut<'a, Result<Holder, StoreError>> {
        Box::pin(async move {
            let client = mek_db::pg::client(&self.pool).await.map_err(store)?;
            holder(&**client, &claim.tenant.tenant, claim.key.name(), claim.value()).await
        })
    }

    fn claim<'a>(&'a self, claim: &'a Claim, at_ms: u64) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            let (tenant, key, value) = (&claim.tenant.tenant, claim.key.name(), claim.value());
            let at = i64::try_from(at_ms).map_err(store)?;
            let mut client = mek_db::pg::client(&self.pool).await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            lock_tenant(&tx, tenant).await?;
            lock_unique(&tx, key).await?;
            match holder(&*tx, tenant, key, value).await? {
                Holder::Another => return Err(StoreError::Taken),
                Holder::Tenant { claimed_at_ms: Some(at) } => return Ok(at),
                Holder::Nobody | Holder::Tenant { claimed_at_ms: None } => {}
            }
            // The version before takes the same locks. Whatever they did, a row another tenant has stays its own.
            let made = tx
                .execute(
                    "INSERT INTO mek_setting_owner AS o (key, value, tenant, claimed_at_ms) VALUES ($1, $2, $3, $4) \
                     ON CONFLICT (key, value) DO UPDATE SET claimed_at_ms = EXCLUDED.claimed_at_ms WHERE o.tenant = EXCLUDED.tenant",
                    &[&key, &value, tenant, &at],
                )
                .await
                .map_err(store)?;
            if made == 0 {
                return Err(StoreError::Taken);
            }
            tx.commit().await.map_err(store)?;
            Ok(at_ms)
        })
    }

    fn release<'a>(
        &'a self,
        claim: &'a Claim,
        claimed_at_ms: u64,
        actor: &'a Actor,
        at_ms: u64,
    ) -> BoxFut<'a, Result<Option<Entry>, StoreError>> {
        Box::pin(async move {
            let (tenant, key, value) = (&claim.tenant.tenant, claim.key.name(), claim.value());
            let claimed = i64::try_from(claimed_at_ms).map_err(store)?;
            let mut client = mek_db::pg::client(&self.pool).await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            lock_tenant(&tx, tenant).await?;
            lock_unique(&tx, key).await?;
            let ended = "DELETE FROM mek_setting_owner WHERE key = $1 AND value = $2 AND tenant = $3 AND claimed_at_ms = $4";
            if tx.execute(ended, &[&key, &value, tenant, &claimed]).await.map_err(store)? == 0 {
                return Err(StoreError::NotClaimed);
            }
            let unset = "DELETE FROM mek_setting WHERE tenant = $1 AND repository = '' AND key = $2 AND value = $3";
            let entry = if tx.execute(unset, &[tenant, &key, &value]).await.map_err(store)? == 0 {
                None
            } else {
                let write = Write::unset(claim.tenant.clone(), claim.key, actor.clone(), at_ms);
                Some(append(&tx, &write, Some(value.to_owned())).await?)
            };
            tx.commit().await.map_err(store)?;
            Ok(entry)
        })
    }
}
