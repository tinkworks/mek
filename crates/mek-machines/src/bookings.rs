//! Bookings kept where a restart of mek finds them: [`MemBookings`], or Postgres with feature
//! `postgres` ([`PgBookings`], migration `000017_machine_bookings`). [`conformance`] is the contract
//! both keep.
//!
//! A booking is the intention docs/design.md asks for ("No machine lost or doubled"): written before
//! the machine is asked for, with its id as the machine's label. It names whose limit pays (a
//! tenant: mek itself, or a repository's owner with its own Fly app, #165), the job, and the most the
//! machine can cost. The month's sum is the tenant's server, what closed bookings did cost, and the
//! most that open ones may; a booking that would pass the tenant's limit is refused in the same
//! transaction that adds the sum up.
//!
//! The limits live here and nowhere else ([`Bookings::set_limit`]): no variable, file or default holds one. Each
//! change is kept with who made it and when ([`Bookings::limit_log`]).
//!
//! A booking counts in the month it was made, also when its machine runs past the turn: a time
//! limit is an hour at most, so that is a few cents in the new month, not counted there.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::Duration;

use mek_core::cache::BoxFut;
use mek_core::clock::lock;

use crate::ledger::{Budget, Refusal};
use crate::money::{Cents, Month, Size};

#[cfg(feature = "postgres")]
mod pg;
#[cfg(feature = "postgres")]
pub use pg::PgBookings;

/// What a booking is asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    /// The booking's id: random, letters and digits, unique. It becomes the machine's label.
    pub id: String,
    /// Whose limit pays.
    pub tenant: String,
    /// The job in mek-runs.
    pub job: String,
    /// The machine's size.
    pub size: Size,
    /// How long the machine may run.
    pub time_limit: Duration,
    /// When, since the Unix epoch.
    pub now: Duration,
}

/// A booking as it is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Booked {
    pub id: String,
    pub tenant: String,
    pub job: String,
    /// The size's name.
    pub size: String,
    /// The most it may cost: the size's price for its time limit.
    pub most: Cents,
    pub month: Month,
    /// When it was made, since the Unix epoch, to the millisecond; `None` for one from before mek kept that.
    pub at: Option<Duration>,
    /// The provider's id for its machine, once mek knows it.
    pub machine: Option<String>,
    /// What it did cost, once settled; `None` while open or when released.
    pub cost: Option<Cents>,
    /// Whether it is closed: settled or released.
    pub closed: bool,
    /// The month past its limit with this booking in it. Only [`Bookings::book`] gives it, for a
    /// budget that [warns](Budget::warns); it isn't kept.
    pub over: Option<Over>,
}

/// A month's sum past a limit that only warns. It has no text of its own: strangers see no amounts (#560).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Over {
    pub month: Month,
    /// What was spent or booked in it, with the new booking.
    pub committed: Cents,
    pub limit: Cents,
}

/// A month's spending for one tenant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spent {
    pub limit: Cents,
    pub server: Cents,
    /// What closed bookings did cost.
    pub settled: Cents,
    /// The most that open bookings may cost.
    pub booked: Cents,
    /// Whether the limit only warns ([`Budget::warns`]).
    pub warns: bool,
}

impl Spent {
    /// Server, settled and booked, saturating.
    pub fn committed(&self) -> Cents {
        Cents(self.server.0.saturating_add(self.settled.0).saturating_add(self.booked.0))
    }
}

/// Why a booking call failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BookingError {
    /// Past the tenant's limit, or a cost that doesn't fit: nothing was booked.
    #[error(transparent)]
    Refused(#[from] Refusal),
    /// The tenant has no limit set: mek starts no machine for it.
    #[error("tenant {0:?} has no monthly limit")]
    NoTenant(String),
    /// No booking has this id.
    #[error("no booking {0:?}")]
    Unknown(String),
    /// The id is taken, or isn't letters and digits.
    #[error("bad booking id {0:?}")]
    BadId(String),
    /// The store failed.
    #[error("bookings store: {0}")]
    Store(String),
}

