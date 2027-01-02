//! Postgres [`Bookings`] (migrations `000017_machine_bookings` and `000049_booked_at`). A booking locks its tenant's budget row
//! first, so two bookings for one tenant add the month up one after the other. A limit's change and its log entry
//! (migration `000033_limit_log`) go in one transaction.

use std::collections::BTreeSet;
use std::time::Duration;

use mek_core::cache::BoxFut;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::Row;

use super::{Ask, Booked, BookingError, Bookings, LimitEntry, MAX_LIMIT_LOG, SetLimit, Spent, fits, most, valid_id};
use crate::ledger::Budget;
use crate::money::{Cents, Month};

pub struct PgBookings {
    pool: Pool,
}

impl PgBookings {
    pub fn new(pool: Pool) -> Self {
        PgBookings { pool }
    }
}

fn store(e: impl std::fmt::Display) -> BookingError {
    BookingError::Store(e.to_string())
}

fn to_db(c: Cents) -> Result<i64, BookingError> {
    i64::try_from(c.0).map_err(store)
}

fn from_db(v: i64) -> Result<Cents, BookingError> {
    u64::try_from(v).map(Cents).map_err(store)
}

fn parse_month(text: &str) -> Result<Month, BookingError> {
    let bad = || store(format!("a kept month doesn't read: {text:?}"));
    let (y, m) = text.split_once('-').ok_or_else(bad)?;
    Ok(Month { year: y.parse().map_err(|_| bad())?, month: m.parse().map_err(|_| bad())? })
}

const BOOKING: &str = "SELECT id, tenant, job, size, most_cents, month, booked_ms, machine, cost_cents, closed FROM mek_machine_booking";

fn booked(row: &Row) -> Result<Booked, BookingError> {
    Ok(Booked {
        id: row.get("id"),
        tenant: row.get("tenant"),
        job: row.get("job"),
        size: row.get("size"),
        most: from_db(row.get("most_cents"))?,
        month: parse_month(row.get("month"))?,
        at: row.get::<_, Option<i64>>("booked_ms").map(|ms| u64::try_from(ms).map(Duration::from_millis).map_err(store)).transpose()?,
        machine: row.get("machine"),
        cost: row.get::<_, Option<i64>>("cost_cents").map(from_db).transpose()?,
        closed: row.get("closed"),
        over: None,
    })
}

/// The month's sums for a tenant: `$1` the tenant, `$2` the month.
const SPENT: &str = "SELECT coalesce(sum(cost_cents) FILTER (WHERE closed), 0)::bigint AS settled, \
                            coalesce(sum(most_cents) FILTER (WHERE NOT closed), 0)::bigint AS booked \
                     FROM mek_machine_booking WHERE tenant = $1 AND month = $2";

fn spent(row: &Row, budget: Budget, month: Month) -> Result<Spent, BookingError> {
    Ok(Spent {
        limit: budget.limit,
        server: budget.server_in(month),
        settled: from_db(row.get("settled"))?,
        booked: from_db(row.get("booked"))?,
        warns: budget.warns,
    })
}

fn budget(row: &Row) -> Result<Budget, BookingError> {
    Ok(Budget { limit: from_db(row.get("limit_cents"))?, server: from_db(row.get("server_cents"))?, warns: row.get("warns") })
}

fn limit_entry(row: &Row) -> Result<LimitEntry, BookingError> {
    let old: Option<i64> = row.get("old_limit_cents");
    let old_warns: Option<bool> = row.get("old_warns");
    Ok(LimitEntry {
        id: u64::try_from(row.get::<_, i64>("id")).map_err(store)?,
        at_ms: u64::try_from(row.get::<_, i64>("at_ms")).map_err(store)?,
        actor: row.get("actor"),
        tenant: row.get("tenant"),
        old: old.map(from_db).transpose()?.zip(old_warns),
        new: (from_db(row.get("new_limit_cents"))?, row.get("new_warns")),
    })
}

