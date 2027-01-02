//! Postgres [`Store`], over `mek-db`'s pool (migrations `000041_issues`, `000055_issue_home`, `000056_issue_own` and
//! `000057_issue_accepted`). An import moves its repository's row of `mek_issue_sync` from where it asked, and writes its issues in the same transaction: of two at
//! once, the second waits for that row, finds it moved and writes nothing. An import and a change of
//! `follows_github` take the repository's advisory lock first, so no import writes after a repository stopped.
//!
//! A change of mek's own fields takes that lock too, and writes the issue, the fields it replaced, the links mek set
//! and the action log's entry in one transaction. The blockers are kept twice for one release: in `own`, which the
//! version before reads, and in `mek_issue_link`, which this one reads. Accepting a text takes it as well, so no import
//! changes the text between the look and the write.

use crate::{
    Ask, Cursor, Entry, MAX_PAGE, Own, Page, Scope, Store, StoreError, Synced, Written, acceptance, accepted_before, accepting, changed,
    logged, person, replaced, replaced_by, target,
};
use mek_core::cache::BoxFut;
use mek_core::clock::SharedClock;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::{GenericClient, IsolationLevel, Row, Transaction};
use mek_settings::action::{self, Action, Principal};
use std::collections::BTreeMap;

/// The first key of the advisory lock a repository's writes hold, apart from the other crates'.
const LOCK: i32 = 1_505_733_268;

/// What [`entry`] reads.
const COLUMNS: &str = "github, own, own_revision, accepted, accepted_entry";

pub struct PgStore {
    pool: Pool,
    clock: SharedClock,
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
        accepted: row.get("accepted"),
        accepted_entry: row.get::<_, Option<i64>>("accepted_entry").map(u64::try_from).transpose().map_err(store)?,
    })
}

/// Issue `number` inside the caller's transaction, without the links.
async fn held(tx: &Transaction<'_>, owner: &str, name: &str, number: i64) -> Result<Entry, StoreError> {
    let sql = format!("SELECT {COLUMNS} FROM mek_issue WHERE tenant = $1 AND repository = $2 AND number = $3");
    let row = tx.query_opt(&sql, &[&owner, &name, &number]).await.map_err(store)?;
    entry(&row.ok_or(StoreError::Missing)?)
}

/// Writes what is accepted of an issue, and the log's entry that changed it, inside the caller's transaction.
async fn keep_accepted(
    tx: &Transaction<'_>,
    (owner, name, number): (&str, &str, i64),
    accepted: Option<&str>,
    entry: u64,
) -> Result<(), StoreError> {
    let sql = "UPDATE mek_issue SET accepted = $4, accepted_entry = $5 WHERE tenant = $1 AND repository = $2 AND number = $3";
    tx.execute(sql, &[&owner, &name, &number, &accepted, &big(entry)?]).await.map_err(store)?;
    Ok(())
}

/// The blockers mek set on issues `low` to `high`, by issue, as their fields name them.
async fn blockers(
    client: &impl GenericClient,
    owner: &str,
    name: &str,
    (low, high): (i64, i64),
) -> Result<BTreeMap<u64, Vec<String>>, StoreError> {
    let sql = "SELECT number, other_repository, other_number FROM mek_issue_link \
               WHERE tenant = $1 AND repository = $2 AND series = 'gh' AND number >= $3 AND number <= $4 \
               AND kind = 'blocked_by' AND set_by = 'mek' ORDER BY number, position";
    let rows = client.query(sql, &[&owner, &name, &low, &high]).await.map_err(store)?;
    let mut blockers: BTreeMap<u64, Vec<String>> = BTreeMap::new();
    for row in &rows {
        let count = |column: &str| u64::try_from(row.get::<_, i64>(column)).map_err(store);
        let (other, number): (String, _) = (row.get("other_repository"), count("other_number")?);
        let text = if other == name { format!("#{number}") } else { format!("{owner}/{other}#{number}") };
        blockers.entry(count("number")?).or_default().push(text);
    }
    Ok(blockers)
}

/// Reads the blockers of `entries` from the links mek set: read after the issues, so a revision is never newer than
/// its blockers, and a write with it is refused rather than losing one.
async fn linked(client: &impl GenericClient, owner: &str, name: &str, entries: &mut [Entry]) -> Result<(), StoreError> {
    let numbers = entries.iter().map(|e| big(e.issue.number)).collect::<Result<Vec<_>, _>>()?;
    let (Some(&low), Some(&high)) = (numbers.iter().min(), numbers.iter().max()) else { return Ok(()) };
    let mut blockers = blockers(client, owner, name, (low, high)).await?;
    for entry in entries {
        entry.own.blocked_by = blockers.remove(&entry.issue.number).unwrap_or_default();
    }
    Ok(())
}

