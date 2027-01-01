//! Postgres [`Store`], over `mek-db`'s pool (migration `000023_trust_ladder`). A change runs in a READ
//! COMMITTED transaction, set here, that first takes the tenant's advisory lock, so the changes in one
//! tenant are serialized; it then reads the levels it needs, appends its entry to `mek_action` and
//! writes the level, and commits both or neither. A level this build doesn't know, written by a newer
//! mek, reads as [`Level::Unknown`]: it grants nothing, its person is not changed here, and its tenant
//! is not founded again. GitHub's ids (migration `000032_trust_github_ids`) are written by `found` on the
//! first owner's row, in its transaction, by a grant that names the account (`change_as`, `accept_transfer_as`)
//! on that person's, in the grant's, and by an operator's `bind_owner`; any other write of a row sets `level`
//! alone and keeps them. The version before writes rows without them.

use super::{
    Accepted, Account, AccountStore, Bind, ChangeError, GithubId, Ladder, Level, Plan, Refused, Rows, Seen, Store, StoreError, Transfer,
    VERB, agents_of, capped, judge_account, judge_bind, plan_change, plan_found, plan_undo, split, target, transfer,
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

    /// Runs `step` inside one transaction holding the tenant's lock, committed when it succeeds.
    async fn locked<R, F>(&self, tenant: &Name, step: F) -> Result<R, ChangeError>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<R, ChangeError>,
    {
        let failed = |e: String| ChangeError::Store(e);
        let mut client = self.pool.get().await.map_err(|e| failed(e.to_string()))?;
        let tx =
            client.build_transaction().isolation_level(IsolationLevel::ReadCommitted).start().await.map_err(|e| failed(e.to_string()))?;
        tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &tenant.as_str()])
            .await
            .map_err(|e| failed(e.to_string()))?;
        let out = step(&*tx).await?;
        tx.commit().await.map_err(|e| failed(e.to_string()))?;
        Ok(out)
    }

    /// Runs `plan` on the levels it reads, inside one transaction holding the tenant's lock.
    async fn changing<F>(&self, tenant: &Name, plan: F) -> Result<Entry, ChangeError>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<Plan, ChangeError>,
    {
        self.locked(tenant, async |tx| self.write(tx, tenant, plan(tx).await?).await).await
    }

    /// Writes what `plan` decided, in the caller's transaction.
    async fn write(&self, tx: &Transaction<'_>, tenant: &Name, plan: Plan) -> Result<Entry, ChangeError> {
        let failed = |e: String| ChangeError::Store(e);
        let entry = action::pg::append_in(tx, self.clock.as_ref(), &plan.action).await?;
        tx.execute(
            "INSERT INTO mek_trust (tenant, subject, level) VALUES ($1, $2, $3) \
             ON CONFLICT (tenant, subject) DO UPDATE SET level = EXCLUDED.level",
            &[&tenant.as_str(), &plan.who.as_str(), &plan.to.name()],
        )
        .await
        .map_err(|e| failed(e.to_string()))?;
        // Its person's agents lowered with it: each an entry of its own, in this transaction.
        for agent in &plan.lowered {
            action::pg::append_in(tx, self.clock.as_ref(), &agent.action).await?;
            tx.execute(
                "UPDATE mek_trust SET level = $3 WHERE tenant = $1 AND subject = $2",
                &[&tenant.as_str(), &agent.who.as_str(), &agent.to.name()],
            )
            .await
            .map_err(|e| failed(e.to_string()))?;
        }
        if let Some(ended) = &plan.ended {
            action::pg::append_in(tx, self.clock.as_ref(), ended).await?;
            delete_transfer(tx, tenant).await.map_err(failed)?;
        }
        Ok(entry)
    }
}

/// The tenant's open transfer.
async fn transfer_of(c: &impl GenericClient, tenant: &Name) -> Result<Option<Transfer>, String> {
    let sql = "SELECT from_owner, to_owner, entry_id FROM mek_trust_transfer WHERE tenant = $1";
    let row = c.query_opt(sql, &[&tenant.as_str()]).await.map_err(|e| e.to_string())?;
    let Some(r) = row else { return Ok(None) };
    let name = |i: usize| Name::new(r.get::<_, &str>(i)).map_err(|e| e.to_string());
    let entry = u64::try_from(r.get::<_, i64>(2)).map_err(|e| e.to_string())?;
    Ok(Some(Transfer { from: name(0)?, to: name(1)?, entry }))
}