impl Bookings for PgBookings {
    fn set_limit<'a>(&'a self, change: &'a SetLimit) -> BoxFut<'a, Result<Option<LimitEntry>, BookingError>> {
        Box::pin(async move {
            let (limit, at_ms) = (to_db(change.limit)?, i64::try_from(change.at_ms).map_err(store)?);
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            // A first limit has no row to lock: the insert makes it, and of two at once the second waits for the first.
            let made = tx
                .execute(
                    "INSERT INTO mek_machine_budget (tenant, limit_cents, server_cents, warns) VALUES ($1, $2, 0, $3) \
                     ON CONFLICT (tenant) DO NOTHING",
                    &[&change.tenant, &limit, &change.warns],
                )
                .await
                .map_err(store)?;
            let old = if made == 1 {
                None
            } else {
                let row = tx
                    .query_one(
                        "SELECT limit_cents, server_cents, warns FROM mek_machine_budget WHERE tenant = $1 FOR UPDATE",
                        &[&change.tenant],
                    )
                    .await
                    .map_err(store)?;
                let old = budget(&row)?;
                if (old.limit, old.warns) == (change.limit, change.warns) {
                    return Ok(None);
                }
                tx.execute(
                    "UPDATE mek_machine_budget SET limit_cents = $2, warns = $3 WHERE tenant = $1",
                    &[&change.tenant, &limit, &change.warns],
                )
                .await
                .map_err(store)?;
                Some(old)
            };
            let old_limit = old.map(|b| to_db(b.limit)).transpose()?;
            let row = tx
                .query_one(
                    "INSERT INTO mek_machine_limit_log (at_ms, actor, tenant, old_limit_cents, old_warns, new_limit_cents, new_warns) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
                    &[&at_ms, &change.actor, &change.tenant, &old_limit, &old.map(|b| b.warns), &limit, &change.warns],
                )
                .await
                .map_err(store)?;
            let entry = limit_entry(&row)?;
            tx.commit().await.map_err(store)?;
            Ok(Some(entry))
        })
    }

