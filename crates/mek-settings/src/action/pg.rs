//! Postgres [`Store`], over `mek-db`'s pool (migration `000011_actions`). An append that follows an
//! action runs in a READ COMMITTED transaction, set here, not taken from the server's default. It
//! first updates the action's row (its `followers` counter): that is the lock, and it holds under any
//! isolation level, because a second update of the same row waits for the first transaction and then
//! sees its commit (or, under a stricter level, fails). Only then does it read the clock and the
//! action's followers, check the step with [`State::next`] and insert, so two steps on one action
//! never both pass and their times follow the order they were taken in.
//!
//! A row this build can't read because a newer mek wrote it (a step or an exception it doesn't know)
//! is skipped by [`Store::get`] and [`Store::log`]; [`Store::state`] of an action that has one is
//! [`State::Unknown`], so a purge a newer mek completed never shows as cancellable; an append that would follow one
//! fails, since its rules are unknown here. A row that is malformed in a way no mek writes is an error.

use super::{Action, AppendError, Entry, Exception, MAX_LOG, Name, Principal, Refused, State, Step, Store, StoreError, at_ms, chained};
use mek_core::cache::BoxFut;
use mek_core::clock::{Clock, SharedClock};
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::{GenericClient, IsolationLevel, Row};

const COLUMNS: &str = "id, at_ms, person, agent, grant_name, what, target, step, of_id, undo, exception, wait_ms";

pub struct PgStore {
    pool: Pool,
    clock: SharedClock,
}

impl PgStore {
    pub fn new(pool: Pool, clock: SharedClock) -> Self {
        PgStore { pool, clock }
    }
}