/// A change of a tenant's monthly limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetLimit {
    pub tenant: String,
    pub limit: Cents,
    /// Past it mek books on ([`Budget::warns`]).
    pub warns: bool,
    /// Who changes it, as the audit log names them.
    pub actor: String,
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
}

/// A change of a limit as the audit log keeps it. Nothing updates or deletes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitEntry {
    pub id: u64,
    pub at_ms: u64,
    pub actor: String,
    pub tenant: String,
    /// The limit before and whether it only warned; `None` when the tenant had none.
    pub old: Option<(Cents, bool)>,
    pub new: (Cents, bool),
}

/// The most entries [`Bookings::limit_log`] reads.
pub const MAX_LIMIT_LOG: usize = 100;

/// Where bookings are kept.
pub trait Bookings: Send + Sync {
    /// Sets a tenant's limit and logs the change, both or neither. `None` when it already is that: nothing is
    /// written. A tenant's first limit starts with nothing booked for its volumes ([`Bookings::set_server`]).
    fn set_limit<'a>(&'a self, change: &'a SetLimit) -> BoxFut<'a, Result<Option<LimitEntry>, BookingError>>;

    /// Sets what `tenant` pays for 30 days whether anything runs or not. A tenant with no limit has nothing to book
    /// it against: nothing is kept.
    fn set_server<'a>(&'a self, tenant: &'a str, server: Cents) -> BoxFut<'a, Result<(), BookingError>>;

    /// Every tenant that has a limit, by name, with its budget.
    fn budgets(&self) -> BoxFut<'_, Result<Vec<(String, Budget)>, BookingError>>;

    /// The newest changes of `tenant`'s limit, newest first, at most `most` and [`MAX_LIMIT_LOG`].
    fn limit_log<'a>(&'a self, tenant: &'a str, most: usize) -> BoxFut<'a, Result<Vec<LimitEntry>, BookingError>>;

    /// Sets `tenant`'s whole budget, for tests: the limit, logged as `test`'s, and the server.
    fn set_budget<'a>(&'a self, tenant: &'a str, budget: Budget) -> BoxFut<'a, Result<(), BookingError>> {
        Box::pin(async move {
            let Budget { limit, server, warns } = budget;
            self.set_limit(&SetLimit { tenant: tenant.to_owned(), limit, warns, actor: "test".to_owned(), at_ms: 0 }).await?;
            self.set_server(tenant, server).await
        })
    }

    /// Books the most `ask`'s machine can cost. When that passes its tenant's limit this month it is
    /// refused, or booked with [`Booked::over`] when the budget only [warns](Budget::warns).
    fn book<'a>(&'a self, ask: &'a Ask) -> BoxFut<'a, Result<Booked, BookingError>>;

    /// Records the machine the provider made for booking `id`.
    fn placed<'a>(&'a self, id: &'a str, machine: &'a str) -> BoxFut<'a, Result<(), BookingError>>;

    /// Closes booking `id` at what its machine did cost; closing a closed one changes nothing, so of two that
    /// close it at once the first sets the cost.
    fn settle<'a>(&'a self, id: &'a str, cost: Cents) -> BoxFut<'a, Result<(), BookingError>>;

    /// Closes booking `id` with no cost: no machine was made. Closing a closed one changes nothing.
    fn release<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<(), BookingError>>;

    /// The ids of `tenant`'s open bookings.
    fn open<'a>(&'a self, tenant: &'a str) -> BoxFut<'a, Result<BTreeSet<String>, BookingError>>;

    /// Every tenant's open bookings, by id: what the sweep looks at.
    fn all_open(&self) -> BoxFut<'_, Result<Vec<Booked>, BookingError>>;

    /// Booking `id`.
    fn get<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<Booked>, BookingError>>;

    /// `tenant`'s spending in `month`.
    fn month<'a>(&'a self, tenant: &'a str, month: Month) -> BoxFut<'a, Result<Spent, BookingError>>;
}

/// An id is 8 to 64 ASCII letters and digits: it goes in a Fly label and a query as it is.
pub fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The most `ask` may cost, or the refusal.
fn most(ask: &Ask) -> Result<Cents, BookingError> {
    ask.size.cost(ask.time_limit).ok_or(BookingError::Refused(Refusal::Overflow))
}

