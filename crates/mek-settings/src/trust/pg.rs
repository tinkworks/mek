//! Postgres [`Store`], over `mek-db`'s pool (migration `000023_trust_ladder`). A change runs in a READ
//! COMMITTED transaction, set here, that first takes the tenant's advisory lock, so the changes in one
//! tenant are serialized; it then reads the levels it needs, appends its entry to `mek_action` and
//! writes the level, and commits both or neither. A level this build doesn't know, written by a newer
//! mek, reads as [`Level::Unknown`]: it grants nothing, its person is not changed here, and its tenant
//! is not founded again.

use super::{
    ChangeError, Level, Plan, Refused, Seen, Store, StoreError, VERB, agents_of, capped, plan_change, plan_found, plan_undo, split,
};
use crate::action::{self, Entry, Name, Principal};
use mek_core::cache::BoxFut;
use mek_core::clock::SharedClock;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::{GenericClient, IsolationLevel, Transaction};
use std::collections::BTreeMap;

/// The first key of the tenant's advisory lock; the second is the tenant's `hashtext`.
pub(crate) const LOCK: i32 = 1_505_733_265;

pub struct PgStore {
    pool: Pool,
    clock: SharedClock,
}

impl PgStore {
    /// `clock` stamps the entries this store appends to the action log, as [`action::PgStore`]'s does.
    pub fn new(pool: Pool, clock: SharedClock) -> Self {
        PgStore { pool, clock }
    }

    /// Runs `plan` on the levels it reads, inside one transaction holding the tenant's lock.
    async fn changing<F>(&self, tenant: &Name, plan: F) -> Result<Entry, ChangeError>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<Plan, ChangeError>,
    {
        let failed = |e: String| ChangeError::Store(e);
        let mut client = self.pool.get().await.map_err(|e| failed(e.to_string()))?;
        let tx =
            client.build_transaction().isolation_level(IsolationLevel::ReadCommitted).start().await.map_err(|e| failed(e.to_string()))?;
        tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &tenant.as_str()])
            .await
            .map_err(|e| failed(e.to_string()))?;
        let plan = plan(&*tx).await?;
        let entry = action::pg::append_in(&*tx, self.clock.as_ref(), &plan.action).await?;
        tx.execute(
            "INSERT INTO mek_trust (tenant, subject, level) VALUES ($1, $2, $3) \
             ON CONFLICT (tenant, subject) DO UPDATE SET level = EXCLUDED.level",
            &[&tenant.as_str(), &plan.who.as_str(), &plan.to.name()],
        )
        .await
        .map_err(|e| failed(e.to_string()))?;
        // Its person's agents lowered with it: each an entry of its own, in this transaction.
        for agent in &plan.lowered {
            action::pg::append_in(&*tx, self.clock.as_ref(), &agent.action).await?;
            tx.execute(
                "UPDATE mek_trust SET level = $3 WHERE tenant = $1 AND subject = $2",
                &[&tenant.as_str(), &agent.who.as_str(), &agent.to.name()],
            )
            .await
            .map_err(|e| failed(e.to_string()))?;
        }
        tx.commit().await.map_err(|e| failed(e.to_string()))?;
        Ok(entry)
    }
}

/// `who`'s level in `tenant`.
async fn level_of(c: &impl GenericClient, tenant: &Name, who: &Name) -> Result<Level, String> {
    let row = c
        .query_opt("SELECT level FROM mek_trust WHERE tenant = $1 AND subject = $2", &[&tenant.as_str(), &who.as_str()])
        .await
        .map_err(|e| e.to_string())?;
    Ok(row.map_or(Level::Stranger, |r| Level::stored(r.get::<_, &str>(0))))
}

/// What `who` may do: the stored level, and for an agent's name no more than its person's.
async fn effective_of(c: &impl GenericClient, tenant: &Name, who: &Name) -> Result<Level, String> {
    let stored = level_of(c, tenant, who).await?;
    match person_of(c, tenant, who).await? {
        Some(person) => Ok(capped(stored, person)),
        None => Ok(stored),
    }
}

/// The level of the person an agent's name belongs to; `None` for a person's name.
async fn person_of(c: &impl GenericClient, tenant: &Name, who: &Name) -> Result<Option<Level>, String> {
    let Some((_, person)) = split(who) else { return Ok(None) };
    match Name::new(person) {
        Ok(person) => level_of(c, tenant, &person).await.map(Some),
        Err(_) => Ok(Some(Level::Unknown)),
    }
}

