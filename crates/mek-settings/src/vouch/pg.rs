//! Postgres [`Store`], over `mek-db`'s pool (migrations `000024_vouches`, `000028_vouch_hidden`). One standing statement per
//! author and person in a project is a partial unique index, so two records at once can't both stand:
//! the second insert does nothing and is refused with the one that won. A retraction locks the row
//! (`FOR UPDATE`), checks it with [`Entry::retractable_by`] and stamps it in one transaction.
//!
//! Hiding a report locks its row too, checks it with [`Entry::hideable_by`], appends the action log's
//! entry in the same transaction and stamps who and when: both or neither.
//!
//! A queued report is stored under the kind `queued-report`, which the version before doesn't know: it
//! skips the row, so it never shows one as a normal report. [`Store::about`] asks for the kinds it knows,
//! which leaves queued ones out; [`Store::queue`] asks for that one. One author's statements are
//! counted under the tenant's trust lock, so two at once can't both pass a limit. A statement is judged, and a
//! report hidden, on the level read from `mek_trust` in the same transaction, under the tenant's trust lock
//! that every change of level takes: the level that counts is the one at the moment it is recorded.
//!
//! A row of a kind this build doesn't know (a newer mek wrote it) is skipped by [`Store::about`] and
//! is unknown to [`Store::retract`]. While it stands it still holds its author's place.

use super::{
    Around, Entry, Hidden, Kind, Level, Limit, Made, Name, Principal, Project, QUEUED, RecordError, Refused, Statement, Store, StoreError,
    Strictness, author, now_ms, page, person, running,
};
use crate::action;
use crate::store::Scope;
use mek_core::cache::BoxFut;
use mek_core::clock::SharedClock;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::{GenericClient, Row};

/// The level of `who` in `tenant` as this transaction sees it: the trust lock is held, so it is the
/// last committed and no change of it runs meanwhile.
async fn level_in(tx: &impl GenericClient, tenant: &str, who: &Name) -> Result<Level, RecordError> {
    let row =
        tx.query_opt("SELECT level FROM mek_trust WHERE tenant = $1 AND subject = $2", &[&tenant, &who.as_str()]).await.map_err(failed)?;
    Ok(row.map_or(Level::Stranger, |r| Level::stored(r.get::<_, &str>(0))))
}

/// Takes the tenant's trust lock, the one a change of level takes.
async fn trust_lock(tx: &impl GenericClient, tenant: &str) -> Result<(), RecordError> {
    tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&crate::trust::TENANT_LOCK, &tenant]).await.map_err(failed)?;
    Ok(())
}

/// The reports about `subject` in `tenant` that may carry a limit on them, oldest first. All of them: which one
/// carries it is derived from every report that stands (`vouch::windows`), and a cut would change the answer.
/// They are vetted people's reports about one person, found by the partial index on `(tenant, subject)`.
async fn effects_of(tx: &impl GenericClient, tenant: &str, subject: &Name) -> Result<Vec<Entry>, RecordError> {
    let rows = tx
        .query(
            &format!("SELECT {COLUMNS} FROM mek_vouch WHERE tenant = $1 AND subject = $2 AND limit_kind IS NOT NULL ORDER BY id"),
            &[&tenant, &subject.as_str()],
        )
        .await
        .map_err(failed)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.extend(entry(row).map_err(RecordError::Store)?);
    }
    Ok(out)
}

/// The limit that runs on `person` in `tenant` at `now`, with levels read in this transaction.
async fn running_on(tx: &impl GenericClient, tenant: &str, person: &Name, now: u64) -> Result<Option<Limit>, RecordError> {
    let found = effects_of(tx, tenant, person).await?;
    let mut reporters = std::collections::BTreeMap::new();
    for e in &found {
        let who = e.statement.author.clone();
        let level = level_in(tx, tenant, &who).await?;
        reporters.insert(who, level);
    }
    let subject = level_in(tx, tenant, person).await?;
    let refs: Vec<&Entry> = found.iter().collect();
    Ok(running(&refs, now, subject, |n| reporters.get(n).copied().unwrap_or(Level::Stranger)))
}