/// Whether `asked` fits under `spent`'s limit; past a limit that only warns, by how much.
fn fits(spent: &Spent, month: Month, asked: Cents) -> Result<Option<Over>, BookingError> {
    let committed = spent.committed();
    match committed.checked_add(asked) {
        Some(sum) if sum <= spent.limit => Ok(None),
        Some(sum) if spent.warns => Ok(Some(Over { month, committed: sum, limit: spent.limit })),
        Some(_) => Err(BookingError::Refused(Refusal::AtLimit { committed, asked, limit: spent.limit })),
        None => Err(BookingError::Refused(Refusal::Overflow)),
    }
}

/// Bookings in memory, for tests and a mek without a database.
#[derive(Debug, Default)]
pub struct MemBookings {
    inner: Mutex<Mem>,
}

#[derive(Debug, Default)]
struct Mem {
    budgets: BTreeMap<String, Budget>,
    bookings: BTreeMap<String, Booked>,
    limits: Vec<LimitEntry>,
    fail_settles: u32,
}

impl MemBookings {
    pub fn new() -> Self {
        MemBookings::default()
    }

    /// The next `n` settles fail and change nothing.
    #[cfg(test)]
    pub(crate) fn fail_settles(&self, n: u32) {
        lock(&self.inner).fail_settles = n;
    }
}

impl Mem {
    fn month(&self, tenant: &str, month: Month) -> Result<Spent, BookingError> {
        let budget = self.budgets.get(tenant).ok_or_else(|| BookingError::NoTenant(tenant.to_owned()))?;
        let mut m =
            Spent { limit: budget.limit, server: budget.server_in(month), settled: Cents::ZERO, booked: Cents::ZERO, warns: budget.warns };
        for b in self.bookings.values().filter(|b| b.tenant == tenant && b.month == month) {
            match (b.closed, b.cost) {
                (false, _) => m.booked = Cents(m.booked.0.saturating_add(b.most.0)),
                (true, Some(cost)) => m.settled = Cents(m.settled.0.saturating_add(cost.0)),
                (true, None) => {}
            }
        }
        Ok(m)
    }

    fn close(&mut self, id: &str, cost: Option<Cents>) -> Result<(), BookingError> {
        let b = self.bookings.get_mut(id).ok_or_else(|| BookingError::Unknown(id.to_owned()))?;
        if !b.closed {
            b.closed = true;
            b.cost = cost;
        }
        Ok(())
    }
}

impl Bookings for MemBookings {
    fn set_limit<'a>(&'a self, change: &'a SetLimit) -> BoxFut<'a, Result<Option<LimitEntry>, BookingError>> {
        let mut inner = lock(&self.inner);
        let before = inner.budgets.get(&change.tenant).copied();
        let old = before.map(|b| (b.limit, b.warns));
        let new = (change.limit, change.warns);
        let entry = (old != Some(new)).then(|| LimitEntry {
            id: u64::try_from(inner.limits.len()).unwrap_or(u64::MAX).saturating_add(1),
            at_ms: change.at_ms,
            actor: change.actor.clone(),
            tenant: change.tenant.clone(),
            old,
            new,
        });
        if let Some(entry) = &entry {
            let server = before.map_or(Cents::ZERO, |b| b.server);
            inner.budgets.insert(change.tenant.clone(), Budget { limit: change.limit, server, warns: change.warns });
            inner.limits.push(entry.clone());
        }
        Box::pin(std::future::ready(Ok(entry)))
    }

    fn set_server<'a>(&'a self, tenant: &'a str, server: Cents) -> BoxFut<'a, Result<(), BookingError>> {
        if let Some(budget) = lock(&self.inner).budgets.get_mut(tenant) {
            budget.server = server;
        }
        Box::pin(std::future::ready(Ok(())))
    }