/// What a change of `who` reads around it: its person's level for an agent's name, else the stored
/// levels of its agents.
async fn seen_of(c: &impl GenericClient, tenant: &Name, who: &Name) -> Result<Seen, String> {
    let person = person_of(c, tenant, who).await?;
    let agents = if split(who).is_some() {
        Vec::new()
    } else {
        let rows =
            c.query("SELECT subject, level FROM mek_trust WHERE tenant = $1", &[&tenant.as_str()]).await.map_err(|e| e.to_string())?;
        let mut all = Vec::with_capacity(rows.len());
        for r in &rows {
            all.push((Name::new(r.get::<_, &str>(0)).map_err(|e| e.to_string())?, Level::stored(r.get::<_, &str>(1))));
        }
        agents_of(all.iter().map(|(w, l)| (w, *l)), who)
    };
    Ok(Seen { person, agents })
}

/// Everyone in `tenant` at a level other than stranger, by name, [`Level::Unknown`] included.
async fn members_of(c: &impl GenericClient, tenant: &Name) -> Result<Vec<(Name, Level)>, String> {
    let rows = c
        .query("SELECT subject, level FROM mek_trust WHERE tenant = $1 ORDER BY subject", &[&tenant.as_str()])
        .await
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        let who = Name::new(r.get::<_, &str>(0)).map_err(|e| e.to_string())?;
        let level = match person_of(c, tenant, &who).await? {
            Some(person) => capped(Level::stored(r.get::<_, &str>(1)), person),
            None => Level::stored(r.get::<_, &str>(1)),
        };
        if level != Level::Stranger {
            out.push((who, level));
        }
    }
    Ok(out)
}

/// Whether anyone in `tenant` has a level stored, known or not.
async fn any_in(c: &impl GenericClient, tenant: &Name) -> Result<bool, String> {
    let row = c.query_opt("SELECT 1 FROM mek_trust WHERE tenant = $1 LIMIT 1", &[&tenant.as_str()]).await.map_err(|e| e.to_string())?;
    Ok(row.is_some())
}

impl Store for PgStore {
    fn level<'a>(&'a self, tenant: &'a Name, who: &'a Name) -> BoxFut<'a, Result<Level, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(|e| StoreError::Store(e.to_string()))?;
            effective_of(&**client, tenant, who).await.map_err(StoreError::Store)
        })
    }

    fn members<'a>(&'a self, tenant: &'a Name) -> BoxFut<'a, Result<Vec<(Name, Level)>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(|e| StoreError::Store(e.to_string()))?;
            members_of(&**client, tenant).await.map_err(StoreError::Store)
        })
    }

    fn found<'a>(&'a self, tenant: &'a Name, owner: &'a Name) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(self.changing(tenant, async |tx| {
            if any_in(tx, tenant).await.map_err(ChangeError::Store)? {
                return Err(Refused::Founded(tenant.clone()).into());
            }
            plan_found(tenant, owner)
        }))
    }

    fn change<'a>(&'a self, tenant: &'a Name, by: &'a Principal, who: &'a Name, to: Level) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(self.changing(tenant, async move |tx| {
            let by_level = level_of(tx, tenant, by.user()).await.map_err(ChangeError::Store)?;
            let from = level_of(tx, tenant, who).await.map_err(ChangeError::Store)?;
            let seen = seen_of(tx, tenant, who).await.map_err(ChangeError::Store)?;
            plan_change(tenant, by, by_level, who, from, to, &seen)
        }))
    }

    fn undo<'a>(&'a self, tenant: &'a Name, by: &'a Principal, id: u64) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(self.changing(tenant, async move |tx| {
            let entry = action::pg::get_in(tx, id).await.map_err(ChangeError::Store)?.ok_or(Refused::NotAChange(id))?;
            // The two levels an undo reads: its subject's and its actor's.
            let mut levels = BTreeMap::new();
            if let Some(who) = super::subject(tenant, &entry.action.target) {
                levels.insert(who.clone(), level_of(tx, tenant, &who).await.map_err(ChangeError::Store)?);
            }
            levels.insert(by.user().clone(), level_of(tx, tenant, by.user()).await.map_err(ChangeError::Store)?);
            // Under the tenant's lock every later change of this level is committed, or not begun.
            let later = action::pg::later_in(tx, VERB, &entry.action.target, entry.id).await.map_err(ChangeError::Store)?;
            let seen = match super::subject(tenant, &entry.action.target) {
                Some(who) => seen_of(tx, tenant, &who).await.map_err(ChangeError::Store)?,
                None => Seen::default(),
            };
            plan_undo(tenant, by, &entry, later, &seen, |w| levels.get(w).copied().unwrap_or(Level::Stranger))
        }))
    }
}
