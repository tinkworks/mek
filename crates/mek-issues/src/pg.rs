//! Postgres [`Store`], over `mek-db`'s pool (migrations `000041_issues` and `000055_issue_home`). An import moves its
//! repository's row of `mek_issue_sync` from where it asked, and writes its issues in the same transaction: of two at
//! once, the second waits for that row, finds it moved and writes nothing. An import and a change of
//! `follows_github` take the repository's advisory lock first, so no import writes after a repository stopped.

use crate::{Ask, Cursor, Entry, MAX_PAGE, Own, Page, Scope, Store, StoreError, Synced};
use mek_core::cache::BoxFut;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::{GenericClient, Row, Transaction};

/// The first key of the advisory lock a repository's writes hold, apart from the other crates'.
const LOCK: i32 = 1_505_733_268;

pub struct PgStore {
    pool: Pool,
}

fn store(e: impl std::fmt::Display) -> StoreError {
    StoreError::Store(e.to_string())
}

fn big(n: u64) -> Result<i64, StoreError> {
    i64::try_from(n).map_err(store)
}

/// The owner and name of `scope`.
fn names(scope: &Scope) -> Result<(&str, &str), StoreError> {
    Ok((scope.tenant_name(), scope.repository_name().ok_or_else(|| store("the scope is no repository"))?))
}

async fn hold(tx: &Transaction<'_>, scope: &Scope) -> Result<(), StoreError> {
    tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &scope.to_string()]).await.map_err(store)?;
    Ok(())
}

/// Whether the repository follows GitHub's issues: it does without a row.
async fn follows(client: &impl GenericClient, owner: &str, name: &str) -> Result<bool, StoreError> {
    let sql = "SELECT follows_github FROM mek_issue_home WHERE tenant = $1 AND repository = $2";
    let row = client.query_opt(sql, &[&owner, &name]).await.map_err(store)?;
    Ok(row.is_none_or(|row| row.get("follows_github")))
}

fn entry(row: &Row) -> Result<Entry, StoreError> {
    Ok(Entry {
        issue: serde_json::from_str(row.get("github")).map_err(store)?,
        own: serde_json::from_str(row.get("own")).map_err(store)?,
        revision: u64::try_from(row.get::<_, i64>("own_revision")).map_err(store)?,
    })
}

impl PgStore {
    pub fn new(pool: Pool) -> Self {
        PgStore { pool }
    }
}