fn store(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn name(text: String) -> Result<Name, String> {
    Name::new(&text).map_err(store)
}

fn id(row: &Row, column: &str) -> Result<u64, String> {
    u64::try_from(row.get::<_, i64>(column)).map_err(store)
}

fn of(row: &Row) -> Result<u64, String> {
    let of: Option<i64> = row.get("of_id");
    u64::try_from(of.ok_or("a step without `of_id`")?).map_err(store)
}

/// The entry in `row`; `None` if a newer mek wrote a step or an exception this build doesn't know.
fn entry(row: &Row) -> Result<Option<Entry>, String> {
    let person = name(row.get("person"))?;
    let agent: Option<String> = row.get("agent");
    let grant: Option<String> = row.get("grant_name");
    let principal = match (agent, grant) {
        (None, None) => Principal::person(person),
        (Some(agent), Some(grant)) => Principal::agent(name(agent)?, person, name(grant)?),
        _ => return Err("an agent without its grant".into()),
    };
    let undo = || row.get::<_, Option<String>>("undo").ok_or("a reversible action without its undo");
    let step = match row.get::<_, String>("step").as_str() {
        "done" => Step::Done { undo: undo()? },
        "undo" => Step::Undo { of: of(row)?, undo: undo()? },
        "request" => {
            let exception: Option<String> = row.get("exception");
            let Some(exception) = exception.as_deref().map(Exception::named) else { return Err("a request without its exception".into()) };
            let Some(exception) = exception else { return Ok(None) };
            let wait_ms: Option<i64> = row.get("wait_ms");
            Step::Request { exception, wait_ms: u64::try_from(wait_ms.ok_or("a request without its wait")?).map_err(store)? }
        }
        "confirm" => Step::Confirm { of: of(row)? },
        "override" => Step::Override { of: of(row)? },
        "complete" => Step::Complete { of: of(row)? },
        "cancel" => Step::Cancel { of: of(row)? },
        _ => return Ok(None),
    };
    Ok(Some(Entry {
        id: id(row, "id")?,
        at_ms: id(row, "at_ms")?,
        action: Action { principal, what: row.get("what"), target: row.get("target"), step },
    }))
}

/// What [`thread`] answers: the entry, if this build can read it, and the followers it can read
/// (`unknown` counts the others).
struct Thread {
    entry: Option<Entry>,
    followers: Vec<Entry>,
    unknown: usize,
}

/// Entry `id` and the entries that follow it, in order; `None` if there is no row `id`. With `lock`,
/// first takes the row's lock by updating it, inside the caller's transaction.
async fn thread(c: &impl GenericClient, id: u64, lock: bool) -> Result<Option<Thread>, String> {
    let key = i64::try_from(id).map_err(store)?;
    if lock && c.execute("UPDATE mek_action SET followers = followers + 1 WHERE id = $1", &[&key]).await.map_err(store)? == 0 {
        return Ok(None);
    }
    let Some(row) = c.query_opt(&format!("SELECT {COLUMNS} FROM mek_action WHERE id = $1"), &[&key]).await.map_err(store)? else {
        return Ok(None);
    };
    let rows = c.query(&format!("SELECT {COLUMNS} FROM mek_action WHERE of_id = $1 ORDER BY id"), &[&key]).await.map_err(store)?;
    let read: Vec<Option<Entry>> = rows.iter().map(entry).collect::<Result<_, _>>()?;
    let unknown = read.iter().filter(|e| e.is_none()).count();
    Ok(Some(Thread { entry: entry(&row)?, followers: read.into_iter().flatten().collect(), unknown }))
}

impl Store for PgStore {
    fn append<'a>(&'a self, action: &'a Action) -> BoxFut<'a, Result<Entry, AppendError>> {
        Box::pin(async move {
            super::check_open(action)?;
            let failed = |e: String| AppendError::Store(e);
            let mut client = self.pool.get().await.map_err(|e| failed(store(e)))?;
            let tx =
                client.build_transaction().isolation_level(IsolationLevel::ReadCommitted).start().await.map_err(|e| failed(store(e)))?;
            let entry = append_in(&*tx, self.clock.as_ref(), action).await?;
            tx.commit().await.map_err(|e| failed(store(e)))?;
            Ok(entry)
        })
    }

    fn get(&self, id: u64) -> BoxFut<'_, Result<Option<Entry>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(|e| StoreError::Store(store(e)))?;
            get_in(&**client, id).await.map_err(StoreError::Store)
        })
    }

    fn state(&self, id: u64) -> BoxFut<'_, Result<Option<State>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(|e| StoreError::Store(store(e)))?;
            let of = async |id: u64| -> Result<Option<State>, StoreError> {
                let Some(Thread { entry: Some(thread), followers, unknown }) =
                    thread(&**client, id, false).await.map_err(StoreError::Store)?
                else {
                    return Ok(None);
                };
                if State::start(&thread.action.step).is_none() {
                    return Ok(None);
                }
                if unknown > 0 {
                    return Ok(Some(State::Unknown));
                }
                State::of(&thread, &followers).map(Some).map_err(|e| StoreError::Store(e.to_string()))
            };
            let Some(first) = of(id).await? else { return Ok(None) };
            let (mut state, mut undos) = (first, Vec::new());
            while let State::Reversible { undone_by: Some(u) } = state {
                undos.push(u);
                state = of(u).await?.ok_or_else(|| StoreError::Store(format!("undo {u} is missing")))?;
                if state == State::Unknown {
                    return Ok(Some(State::Unknown));
                }
            }
            Ok(Some(chained(first, &undos)))
        })
    }

    fn log<'a>(&'a self, target: &'a str, limit: usize) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(|e| StoreError::Store(store(e)))?;
            let limit = i64::try_from(limit.min(MAX_LOG)).map_err(|e| StoreError::Store(store(e)))?;
            let sql = format!("SELECT {COLUMNS} FROM mek_action WHERE target = $1 ORDER BY id DESC LIMIT $2");
            let rows = client.query(&sql, &[&target, &limit]).await.map_err(|e| StoreError::Store(store(e)))?;
            let read: Vec<Option<Entry>> = rows.iter().map(entry).collect::<Result<_, _>>().map_err(StoreError::Store)?;
            Ok(read.into_iter().flatten().collect())
        })
    }
}

/// [`Store::append`] inside the caller's READ COMMITTED transaction, so a domain store
/// ([`crate::trust`]) commits its change and its entry together. Checks the action ([`Action::check`])
/// but allows a reserved verb: only a domain store calls it.
pub(crate) async fn append_in(tx: &impl GenericClient, clock: &dyn Clock, action: &Action) -> Result<Entry, AppendError> {
    action.check().map_err(Refused::from)?;
    let failed = |e: String| AppendError::Store(e);
    let locked = match action.step.of() {
        Some(of) => {
            let t = thread(tx, of, true).await.map_err(failed)?.ok_or(Refused::Unknown(of))?;
            let (Some(thread), 0) = (t.entry, t.unknown) else {
                return Err(failed(format!("action {of} has a step this mek doesn't know")));
            };
            Some((thread, t.followers))
        }
        None => None,
    };
    // The time is read once the lock is held, as the memory store reads it under its mutex.
    let now_ms = at_ms(clock).map_err(failed)?;
    if let Some((thread, followers)) = locked {
        // The entry's id is known only after the insert; the check keeps no state that names it.
        State::of(&thread, &followers)?.next(&thread, action, 0, now_ms)?;
    }
    let id = insert(tx, action, now_ms).await?;
    Ok(Entry { id, at_ms: now_ms, action: action.clone() })
}

