//! Which mek acts, while a deploy has a new machine serving beside the old one. One row says who holds: the new
//! one [waits](acquire) until the holder releases it, and only then starts what acts on shared state (runs,
//! machines, jobs). There is no heartbeat: a holder writes the row when it takes it and when it releases it, and
//! only a mek that waits at boot asks again, so an idle mek asks the database nothing.
//!
//! **A database that fails** never lets a mek act: without the row it can't know that nobody else does. It asks
//! again, every [`POLL`] and past the [`DEADLINE`] every [`SLOW`], until a take or a seizure is stored.

use crate::Error;
use mek_core::cache::BoxFut;
use mek_core::clock::{Clock, lock};
use mek_core::retry::Sleeper;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

/// How long a mek that waits sleeps between two asks.
pub const POLL: Duration = Duration::from_secs(1);
/// How long it waits for a holder that doesn't release, as one that crashed doesn't, before it takes anyway.
pub const DEADLINE: Duration = Duration::from_secs(180);
/// How long between two asks once the deadline has passed and the database still fails.
pub const SLOW: Duration = Duration::from_secs(10);

/// The one row.
pub trait Holder: Send + Sync {
    /// Makes `me` the holder when there is none, the holder released, or the holder is `me`. Writes nothing otherwise.
    fn take<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>>;
    /// Makes `me` the holder whoever holds.
    fn seize<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<(), Error>>;
    /// Whether a mek other than `me` holds and hasn't released. Writes nothing.
    fn another<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>>;
    /// Releases the row, if `me` still holds it.
    fn release<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>>;
}

/// How a mek came to hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Took {
    /// Nobody held: none yet, the holder released, or it is this machine's own earlier start.
    Free,
    /// The holder didn't release within the [`DEADLINE`].
    Deadline,
}

/// Waits until `me` holds. `None` when `stop` resolves first: then nothing was taken. `stop` ends a sleep and keeps
/// the next ask from being made, but never cuts off a statement, which the database could still apply.
pub async fn acquire<S: Sleeper>(
    holder: &dyn Holder,
    me: &str,
    clock: &dyn Clock,
    sleeper: &S,
    stop: impl Future<Output = ()>,
) -> Option<Took> {
    let mut stop = std::pin::pin!(stop);
    let began = clock.now();
    let mut said = false;
    loop {
        tokio::select! {
            biased;
            () = &mut stop => return None,
            () = std::future::ready(()) => {}
        }
        let late = clock.now().saturating_duration_since(began) >= DEADLINE;
        let mut failed = false;
        match holder.take(me).await {
            Ok(true) => return Some(Took::Free),
            Ok(false) => {
                if !said {
                    said = true;
                    tracing::info!(me, "handover: waiting for the mek that holds to release");
                }
            }
            Err(error) => {
                failed = true;
                tracing::warn!(%error, "handover: the database failed; nothing acts until a statement is stored");
            }
        }
        if late {
            match holder.seize(me).await {
                Ok(()) => return Some(Took::Deadline),
                Err(error) => {
                    failed = true;
                    tracing::warn!(%error, "handover: the database failed; nothing acts until a statement is stored");
                }
            }
        }
        let pause = if failed && late { SLOW } else { POLL };
        tokio::select! {
            biased;
            () = &mut stop => return None,
            () = sleeper.sleep(pause) => {}
        }
    }
}

/// [`Holder`] in memory, for tests.
pub struct MemHolder {
    row: Mutex<(String, bool)>,
}

impl Default for MemHolder {
    fn default() -> Self {
        MemHolder { row: Mutex::new((String::new(), true)) }
    }
}

impl MemHolder {
    /// The holder and whether it released.
    pub fn row(&self) -> (String, bool) {
        lock(&self.row).clone()
    }
}

impl Holder for MemHolder {
    fn take<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>> {
        Box::pin(async move {
            let mut row = lock(&self.row);
            let free = row.1 || row.0 == me;
            if free {
                *row = (me.to_owned(), false);
            }
            Ok(free)
        })
    }