async fn delete_transfer(c: &impl GenericClient, tenant: &Name) -> Result<(), String> {
    c.execute("DELETE FROM mek_trust_transfer WHERE tenant = $1", &[&tenant.as_str()]).await.map(|_| ()).map_err(|e| e.to_string())
}

/// The tenant's owner: the one row the partial unique index allows.
async fn owner_of(c: &impl GenericClient, tenant: &Name) -> Result<Option<Name>, String> {
    let sql = "SELECT subject FROM mek_trust WHERE tenant = $1 AND level = 'owner'";
    let row = c.query_opt(sql, &[&tenant.as_str()]).await.map_err(|e| e.to_string())?;
    row.map(|r| Name::new(r.get::<_, &str>(0)).map_err(|e| e.to_string())).transpose()
}

/// Sets `who`'s level in `tenant`: a statement of its own, so that the index of one owner holds at each.
async fn set_level(c: &impl GenericClient, tenant: &Name, who: &Name, level: Level) -> Result<(), String> {
    let sql = "UPDATE mek_trust SET level = $3 WHERE tenant = $1 AND subject = $2";
    match c.execute(sql, &[&tenant.as_str(), &who.as_str(), &level.name()]).await.map_err(|e| e.to_string())? {
        1 => Ok(()),
        n => Err(format!("{who} has {n} rows of levels in {tenant}")),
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
    let transfer = if split(who).is_some() { None } else { transfer_of(c, tenant).await? };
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
    Ok(Seen { person, agents, transfer })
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

/// An id as a column holds it: `None` for NULL, and for a value that is no id, which nothing here writes.
fn id_in(r: &mek_db::pg::tokio_postgres::Row, i: usize) -> Option<GithubId> {
    r.get::<_, Option<i64>>(i).and_then(GithubId::stored)
}

/// What a read with ids sees of `tenant`, in one statement: its rows, their tenant ids, and `who`'s row.
async fn rows_of(c: &impl GenericClient, tenant: &Name, who: &Name) -> Result<Rows, String> {
    let sql = "SELECT subject, level, github_id, tenant_github_id FROM mek_trust WHERE tenant = $1";
    let rows = c.query(sql, &[&tenant.as_str()]).await.map_err(|e| e.to_string())?;
    let mut out = Rows { any: !rows.is_empty(), tenant_ids: Vec::new(), who: None };
    for r in &rows {
        out.tenant_ids.extend(id_in(r, 3));
        if r.get::<_, &str>(0) == who.as_str() {
            out.who = Some((Level::stored(r.get::<_, &str>(1)), id_in(r, 2)));
        }
    }
    Ok(out)
}

/// Stores `id` as `who`'s account; the tenant's id on the row stays.
async fn bind(c: &impl GenericClient, tenant: &Name, who: &Name, id: GithubId) -> Result<(), String> {
    let sql = "UPDATE mek_trust SET github_id = $3 WHERE tenant = $1 AND subject = $2";
    c.execute(sql, &[&tenant.as_str(), &who.as_str(), &id.get()]).await.map(|_| ()).map_err(|e| e.to_string())
}

/// Stores both accounts' ids on the owner's row.
async fn bind_both(c: &impl GenericClient, tenant: &Account, owner: &Account) -> Result<(), String> {
    let sql = "UPDATE mek_trust SET github_id = $3, tenant_github_id = $4 WHERE tenant = $1 AND subject = $2";
    let (owner_id, tenant_id) = (owner.id.get(), tenant.id.get());
    c.execute(sql, &[&tenant.login.as_str(), &owner.login.as_str(), &owner_id, &tenant_id]).await.map(|_| ()).map_err(|e| e.to_string())
}

/// The rows of `tenant`, or of every tenant, as [`Store::ladders`] gives them. Sorted here: the database's
/// collation may order names otherwise.
async fn ladders_of(c: &impl GenericClient, tenant: Option<&Name>) -> Result<Vec<Ladder>, String> {
    let sql = "SELECT subject, level, github_id, tenant_github_id, tenant FROM mek_trust WHERE $1::text IS NULL OR tenant = $1";
    let rows = c.query(sql, &[&tenant.map(Name::as_str)]).await.map_err(|e| e.to_string())?;
    let name = |text: &str| Name::new(text).map_err(|e| e.to_string());
    let mut all = BTreeMap::new();
    for r in &rows {
        all.insert((name(r.get(4))?, name(r.get(0))?), (Level::stored(r.get(1)), id_in(r, 2), id_in(r, 3)));
    }
    let mut out: BTreeMap<Name, Ladder> = BTreeMap::new();
    for ((tenant, who), (level, id, tenant_id)) in all {
        out.entry(tenant.clone()).or_insert_with(|| Ladder::new(tenant)).add(who, level, id, tenant_id);
    }
    Ok(out.into_values().collect())
}

/// Whether anyone in `tenant` has a level stored, known or not.
async fn any_in(c: &impl GenericClient, tenant: &Name) -> Result<bool, String> {
    let row = c.query_opt("SELECT 1 FROM mek_trust WHERE tenant = $1 LIMIT 1", &[&tenant.as_str()]).await.map_err(|e| e.to_string())?;
    Ok(row.is_some())
}

impl AccountStore for PgStore {
    fn level_of_account<'a>(&'a self, tenant: &'a Account, who: &'a Account) -> BoxFut<'a, Result<Level, ChangeError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(|e| ChangeError::Store(e.to_string()))?;
            let rows = rows_of(&**client, &tenant.login, &who.login).await.map_err(ChangeError::Store)?;
            Ok(judge_account(tenant, who, &rows)?)
        })
    }

    fn found<'a>(&'a self, tenant: &'a Account, owner: &'a Account) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(self.locked(&tenant.login, async |tx| {
            let failed = |e: String| ChangeError::Store(e);
            let rows = rows_of(tx, &tenant.login, &owner.login).await.map_err(failed)?;
            if rows.any {
                if rows.tenant_ids.iter().any(|id| *id != tenant.id) {
                    return Err(Refused::OtherTenant(tenant.login.clone()).into());
                }
                return Err(Refused::Founded(tenant.login.clone()).into());
            }
            let entry = self.write(tx, &tenant.login, plan_found(&tenant.login, &owner.login)?).await?;
            bind_both(tx, tenant, owner).await.map_err(failed)?;
            Ok(entry)
        }))
    }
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

    fn change_as<'a>(
        &'a self,
        tenant: &'a Name,
        by: &'a Principal,
        who: &'a Name,
        to: Level,
        ids: Option<Bind>,
    ) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(self.locked(tenant, async move |tx| {
            let failed = ChangeError::Store;
            let by_level = level_of(tx, tenant, by.user()).await.map_err(failed)?;
            let from = level_of(tx, tenant, who).await.map_err(failed)?;
            let seen = seen_of(tx, tenant, who).await.map_err(failed)?;
            let plan = plan_change(tenant, by, by_level, who, from, to, &seen)?;
            let ids = ids.filter(|_| to > from);
            if let Some(ids) = ids {
                judge_bind(tenant, who, &rows_of(tx, tenant, who).await.map_err(failed)?, ids)?;
            }
            let entry = self.write(tx, tenant, plan).await?;
            if let Some(ids) = ids {
                bind(tx, tenant, who, ids.who).await.map_err(failed)?;
            }
            Ok(entry)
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

    fn transfer<'a>(&'a self, tenant: &'a Name) -> BoxFut<'a, Result<Option<Transfer>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(|e| StoreError::Store(e.to_string()))?;
            transfer_of(&**client, tenant).await.map_err(StoreError::Store)
        })
    }

    fn start_transfer<'a>(&'a self, tenant: &'a Name, by: &'a Principal, to: &'a Name) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(self.locked(tenant, async move |tx| {
            let failed = ChangeError::Store;
            let by_level = level_of(tx, tenant, by.user()).await.map_err(failed)?;
            let to_level = level_of(tx, tenant, to).await.map_err(failed)?;
            let action = transfer::plan_start(tenant, by, by_level, to, to_level)?;
            let entry = action::pg::append_in(tx, self.clock.as_ref(), &action).await?;
            let sql = "INSERT INTO mek_trust_transfer (tenant, from_owner, to_owner, entry_id) VALUES ($1, $2, $3, $4) \
                       ON CONFLICT (tenant) DO UPDATE SET from_owner = EXCLUDED.from_owner, to_owner = EXCLUDED.to_owner, \
                       entry_id = EXCLUDED.entry_id";
            let id = i64::try_from(entry.id).map_err(|e| failed(e.to_string()))?;
            tx.execute(sql, &[&tenant.as_str(), &by.user().as_str(), &to.as_str(), &id]).await.map_err(|e| failed(e.to_string()))?;
            Ok(entry)
        }))
    }

    fn withdraw_transfer<'a>(&'a self, tenant: &'a Name, by: &'a Principal) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(self.locked(tenant, async move |tx| {
            let failed = ChangeError::Store;
            let by_level = level_of(tx, tenant, by.user()).await.map_err(failed)?;
            let open = transfer_of(tx, tenant).await.map_err(failed)?;
            let action = transfer::plan_withdraw(tenant, by, by_level, open.as_ref())?;
            let entry = action::pg::append_in(tx, self.clock.as_ref(), &action).await?;
            delete_transfer(tx, tenant).await.map_err(failed)?;
            Ok(entry)
        }))
    }

    fn accept_transfer_as<'a>(
        &'a self,
        tenant: &'a Name,
        by: &'a Principal,
        ids: Option<Bind>,
    ) -> BoxFut<'a, Result<Accepted, ChangeError>> {
        Box::pin(self.locked(tenant, async move |tx| {
            let failed = ChangeError::Store;
            let by_level = level_of(tx, tenant, by.user()).await.map_err(failed)?;
            let open = transfer_of(tx, tenant).await.map_err(failed)?;
            let owner = owner_of(tx, tenant).await.map_err(failed)?;
            // Under the tenant's lock every change of this level is committed, or not begun.
            let later = match &open {
                Some(t) => action::pg::later_in(tx, VERB, &target(tenant, by.user()), t.entry).await.map_err(failed)?,
                None => None,
            };
            let plan = transfer::plan_accept(tenant, by, by_level, open.as_ref(), owner.as_ref(), later)?;
            if let Some(ids) = ids {
                judge_bind(tenant, by.user(), &rows_of(tx, tenant, by.user()).await.map_err(failed)?, ids)?;
            }
            let entry = action::pg::append_in(tx, self.clock.as_ref(), &plan.entry).await?;
            let demoted = action::pg::append_in(tx, self.clock.as_ref(), &plan.demote.1).await?;
            let promoted = action::pg::append_in(tx, self.clock.as_ref(), &plan.promote.1).await?;
            // The old owner first: the index `mek_trust_one_owner` allows one owner at each statement, so
            // the new one is raised only once the old one is not an owner.
            set_level(tx, tenant, &plan.demote.0, Level::Maintainer).await.map_err(failed)?;
            set_level(tx, tenant, &plan.promote.0, Level::Owner).await.map_err(failed)?;
            if let Some(ids) = ids {
                bind(tx, tenant, by.user(), ids.who).await.map_err(failed)?;
            }
            delete_transfer(tx, tenant).await.map_err(failed)?;
            Ok(Accepted { entry, demoted, promoted })
        }))
    }

    fn ladders(&self) -> BoxFut<'_, Result<Vec<Ladder>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(|e| StoreError::Store(e.to_string()))?;
            ladders_of(&**client, None).await.map_err(StoreError::Store)
        })
    }

    fn bind_owner<'a>(&'a self, tenant: &'a Account, owner: &'a Account) -> BoxFut<'a, Result<(), ChangeError>> {
        Box::pin(self.locked(&tenant.login, async |tx| {
            let ladder = ladders_of(tx, Some(&tenant.login)).await.map_err(ChangeError::Store)?.pop();
            ladder.unwrap_or_else(|| Ladder::new(tenant.login.clone())).may_bind_owner(tenant, owner)?;
            bind_both(tx, tenant, owner).await.map_err(ChangeError::Store)
        }))
    }
}

