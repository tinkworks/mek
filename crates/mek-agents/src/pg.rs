//! Postgres [`Store`], over `mek-db`'s pool (migration `000038_agents`). Every write takes an advisory lock for
//! its repository and holds it until it commits, so one claimant wins, and events commit in the order of their
//! ids: the next id is the last one's and one more, which no other writer can see before.

use crate::store::may_release;
use crate::{
    Ask, By, Caps, Claim, Event, MAX_CLAIMS, MAX_PAGE, MAX_PAGE_BYTES, NewClaim, NewEvent, Page, Store, StoreError, Subject, kept_as,
    repository,
};
use mek_core::cache::BoxFut;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::types::ToSql;
use mek_db::pg::tokio_postgres::{Row, Transaction};
use mek_settings::store::Scope;

/// The lock's first half: every write here in this database. The second is the repository's hash.
const LOCK: i32 = 1_505_733_267;

const CLAIM: &str = "id, subject, note, agent, person, grant_name, at_ms, until_ms";

pub struct PgStore {
    pool: Pool,
    caps: Caps,
}

fn store(e: impl std::fmt::Display) -> StoreError {
    StoreError::Store(e.to_string())
}

fn big(n: u64) -> Result<i64, StoreError> {
    i64::try_from(n).map_err(store)
}

fn number(row: &Row, column: &str) -> Result<u64, StoreError> {
    u64::try_from(row.get::<_, i64>(column)).map_err(store)
}

fn by(row: &Row) -> By {
    By { agent: row.get("agent"), user: row.get("person"), grant: row.get("grant_name") }
}

fn claim(row: &Row) -> Result<Claim, StoreError> {
    Ok(Claim {
        id: number(row, "id")?,
        subject: row.get("subject"),
        note: row.get("note"),
        by: by(row),
        at_ms: number(row, "at_ms")?,
        until_ms: number(row, "until_ms")?,
    })
}

fn event(row: &Row) -> Result<Event, StoreError> {
    Ok(Event {
        id: number(row, "id")?,
        at_ms: number(row, "at_ms")?,
        by: by(row),
        kind: row.get("kind"),
        about: row.get("about"),
        detail: serde_json::from_str(row.get("detail")).map_err(store)?,
    })
}

/// The owner and name of `scope`.
fn names(scope: &Scope) -> Result<(&str, &str), StoreError> {
    repository(scope).map_err(store)
}

async fn hold(tx: &Transaction<'_>, scope: &Scope) -> Result<(), StoreError> {
    tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &scope.to_string()]).await.map_err(store)?;
    Ok(())
}

/// Appends `event` and drops the oldest past `caps`, under the repository's lock. The new event always stays, so
/// the last id does too, and none is used again.
async fn append(tx: &Transaction<'_>, event: &NewEvent, caps: Caps) -> Result<Event, StoreError> {
    let (owner, name) = names(&event.scope)?;
    let last = tx
        .query_opt(
            "SELECT id, total_bytes FROM mek_agent_event WHERE tenant = $1 AND repository = $2 ORDER BY id DESC LIMIT 1",
            &[&owner, &name],
        )
        .await
        .map_err(store)?;
    let (last, before): (i64, i64) = last.map_or((0, 0), |row| (row.get(0), row.get(1)));
    let bytes = big(event.bytes())?;
    let total = before.checked_add(bytes).ok_or_else(|| store("the log's bytes ran out"))?;
    let id = last.checked_add(1).ok_or_else(|| store("ids ran out"))?;
    tx.execute(
        "INSERT INTO mek_agent_event (tenant, repository, id, at_ms, agent, person, grant_name, kind, about, detail, bytes, \
         total_bytes) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        &[
            &owner,
            &name,
            &id,
            &big(event.at_ms)?,
            &event.by.agent,
            &event.by.user,
            &event.by.grant,
            &event.kind.as_str(),
            &event.about,
            &event.detail.to_string(),
            &bytes,
            &total,
        ],
    )
    .await
    .map_err(store)?;
    // What is left of the log once an event goes is the total less the total up to it, so an event goes while the
    // log without the ones before it is still over.
    let (gone, over) = (id.saturating_sub(big(caps.events)?), total.saturating_sub(big(caps.bytes)?));
    tx.execute(
        "DELETE FROM mek_agent_event WHERE tenant = $1 AND repository = $2 AND id < $3 AND (id <= $4 OR total_bytes - bytes < $5)",
        &[&owner, &name, &id, &gone, &over],
    )
    .await
    .map_err(store)?;
    Ok(event.kept(u64::try_from(id).map_err(store)?))
}