/// `append_in` for the issue store (`mek-issues`), inside its transaction: `issue.*` verbs.
pub async fn append_issue_in(tx: &impl GenericClient, clock: &dyn Clock, action: &Action) -> Result<Entry, AppendError> {
    super::check_issue(action)?;
    append_in(tx, clock, action).await
}

/// Entry `id` for the issue store, inside its transaction: one of its own verbs, else `None`.
pub async fn get_issue_in(c: &impl GenericClient, id: u64) -> Result<Option<Entry>, String> {
    Ok(get_in(c, id).await?.filter(|e| e.action.what.starts_with("issue.")))
}

/// `append_in` for the store of strangers' requests, in `mek-server`: `request.*` verbs and the removal of one.
pub async fn append_request_in(tx: &impl GenericClient, clock: &dyn Clock, action: &Action) -> Result<Entry, AppendError> {
    super::check_request(action)?;
    append_in(tx, clock, action).await
}

/// Entry `id` for the store of strangers' requests, inside its transaction: one whose target is its own, else `None`.
pub async fn get_request_in(c: &impl GenericClient, id: u64) -> Result<Option<Entry>, String> {
    Ok(get_in(c, id).await?.filter(|e| e.action.target.starts_with("requests/")))
}

/// Entry `id`, inside the caller's transaction; `None` if there is none this build can read.
pub(crate) async fn get_in(c: &impl GenericClient, id: u64) -> Result<Option<Entry>, String> {
    let key = i64::try_from(id).map_err(store)?;
    let row = c.query_opt(&format!("SELECT {COLUMNS} FROM mek_action WHERE id = $1"), &[&key]).await.map_err(store)?;
    Ok(row.as_ref().map(entry).transpose()?.flatten())
}

/// The first entry after `after` with this `what` on `target`, if any, inside the caller's transaction.
pub(crate) async fn later_in(c: &impl GenericClient, what: &str, target: &str, after: u64) -> Result<Option<u64>, String> {
    let key = i64::try_from(after).map_err(store)?;
    let row = c
        .query_opt("SELECT id FROM mek_action WHERE target = $1 AND what = $2 AND id > $3 ORDER BY id LIMIT 1", &[&target, &what, &key])
        .await
        .map_err(store)?;
    row.map(|r| id(&r, "id")).transpose()
}

/// Inserts `action` at `now_ms`, inside the caller's transaction, and answers its id.
async fn insert(tx: &impl GenericClient, action: &Action, now_ms: u64) -> Result<u64, AppendError> {
    let failed = |e: String| AppendError::Store(e);
    let (agent, grant) = match &action.principal {
        Principal::Person { .. } => (None, None),
        Principal::Agent { agent, grant, .. } => (Some(agent.as_str()), Some(grant.as_str())),
    };
    let (undo, exception, wait_ms) = match &action.step {
        Step::Done { undo } | Step::Undo { undo, .. } => (Some(undo.as_str()), None, None),
        // `check` kept the wait within `bigint`: a failure here is a refusal all the same.
        Step::Request { exception, wait_ms } => {
            (None, Some(exception.name()), Some(i64::try_from(*wait_ms).map_err(|_| Refused::Invalid(super::InvalidAction::Wait))?))
        }
        _ => (None, None, None),
    };
    let of = action.step.of().map(i64::try_from).transpose().map_err(|e| failed(store(e)))?;
    let at = i64::try_from(now_ms).map_err(|e| failed(store(e)))?;
    let row = tx
        .query_one(
            "INSERT INTO mek_action (at_ms, person, agent, grant_name, what, target, step, of_id, undo, exception, wait_ms) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING id",
            &[
                &at,
                &action.principal.user().as_str(),
                &agent,
                &grant,
                &action.what,
                &action.target,
                &action.step.name(),
                &of,
                &undo,
                &exception,
                &wait_ms,
            ],
        )
        .await
        .map_err(|e| failed(store(e)))?;
    u64::try_from(row.get::<_, i64>(0)).map_err(|e| failed(store(e)))
}