    fn budgets(&self) -> BoxFut<'_, Result<Vec<(String, Budget)>, BookingError>> {
        let budgets = lock(&self.inner).budgets.iter().map(|(tenant, budget)| (tenant.clone(), *budget)).collect();
        Box::pin(std::future::ready(Ok(budgets)))
    }

    fn limit_log<'a>(&'a self, tenant: &'a str, most: usize) -> BoxFut<'a, Result<Vec<LimitEntry>, BookingError>> {
        let inner = lock(&self.inner);
        let entries = inner.limits.iter().rev().filter(|e| e.tenant == tenant).take(most.min(MAX_LIMIT_LOG)).cloned().collect();
        Box::pin(std::future::ready(Ok(entries)))
    }

    fn book<'a>(&'a self, ask: &'a Ask) -> BoxFut<'a, Result<Booked, BookingError>> {
        let result = (|| {
            let mut inner = lock(&self.inner);
            if !valid_id(&ask.id) || inner.bookings.contains_key(&ask.id) {
                return Err(BookingError::BadId(ask.id.clone()));
            }
            let month = Month::of(ask.now);
            let most = most(ask)?;
            let over = fits(&inner.month(&ask.tenant, month)?, month, most)?;
            let booked = Booked {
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
                over: None,
            };
            inner.bookings.insert(ask.id.clone(), booked.clone());
            Ok(Booked { over, ..booked })
        })();
        Box::pin(std::future::ready(result))
    }

    fn placed<'a>(&'a self, id: &'a str, machine: &'a str) -> BoxFut<'a, Result<(), BookingError>> {
        let result = match lock(&self.inner).bookings.get_mut(id) {
            Some(b) => {
                b.machine = Some(machine.to_owned());
                Ok(())
            }
            None => Err(BookingError::Unknown(id.to_owned())),
        };
        Box::pin(std::future::ready(result))
    }

    fn settle<'a>(&'a self, id: &'a str, cost: Cents) -> BoxFut<'a, Result<(), BookingError>> {
        let mut inner = lock(&self.inner);
        let failed = inner.fail_settles.checked_sub(1);
        inner.fail_settles = failed.unwrap_or(0);
        Box::pin(std::future::ready(match failed {
            Some(_) => Err(BookingError::Store("no answer".to_owned())),
            None => inner.close(id, Some(cost)),
        }))
    }

    fn release<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<(), BookingError>> {
        Box::pin(std::future::ready(lock(&self.inner).close(id, None)))
    }

    fn open<'a>(&'a self, tenant: &'a str) -> BoxFut<'a, Result<BTreeSet<String>, BookingError>> {
        let inner = lock(&self.inner);
        let open = inner.bookings.values().filter(|b| b.tenant == tenant && !b.closed).map(|b| b.id.clone()).collect();
        Box::pin(std::future::ready(Ok(open)))
    }

    fn all_open(&self) -> BoxFut<'_, Result<Vec<Booked>, BookingError>> {
        let open = lock(&self.inner).bookings.values().filter(|b| !b.closed).cloned().collect();
        Box::pin(std::future::ready(Ok(open)))
    }

    fn get<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<Booked>, BookingError>> {
        Box::pin(std::future::ready(Ok(lock(&self.inner).bookings.get(id).cloned())))
    }

    fn month<'a>(&'a self, tenant: &'a str, month: Month) -> BoxFut<'a, Result<Spent, BookingError>> {
        Box::pin(std::future::ready(lock(&self.inner).month(tenant, month)))
    }
}