/// The fields of an issue as a read shows them, and their revision, inside the caller's transaction: the blockers
/// are the links mek set, not those in `own`, which a later mek stops writing.
async fn fields(tx: &Transaction<'_>, owner: &str, name: &str, number: i64) -> Result<(Own, u64), StoreError> {
    let sql = "SELECT own, own_revision FROM mek_issue WHERE tenant = $1 AND repository = $2 AND number = $3";
    let row = tx.query_opt(sql, &[&owner, &name, &number]).await.map_err(store)?.ok_or(StoreError::Missing)?;
    let mut own: Own = serde_json::from_str(row.get("own")).map_err(store)?;
    let mut links = blockers(tx, owner, name, (number, number)).await?;
    own.blocked_by = links.pop_first().map_or_else(Vec::new, |(_, blockers)| blockers);
    Ok((own, u64::try_from(row.get::<_, i64>("own_revision")).map_err(store)?))
}

/// Replaces the fields `was` at `revision` with `own`, keeping `was`, inside the caller's transaction; the new
/// revision.
async fn replace(
    tx: &Transaction<'_>,
    (owner, name, number): (&str, &str, i64),
    (was, revision): (&Own, u64),
    own: &Own,
) -> Result<u64, StoreError> {
    let next = revision.checked_add(1).ok_or(StoreError::Moved)?;
    let was = serde_json::to_string(was).map_err(store)?;
    tx.execute(
        "INSERT INTO mek_issue_own_history (tenant, repository, series, number, revision, own) \
         VALUES ($1, $2, 'gh', $3, $4, $5)",
        &[&owner, &name, &number, &big(revision)?, &was],
    )
    .await
    .map_err(store)?;
    let text = serde_json::to_string(own).map_err(store)?;
    tx.execute(
        "UPDATE mek_issue SET own = $4, own_revision = $5 WHERE tenant = $1 AND repository = $2 AND number = $3",
        &[&owner, &name, &number, &text, &big(next)?],
    )
    .await
    .map_err(store)?;
    tx.execute(
        "DELETE FROM mek_issue_link WHERE tenant = $1 AND repository = $2 AND series = 'gh' AND number = $3 \
         AND kind = 'blocked_by' AND set_by = 'mek'",
        &[&owner, &name, &number],
    )
    .await
    .map_err(store)?;
    for (position, (other, other_number)) in (0_i32..).zip(own.links(name)) {
        tx.execute(
            "INSERT INTO mek_issue_link \
             (tenant, repository, series, number, kind, set_by, other_repository, other_series, other_number, position) \
             VALUES ($1, $2, 'gh', $3, 'blocked_by', 'mek', $4, 'gh', $5, $6)",
            &[&owner, &name, &number, &other, &big(other_number)?, &position],
        )
        .await
        .map_err(store)?;
    }
    Ok(next)
}

