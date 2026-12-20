//! Postgres [`Bookings`] (migration `000017_machine_bookings`). A booking locks its tenant's budget row
//! first, so two bookings for one tenant add the month up one after the other.

use std::collections::BTreeSet;

use mek_core::cache::BoxFut;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::Row;

use super::{Ask, Booked, BookingError, Bookings, Spent, fits, most, valid_id};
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

const BOOKING: &str = "SELECT id, tenant, job, size, most_cents, month, machine, cost_cents, closed FROM mek_machine_booking";

fn booked(row: &Row) -> Result<Booked, BookingError> {
    Ok(Booked {
        id: row.get("id"),
        tenant: row.get("tenant"),
        job: row.get("job"),
        size: row.get("size"),
        most: from_db(row.get("most_cents"))?,
        month: parse_month(row.get("month"))?,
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

impl Bookings for PgBookings {
    fn set_budget<'a>(&'a self, tenant: &'a str, b: Budget) -> BoxFut<'a, Result<(), BookingError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client
                .execute(
                    "INSERT INTO mek_machine_budget (tenant, limit_cents, server_cents, warns) VALUES ($1, $2, $3, $4) \
                     ON CONFLICT (tenant) DO UPDATE SET limit_cents = $2, server_cents = $3, warns = $4",
                    &[&tenant, &to_db(b.limit)?, &to_db(b.server)?, &b.warns],
                )
                .await
                .map_err(store)?;
            Ok(())
        })
    }

    fn caps(&self) -> BoxFut<'_, Result<(), BookingError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client.execute("UPDATE mek_machine_budget SET warns = false WHERE warns", &[]).await.map_err(store)?;
            Ok(())
        })
    }

    fn book<'a>(&'a self, ask: &'a Ask) -> BoxFut<'a, Result<Booked, BookingError>> {
        Box::pin(async move {
            if !valid_id(&ask.id) {
                return Err(BookingError::BadId(ask.id.clone()));
            }
            let most = most(ask)?;
            let month = Month::of(ask.now);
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
                    "INSERT INTO mek_machine_booking (id, tenant, job, size, most_cents, month) VALUES ($1, $2, $3, $4, $5, $6) \
                     ON CONFLICT DO NOTHING",
                    &[&ask.id, &ask.tenant, &ask.job, &ask.size.name, &to_db(most)?, &month.to_string()],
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