/// Claim `id` on `subject`, if it is held at `now_ms`, under the repository's lock.
async fn held(tx: &Transaction<'_>, scope: &Scope, subject: &Subject, id: u64, now_ms: u64) -> Result<Claim, StoreError> {
    let (owner, name) = names(scope)?;
    let sql = format!(
        "SELECT {CLAIM} FROM mek_agent_claim WHERE tenant = $1 AND repository = $2 AND subject = ANY($3) AND id = $4 AND until_ms > $5"
    );
    let row = tx.query_opt(&sql, &[&owner, &name, &kept_as(subject.as_str()), &big(id)?, &big(now_ms)?]).await.map_err(store)?;
    row.as_ref().map_or(Err(StoreError::Over), claim)
}

impl PgStore {
    pub fn new(pool: Pool) -> Self {
        PgStore::with_caps(pool, Caps::SERVER)
    }

    pub fn with_caps(pool: Pool, caps: Caps) -> Self {
        PgStore { pool, caps }
    }
}

impl Store for PgStore {
    fn take<'a>(&'a self, new: &'a NewClaim) -> BoxFut<'a, Result<Claim, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(&new.scope)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            hold(&tx, &new.scope).await?;
            tx.execute(
                "DELETE FROM mek_agent_claim WHERE tenant = $1 AND repository = $2 AND until_ms <= $3",
                &[&owner, &name, &big(new.at_ms)?],
            )
            .await
            .map_err(store)?;
            // Two of its names can be held at once, from before this release.
            let sql = format!(
                "SELECT {CLAIM} FROM mek_agent_claim WHERE tenant = $1 AND repository = $2 AND subject = ANY($3) ORDER BY id LIMIT 1"
            );
            if let Some(row) = tx.query_opt(&sql, &[&owner, &name, &kept_as(new.subject.as_str())]).await.map_err(store)? {
                return Err(StoreError::Held(Box::new(claim(&row)?)));
            }
            let count: i64 = tx
                .query_one("SELECT count(*) FROM mek_agent_claim WHERE tenant = $1 AND repository = $2", &[&owner, &name])
                .await
                .map_err(store)?
                .get(0);
            if usize::try_from(count).map_err(store)? >= MAX_CLAIMS {
                return Err(StoreError::Full);
            }
            let taken = new.held(append(&tx, &new.event(), self.caps).await?.id);
            tx.execute(
                "INSERT INTO mek_agent_claim (tenant, repository, subject, id, note, agent, person, grant_name, at_ms, until_ms) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                &[
                    &owner,
                    &name,
                    &taken.subject,
                    &big(taken.id)?,
                    &taken.note,
                    &taken.by.agent,
                    &taken.by.user,
                    &taken.by.grant,
                    &big(taken.at_ms)?,
                    &big(taken.until_ms)?,
                ],
            )
            .await
            .map_err(store)?;
            tx.commit().await.map_err(store)?;
            Ok(taken)
        })
    }

    fn renew<'a>(
        &'a self,
        scope: &'a Scope,
        subject: &'a Subject,
        id: u64,
        by: &'a By,
        now_ms: u64,
        until_ms: u64,
    ) -> BoxFut<'a, Result<Claim, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            hold(&tx, scope).await?;
            let claim = held(&tx, scope, subject, id, now_ms).await?;
            if !claim.by.same(by) {
                return Err(StoreError::NotYours);
            }
            tx.execute(
                "UPDATE mek_agent_claim SET until_ms = $4 WHERE tenant = $1 AND repository = $2 AND subject = $3",
                &[&owner, &name, &claim.subject, &big(until_ms)?],
            )
            .await
            .map_err(store)?;
            tx.commit().await.map_err(store)?;
            Ok(Claim { until_ms, ..claim })
        })
    }

    fn release<'a>(
        &'a self,
        scope: &'a Scope,
        subject: &'a Subject,
        id: u64,
        by: &'a By,
        any: bool,
        now_ms: u64,
    ) -> BoxFut<'a, Result<Claim, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            hold(&tx, scope).await?;
            let claim = held(&tx, scope, subject, id, now_ms).await?;
            if !may_release(&claim, by, any) {
                return Err(StoreError::NotYours);
            }
            append(&tx, &claim.released(scope, by, now_ms), self.caps).await?;
            tx.execute(
                "DELETE FROM mek_agent_claim WHERE tenant = $1 AND repository = $2 AND subject = $3",
                &[&owner, &name, &claim.subject],
            )
            .await
            .map_err(store)?;
            tx.commit().await.map_err(store)?;
            Ok(claim)
        })
    }

    fn claims<'a>(&'a self, scope: &'a Scope, now_ms: u64) -> BoxFut<'a, Result<Vec<Claim>, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let client = self.pool.get().await.map_err(store)?;
            let sql = format!("SELECT {CLAIM} FROM mek_agent_claim WHERE tenant = $1 AND repository = $2 AND until_ms > $3 ORDER BY id");
            let rows = client.query(&sql, &[&owner, &name, &big(now_ms)?]).await.map_err(store)?;
            rows.iter().map(claim).collect()
        })
    }

    fn record<'a>(&'a self, event: &'a NewEvent) -> BoxFut<'a, Result<Event, StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            hold(&tx, &event.scope).await?;
            let kept = append(&tx, event, self.caps).await?;
            tx.commit().await.map_err(store)?;
            Ok(kept)
        })
    }

    fn events<'a>(&'a self, scope: &'a Scope, ask: &'a Ask) -> BoxFut<'a, Result<Page, StoreError>> {
        Box::pin(async move {
            let (owner, name) = names(scope)?;
            let limit = ask.limit.min(MAX_PAGE);
            let client = self.pool.get().await.map_err(store)?;
            // The end first: every event up to it is committed, so the second read finds them all.
            let end: i64 = client
                .query_one("SELECT coalesce(max(id), 0) FROM mek_agent_event WHERE tenant = $1 AND repository = $2", &[&owner, &name])
                .await
                .map_err(store)?
                .get(0);
            let (after, rows) = (big(ask.after)?, i64::try_from(limit).map_err(store)?);
            let most = big(MAX_PAGE_BYTES)?;
            let kind = ask.kind.map(crate::Kind::as_str);
            let about = ask.about.as_deref().map(kept_as);
            let mut which = "tenant = $1 AND repository = $2 AND id > $3 AND id <= $4".to_owned();
            let mut with: Vec<&(dyn ToSql + Sync)> = vec![&owner, &name, &after, &end, &rows, &most];
            if let Some(kind) = &kind {
                with.push(kind);
                which += &format!(" AND kind = ${}", with.len());
            }
            if let Some(names) = &about {
                with.push(names);
                which += &format!(" AND about = ANY(${})", with.len());
            }
            // The sizes decide how many events fit, and only those events' text is read.
            let sql = format!(
                "SELECT e.id, e.at_ms, e.agent, e.person, e.grant_name, e.kind, e.about, e.detail, fits.matched FROM \
                 (SELECT id, bytes, CAST(sum(bytes) OVER (ORDER BY id) AS bigint) AS size, count(*) OVER () AS matched FROM \
                 (SELECT id, bytes FROM mek_agent_event WHERE {which} ORDER BY id LIMIT $5) AS first) AS fits \
                 JOIN mek_agent_event AS e ON e.tenant = $1 AND e.repository = $2 AND e.id = fits.id \
                 WHERE fits.size <= $6 OR fits.size = fits.bytes ORDER BY e.id"
            );
            let found = client.query(&sql, &with).await.map_err(store)?;
            let matched = found.first().map_or(0, |row| row.get::<_, i64>("matched"));
            let events = found.iter().map(event).collect::<Result<Vec<_>, _>>()?;
            let more = matched >= rows || usize::try_from(matched).map_err(store)? > events.len();
            // The oldest last: an event dropped since the end was read is told as missed, never passed over.
            let oldest: i64 = client
                .query_one("SELECT coalesce(min(id), 0) FROM mek_agent_event WHERE tenant = $1 AND repository = $2", &[&owner, &name])
                .await
                .map_err(store)?
                .get(0);
            Ok(Page::of(events, more, ask.after, u64::try_from(oldest).map_err(store)?, u64::try_from(end).map_err(store)?))
        })
    }
}