    fn set_server<'a>(&'a self, tenant: &'a str, server: Cents) -> BoxFut<'a, Result<(), BookingError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client
                .execute("UPDATE mek_machine_budget SET server_cents = $2 WHERE tenant = $1", &[&tenant, &to_db(server)?])
                .await
                .map_err(store)?;
            Ok(())
        })
    }

    fn budgets(&self) -> BoxFut<'_, Result<Vec<(String, Budget)>, BookingError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let rows = client
                .query("SELECT tenant, limit_cents, server_cents, warns FROM mek_machine_budget ORDER BY tenant", &[])
                .await
                .map_err(store)?;
            rows.iter().map(|row| Ok((row.get("tenant"), budget(row)?))).collect()
        })
    }

    fn limit_log<'a>(&'a self, tenant: &'a str, most: usize) -> BoxFut<'a, Result<Vec<LimitEntry>, BookingError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let most = i64::try_from(most.min(MAX_LIMIT_LOG)).map_err(store)?;
            let rows = client
                .query("SELECT * FROM mek_machine_limit_log WHERE tenant = $1 ORDER BY id DESC LIMIT $2", &[&tenant, &most])
                .await
                .map_err(store)?;
            rows.iter().map(limit_entry).collect()
        })
    }

    fn book<'a>(&'a self, ask: &'a Ask) -> BoxFut<'a, Result<Booked, BookingError>> {
        Box::pin(async move {
            if !valid_id(&ask.id) {
                return Err(BookingError::BadId(ask.id.clone()));
            }
            let most = most(ask)?;
            let month = Month::of(ask.now);
            let booked_ms = i64::try_from(ask.now.as_millis()).map_err(store)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            let row = tx
                .query_opt("SELECT limit_cents, server_cents, warns FROM mek_machine_budget WHERE tenant = $1 FOR UPDATE", &[&ask.tenant])
                .await
                .map_err(store)?;
            let b = budget(&row.ok_or_else(|| BookingError::NoTenant(ask.tenant.clone()))?)?;
            let row = tx.query_one(SPENT, &[&ask.tenant, &month.to_string()]).await.map_err(store)?;
            let over = fits(&spent(&row, b, month)?, month, most)?;
            let made = tx
                .execute(
                    "INSERT INTO mek_machine_booking (id, tenant, job, size, most_cents, month, booked_ms) VALUES ($1, $2, $3, $4, $5, $6, $7) \
                     ON CONFLICT DO NOTHING",
                    &[&ask.id, &ask.tenant, &ask.job, &ask.size.name, &to_db(most)?, &month.to_string(), &booked_ms],
                )
                .await
                .map_err(store)?;
            if made == 0 {
                return Err(BookingError::BadId(ask.id.clone()));
            }
            tx.commit().await.map_err(store)?;
            Ok(Booked {
                id: ask.id.clone(),
                tenant: ask.tenant.clone(),
                job: ask.job.clone(),
                size: ask.size.name.to_owned(),
                most,
                month,
                at: Some(ask.now),
                machine: None,
                cost: None,
                closed: false,
                over,
            })
        })
    }

    fn placed<'a>(&'a self, id: &'a str, machine: &'a str) -> BoxFut<'a, Result<(), BookingError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let n = client.execute("UPDATE mek_machine_booking SET machine = $2 WHERE id = $1", &[&id, &machine]).await.map_err(store)?;
            if n == 0 { Err(BookingError::Unknown(id.to_owned())) } else { Ok(()) }
        })
    }

    fn settle<'a>(&'a self, id: &'a str, cost: Cents) -> BoxFut<'a, Result<(), BookingError>> {
        Box::pin(async move { self.close(id, Some(cost)).await })
    }

    fn release<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<(), BookingError>> {
        Box::pin(async move { self.close(id, None).await })
    }

    fn open<'a>(&'a self, tenant: &'a str) -> BoxFut<'a, Result<BTreeSet<String>, BookingError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let rows =
                client.query("SELECT id FROM mek_machine_booking WHERE tenant = $1 AND NOT closed", &[&tenant]).await.map_err(store)?;
            Ok(rows.iter().map(|r| r.get::<_, String>("id")).collect())
        })
    }

    fn all_open(&self) -> BoxFut<'_, Result<Vec<Booked>, BookingError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let rows = client.query(&format!("{BOOKING} WHERE NOT closed ORDER BY id"), &[]).await.map_err(store)?;
            rows.iter().map(booked).collect()
        })
    }

    fn get<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<Booked>, BookingError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client.query_opt(&format!("{BOOKING} WHERE id = $1"), &[&id]).await.map_err(store)?;
            row.as_ref().map(booked).transpose()
        })
    }

    fn month<'a>(&'a self, tenant: &'a str, month: Month) -> BoxFut<'a, Result<Spent, BookingError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client
                .query_opt("SELECT limit_cents, server_cents, warns FROM mek_machine_budget WHERE tenant = $1", &[&tenant])
                .await
                .map_err(store)?;
            let b = budget(&row.ok_or_else(|| BookingError::NoTenant(tenant.to_owned()))?)?;
            let row = client.query_one(SPENT, &[&tenant, &month.to_string()]).await.map_err(store)?;
            spent(&row, b, month)
        })
    }
}

impl PgBookings {
    async fn close(&self, id: &str, cost: Option<Cents>) -> Result<(), BookingError> {
        let client = self.pool.get().await.map_err(store)?;
        let cost = cost.map(to_db).transpose()?;
        client
            .execute("UPDATE mek_machine_booking SET closed = true, cost_cents = $2 WHERE id = $1 AND NOT closed", &[&id, &cost])
            .await
            .map_err(store)?;
        let known = client.query_opt("SELECT 1 FROM mek_machine_booking WHERE id = $1", &[&id]).await.map_err(store)?;
        if known.is_none() { Err(BookingError::Unknown(id.to_owned())) } else { Ok(()) }
    }
}
