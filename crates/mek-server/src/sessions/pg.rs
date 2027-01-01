//! Postgres [`Sessions`], over `mek-db`'s pool (migration `000013_app_sessions`; an
//! account's go with the account, `000036_account_grants`). A put takes an advisory
//! lock for its person, so the upsert and dropping past [`MAX_KEPT`] happen as one.

use super::{Client, Kept, MAX_KEPT, Owner, Sessions, StoreError};
use mek_core::cache::BoxFut;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::Row;

/// The lock's first half: every session kept in this database. The second is the person's hash.
const LOCK: i32 = 1_505_733_264;

pub struct PgSessions {
    pool: Pool,
}

fn store(e: impl std::fmt::Display) -> StoreError {
    StoreError::Store(e.to_string())
}

impl PgSessions {
    pub fn new(pool: Pool) -> Self {
        PgSessions { pool }
    }
}

fn kept(row: &Row) -> Result<Kept, StoreError> {
    let client: String = row.get("client");
    Ok(Kept {
        id: row.get("id"),
        client: Client::parse(&client).ok_or_else(|| store(format!("a session's client is `{client}`")))?,
        updated_ms: u64::try_from(row.get::<_, i64>("updated_ms")).map_err(store)?,
        text: row.get("text"),
    })
}

impl Sessions for PgSessions {
    fn put<'a>(&'a self, owner: &'a Owner, session: &'a Kept) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let updated = i64::try_from(session.updated_ms).map_err(store)?;
            let limit = i64::try_from(MAX_KEPT).map_err(store)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            let whose = format!("{}/{}", owner.tenant, owner.user);
            tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &whose]).await.map_err(store)?;
            tx.execute(
                "INSERT INTO mek_app_session (tenant, person, id, client, updated_ms, seq, text, account) \
                 VALUES ($1, $2, $3, $4, $5, nextval('mek_app_session_seq'), $6, $7) \
                 ON CONFLICT (tenant, person, id) DO UPDATE SET client = EXCLUDED.client, updated_ms = EXCLUDED.updated_ms, \
                 seq = EXCLUDED.seq, text = EXCLUDED.text",
                &[&owner.tenant, &owner.user, &session.id, &session.client.as_str(), &updated, &session.text, &owner.account_id()],
            )
            .await
            .map_err(store)?;
            tx.execute(
                "DELETE FROM mek_app_session WHERE tenant = $1 AND person = $2 AND seq NOT IN \
                 (SELECT seq FROM mek_app_session WHERE tenant = $1 AND person = $2 ORDER BY seq DESC LIMIT $3)",
                &[&owner.tenant, &owner.user, &limit],
            )
            .await
            .map_err(store)?;
            tx.commit().await.map_err(store)?;
            Ok(())
        })
    }

    fn list<'a>(&'a self, owner: &'a Owner) -> BoxFut<'a, Result<Vec<Kept>, StoreError>> {
        Box::pin(async move {
            let limit = i64::try_from(MAX_KEPT).map_err(store)?;
            let client = self.pool.get().await.map_err(store)?;
            let rows = client
                .query(
                    "SELECT id, client, updated_ms, text FROM mek_app_session WHERE tenant = $1 AND person = $2 \
                     ORDER BY seq DESC LIMIT $3",
                    &[&owner.tenant, &owner.user, &limit],
                )
                .await
                .map_err(store)?;
            rows.iter().map(kept).collect()
        })
    }

    fn get<'a>(&'a self, owner: &'a Owner, id: &'a str) -> BoxFut<'a, Result<Option<Kept>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client
                .query_opt(
                    "SELECT id, client, updated_ms, text FROM mek_app_session WHERE tenant = $1 AND person = $2 AND id = $3",
                    &[&owner.tenant, &owner.user, &id],
                )
                .await
                .map_err(store)?;
            row.as_ref().map(kept).transpose()
        })
    }
}