/// The first key of an author's advisory lock in a project; the second is the `hashtext` of their name.
const LOCK: i32 = 1_505_733_266;

const COLUMNS: &str = "id, at_ms, tenant, repository, kind, author, subject, reason, retracted_at_ms, hidden_by, hidden_at_ms, limit_kind, lifted_by, lifted_at_ms, first_hidden_at_ms, \
    (SELECT min(a.at_ms) FROM mek_action a WHERE a.what = 'vouch.hide' \
     AND a.target = 'vouch/' || mek_vouch.tenant || '/' || mek_vouch.repository || '/' || mek_vouch.id) AS logged_hidden_at_ms";

pub struct PgStore {
    pool: Pool,
    clock: SharedClock,
}

impl PgStore {
    pub fn new(pool: Pool, clock: SharedClock) -> Self {
        PgStore { pool, clock }
    }
}

fn failed(e: impl std::fmt::Display) -> RecordError {
    RecordError::Store(e.to_string())
}

fn unsigned(row: &Row, column: &str) -> Result<u64, String> {
    u64::try_from(row.get::<_, i64>(column)).map_err(|e| e.to_string())
}

fn signed(n: u64) -> Result<i64, String> {
    i64::try_from(n).map_err(|e| e.to_string())
}

/// The entry in `row`; `None` if a newer mek wrote a kind this build doesn't know.
fn entry(row: &Row) -> Result<Option<Entry>, String> {
    let Some((kind, queued)) = Statement::from_stored(row.get("kind")) else { return Ok(None) };
    let name = |column: &str| Name::new(row.get(column)).map_err(|e| e.to_string());
    let scope = Scope::repository(row.get("tenant"), row.get("repository")).map_err(|e| e.to_string())?;
    let statement = Statement {
        project: Project::new(scope).map_err(|e| e.to_string())?,
        kind,
        author: name("author")?,
        subject: name("subject")?,
        reason: row.get("reason"),
        queued,
        limit: row.get::<_, Option<&str>>("limit_kind").map(Strictness::stored),
        asks: Strictness::default(),
    };
    let retracted: Option<i64> = row.get("retracted_at_ms");
    let who_when = |by: &str, at: &str| match (row.get::<_, Option<&str>>(by), row.get::<_, Option<i64>>(at)) {
        (Some(by), Some(at)) => {
            Ok(Some(Hidden { by: Name::new(by).map_err(|e| e.to_string())?, at_ms: u64::try_from(at).map_err(|e| e.to_string())? }))
        }
        _ => Ok::<_, String>(None),
    };
    let hidden = who_when("hidden_by", "hidden_at_ms")?;
    let lifted = who_when("lifted_by", "lifted_at_ms")?;
    // A version from before `first_hidden_at_ms` (a rollback to it) hides and shows without stamping it: the
    // action log, which that version writes too, still says when.
    let first_hidden = ["first_hidden_at_ms", "logged_hidden_at_ms"].iter().filter_map(|c| row.get::<_, Option<i64>>(*c)).min();
    Ok(Some(Entry {
        id: unsigned(row, "id")?,
        at_ms: unsigned(row, "at_ms")?,
        statement,
        retracted_at_ms: retracted.map(u64::try_from).transpose().map_err(|e| e.to_string())?,
        hidden,
        lifted,
        first_hidden_at_ms: first_hidden.map(u64::try_from).transpose().map_err(|e| e.to_string())?,
    }))
}

