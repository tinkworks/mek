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
//! which leaves queued ones out; [`Store::queue`] asks for that one. One author's reports in a project are
//! counted under an advisory lock of the author, so two at once can't both pass the limit.
//!
//! A row of a kind this build doesn't know (a newer mek wrote it) is skipped by [`Store::about`] and
//! is unknown to [`Store::retract`]. While it stands it still holds its author's place.

use super::{
    Entry, Hidden, Kind, MAX_LIST, MAX_REPORTS, Name, Principal, Project, QUEUED, RecordError, Refused, Statement, Store, StoreError,
    author, now_ms, person,
};
use crate::action;
use crate::store::Scope;
use mek_core::cache::BoxFut;
use mek_core::clock::SharedClock;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::Row;

/// The first key of an author's advisory lock in a project; the second is the `hashtext` of their name.
const LOCK: i32 = 1_505_733_266;

const COLUMNS: &str = "id, at_ms, tenant, repository, kind, author, subject, reason, retracted_at_ms, hidden_by, hidden_at_ms";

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
    };
    let retracted: Option<i64> = row.get("retracted_at_ms");
    let hidden = match (row.get::<_, Option<&str>>("hidden_by"), row.get::<_, Option<i64>>("hidden_at_ms")) {
        (Some(by), Some(at)) => {
            Some(Hidden { by: Name::new(by).map_err(|e| e.to_string())?, at_ms: u64::try_from(at).map_err(|e| e.to_string())? })
        }
        _ => None,
    };
    Ok(Some(Entry {
        id: unsigned(row, "id")?,
        at_ms: unsigned(row, "at_ms")?,
        statement,
        retracted_at_ms: retracted.map(u64::try_from).transpose().map_err(|e| e.to_string())?,
        hidden,
    }))
}

impl Store for PgStore {
    fn record<'a>(&'a self, statement: &'a Statement) -> BoxFut<'a, Result<Entry, RecordError>> {
        Box::pin(async move {
            statement.check()?;
            let s = statement;
            let mut client = self.pool.get().await.map_err(failed)?;
            let at_ms = now_ms(self.clock.as_ref()).map_err(RecordError::Store)?;
            let tx = client.transaction().await.map_err(failed)?;
            let key = format!("{}/{}/{}", s.project.owner(), s.project.name(), s.author);
            tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &key]).await.map_err(failed)?;
            if s.kind == Kind::Report {
                let reports = tx
                    .query_one(
                        "SELECT count(*) FROM mek_vouch WHERE tenant = $1 AND repository = $2 AND author = $3 AND kind IN ('report', $4)",
                        &[&s.project.owner(), &s.project.name(), &s.author.as_str(), &QUEUED],
                    )
                    .await
                    .map_err(failed)?;
                if usize::try_from(reports.get::<_, i64>(0)).map_err(failed)? >= MAX_REPORTS {
                    return Err(Refused::TooManyReports.into());
                }
            }
            let row = tx
                .query_opt(
                    "INSERT INTO mek_vouch (at_ms, tenant, repository, kind, author, subject, reason) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7) \
                     ON CONFLICT (tenant, repository, author, subject) WHERE retracted_at_ms IS NULL DO NOTHING RETURNING id",
                    &[
                        &signed(at_ms).map_err(RecordError::Store)?,
                        &s.project.owner(),
                        &s.project.name(),
                        &s.stored_kind(),
                        &s.author.as_str(),
                        &s.subject.as_str(),
                        &s.reason,
                    ],
                )
                .await
                .map_err(failed)?;
            if let Some(row) = row {
                tx.commit().await.map_err(failed)?;
                return Ok(Entry {
                    id: unsigned(&row, "id").map_err(RecordError::Store)?,
                    at_ms,
                    statement: s.clone(),
                    retracted_at_ms: None,
                    hidden: None,
                });
            }
            let standing = tx
                .query_opt(
                    "SELECT id FROM mek_vouch \
                     WHERE tenant = $1 AND repository = $2 AND author = $3 AND subject = $4 AND retracted_at_ms IS NULL",
                    &[&s.project.owner(), &s.project.name(), &s.author.as_str(), &s.subject.as_str()],
                )
                .await
                .map_err(failed)?;
            match standing {
                Some(row) => Err(Refused::Standing(unsigned(&row, "id").map_err(RecordError::Store)?).into()),
                // It was retracted between the insert and this read: the author may try again.
                None => Err(RecordError::Store("the standing statement changed while recording; try again".into())),
            }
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
            let at_ms = now_ms(self.clock.as_ref()).map_err(RecordError::Store)?;
            action::pg::append_in(&*tx, self.clock.as_ref(), &entry.moderation(by, hide)?)
                .await
                .map_err(|e| RecordError::Store(e.to_string()))?;
            let (who, at) = if hide { (Some(author(by)?), Some(signed(at_ms).map_err(RecordError::Store)?)) } else { (None, None) };
            tx.execute(
                "UPDATE mek_vouch SET hidden_by = $2, hidden_at_ms = $3 WHERE id = $1",
                &[&key, &who.as_ref().map(Name::as_str), &at],
            )
            .await
            .map_err(failed)?;
            tx.commit().await.map_err(failed)?;
            entry.hidden = who.map(|by| Hidden { by, at_ms });
            Ok(entry)
        })
    }

    fn about<'a>(
        &'a self,
        project: &'a Project,
        subject: &'a Name,
        limit: usize,
        hidden: bool,
    ) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let err = |e: String| StoreError::Store(e);
            let subject = person(subject).map_err(|e| err(e.to_string()))?;
            let limit = i64::try_from(limit.min(MAX_LIST)).map_err(|e| err(e.to_string()))?;
            let client = self.pool.get().await.map_err(|e| err(e.to_string()))?;
            // Rows of a kind this build doesn't know are skipped, so ask for the kinds it does.
            let kinds: Vec<&str> = Kind::ALL.iter().map(|k| k.name()).collect();
            let shown = if hidden { "" } else { " AND hidden_at_ms IS NULL" };
            let rows = client
                .query(
                    &format!(
                        "SELECT {COLUMNS} FROM mek_vouch WHERE tenant = $1 AND repository = $2 AND subject = $3 AND kind = ANY($4){shown} \
                         ORDER BY id DESC LIMIT $5"
                    ),
                    &[&project.owner(), &project.name(), &subject.as_str(), &kinds, &limit],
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

    fn queue<'a>(&'a self, project: &'a Project, limit: usize) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let err = |e: String| StoreError::Store(e);
            let limit = i64::try_from(limit.min(MAX_LIST)).map_err(|e| err(e.to_string()))?;
            let client = self.pool.get().await.map_err(|e| err(e.to_string()))?;
            let rows = client
                .query(
                    &format!(
                        "SELECT {COLUMNS} FROM mek_vouch WHERE tenant = $1 AND repository = $2 AND kind = $3 ORDER BY id DESC LIMIT $4"
                    ),
                    &[&project.owner(), &project.name(), &QUEUED, &limit],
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
}