impl Store for PgStore {
    fn synced<'a>(&'a self, scope: &'a Scope) -> BoxFut<'a, Result<Option<Synced>, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let client = self.pool.get().await.map_err(store)?;
            let sql = "SELECT since_ms, skip, anchor, complete FROM mek_issue_sync WHERE tenant = $1 AND repository = $2";
            let Some(row) = client.query_opt(sql, &[&owner, &name]).await.map_err(store)? else { return Ok(None) };
            let count = |column: &str| u64::try_from(row.get::<_, i64>(column)).map_err(store);
            let at = Cursor { since_ms: row.get("since_ms"), skip: count("skip")?, anchor: count("anchor")? };
            Ok(Some(Synced { at, complete: row.get("complete") }))
        })
    }

    fn follows_github<'a>(&'a self, scope: &'a Scope) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let client = self.pool.get().await.map_err(store)?;
            follows(&**client, owner, name).await
        })
    }

    fn set_follows_github<'a>(&'a self, scope: &'a Scope, stopped_ms: Option<i64>) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            hold(&tx, scope).await?;
            tx.execute(
                "INSERT INTO mek_issue_home (tenant, repository, follows_github, stopped_ms) VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (tenant, repository) DO UPDATE \
                 SET follows_github = EXCLUDED.follows_github, stopped_ms = EXCLUDED.stopped_ms",
                &[&owner, &name, &stopped_ms.is_none(), &stopped_ms],
            )
            .await
            .map_err(store)?;
            tx.commit().await.map_err(store)
        })
    }

    fn import<'a>(&'a self, scope: &'a Scope, from: Cursor, page: &'a Page) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            hold(&tx, scope).await?;
            if !follows(&*tx, owner, name).await? {
                return Ok(false);
            }
            let start = Cursor::default();
            tx.execute(
                "INSERT INTO mek_issue_sync (tenant, repository, since_ms, skip, anchor, complete) VALUES ($1, $2, $3, $4, $5, FALSE) \
                 ON CONFLICT (tenant, repository) DO NOTHING",
                &[&owner, &name, &start.since_ms, &big(start.skip)?, &big(start.anchor)?],
            )
            .await
            .map_err(store)?;
            let moved = tx
                .execute(
                    "UPDATE mek_issue_sync SET since_ms = $6, skip = $7, anchor = $8, complete = complete OR $9 \
                     WHERE tenant = $1 AND repository = $2 AND since_ms = $3 AND skip = $4 AND anchor = $5",
                    &[
                        &owner,
                        &name,
                        &from.since_ms,
                        &big(from.skip)?,
                        &big(from.anchor)?,
                        &page.next.since_ms,
                        &big(page.next.skip)?,
                        &big(page.next.anchor)?,
                        &page.complete,
                    ],
                )
                .await
                .map_err(store)?;
            if moved == 0 {
                return Ok(false);
            }
            let keep = tx
                .prepare(
                    "INSERT INTO mek_issue (tenant, repository, number, state, updated_ms, github) VALUES ($1, $2, $3, $4, $5, $6) \
                     ON CONFLICT (tenant, repository, number) DO UPDATE \
                     SET state = EXCLUDED.state, updated_ms = EXCLUDED.updated_ms, github = EXCLUDED.github \
                     WHERE mek_issue.updated_ms <= EXCLUDED.updated_ms",
                )
                .await
                .map_err(store)?;
            for (number, (issue, updated_ms)) in page.by_number() {
                let github = serde_json::to_string(issue).map_err(store)?;
                // A NUL in the JSON is the six characters of its escape, which `text` takes; the column of the state has none.
                let state = issue.state.replace('\0', "");
                tx.execute(&keep, &[&owner, &name, &big(number)?, &state, updated_ms, &github]).await.map_err(store)?;
            }
            tx.commit().await.map_err(store)?;
            Ok(true)
        })
    }

    fn list<'a>(&'a self, scope: &'a Scope, ask: Ask) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let before = ask.before.and_then(|n| i64::try_from(n).ok()).unwrap_or(i64::MAX);
            let limit = i64::try_from(ask.limit.min(MAX_PAGE)).map_err(store)?;
            let state = match ask.open {
                None => "",
                Some(true) => " AND state = 'open'",
                Some(false) => " AND state = 'closed'",
            };
            let sql = format!(
                "SELECT github, own, own_revision FROM mek_issue \
                 WHERE tenant = $1 AND repository = $2 AND number < $3{state} ORDER BY number DESC LIMIT $4"
            );
            let client = self.pool.get().await.map_err(store)?;
            let rows = client.query(&sql, &[&owner, &name, &before, &limit]).await.map_err(store)?;
            rows.iter().map(entry).collect()
        })
    }

    fn one<'a>(&'a self, scope: &'a Scope, number: u64) -> BoxFut<'a, Result<Option<Entry>, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let Ok(number) = i64::try_from(number) else { return Ok(None) };
            let client = self.pool.get().await.map_err(store)?;
            let sql = "SELECT github, own, own_revision FROM mek_issue WHERE tenant = $1 AND repository = $2 AND number = $3";
            client.query_opt(sql, &[&owner, &name, &number]).await.map_err(store)?.as_ref().map(entry).transpose()
        })
    }

    fn set_own<'a>(&'a self, scope: &'a Scope, number: u64, revision: u64, own: &'a Own) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            own.check()?;
            let (owner, name) = names(scope)?;
            let Ok(number) = i64::try_from(number) else { return Err(StoreError::Missing) };
            let Ok(revision) = i64::try_from(revision) else { return Err(StoreError::Moved) };
            let own = serde_json::to_string(own).map_err(store)?;
            let client = self.pool.get().await.map_err(store)?;
            let changed = client
                .query_opt(
                    "UPDATE mek_issue SET own = $5, own_revision = own_revision + 1 \
                     WHERE tenant = $1 AND repository = $2 AND number = $3 AND own_revision = $4 RETURNING own_revision",
                    &[&owner, &name, &number, &revision, &own],
                )
                .await
                .map_err(store)?;
            if let Some(row) = changed {
                return u64::try_from(row.get::<_, i64>(0)).map_err(store);
            }
            let sql = "SELECT 1 FROM mek_issue WHERE tenant = $1 AND repository = $2 AND number = $3";
            let there = client.query_opt(sql, &[&owner, &name, &number]).await.map_err(store)?;
            Err(if there.is_some() { StoreError::Moved } else { StoreError::Missing })
        })
    }
}
