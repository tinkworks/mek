//! Who gets a machine (docs/design.md, "Forks" and "The monthly limit").
//!
//! A fork never does: its jobs are to take the answer of the `ci.yml` run GitHub starts for it. When the
//! machine's booking would pass the month's limit, mek is to start the repository's `ci.yml` on
//! GitHub's runners instead. Otherwise the job gets a machine, its most possible cost booked first.
//!
//! Planned, not built: the pipeline doesn't call this. It books through `Dispatcher`, which refuses a
//! booking past a cap, so the job has no answer; and it starts no machine for a fork or for a merge group that isn't known to be one of the repository's own pull requests.

use crate::ledger::{Booking, Ledger, Refusal};
use crate::money::Cents;
use crate::provider::{Job, MachineId, Provider, ProviderError, State};

/// Where a pull request's code comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// A branch of the repository itself, or main.
    Repository,
    /// Another repository: its code never runs on mek's machines.
    Fork,
}

/// What a job that needs a machine gets.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// No machine and nothing for mek to start: the job takes the answer of the fork's own
    /// `ci.yml` run, which GitHub starts by itself.
    Fork,
    /// No machine: mek starts the repository's `ci.yml` on GitHub's runners, and the job takes its
    /// answer.
    CiYml(Refusal),
    /// A machine, with its most possible cost booked.
    Machine(Booking),
}

/// Decides for `job` from `origin`, booking its most possible cost in `ledger` when it gets a
/// machine. A cost that doesn't fit in [`Cents`] is refused like one past the limit.
pub fn decide(origin: Origin, job: &Job, ledger: &Ledger) -> Decision {
    if origin == Origin::Fork {
        return Decision::Fork;
    }
    let Some(most) = job.size.cost(job.time_limit) else {
        return Decision::CiYml(Refusal::Overflow);
    };
    match ledger.book(most, job.time_limit) {
        Ok(booking) => Decision::Machine(booking),
        Err(refusal) => Decision::CiYml(refusal),
    }
}

/// A machine that runs a job, and the money booked for it.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a started machine costs until it is finished"]
pub struct Started {
    /// The provider's id for it.
    pub id: MachineId,
    booking: Booking,
}

impl Started {
    /// The money booked for it.
    pub fn booking(&self) -> &Booking {
        &self.booking
    }
}

/// Where a job runs.
#[derive(Debug, PartialEq, Eq)]
pub enum Placement {
    /// See [`Decision::Fork`].
    Fork,
    /// See [`Decision::CiYml`].
    CiYml(Refusal),
    /// On this machine.
    Machine(Started),
}

/// Why [`Machines::place`] has no machine to give.
#[derive(Debug, PartialEq, Eq)]
pub enum Unplaced {
    /// The provider refused the start and made no machine; the booking was given back.
    Refused(ProviderError),
    /// The start failed in a way that leaves it unknown whether a machine was made, so the booking
    /// stays: a machine may be running and costing. The caller holds it until the sweep that asks
    /// the provider for machines with no owner (docs/design.md, "The monthly limit") finds the job's
    /// machine by its label and stops it, or finds none; then it settles or releases the booking.
    Unknown {
        /// The money still booked for the machine that may be running.
        booking: Booking,
        /// What the provider said.
        error: ProviderError,
    },
}

/// A provider and the month's ledger: places a job and settles its machine.
#[derive(Debug)]
pub struct Machines<P> {
    provider: P,
    ledger: Ledger,
}

impl<P: Provider> Machines<P> {
    /// Machines from `provider`, within `ledger`'s limit.
    pub fn new(provider: P, ledger: Ledger) -> Self {
        Machines { provider, ledger }
    }

    /// The provider.
    pub fn provider(&self) -> &P {
        &self.provider
    }

