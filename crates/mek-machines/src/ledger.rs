//! The month's spending against mek's limit (docs/design.md, "The monthly limit").
//!
//! The month starts with mek's own server booked. Before a machine starts, the most it can cost is
//! booked; [`Ledger::book`] refuses when the month's sum is at the limit or the booking would pass
//! it, unless the budget only [warns](Budget::warns). When the machine is gone, [`Ledger::settle`]
//! turns the booking into what it did cost.
//!
//! A machine still running when the month turns is booked in the new month too, for the part of its
//! booking its time has not reached: a booking of `most` for `time`, made at `from`, keeps
//! `most × (from + time − turn) / time` of it, rounded up. The new month books that without asking,
//! as it can't stop a running machine; when it is settled, the new month counts what it cost less
//! the part that fell in the months before. So a month's sum passes the limit only by what a
//! machine ran over its booking, and by what was carried in at its turn when that is more than the
//! limit leaves.
//!
//! The warm slots' volumes are booked with the server, as a monthly cost: the GB of those on Fly when mek starts, at
//! $0.15 a GB ([`crate::slots::monthly_held`]). Not booked, so also past the limit when they add up (docs/design.md,
//! "What Fly bills"): the root disks of stopped machines (the slots' and the spares'), whose size Fly's Machines API
//! doesn't give, and traffic out.
//!
//! In memory for now; on Postgres the booking and the month's sum go in one transaction.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use mek_core::clock::{SharedClock, lock};

use crate::money::{Cents, Month};

/// What mek may spend in a month, and what its own server costs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// The most mek spends in a month, its server included.
    pub limit: Cents,
    /// mek's own server for 30 days, as Fly prices it; [`Budget::server_in`] gives a month's.
    pub server: Cents,
    /// Past the limit mek warns and books on, with no upper bound, instead of refusing.
    pub warns: bool,
}

impl Default for Budget {
    /// [`Budget::DEFAULT_LIMIT`] a month, with mek's `shared-cpu-1x` server at $6.70 for 30 days (docs/design.md,
    /// "What Fly bills").
    fn default() -> Self {
        Budget { limit: Budget::DEFAULT_LIMIT, server: Cents(670), warns: false }
    }
}

impl Budget {
    /// The limit of [`Budget::default`], used by tests only: $250, the owner's of 2026-12-21. In production a tenant's
    /// limit is its entry of `MEK_MACHINE_BUDGETS` (`tinkworks=25000`); with no entry it gets no machine.
    pub const DEFAULT_LIMIT: Cents = Cents(25_000);

    /// One entry of `MEK_MACHINE_BUDGETS`: `owner=cents`, a cap, or `owner=cents:warn`, where the limit
    /// only warns. The owner, and the budget with no server. `None` when it reads as neither: a mistyped
    /// word is never taken for a cap that doesn't hold, nor for one that does.
    pub fn parse(entry: &str) -> Option<(&str, Budget)> {
        let (owner, rest) = entry.split_once('=')?;
        let (cents, warns) = match rest.split_once(':') {
            None => (rest, false),
            Some((cents, word)) if word.trim() == "warn" => (cents, true),
            Some(_) => return None,
        };
        let owner = owner.trim();
        let limit = Cents(cents.trim().parse().ok()?);
        (!owner.is_empty()).then_some((owner, Budget { limit, server: Cents::ZERO, warns }))
    }

    /// The server for `month`: its 30-day price times the month's days over 30, rounded up, so a
    /// 31-day month books $6.93 and February $6.26 or $6.48. `u64::MAX` cents when it doesn't fit,
    /// which is past any limit.
    pub fn server_in(&self, month: Month) -> Cents {
        let cents = u128::from(self.server.0).checked_mul(u128::from(month.days())).map(|c| c.div_ceil(30));
        Cents(cents.and_then(|c| u64::try_from(c).ok()).unwrap_or(u64::MAX))
    }
}

/// Money set aside for one machine before it starts. Neither `Clone` nor `Copy`: it is settled once.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a booking holds money until it is settled"]
pub struct Booking {
    id: u64,
    month: Month,
    cents: Cents,
}

