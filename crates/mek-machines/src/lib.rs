//! Machines for the jobs that need one (docs/design.md, "The monthly limit").
//!
//! - [`Provider`]: start a machine for a job, stop it, report its state and what it cost. Fly is
//!   the first; another provider implements the same three calls. [`FlyProvider`] is Fly's, one
//!   request per call; [`FakeProvider`] is for tests.
//! - [`Ledger`]: the month's spending in integer cents, with mek's own server booked from the
//!   month's start. A machine's most possible cost is booked before it starts, and the booking
//!   becomes what it did cost when it is gone; one running when the month turns is booked in the
//!   new month for what is left of it.
//! - [`decide()`]: a fork never gets a machine; when the booking would pass the limit, the
//!   repository's `ci.yml` is to run on GitHub's runners instead; otherwise a machine. Not called by
//!   the pipeline yet: it books through `dispatch::Dispatcher`, and a job past a cap has no answer.
//! - [`Machines`]: the three together, for one job.
//! - [`Runners`] and [`RunnerProvider`]: machines someone keeps themselves, such as the owner's Mac,
//!   that ask mek for work over an outgoing connection and cost nothing (#231).
//! - [`sweep()`]: stops each of mek's machines that nobody waits for and closes its booking, and
//!   leaves alone what it can't tell.
//! - [`fetch`]: a job's fetch phase (#230): pinned downloads and a cache, before an offline command;
//!   [`store`] signs the cache's URLs for an S3-compatible bucket.
//!
//! A budget that only warns ([`Budget::warns`]) books past its limit, and has no upper bound. What a
//! month can bill past a limit that is a cap: a machine that ran over its booking, a machine carried
//! into the month for more than the limit leaves, and what is not booked at all, the disks of
//! stopped machines and traffic out (docs/design.md, "What Fly bills"), which mek does not yet
//! count.

pub mod board;
pub mod bookings;
pub mod built;
pub mod decide;
pub mod dispatch;
pub mod fake;
pub mod fetch;
pub mod fly;
pub mod grotz;
pub mod handover;
pub mod job;
pub mod ledger;
pub mod money;
pub mod muztazh;
pub mod net;
pub mod plain_tar;
pub mod provider;
pub mod runner;
pub mod slots;
pub mod split;
pub use mek_client::s3 as store;
pub mod sweep;

pub use bookings::{Ask, Booked, BookingError, Bookings, LimitEntry, MemBookings, Over, SetLimit, Spent};
pub use decide::{Decision, Machines, Origin, Placement, Started, Unplaced, decide};
pub use fake::FakeProvider;
pub use fly::{FlyProvider, Template};
pub use ledger::{Booking, Budget, Ledger, Refusal, Spending};
pub use money::{Cents, Month, Size};
pub use provider::{Job, List, Listed, MachineId, Provider, ProviderError, State, Status, Work};
pub use runner::{RunnerDispatcher, RunnerProvider, Runners};
pub use sweep::{RunState, SweepError, Swept, sweep};