    /// The month's ledger.
    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// Decides where `job` runs and, when on a machine, starts it. A start the provider refused
    /// gives the booking back; one whose outcome is unknown keeps it ([`Unplaced::Unknown`]).
    pub async fn place(&self, origin: Origin, job: &Job) -> Result<Placement, Unplaced> {
        match decide(origin, job, &self.ledger) {
            Decision::Fork => Ok(Placement::Fork),
            Decision::CiYml(refusal) => Ok(Placement::CiYml(refusal)),
            Decision::Machine(booking) => match self.provider.start(job).await {
                Ok(id) => Ok(Placement::Machine(Started { id, booking })),
                Err(e @ ProviderError::Refused(_)) => {
                    self.ledger.release(booking);
                    Err(Unplaced::Refused(e))
                }
                Err(error) => Err(Unplaced::Unknown { booking, error }),
            },
        }
    }

    /// Stops the machine and, once the provider says it is stopped, settles its booking at what it
    /// did cost. A machine the provider no longer has costs nothing more, but what it did cost is
    /// unknown: it is settled at its booking. When the provider fails, or the machine is still
    /// stopping and may cost more, the booking stays and `started` comes back to try again.
    pub async fn finish(&self, started: Started) -> Result<Cents, (Started, ProviderError)> {
        let status = match self.provider.stop(&started.id).await {
            Ok(()) => self.provider.status(&started.id).await,
            Err(e) => Err(e),
        };
        match status {
            Ok(status) if status.state == State::Stopped => {
                self.ledger.settle(started.booking, status.cost);
                Ok(status.cost)
            }
            Ok(_) => {
                let id = started.id.clone();
                Err((started, ProviderError::NotStopped(id)))
            }
            Err(ProviderError::Unknown(_)) => {
                let cost = started.booking.cents();
                self.ledger.settle(started.booking, cost);
                Ok(cost)
            }
            Err(e) => Err((started, e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use mek_core::clock::Fake;

    use super::*;
    use crate::fake::{FakeProvider, ready};
    use crate::ledger::Budget;
    use crate::money::Size;

    /// 2027-01-01T00:00:00Z: a month of 31 days, whose server is $6.93.
    fn january() -> Fake {
        Fake::at_unix(1_798_761_600)
    }

    fn job(hours: u64) -> Job {
        Job { id: "build".into(), size: Size::PERFORMANCE_8X, time_limit: Duration::from_hours(hours), env: Vec::new(), pool: None }
    }

    fn machines(clock: &Fake) -> Machines<FakeProvider> {
        Machines::new(
            FakeProvider::new(Arc::new(clock.clone())),
            Ledger::new(Arc::new(clock.clone()), Budget { limit: Cents(2_500), ..Budget::default() }),
        )
    }

    #[test]
    fn a_fork_never_gets_a_machine_nor_a_booking() {
        let clock = january();
        let m = machines(&clock);
        assert_eq!(ready(m.place(Origin::Fork, &job(1))), Ok(Placement::Fork));
        assert_eq!(m.provider().running(), Vec::<MachineId>::new());
        assert_eq!(m.ledger().spending().booked, Cents::ZERO);
    }

    #[test]
    fn a_job_within_the_limit_gets_a_machine_and_pays_what_it_cost() {
        let clock = january();
        let m = machines(&clock);
        let Ok(Placement::Machine(started)) = ready(m.place(Origin::Repository, &job(1))) else { panic!("no machine") };
        assert_eq!(started.booking().cents(), Cents(37));
        assert_eq!(m.ledger().spending().committed(), Cents(730));
        clock.advance(Duration::from_mins(10));
        assert_eq!(ready(m.finish(started)), Ok(Cents(7)));
        assert_eq!(m.provider().running(), Vec::<MachineId>::new());
        assert_eq!(m.ledger().spending().committed(), Cents(700));
    }

    #[test]
    fn at_the_limit_the_job_runs_ci_yml_on_githubs_runners() {
        let clock = january();
        let m = machines(&clock);
        // With a limit of $25, $18.07 is left after January's server: 48 hours of performance-8x is $17.76, 49 would be $18.13.
        assert!(matches!(ready(m.place(Origin::Repository, &job(49))), Ok(Placement::CiYml(Refusal::AtLimit { .. }))));
        let Ok(Placement::Machine(_held)) = ready(m.place(Origin::Repository, &job(48))) else { panic!("no machine") };
        assert!(matches!(ready(m.place(Origin::Repository, &job(1))), Ok(Placement::CiYml(Refusal::AtLimit { .. }))));
        assert_eq!(m.provider().running().len(), 1);
    }

    #[test]
    fn a_cost_too_large_to_count_runs_ci_yml() {
        let l = Ledger::new(Arc::new(january()), Budget::default());
        let huge = Job {
            id: "x".into(),
            size: Size { name: "huge", cents_per_hour: u64::MAX },
            time_limit: Duration::from_secs(u64::MAX),
            env: Vec::new(),
            pool: None,
        };
        assert_eq!(decide(Origin::Repository, &huge, &l), Decision::CiYml(Refusal::Overflow));
    }

    #[test]
    fn a_refused_start_gives_the_booking_back() {
        let clock = january();
        let m = machines(&clock);
        m.provider().fail_starts(1);
        assert!(matches!(ready(m.place(Origin::Repository, &job(1))), Err(Unplaced::Refused(_))));
        assert_eq!(m.ledger().spending().booked, Cents::ZERO);
    }

    /// Regression: any failed start gave the booking back, so a start that timed out after the
    /// provider made the machine left it running and costing with nothing booked for it.
    #[test]
    fn a_start_with_an_unknown_outcome_keeps_the_booking() {
        let clock = january();
        let m = machines(&clock);
        m.provider().lose_starts(1);
        let Err(Unplaced::Unknown { booking, error: ProviderError::Failed(_) }) = ready(m.place(Origin::Repository, &job(1))) else {
            panic!("an unknown outcome")
        };
        assert_eq!(m.provider().running().len(), 1);
        assert_eq!(m.ledger().spending().booked, Cents(37));
        m.ledger().release(booking);
    }

    /// Regression: `finish` settled at the cost the provider reported right after the stop, while
    /// the machine was still stopping, so what it cost after that was on no month's books.
    #[test]
    fn a_machine_still_stopping_keeps_its_booking_until_it_stops() {
        let clock = january();
        let m = machines(&clock);
        let Ok(Placement::Machine(started)) = ready(m.place(Origin::Repository, &job(1))) else { panic!("no machine") };
        clock.advance(Duration::from_mins(40));
        m.provider().slow_stops(1);
        let Err((started, ProviderError::NotStopped(_))) = ready(m.finish(started)) else { panic!("still stopping") };
        assert_eq!(m.ledger().spending().booked, Cents(37));
        clock.advance(Duration::from_mins(20));
        assert_eq!(ready(m.finish(started)), Ok(Cents(37)));
        assert_eq!(m.ledger().spending().settled, Cents(37));
    }

    #[test]
    fn a_machine_gone_from_the_provider_settles_at_its_booking() {
        let clock = january();
        let m = machines(&clock);
        let Ok(Placement::Machine(started)) = ready(m.place(Origin::Repository, &job(1))) else { panic!("no machine") };
        m.provider().forget(&started.id);
        assert_eq!(ready(m.finish(started)), Ok(Cents(37)));
        assert_eq!((m.ledger().spending().booked, m.ledger().spending().settled), (Cents::ZERO, Cents(37)));
    }

    #[test]
    fn a_failed_stop_keeps_the_booking_to_try_again() {
        let clock = january();
        let m = machines(&clock);
        let Ok(Placement::Machine(started)) = ready(m.place(Origin::Repository, &job(1))) else { panic!("no machine") };
        m.provider().fail_stops(1);
        let Err((started, _)) = ready(m.finish(started)) else { panic!("the stop failed") };
        assert_eq!(m.ledger().spending().booked, Cents(37));
        assert_eq!(ready(m.finish(started)), Ok(Cents(0)));
        assert_eq!(m.ledger().spending().booked, Cents::ZERO);
    }
}