    fn seize<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<(), Error>> {
        Box::pin(async move {
            *lock(&self.row) = (me.to_owned(), false);
            Ok(())
        })
    }

    fn another<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>> {
        Box::pin(async move {
            let row = lock(&self.row);
            Ok(!row.1 && row.0 != me)
        })
    }

    fn release<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>> {
        Box::pin(async move {
            let mut row = lock(&self.row);
            let mine = row.0 == me;
            if mine {
                row.1 = true;
            }
            Ok(mine)
        })
    }
}

#[cfg(feature = "postgres")]
pub use pg::PgHolder;

#[cfg(feature = "postgres")]
mod pg {
    use super::{BoxFut, Error, Holder};
    use mek_db::pg::Pool;
    use mek_db::pg::tokio_postgres::types::ToSql;
    use std::time::Duration;

    /// How long one statement of the handover may take.
    const STATEMENT: Duration = Duration::from_secs(10);

    /// [`Holder`] in Postgres, in the table `mek_holder`.
    pub struct PgHolder {
        pool: Pool,
    }

    impl PgHolder {
        pub fn new(pool: Pool) -> PgHolder {
            PgHolder { pool }
        }

        /// Runs `statement` with `me` as `$1`, and says how many rows it wrote or found.
        async fn run(&self, statement: &str, me: &str) -> Result<u64, Error> {
            let failed = |e: &dyn std::fmt::Display| Error::Store(e.to_string());
            let client = mek_db::pg::client(&self.pool).await.map_err(|e| failed(&e))?;
            let params: [&(dyn ToSql + Sync); 1] = [&me];
            // A stalled statement has no timeout of its own, and would keep the gate shut behind a passing health
            // check. Each statement can run again, so one that the database applied after all does no harm.
            match tokio::time::timeout(STATEMENT, client.execute(statement, &params)).await {
                Ok(written) => written.map_err(|e| failed(&e)),
                Err(elapsed) => Err(failed(&elapsed)),
            }
        }
    }

    impl Holder for PgHolder {
        fn take<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>> {
            let take = "UPDATE mek_holder SET holder = $1, released = FALSE WHERE id = 1 AND (released OR holder = $1)";
            Box::pin(async move { Ok(self.run(take, me).await? > 0) })
        }

        fn seize<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<(), Error>> {
            let seize = "INSERT INTO mek_holder (id, holder, released) VALUES (1, $1, FALSE)
                         ON CONFLICT (id) DO UPDATE SET holder = $1, released = FALSE";
            Box::pin(async move { self.run(seize, me).await.map(drop) })
        }

        fn another<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>> {
            let another = "SELECT 1 FROM mek_holder WHERE id = 1 AND NOT released AND holder <> $1";
            Box::pin(async move { Ok(self.run(another, me).await? > 0) })
        }

        fn release<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>> {
            let release = "UPDATE mek_holder SET released = TRUE WHERE id = 1 AND holder = $1";
            Box::pin(async move { Ok(self.run(release, me).await? > 0) })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_core::clock::Fake;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A sleep moves the fake clock and runs `then` with the number of sleeps so far.
    struct Moves<'a> {
        clock: Fake,
        slept: AtomicU32,
        then: &'a (dyn Fn(u32) + Send + Sync),
    }

    impl Sleeper for Moves<'_> {
        fn sleep(&self, d: Duration) -> impl Future<Output = ()> + Send {
            self.clock.advance(d);
            (self.then)(self.slept.fetch_add(1, Ordering::Relaxed).saturating_add(1));
            std::future::ready(())
        }
    }