#[cfg(any(test, feature = "conformance"))]
impl super::conformance::VersionBefore for PgStore {
    fn found_before<'a>(&'a self, tenant: &'a Name, owner: &'a Name) -> BoxFut<'a, Result<Entry, ChangeError>> {
        // The version before's statements: it reads `mek_trust` and inserts the owner's row by naming its three columns.
        Box::pin(self.changing(tenant, async |tx| {
            if any_in(tx, tenant).await.map_err(ChangeError::Store)? {
                return Err(Refused::Founded(tenant.clone()).into());
            }
            plan_found(tenant, owner)
        }))
    }

    fn change_before<'a>(
        &'a self,
        tenant: &'a Name,
        by: &'a Principal,
        who: &'a Name,
        to: Level,
    ) -> BoxFut<'a, Result<Entry, ChangeError>> {
        Box::pin(self.changing(tenant, async move |tx| {
            let by_level = level_of(tx, tenant, by.user()).await.map_err(ChangeError::Store)?;
            let from = level_of(tx, tenant, who).await.map_err(ChangeError::Store)?;
            let seen = Seen { transfer: None, ..seen_of(tx, tenant, who).await.map_err(ChangeError::Store)? };
            plan_change(tenant, by, by_level, who, from, to, &seen)
        }))
    }
}