impl Store for PgStore {
    fn record<'a>(&'a self, statement: &'a Statement) -> BoxFut<'a, Result<Entry, RecordError>> {
        Box::pin(async move {
            statement.check()?;
            let mut client = self.pool.get().await.map_err(failed)?;
            let at_ms = now_ms(self.clock.as_ref()).map_err(RecordError::Store)?;
            let tx = client.transaction().await.map_err(failed)?;
            // The tenant's trust lock first, then the author's: the level is read under the first, so it is
            // the level at the moment this is recorded, and no change of it runs between.
            trust_lock(&*tx, statement.project.owner()).await?;
            let tenant = statement.project.owner();
            let level = if statement.by_agent() { Level::Stranger } else { level_in(&*tx, tenant, &statement.author).await? };
            // The limit on the author, and the one that may start on the subject, are read in the same step.
            let person = statement.person();
            let own = running_on(&*tx, tenant, &person, at_ms).await?;
            let around = Around {
                limited: own.map(|l| (l.strictness, l.until_ms)),
                subject_level: level_in(&*tx, tenant, &statement.subject).await?,
            };
            let s = &statement.judged(level, &around)?;
            let key = format!("{}/{}/{}", s.project.owner(), s.project.name(), s.author);
            tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &key]).await.map_err(failed)?;
            // A standing statement is answered first, as the memory store does, whatever the limits say.
            let standing = tx
                .query_opt(
                    "SELECT id FROM mek_vouch \
                     WHERE tenant = $1 AND repository = $2 AND author = $3 AND subject = $4 AND retracted_at_ms IS NULL",
                    &[&s.project.owner(), &s.project.name(), &s.author.as_str(), &s.subject.as_str()],
                )
                .await
                .map_err(failed)?;
            if let Some(row) = standing {
                return Err(Refused::Standing(unsigned(&row, "id").map_err(RecordError::Store)?).into());
            }
            // The author's, of this kind: the trust lock is the whole tenant's, so no other record of theirs, in any
            // project of it, runs between this count and the insert.
            let kinds: &[&str] = match s.kind {
                Kind::Report => &["report", QUEUED],
                Kind::Vouch => &["vouch"],
            };
            let counts = tx
                .query_one(
                    "SELECT count(*), count(*) FILTER (WHERE repository = $2), \
                     count(*) FILTER (WHERE repository = $2 AND retracted_at_ms IS NULL) FROM mek_vouch \
                     WHERE tenant = $1 AND author = $3 AND kind = ANY($4)",
                    &[&s.project.owner(), &s.project.name(), &s.author.as_str(), &kinds],
                )
                .await
                .map_err(failed)?;
            let count = |i: usize| usize::try_from(counts.get::<_, i64>(i)).map_err(failed);
            Made { in_tenant: count(0)?, in_project: count(1)?, standing: count(2)? }.room_for(s.kind)?;
            let row = tx
                .query_opt(
                    "INSERT INTO mek_vouch (at_ms, tenant, repository, kind, author, subject, reason, limit_kind) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
                     ON CONFLICT (tenant, repository, author, subject) WHERE retracted_at_ms IS NULL DO NOTHING RETURNING id",
                    &[
                        &signed(at_ms).map_err(RecordError::Store)?,
                        &s.project.owner(),
                        &s.project.name(),
                        &s.stored_kind(),
                        &s.author.as_str(),
                        &s.subject.as_str(),
                        &s.reason,
                        &s.limit.map(Strictness::name),
                    ],
                )
                .await
                .map_err(failed)?;
            // Under the author's lock nothing else stands in the way: a conflict here would be a bug.
            let Some(row) = row else { return Err(RecordError::Store("the standing statement changed while recording; try again".into())) };
            tx.commit().await.map_err(failed)?;
            Ok(Entry {
                id: unsigned(&row, "id").map_err(RecordError::Store)?,
                at_ms,
                statement: s.clone(),
                retracted_at_ms: None,
                hidden: None,
                lifted: None,
                first_hidden_at_ms: None,
            })
        })
    }

    fn retract<'a>(&'a self, project: &'a Project, id: u64, by: &'a Principal) -> BoxFut<'a, Result<Entry, RecordError>> {
        Box::pin(async move {
            let Ok(key) = i64::try_from(id) else { return Err(Refused::Unknown(id).into()) };
            let mut client = self.pool.get().await.map_err(failed)?;
            let tx = client.transaction().await.map_err(failed)?;
            let row = tx
                .query_opt(
                    &format!("SELECT {COLUMNS} FROM mek_vouch WHERE id = $1 AND tenant = $2 AND repository = $3 FOR UPDATE"),
                    &[&key, &project.owner(), &project.name()],
                )
                .await
                .map_err(failed)?;
            let found = row.as_ref().map(entry).transpose().map_err(RecordError::Store)?.flatten();
            let Some(mut entry) = found else { return Err(Refused::Unknown(id).into()) };
            entry.retractable_by(by)?;
            let at_ms = now_ms(self.clock.as_ref()).map_err(RecordError::Store)?;
            tx.execute("UPDATE mek_vouch SET retracted_at_ms = $2 WHERE id = $1", &[&key, &signed(at_ms).map_err(RecordError::Store)?])
                .await
                .map_err(failed)?;
            tx.commit().await.map_err(failed)?;
            entry.retracted_at_ms = Some(at_ms);
            Ok(entry)
        })
    }

    fn hide<'a>(&'a self, project: &'a Project, id: u64, by: &'a Principal, hide: bool) -> BoxFut<'a, Result<Entry, RecordError>> {
        Box::pin(async move {
            let Ok(key) = i64::try_from(id) else { return Err(Refused::Unknown(id).into()) };
            let mut client = self.pool.get().await.map_err(failed)?;
            let tx = client.transaction().await.map_err(failed)?;
            trust_lock(&*tx, project.owner()).await?;
            let row = tx
                .query_opt(
                    &format!("SELECT {COLUMNS} FROM mek_vouch WHERE id = $1 AND tenant = $2 AND repository = $3 FOR UPDATE"),
                    &[&key, &project.owner(), &project.name()],
                )
                .await
                .map_err(failed)?;
            let found = row.as_ref().map(entry).transpose().map_err(RecordError::Store)?.flatten();
            let Some(mut entry) = found else { return Err(Refused::Unknown(id).into()) };
            if hide {
                entry.hideable_by(by)?;
            } else {
                entry.showable_by(by)?;
            }
            if level_in(&*tx, project.owner(), &author(by)?).await? < Level::Maintainer {
                return Err(Refused::NotMaintainer.into());
            }
            let at_ms = now_ms(self.clock.as_ref()).map_err(RecordError::Store)?;
            action::pg::append_in(&*tx, self.clock.as_ref(), &entry.moderation(by, hide)?)
                .await
                .map_err(|e| RecordError::Store(e.to_string()))?;
            let (who, at) = if hide { (Some(author(by)?), Some(signed(at_ms).map_err(RecordError::Store)?)) } else { (None, None) };
            tx.execute(
                "UPDATE mek_vouch SET hidden_by = $2, hidden_at_ms = $3, first_hidden_at_ms = COALESCE(first_hidden_at_ms, $3) WHERE id = $1",
                &[&key, &who.as_ref().map(Name::as_str), &at],
            )
            .await
            .map_err(failed)?;
            tx.commit().await.map_err(failed)?;
            entry.hidden = who.map(|by| Hidden { by, at_ms });
            if hide {
                entry.first_hidden_at_ms.get_or_insert(at_ms);
            }
            Ok(entry)
        })
    }

    fn about<'a>(
        &'a self,
        project: &'a Project,
        subject: &'a Name,
        limit: usize,
        hidden: bool,
        before: Option<u64>,
    ) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let err = |e: String| StoreError::Store(e);
            let subject = person(subject).map_err(|e| err(e.to_string()))?;
            let limit = i64::try_from(page(limit)).map_err(|e| err(e.to_string()))?;
            // A cursor past what Postgres holds is every id there is, as it is in memory.
            let before = before.map_or(i64::MAX, |b| i64::try_from(b).unwrap_or(i64::MAX));
            let client = self.pool.get().await.map_err(|e| err(e.to_string()))?;
            // Rows of a kind this build doesn't know are skipped, so ask for the kinds it does.
            let kinds: Vec<&str> = Kind::ALL.iter().map(|k| k.name()).collect();
            let shown = if hidden { "" } else { " AND hidden_at_ms IS NULL" };
            let rows = client
                .query(
                    &format!(
                        "SELECT {COLUMNS} FROM mek_vouch WHERE tenant = $1 AND repository = $2 AND subject = $3 AND kind = ANY($4) AND id < $6{shown} \
                         ORDER BY id DESC LIMIT $5"
                    ),
                    &[&project.owner(), &project.name(), &subject.as_str(), &kinds, &limit, &before],
                )
                .await
                .map_err(|e| err(e.to_string()))?;
            let mut out = Vec::with_capacity(rows.len());
            for row in &rows {
                out.extend(entry(row).map_err(err)?);
            }
            Ok(out)
        })
    }

    fn queue<'a>(&'a self, project: &'a Project, limit: usize, before: Option<u64>) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let err = |e: String| StoreError::Store(e);
            let limit = i64::try_from(page(limit)).map_err(|e| err(e.to_string()))?;
            // A cursor past what Postgres holds is every id there is, as it is in memory.
            let before = before.map_or(i64::MAX, |b| i64::try_from(b).unwrap_or(i64::MAX));
            let client = self.pool.get().await.map_err(|e| err(e.to_string()))?;
            let rows = client
                .query(
                    &format!(
                        "SELECT {COLUMNS} FROM mek_vouch WHERE tenant = $1 AND repository = $2 AND kind = $3 AND id < $5 ORDER BY id DESC LIMIT $4"
                    ),
                    &[&project.owner(), &project.name(), &QUEUED, &limit, &before],
                )
                .await
                .map_err(|e| err(e.to_string()))?;
            let mut out = Vec::with_capacity(rows.len());
            for row in &rows {
                out.extend(entry(row).map_err(err)?);
            }
            Ok(out)
        })
    }

    fn limit_of<'a>(&'a self, tenant: &'a Name, person: &'a Name) -> BoxFut<'a, Result<Option<Limit>, StoreError>> {
        Box::pin(async move {
            let err = |e: RecordError| StoreError::Store(e.to_string());
            let at_ms = now_ms(self.clock.as_ref()).map_err(StoreError::Store)?;
            let client = self.pool.get().await.map_err(|e| StoreError::Store(e.to_string()))?;
            running_on(&**client, tenant.as_str(), person, at_ms).await.map_err(err)
        })
    }

    fn lift<'a>(&'a self, tenant: &'a Name, subject: &'a Name, by: &'a Principal) -> BoxFut<'a, Result<Limit, RecordError>> {
        Box::pin(async move {
            let who = author(by)?;
            let mut client = self.pool.get().await.map_err(failed)?;
            let tx = client.transaction().await.map_err(failed)?;
            trust_lock(&*tx, tenant.as_str()).await?;
            if level_in(&*tx, tenant.as_str(), &who).await? < Level::Maintainer {
                return Err(Refused::NotMaintainer.into());
            }
            if who == *subject {
                return Err(Refused::OwnLimit.into());
            }
            let at_ms = now_ms(self.clock.as_ref()).map_err(RecordError::Store)?;
            let limit = running_on(&*tx, tenant.as_str(), subject, at_ms).await?.ok_or(Refused::NotLimited)?;
            let key = signed(limit.report).map_err(RecordError::Store)?;
            let row = tx.query_opt(&format!("SELECT {COLUMNS} FROM mek_vouch WHERE id = $1 FOR UPDATE"), &[&key]).await.map_err(failed)?;
            let found = row.as_ref().map(entry).transpose().map_err(RecordError::Store)?.flatten();
            let Some(entry) = found else { return Err(Refused::Unknown(limit.report).into()) };
            action::pg::append_in(&*tx, self.clock.as_ref(), &entry.lifting(by)?).await.map_err(|e| RecordError::Store(e.to_string()))?;
            tx.execute(
                "UPDATE mek_vouch SET lifted_by = $2, lifted_at_ms = $3 WHERE id = $1",
                &[&key, &who.as_str(), &signed(at_ms).map_err(RecordError::Store)?],
            )
            .await
            .map_err(failed)?;
            tx.commit().await.map_err(failed)?;
            Ok(limit)
        })
    }
}