impl PgStore {
    /// `clock` stamps the action log's entries.
    pub fn new(pool: Pool, clock: SharedClock) -> Self {
        PgStore { pool, clock }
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
                "SELECT {COLUMNS} FROM mek_issue \
                 WHERE tenant = $1 AND repository = $2 AND number < $3{state} ORDER BY number DESC LIMIT $4"
            );
            let client = self.pool.get().await.map_err(store)?;
            let rows = client.query(&sql, &[&owner, &name, &before, &limit]).await.map_err(store)?;
            let mut entries = rows.iter().map(entry).collect::<Result<Vec<_>, _>>()?;
            linked(&**client, owner, name, &mut entries).await?;
            Ok(entries)
        })
    }

    fn one<'a>(&'a self, scope: &'a Scope, number: u64) -> BoxFut<'a, Result<Option<Entry>, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let Ok(number) = i64::try_from(number) else { return Ok(None) };
            let client = self.pool.get().await.map_err(store)?;
            let sql = format!("SELECT {COLUMNS} FROM mek_issue WHERE tenant = $1 AND repository = $2 AND number = $3");
            let row = client.query_opt(&sql, &[&owner, &name, &number]).await.map_err(store)?;
            let Some(mut found) = row.as_ref().map(entry).transpose()? else { return Ok(None) };
            linked(&**client, owner, name, std::slice::from_mut(&mut found)).await?;
            Ok(Some(found))
        })
    }

    fn set_own<'a>(
        &'a self,
        scope: &'a Scope,
        number: u64,
        revision: u64,
        own: &'a Own,
        who: &'a Principal,
    ) -> BoxFut<'a, Result<Written, StoreError>> {
        Box::pin(async move {
            let own = own.kept(scope, number)?;
            let (owner, name) = names(scope)?;
            let Ok(key) = i64::try_from(number) else { return Err(StoreError::Missing) };
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.build_transaction().isolation_level(IsolationLevel::ReadCommitted).start().await.map_err(store)?;
            hold(&tx, scope).await?;
            let (was, now) = fields(&tx, owner, name, key).await?;
            if now != revision {
                return Err(StoreError::Moved);
            }
            let next = replace(&tx, (owner, name, key), (&was, now), &own).await?;
            let action = changed(who, scope, number, revision)?;
            let entry = action::append_issue_in(&*tx, self.clock.as_ref(), &action).await.map_err(logged)?;
            tx.commit().await.map_err(store)?;
            Ok(Written { revision: next, entry: entry.id })
        })
    }

    fn undo_own<'a>(&'a self, scope: &'a Scope, number: u64, id: u64, who: &'a Principal) -> BoxFut<'a, Result<Written, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let Ok(key) = i64::try_from(number) else { return Err(StoreError::Missing) };
            if i64::try_from(id).is_err() {
                return Err(StoreError::NoChange);
            }
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.build_transaction().isolation_level(IsolationLevel::ReadCommitted).start().await.map_err(store)?;
            hold(&tx, scope).await?;
            let (was, revision) = fields(&tx, owner, name, key).await?;
            let done = action::get_issue_in(&*tx, id).await.map_err(store)?.ok_or(StoreError::NoChange)?;
            let before = replaced_by(&done, &target(scope, number)).ok_or(StoreError::NoChange)?;
            if before.checked_add(1) != Some(revision) {
                return Err(StoreError::Moved);
            }
            let sql = "SELECT own FROM mek_issue_own_history \
                       WHERE tenant = $1 AND repository = $2 AND series = 'gh' AND number = $3 AND revision = $4";
            let row = tx.query_opt(sql, &[&owner, &name, &key, &big(before)?]).await.map_err(store)?;
            let own: Own = serde_json::from_str(row.ok_or(StoreError::NoChange)?.get("own")).map_err(store)?;
            let next = replace(&tx, (owner, name, key), (&was, revision), &own).await?;
            let undo = Action::undo(who.clone(), &done, &replaced(revision)).map_err(store)?;
            let entry = action::append_issue_in(&*tx, self.clock.as_ref(), &undo).await.map_err(logged)?;
            tx.commit().await.map_err(store)?;
            Ok(Written { revision: next, entry: entry.id })
        })
    }

    fn accept<'a>(&'a self, scope: &'a Scope, number: u64, text: &'a str, who: &'a Principal) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let Ok(key) = i64::try_from(number) else { return Err(StoreError::Missing) };
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.build_transaction().isolation_level(IsolationLevel::ReadCommitted).start().await.map_err(store)?;
            hold(&tx, scope).await?;
            let issue = held(&tx, owner, name, key).await?;
            issue.may_accept(text, who)?;
            let action = accepting(who, scope, number, issue.accepted.as_deref(), text)?;
            let entry = action::append_issue_in(&*tx, self.clock.as_ref(), &action).await.map_err(logged)?;
            keep_accepted(&tx, (owner, name, key), Some(text), entry.id).await?;
            tx.commit().await.map_err(store)?;
            Ok(entry.id)
        })
    }

    fn undo_accept<'a>(&'a self, scope: &'a Scope, number: u64, id: u64, who: &'a Principal) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            person(who)?;
            let (owner, name) = names(scope)?;
            let Ok(key) = i64::try_from(number) else { return Err(StoreError::Missing) };
            if i64::try_from(id).is_err() {
                return Err(StoreError::NoChange);
            }
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.build_transaction().isolation_level(IsolationLevel::ReadCommitted).start().await.map_err(store)?;
            hold(&tx, scope).await?;
            let issue = held(&tx, owner, name, key).await?;
            let done = action::get_issue_in(&*tx, id).await.map_err(store)?.ok_or(StoreError::NoChange)?;
            let was = accepted_before(&done, &target(scope, number))?;
            if issue.accepted_entry != Some(id) {
                return Err(StoreError::Moved);
            }
            let redo = acceptance(issue.accepted.as_deref(), was.as_deref());
            let undo = Action::undo(who.clone(), &done, &redo).map_err(store)?;
            let entry = action::append_issue_in(&*tx, self.clock.as_ref(), &undo).await.map_err(logged)?;
            keep_accepted(&tx, (owner, name, key), was.as_deref(), entry.id).await?;
            tx.commit().await.map_err(store)?;
            Ok(entry.id)
        })
    }
}