impl Booking {
    /// The most the machine may cost.
    pub fn cents(&self) -> Cents {
        self.cents
    }

    /// The month it was made in.
    pub fn month(&self) -> Month {
        self.month
    }
}

/// What a refusal at the limit says. Checks on public repositories show it, so it names no amount (#560).
pub const AT_LIMIT: &str = "the monthly limit for machines is reached, so no machine starts";

/// Why no booking was made. Its text is shown to strangers; the amounts are for mek's own log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// The month's sum is at the limit, or the booking would pass it.
    #[error("{}", AT_LIMIT)]
    AtLimit {
        /// The month's sum before this booking.
        committed: Cents,
        /// The amount asked for.
        asked: Cents,
        /// The limit.
        limit: Cents,
    },
    /// The amount doesn't fit in [`Cents`]: no limit allows it.
    #[error("the amount overflows")]
    Overflow,
}

/// The month's spending, as [`Ledger::spending`] reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spending {
    /// The month it is for.
    pub month: Month,
    /// The limit.
    pub limit: Cents,
    /// mek's own server for this month.
    pub server: Cents,
    /// What machines that are gone did cost in this month.
    pub settled: Cents,
    /// The most that machines still running may cost in this month.
    pub booked: Cents,
    /// What was booked when the month turned, for machines still running from before it.
    pub carried: Cents,
}

impl Spending {
    /// Server, settled and booked together, saturating: past `u64::MAX` cents is past any limit.
    pub fn committed(&self) -> Cents {
        Cents(self.server.0.saturating_add(self.settled.0).saturating_add(self.booked.0))
    }
}

/// An open booking.
#[derive(Debug)]
struct Open {
    /// The most the machine may cost in all.
    most: Cents,
    /// When it was booked.
    from: Duration,
    /// How long it may run.
    time: Duration,
    /// The part booked in this month: `most` in the month it was made, less after a turn.
    here: Cents,
}

impl Open {
    /// The part of `most` its time has not reached at `turn`, rounded up.
    fn left_at(&self, turn: Duration) -> Cents {
        let Some(until) = self.from.checked_add(self.time) else { return self.most };
        if until <= turn {
            return Cents::ZERO;
        }
        if turn <= self.from {
            return self.most;
        }
        // until > turn > from, so both differences are positive and `left ≤ time`.
        let left = until.saturating_sub(turn).as_nanos();
        let part = u128::from(self.most.0).checked_mul(left).map(|c| c.div_ceil(self.time.as_nanos()));
        part.and_then(|c| u64::try_from(c).ok()).map_or(self.most, Cents)
    }
}

#[derive(Debug)]
struct Inner {
    month: Month,
    server: Cents,
    settled: Cents,
    booked: Cents,
    carried: Cents,
    open: BTreeMap<u64, Open>,
    next: u64,
}

/// The month's spending, on a [`mek_core::clock::Clock`].
pub struct Ledger {
    clock: SharedClock,
    budget: Budget,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for Ledger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ledger").field("budget", &self.budget).field("inner", &self.inner).finish_non_exhaustive()
    }
}

impl Ledger {
    /// A ledger for `budget` whose month is the clock's.
    pub fn new(clock: SharedClock, budget: Budget) -> Self {
        let month = Month::of(clock.unix());
        let inner = Inner {
            month,
            server: budget.server_in(month),
            settled: Cents::ZERO,
            booked: Cents::ZERO,
            carried: Cents::ZERO,
            open: BTreeMap::new(),
            next: 0,
        };
        Ledger { clock, budget, inner: Mutex::new(inner) }
    }

    /// The budget it enforces.
    pub fn budget(&self) -> Budget {
        self.budget
    }