    fn moves(then: &(dyn Fn(u32) + Send + Sync)) -> Moves<'_> {
        Moves { clock: Fake::at_unix(0), slept: AtomicU32::new(0), then }
    }

    async fn run(holder: &dyn Holder, me: &str, sleeper: &Moves<'_>) -> Option<Took> {
        acquire(holder, me, &sleeper.clock, sleeper, std::future::pending()).await
    }

    #[tokio::test]
    async fn a_free_row_and_this_machines_own_are_taken_at_once() {
        let holder = MemHolder::default();
        let sleeper = moves(&|_| {});
        assert_eq!(run(&holder, "a", &sleeper).await, Some(Took::Free), "nobody yet");
        assert_eq!(run(&holder, "a", &sleeper).await, Some(Took::Free), "a restart of the same machine");
        holder.release("a").await.expect("release");
        assert_eq!(run(&holder, "b", &sleeper).await, Some(Took::Free), "released");
        assert_eq!(sleeper.slept.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_new_mek_waits_for_the_holder_to_release_and_writes_nothing_meanwhile() {
        let holder = MemHolder::default();
        holder.seize("old").await.expect("old");
        let then = |slept| {
            assert_eq!(holder.row(), ("old".to_owned(), false), "waiting writes nothing");
            if slept == 3 {
                *lock(&holder.row) = ("old".to_owned(), true);
            }
        };
        let sleeper = moves(&then);
        assert_eq!(run(&holder, "new", &sleeper).await, Some(Took::Free));
        assert_eq!(sleeper.slept.load(Ordering::Relaxed), 3);
        assert_eq!(holder.row(), ("new".to_owned(), false));
        assert!(!holder.release("old").await.expect("release"), "the old one has nothing left to release");
    }

    #[tokio::test]
    async fn a_holder_that_never_releases_is_taken_over_at_the_deadline() {
        let holder = MemHolder::default();
        holder.seize("crashed").await.expect("seize");
        let sleeper = moves(&|_| {});
        assert_eq!(run(&holder, "new", &sleeper).await, Some(Took::Deadline));
        assert_eq!(u64::from(sleeper.slept.load(Ordering::Relaxed)), DEADLINE.as_secs());
        assert_eq!(holder.row(), ("new".to_owned(), false));
    }

    #[tokio::test]
    async fn a_mek_told_to_stop_while_it_waits_takes_nothing() {
        let holder = MemHolder::default();
        holder.seize("old").await.expect("seize");
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let tx = Mutex::new(Some(tx));
        let then = |_| {
            if let Some(tx) = lock(&tx).take() {
                let _ = tx.send(());
                *lock(&holder.row) = ("old".to_owned(), true);
            }
        };
        let sleeper = moves(&then);
        let stop = async {
            let _ = rx.await;
        };
        assert_eq!(acquire(&holder, "new", &sleeper.clock, &sleeper, stop).await, None);
        assert_eq!(holder.row(), ("old".to_owned(), true), "released meanwhile, and still not taken");
    }

    /// Fails its first `failures` statements.
    struct Failing {
        failures: AtomicU32,
        row: MemHolder,
    }

    impl Failing {
        fn fail(&self) -> Result<(), Error> {
            let Some(left) = self.failures.load(Ordering::Relaxed).checked_sub(1) else { return Ok(()) };
            self.failures.store(left, Ordering::Relaxed);
            Err(Error::Store("no database".to_owned()))
        }
    }

    impl Holder for Failing {
        fn take<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>> {
            Box::pin(async move {
                self.fail()?;
                self.row.take(me).await
            })
        }

        fn seize<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<(), Error>> {
            Box::pin(async move {
                self.fail()?;
                self.row.seize(me).await
            })
        }

        fn another<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>> {
            Box::pin(async move {
                self.fail()?;
                self.row.another(me).await
            })
        }

        fn release<'a>(&'a self, me: &'a str) -> BoxFut<'a, Result<bool, Error>> {
            self.row.release(me)
        }
    }

    #[tokio::test]
    async fn a_database_that_fails_never_lets_a_mek_act() {
        let holder = Failing { failures: AtomicU32::new(400), row: MemHolder::default() };
        let sleeper = moves(&|_| {});
        assert_eq!(run(&holder, "new", &sleeper).await, Some(Took::Free), "only once a statement is stored");
        assert_eq!(holder.failures.load(Ordering::Relaxed), 0);
        assert!(sleeper.clock.unix() > DEADLINE, "long past the deadline");
    }
}