/// The contract every [`Bookings`] keeps. Each check uses its own tenant, so a store can be shared.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use std::time::Duration;

    use super::{Ask, BookingError, Bookings, LimitEntry, Over, SetLimit};
    use crate::ledger::{Budget, Refusal};
    use crate::money::{Cents, Month, Size};

    /// 2026-12-18 12:00 UTC.
    const NOW: Duration = Duration::from_hours(490_572);

    fn ask(id: &str, tenant: &str, hours: u64) -> Ask {
        Ask {
            id: id.to_owned(),
            tenant: tenant.to_owned(),
            job: format!("job-{id}"),
            size: Size::PERFORMANCE_8X,
            time_limit: Duration::from_hours(hours),
            now: NOW,
        }
    }

    pub async fn run(store: &dyn Bookings) {
        a_booking_counts_its_most_until_settled(store).await;
        past_the_limit_nothing_is_booked(store).await;
        past_a_limit_that_warns_it_books_and_says_so(store).await;
        a_release_costs_nothing_and_closing_twice_changes_nothing(store).await;
        ids_are_checked_and_unique(store).await;
        a_tenant_without_a_budget_gets_no_machine(store).await;
        tenants_are_apart(store).await;
        every_tenants_open_bookings_are_listed(store).await;
        of_two_that_close_a_booking_the_first_sets_the_cost(store).await;
        a_limit_is_kept_with_who_changed_it(store).await;
    }

    async fn a_limit_is_kept_with_who_changed_it(store: &dyn Bookings) {
        let set =
            |limit, warns, actor: &str, at_ms| SetLimit { tenant: "t11".into(), limit: Cents(limit), warns, actor: actor.into(), at_ms };
        // With no limit there is nothing to book a server against.
        store.set_server("t11", Cents(30)).await.expect("no row, no error");
        assert_eq!(store.month("t11", Month::of(NOW)).await, Err(BookingError::NoTenant("t11".to_owned())));

        let first = store.set_limit(&set(4_200, false, "user:ana", 5)).await.expect("set").expect("a change");
        assert_eq!((first.old, first.new, first.actor.as_str(), first.at_ms), (None, (Cents(4_200), false), "user:ana", 5));
        store.set_server("t11", Cents(30)).await.expect("server");
        assert_eq!(store.set_limit(&set(4_200, false, "user:ben", 6)).await.expect("set"), None, "the same limit changes nothing");
        let second = store.set_limit(&set(4_300, true, "user:ben", 7)).await.expect("set").expect("a change");
        assert_eq!((second.old, second.new), (Some((Cents(4_200), false)), (Cents(4_300), true)));

        let budgets = store.budgets().await.expect("budgets");
        let own: Vec<Budget> = budgets.iter().filter(|(t, _)| t == "t11").map(|(_, b)| *b).collect();
        assert_eq!(own, vec![Budget { limit: Cents(4_300), server: Cents(30), warns: true }], "a new limit keeps the server");
        let log: Vec<LimitEntry> = store.limit_log("t11", 10).await.expect("log");
        assert_eq!(log, vec![second.clone(), first], "newest first, and nobody else's");
        assert_eq!(store.limit_log("t11", 1).await.expect("log"), vec![second]);
        assert_eq!(store.limit_log("nobody", 10).await, Ok(Vec::new()));

        // Two at once, and a tenant's first: each is logged, and the second says what the first left.
        let [one, two] = [("user:ana", 1_100), ("user:ben", 1_200)].map(|(actor, limit)| SetLimit {
            tenant: "t12".into(),
            limit: Cents(limit),
            warns: false,
            actor: actor.into(),
            at_ms: 8,
        });
        let (a, b) = tokio::join!(store.set_limit(&one), store.set_limit(&two));
        assert!(a.is_ok_and(|e| e.is_some()) && b.is_ok_and(|e| e.is_some()), "both changed it");
        let log = store.limit_log("t12", 10).await.expect("log");
        assert_eq!((log.len(), log[1].old, log[0].old), (2, None, Some(log[1].new)), "{log:?}");
        assert_eq!(store.month("t12", Month::of(NOW)).await.expect("month").limit, log[0].new.0, "the last one logged stands");
    }

    async fn every_tenants_open_bookings_are_listed(store: &dyn Bookings) {
        for tenant in ["t8", "t9"] {
            store.set_budget(tenant, Budget { limit: Cents(2_600), server: Cents(0), warns: false }).await.expect("budget");
        }
        for (id, tenant) in [("hhhhhhh1", "t8"), ("hhhhhhh2", "t9"), ("hhhhhhh3", "t9"), ("hhhhhhh4", "t9")] {
            store.book(&ask(id, tenant, 1)).await.expect("book");
        }
        store.placed("hhhhhhh2", "m2").await.expect("placed");
        store.settle("hhhhhhh3", Cents(1)).await.expect("settle");
        store.release("hhhhhhh4").await.expect("release");
        // The store may be shared: only this check's own.
        let open = store.all_open().await.expect("open").into_iter().filter(|b| b.id.starts_with("hhhhhhh"));
        let open: Vec<_> = open.map(|b| (b.id, b.tenant, b.job, b.machine, b.closed)).collect();
        let of = |id: &str, tenant: &str, machine: Option<&str>| {
            (id.to_owned(), tenant.to_owned(), format!("job-{id}"), machine.map(str::to_owned), false)
        };
        assert_eq!(open, vec![of("hhhhhhh1", "t8", None), of("hhhhhhh2", "t9", Some("m2"))]);
    }

    async fn of_two_that_close_a_booking_the_first_sets_the_cost(store: &dyn Bookings) {
        store.set_budget("t10", Budget { limit: Cents(2_600), server: Cents(0), warns: false }).await.expect("budget");
        store.book(&ask("iiiiiii1", "t10", 1)).await.expect("book");
        store.settle("iiiiiii1", Cents(4)).await.expect("settle");
        store.settle("iiiiiii1", Cents(9)).await.expect("settle again");
        store.release("iiiiiii1").await.expect("release after settle");
        assert_eq!(store.get("iiiiiii1").await.expect("get").and_then(|b| b.cost), Some(Cents(4)));
        // At the same time: one of them, and the month counts it once.
        store.book(&ask("iiiiiii2", "t10", 1)).await.expect("book");
        let (a, b) = tokio::join!(store.settle("iiiiiii2", Cents(5)), store.settle("iiiiiii2", Cents(6)));
        assert_eq!((a, b), (Ok(()), Ok(())));
        let cost = store.get("iiiiiii2").await.expect("get").and_then(|b| b.cost).expect("closed at a cost");
        assert!([Cents(5), Cents(6)].contains(&cost), "{cost}");
        let month = store.month("t10", Month::of(NOW)).await.expect("month");
        assert_eq!((month.booked, month.settled), (Cents::ZERO, Cents(cost.0.saturating_add(4))));
    }

    async fn a_booking_counts_its_most_until_settled(store: &dyn Bookings) {
        store.set_budget("t1", Budget { limit: Cents(2_600), server: Cents(0), warns: false }).await.expect("budget");
        let b = store.book(&ask("aaaaaaa1", "t1", 1)).await.expect("book");
        assert_eq!((b.most, b.closed, b.machine.as_deref()), (Cents(37), false, None));
        assert_eq!(store.get("aaaaaaa1").await.expect("get").and_then(|b| b.at), Some(NOW), "when it was made is kept");
        store.placed("aaaaaaa1", "148e21ea7e5089").await.expect("placed");
        assert_eq!(store.get("aaaaaaa1").await.expect("get").and_then(|b| b.machine).as_deref(), Some("148e21ea7e5089"));
        assert_eq!(store.open("t1").await.expect("open").into_iter().collect::<Vec<_>>(), vec!["aaaaaaa1".to_owned()]);
        let month = store.month("t1", Month::of(NOW)).await.expect("month");
        assert_eq!((month.booked, month.settled), (Cents(37), Cents::ZERO));
        store.settle("aaaaaaa1", Cents(4)).await.expect("settle");
        let month = store.month("t1", Month::of(NOW)).await.expect("month");
        assert_eq!((month.booked, month.settled), (Cents::ZERO, Cents(4)));
        assert!(store.open("t1").await.expect("open").is_empty());
    }

    async fn past_the_limit_nothing_is_booked(store: &dyn Bookings) {
        // $1.00 with a $0.20 server: 37 cents twice fits, a third time doesn't.
        store.set_budget("t2", Budget { limit: Cents(100), server: Cents(20), warns: false }).await.expect("budget");
        let server = Budget { limit: Cents(100), server: Cents(20), warns: false }.server_in(Month::of(NOW));
        store.book(&ask("bbbbbbb1", "t2", 1)).await.expect("first");
        store.book(&ask("bbbbbbb2", "t2", 1)).await.expect("second");
        let refused = store.book(&ask("bbbbbbb3", "t2", 1)).await;
        let committed = server.checked_add(Cents(74)).expect("small");
        assert_eq!(refused, Err(BookingError::Refused(Refusal::AtLimit { committed, asked: Cents(37), limit: Cents(100) })));
        assert_eq!(store.get("bbbbbbb3").await.expect("get"), None);
        assert_eq!(store.open("t2").await.expect("open").len(), 2);
    }

    async fn past_a_limit_that_warns_it_books_and_says_so(store: &dyn Bookings) {
        let warns = Budget { limit: Cents(50), server: Cents(0), warns: true };
        store.set_budget("t7", warns).await.expect("budget");
        assert_eq!(store.book(&ask("ggggggg1", "t7", 1)).await.expect("under it").over, None);
        let over = store.book(&ask("ggggggg2", "t7", 1)).await.expect("past it").over;
        assert_eq!(over, Some(Over { month: Month::of(NOW), committed: Cents(74), limit: Cents(50) }));
        let month = store.month("t7", Month::of(NOW)).await.expect("month");
        assert_eq!((month.booked, month.warns), (Cents(74), true), "the sum counts what passed the limit");
        // Set back to a cap, it refuses again.
        let at_limit = Err(BookingError::Refused(Refusal::AtLimit { committed: Cents(74), asked: Cents(37), limit: Cents(50) }));
        store.set_budget("t7", Budget { warns: false, ..warns }).await.expect("budget");
        assert_eq!(store.book(&ask("ggggggg3", "t7", 1)).await, at_limit);
    }

    async fn a_release_costs_nothing_and_closing_twice_changes_nothing(store: &dyn Bookings) {
        store.set_budget("t3", Budget { limit: Cents(2_600), server: Cents(0), warns: false }).await.expect("budget");
        store.book(&ask("ccccccc1", "t3", 1)).await.expect("book");
        store.release("ccccccc1").await.expect("release");
        store.settle("ccccccc1", Cents(9)).await.expect("settle after release");
        let b = store.get("ccccccc1").await.expect("get").expect("kept");
        assert_eq!((b.closed, b.cost), (true, None));
        let month = store.month("t3", Month::of(NOW)).await.expect("month");
        assert_eq!((month.booked, month.settled), (Cents::ZERO, Cents::ZERO));
        assert_eq!(store.settle("nope0000", Cents(1)).await, Err(BookingError::Unknown("nope0000".to_owned())));
    }

    async fn ids_are_checked_and_unique(store: &dyn Bookings) {
        store.set_budget("t4", Budget { limit: Cents(2_600), server: Cents(0), warns: false }).await.expect("budget");
        store.book(&ask("ddddddd1", "t4", 1)).await.expect("book");
        assert_eq!(store.book(&ask("ddddddd1", "t4", 1)).await, Err(BookingError::BadId("ddddddd1".to_owned())));
        assert_eq!(store.book(&ask("a-b", "t4", 1)).await, Err(BookingError::BadId("a-b".to_owned())));
    }

    async fn a_tenant_without_a_budget_gets_no_machine(store: &dyn Bookings) {
        assert_eq!(store.book(&ask("eeeeeee1", "nobody", 1)).await, Err(BookingError::NoTenant("nobody".to_owned())));
    }

    async fn tenants_are_apart(store: &dyn Bookings) {
        store.set_budget("t5", Budget { limit: Cents(40), server: Cents(0), warns: false }).await.expect("budget");
        store.set_budget("t6", Budget { limit: Cents(40), server: Cents(0), warns: false }).await.expect("budget");
        store.book(&ask("fffffff1", "t5", 1)).await.expect("t5");
        store.book(&ask("fffffff2", "t6", 1)).await.expect("t6 has its own limit");
        assert_eq!(store.open("t5").await.expect("open").len(), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::ready;

    #[test]
    fn the_memory_store_keeps_the_contract() {
        ready(conformance::run(&MemBookings::new()));
    }
}