    /// Books `most` for a machine that may run for `time`, or refuses when the month's sum is at the
    /// limit or `most` would pass it, unless the budget only [warns](Budget::warns).
    pub fn book(&self, most: Cents, time: Duration) -> Result<Booking, Refusal> {
        let mut inner = self.current();
        let committed = read(&inner, self.budget.limit).committed();
        let limit = self.budget.limit;
        let after = committed.checked_add(most).ok_or(Refusal::Overflow)?;
        if !self.budget.warns && (committed >= limit || after > limit) {
            return Err(Refusal::AtLimit { committed, asked: most, limit });
        }
        let id = inner.next;
        inner.next = id.checked_add(1).ok_or(Refusal::Overflow)?;
        // `after` fit, so `booked + most` does too.
        inner.booked = inner.booked.checked_add(most).ok_or(Refusal::Overflow)?;
        inner.open.insert(id, Open { most, from: self.clock.unix(), time, here: most });
        Ok(Booking { id, month: inner.month, cents: most })
    }

    /// Turns `booking` into what the machine did cost, which may be more than was booked when it
    /// ran past its time. A booking carried over a month's turn counts here what it cost less the
    /// part that fell before the turn.
    pub fn settle(&self, booking: Booking, cost: Cents) {
        let mut inner = self.current();
        if let Some(open) = inner.open.remove(&booking.id) {
            let before = open.most.saturating_sub(open.here);
            inner.booked = inner.booked.saturating_sub(open.here);
            inner.settled = Cents(inner.settled.0.saturating_add(cost.saturating_sub(before).0));
        }
    }

    /// Gives `booking` back: its machine never started.
    pub fn release(&self, booking: Booking) {
        self.settle(booking, Cents::ZERO);
    }

    /// The month's spending now.
    pub fn spending(&self) -> Spending {
        let inner = self.current();
        read(&inner, self.budget.limit)
    }

    /// The state, started again when the clock is in a later month: the server for that month, and
    /// each open booking for the part its time has not reached at the month's first second.
    fn current(&self) -> std::sync::MutexGuard<'_, Inner> {
        let mut inner = lock(&self.inner);
        let unix = self.clock.unix();
        let now = Month::of(unix);
        if now > inner.month {
            let turn = now.start().unwrap_or(unix);
            let inner = &mut *inner;
            let mut carried = Cents::ZERO;
            for open in inner.open.values_mut() {
                open.here = open.left_at(turn);
                carried = Cents(carried.0.saturating_add(open.here.0));
            }
            (inner.month, inner.server) = (now, self.budget.server_in(now));
            (inner.settled, inner.booked, inner.carried) = (Cents::ZERO, carried, carried);
        }
        inner
    }
}

fn read(inner: &Inner, limit: Cents) -> Spending {
    Spending { month: inner.month, limit, server: inner.server, settled: inner.settled, booked: inner.booked, carried: inner.carried }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use mek_core::clock::{Clock, Fake};

    use super::*;

    /// 2026-12-31T23:00:00Z: an hour before the month turns.
    const NEW_YEARS_EVE: u64 = 1_798_758_000;
    /// 2026-11-15T00:00:00Z: in a month of 30 days.
    const MID_NOVEMBER: u64 = 1_795_132_800;
    const HOUR: Duration = Duration::from_hours(1);

    /// A limit of $25, mek's until 2026-12-21: the sums below are worked out for it.
    const TEST_LIMIT: Cents = Cents(2_500);

    fn ledger(clock: &Fake) -> Ledger {
        Ledger::new(Arc::new(clock.clone()), Budget { limit: TEST_LIMIT, ..Budget::default() })
    }

    #[test]
    fn the_month_starts_with_the_server_booked() {
        let l = ledger(&Fake::at_unix(NEW_YEARS_EVE));
        let s = l.spending();
        assert_eq!(s.committed(), Cents(693));
        assert_eq!(s.month, Month { year: 2026, month: 12 });
        assert_eq!(l.budget().limit, TEST_LIMIT);
        assert_eq!(Budget::default().limit, Cents(25_000), "$250 a month unless configured (the owner, 2026-12-21)");
    }

    /// Regression: the server was booked at its 30-day price in every month, so a 31-day month
    /// could bill 23 cents past the limit with no machine running over.
    #[test]
    fn the_server_is_booked_for_the_months_days() {
        let b = Budget::default();
        let in_month = |year, month| b.server_in(Month { year, month });
        assert_eq!(
            [in_month(2026, 11), in_month(2026, 12), in_month(2027, 2), in_month(2028, 2)],
            [Cents(670), Cents(693), Cents(626), Cents(648)]
        );
        assert_eq!(ledger(&Fake::at_unix(MID_NOVEMBER)).spending().server, Cents(670));
        assert_eq!(
            Budget { limit: Cents(1), server: Cents(u64::MAX), warns: false }.server_in(Month { year: 2026, month: 12 }),
            Cents(u64::MAX)
        );
    }

    #[test]
    fn a_budget_that_warns_books_past_its_limit_but_never_an_overflow() {
        let budget = Budget { warns: true, limit: TEST_LIMIT, ..Budget::default() };
        let l = Ledger::new(Arc::new(Fake::at_unix(NEW_YEARS_EVE)), budget);
        let _ = l.book(Cents(1_807), HOUR).expect("at the limit");
        let _ = l.book(Cents(500), HOUR).expect("past it");
        assert_eq!(l.spending().committed(), Cents(3_000), "the sum still counts it");
        assert_eq!(l.book(Cents(u64::MAX), HOUR), Err(Refusal::Overflow));
    }

    #[test]
    fn a_budget_entry_is_a_cap_unless_it_says_warn() {
        let cap = Budget { limit: Cents(500), server: Cents::ZERO, warns: false };
        assert_eq!(Budget::parse("tinkworks=500"), Some(("tinkworks", cap)));
        assert_eq!(Budget::parse(" box:tinkworks = 500 "), Some(("box:tinkworks", cap)));
        assert_eq!(Budget::parse("tinkworks=500:warn"), Some(("tinkworks", Budget { warns: true, ..cap })));
        for bad in
            ["", "tinkworks", "=500", "tinkworks=", "tinkworks=5.00", "tinkworks=500:", "tinkworks=500:wran", "tinkworks=500:warn:warn"]
        {
            assert_eq!(Budget::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn books_up_to_the_limit_and_refuses_past_it() {
        let l = ledger(&Fake::at_unix(NEW_YEARS_EVE));
        let a = l.book(Cents(1_807), HOUR).expect("ok");
        assert_eq!(l.spending().committed(), Cents(2_500));
        assert_eq!(l.book(Cents(0), HOUR), Err(Refusal::AtLimit { committed: Cents(2_500), asked: Cents(0), limit: Cents(2_500) }));
        l.settle(a, Cents(807));
        assert_eq!(l.spending().committed(), Cents(1_500));
        assert!(matches!(l.book(Cents(1_001), HOUR), Err(Refusal::AtLimit { .. })));
        let _ = l.book(Cents(1_000), HOUR).expect("ok");
    }

    #[test]
    fn an_amount_that_overflows_is_refused() {
        let l = ledger(&Fake::at_unix(NEW_YEARS_EVE));
        assert_eq!(l.book(Cents(u64::MAX), HOUR), Err(Refusal::Overflow));
    }

    #[test]
    fn a_machine_that_ran_over_its_booking_counts_what_it_cost() {
        let l = ledger(&Fake::at_unix(NEW_YEARS_EVE));
        let a = l.book(Cents(100), HOUR).expect("ok");
        l.settle(a, Cents(2_000));
        assert_eq!(l.spending().committed(), Cents(2_693));
        assert!(matches!(l.book(Cents(1), HOUR), Err(Refusal::AtLimit { .. })));
    }

    #[test]
    fn a_released_booking_costs_nothing() {
        let l = ledger(&Fake::at_unix(NEW_YEARS_EVE));
        let a = l.book(Cents(500), HOUR).expect("ok");
        l.release(a);
        assert_eq!(l.spending().committed(), Cents(693));
    }

    #[test]
    fn the_next_month_starts_from_its_server_when_nothing_runs() {
        let clock = Fake::at_unix(NEW_YEARS_EVE);
        let l = ledger(&clock);
        let old = l.book(Cents(1_807), Duration::from_mins(30)).expect("ok");
        assert!(l.book(Cents(1), HOUR).is_err());
        clock.advance(HOUR);
        let s = l.spending();
        assert_eq!(s.month, Month { year: 2027, month: 1 });
        assert_eq!((s.committed(), s.carried), (Cents(693), Cents::ZERO));
        l.settle(old, Cents(1_807));
        assert_eq!(l.spending().committed(), Cents(693));
        let _ = l.book(Cents(1), HOUR).expect("ok");
    }

    /// Regression: a month's turn dropped its open bookings, so a machine running across it cost
    /// the new month nothing on mek's books and the new month could book the whole limit again.
    #[test]
    fn a_machine_running_across_the_turn_is_booked_in_the_new_month() {
        let clock = Fake::at_unix(NEW_YEARS_EVE);
        let l = ledger(&clock);
        // 49 hours of performance-8x from 23:00: one hour in December, 48 in January.
        let held = l.book(Cents(1_807), Duration::from_hours(49)).expect("ok");
        clock.advance(HOUR);
        let s = l.spending();
        // 1,807 × 48 / 49 = 1,770.1, rounded up.
        assert_eq!((s.booked, s.carried, s.committed()), (Cents(1_771), Cents(1_771), Cents(2_464)));
        assert!(matches!(l.book(Cents(37), HOUR), Err(Refusal::AtLimit { .. })));
        let _ = l.book(Cents(36), HOUR).expect("ok");
        // It ran the whole 49 hours and cost 1,813: January counts it less December's 36.
        clock.advance(Duration::from_hours(48));
        l.settle(held, Cents(1_813));
        let s = l.spending();
        assert_eq!((s.settled, s.booked), (Cents(1_777), Cents(36)));
    }

    #[test]
    fn a_booking_carried_over_two_turns_keeps_only_what_is_left() {
        let clock = Fake::at_unix(NEW_YEARS_EVE);
        let l = ledger(&clock);
        // 40 days, long past January.
        let held = l.book(Cents(1_000), Duration::from_hours(960)).expect("ok");
        clock.advance(Duration::from_hours(1 + 31 * 24));
        let s = l.spending();
        assert_eq!(s.month, Month { year: 2027, month: 2 });
        // At February's first second, 960 − 1 − 744 = 215 of the 960 hours are left.
        assert_eq!(s.carried, Cents(224));
        l.release(held);
        assert_eq!(l.spending().committed(), Cents(626));
    }

    mod model {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        #[derive(Clone, Debug)]
        enum Act {
            /// Book this much for this many seconds.
            Book(u64, u64),
            /// Settle the open booking at this index (mod how many), at this cost.
            Settle(usize, u64),
            Release(usize),
            AdvanceSecs(u64),
        }

        /// The model's open booking: what was booked, when, for how long, and its part this month.
        struct Held {
            booking: Booking,
            most: u128,
            from: u128,
            time: u128,
            here: u128,
        }

        /// Whatever the order of bookings, settlements and time: a booking is granted exactly when
        /// the month's sum stays within the limit; the sum is the month's server plus what was
        /// settled and booked in it; a booking still open at a turn is booked in the new month for
        /// the part of its time not yet reached; so a month's sum passes the limit only by what
        /// machines ran over their bookings and by what was carried in past the limit.
        #[test]
        fn spending_never_passes_the_limit_but_by_overruns() {
            let act = gens::frequency([
                (4, gens::tuple((gens::u64_range(0..=2_000), gens::u64_range(0..=4_000_000))).map(|(c, t)| Act::Book(c, t))),
                (1, gens::tuple((gens::u64_range(0..=u64::MAX), gens::u64_range(0..=u64::MAX))).map(|(c, t)| Act::Book(c, t))),
                (3, gens::tuple((gens::usize_range(0..=8), gens::u64_range(0..=2_500))).map(|(i, c)| Act::Settle(i, c))),
                (1, gens::usize_range(0..=8).map(Act::Release)),
                // Up to about 40 days: some steps cross a month, some cross two.
                (2, gens::u64_range(0..=3_500_000).map(Act::AdvanceSecs)),
            ]);
            let limits = gens::tuple((gens::u64_range(0..=5_000), gens::u64_range(0..=3_000)));
            property(gens::tuple((limits, gens::vec(act, 0..=60))), |_cx, ((limit, server), acts): ((u64, u64), Vec<Act>)| {
                let clock = Fake::at_unix(NEW_YEARS_EVE);
                let budget = Budget { limit: Cents(limit), server: Cents(server), warns: false };
                let l = Ledger::new(Arc::new(clock.clone()), budget);
                let server_in = |m: Month| (u128::from(server) * u128::from(m.days())).div_ceil(30);
                let mut open: Vec<Held> = Vec::new();
                // The model: this month, its server, its settled and booked sums, what it carried
                // in, and how far settlements ran over.
                let mut month = Month::of(clock.unix());
                let (mut month_server, mut settled, mut booked, mut carried, mut overrun) = (server_in(month), 0u128, 0u128, 0u128, 0u128);
                for act in acts {
                    match act {
                        Act::Book(most, secs) => {
                            let committed = month_server + settled + booked;
                            let fits = committed < u128::from(limit) && committed + u128::from(most) <= u128::from(limit);
                            let got = l.book(Cents(most), Duration::from_secs(secs));
                            prop_assert_eq!(got.is_ok(), fits, "book {most} with {committed} of {limit} committed: {got:?}");
                            if let Ok(booking) = got {
                                booked += u128::from(most);
                                let from = u128::from(clock.unix().as_secs());
                                open.push(Held { booking, most: u128::from(most), from, time: u128::from(secs), here: u128::from(most) });
                            }
                        }
                        Act::Settle(i, _) | Act::Release(i) if !open.is_empty() => {
                            let cost = if let Act::Settle(_, c) = act { u128::from(c) } else { 0 };
                            let h = open.remove(i % open.len());
                            let here_cost = cost.saturating_sub(h.most - h.here);
                            booked -= h.here;
                            settled += here_cost;
                            overrun += here_cost.saturating_sub(h.here);
                            l.settle(h.booking, Cents(u64::try_from(cost).expect("fits")));
                        }
                        Act::Settle(..) | Act::Release(_) => {}
                        Act::AdvanceSecs(s) => {
                            clock.advance(Duration::from_secs(s));
                            let now = Month::of(clock.unix());
                            if now != month {
                                let turn = u128::from(now.start().expect("fits").as_secs());
                                for h in &mut open {
                                    let until = h.from + h.time;
                                    // A time whose end doesn't fit in a `Duration` never ends.
                                    h.here = if until > u128::from(u64::MAX) {
                                        h.most
                                    } else if until <= turn {
                                        0
                                    } else {
                                        (h.most * (until - turn)).div_ceil(h.time)
                                    };
                                }
                                carried = open.iter().map(|h| h.here).sum();
                                (month, month_server, settled, booked, overrun) = (now, server_in(now), 0, carried, 0);
                                prop_assert_eq!(
                                    u128::from(l.spending().committed().0),
                                    month_server + carried,
                                    "a new month starts from its server and what runs on"
                                );
                            }
                        }
                    }
                    let s = l.spending();
                    prop_assert_eq!(s.month, month);
                    prop_assert_eq!(u128::from(s.server.0), month_server);
                    prop_assert_eq!(u128::from(s.settled.0), settled);
                    prop_assert_eq!(u128::from(s.booked.0), booked);
                    prop_assert_eq!(u128::from(s.carried.0), carried);
                    let committed = month_server + settled + booked;
                    prop_assert!(
                        committed <= u128::from(limit).max(month_server + carried) + overrun,
                        "{committed} committed against a limit of {limit} with {carried} carried in and {overrun} overrun"
                    );
                }
            })
            .check();
        }
    }
}
