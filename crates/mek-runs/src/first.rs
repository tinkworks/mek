//! Values that are decided once for a repository and then stand: the first one written under a name wins, whoever asks
//! later, in another round of the run, after a restart or from another mek.
//!
//! The split of a partitioned `test()` is one (#407): every share of a commit runs its tests by the same split, or a test
//! would run twice and another never, so no later look may decide it again.
//!
//! A value is for one commit, and the first one of another commit takes a few old ones with it ([`FIRST_LIFE`]): nothing
//! looks for them on a timer.
//!
//! [`MemFirsts`] is the store for tests and for a mek without a database, and [`PgFirsts`] (feature `postgres`) the real
//! one.

use crate::{Commit, Error, MAX_RECENT, Store};
use mek_core::cache::BoxFut;
use mek_core::clock::{SharedClock, lock};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The longest name, and the longest value, in bytes.
pub const MAX_FIRST_NAME: usize = 512;
pub const MAX_FIRST_VALUE: usize = 256 << 10;

/// How long a value stays at least, and how long after the end of the last run of its commit: a later round of a run may keep
/// answers that were made by it. While a run of the commit is open it stays, however old it is.
pub const FIRST_LIFE: Duration = Duration::from_hours(30 * 24);

/// The most values that one new value takes with it, the oldest first.
pub const MAX_FORGOTTEN: usize = 20;

/// What was decided first.
pub trait Firsts: Send + Sync {
    /// The value under `name` in the repository with GitHub's number `repository`: `value` if there was none, which then
    /// stands for the runs of `files`, or the one there was. A new one deletes at most [`MAX_FORGOTTEN`] whose
    /// [`FIRST_LIFE`] is over, of any repository. That it couldn't is no error.
    fn settle<'a>(&'a self, repository: u64, files: &'a Commit, name: &'a str, value: &'a str) -> BoxFut<'a, Result<String, Error>>;
}

/// The repository's number as the store has it, and the other two within their limits.
fn checked(repository: u64, name: &str, value: &str) -> Result<i64, Error> {
    let fits =
        (1..=MAX_FIRST_NAME).contains(&name.len()) && value.len() <= MAX_FIRST_VALUE && !name.contains('\0') && !value.contains('\0');
    i64::try_from(repository)
        .ok()
        .filter(|_| fits)
        .ok_or_else(|| Error::Refused(format!("{name:.100?} of {repository} isn't a value to keep")))
}

struct Kept {
    files: Commit,
    value: String,
    /// When it was written, since the Unix epoch.
    at: Duration,
}

/// In-memory [`Firsts`]: nothing is left after a restart.
#[derive(Default)]
pub struct MemFirsts {
    values: Mutex<BTreeMap<(i64, String), Kept>>,
    /// The time, and the runs that may still use a value. Without them nothing is deleted.
    old: Option<(SharedClock, Arc<dyn Store>)>,
}

impl MemFirsts {
    /// Values for the runs in `runs`, which are deleted when their time is over by `clock`. A run that `runs` has no times of
    /// keeps its commit's.
    pub fn new(clock: SharedClock, runs: Arc<dyn Store>) -> MemFirsts {
        MemFirsts { values: Mutex::default(), old: Some((clock, runs)) }
    }

    fn now(&self) -> Duration {
        self.old.as_ref().map_or_default(|(clock, _)| clock.unix())
    }

    /// Deletes the oldest values that no run needs.
    async fn forget(&self) -> Result<(), Error> {
        let Some((_, runs)) = &self.old else { return Ok(()) };
        let Some(before) = self.now().checked_sub(FIRST_LIFE) else { return Ok(()) };
        let mut old: Vec<(Duration, (i64, String), Commit)> = {
            let values = lock(&self.values);
            values.iter().filter(|(_, v)| v.at <= before).map(|(key, v)| (v.at, key.clone(), v.files.clone())).collect()
        };
        if old.is_empty() {
            return Ok(());
        }
        old.sort();
        let ended = i64::try_from(before.as_millis()).unwrap_or(i64::MAX);
        let mut needed = BTreeSet::new();
        let mut from = None;
        loop {
            let page = runs.history(None, from, MAX_RECENT).await?;
            let Some((last, _)) = page.last() else { break };
            from = Some(last.id);
            for (run, times) in page {
                if run.outcome.is_none() || times.ended_ms.is_none_or(|at| at > ended) {
                    needed.insert((i64::try_from(run.about.repository.id).ok(), run.about.files));
                }
            }
        }
        let over = old.into_iter().filter(|(_, key, files)| !needed.contains(&(Some(key.0), files.clone())));
        let mut values = lock(&self.values);
        for (_, key, _) in over.take(MAX_FORGOTTEN) {
            values.remove(&key);
        }
        Ok(())
    }

    async fn settle_at(&self, repository: u64, files: &Commit, name: &str, value: &str) -> Result<String, Error> {
        let key = (checked(repository, name, value)?, name.to_owned());
        let at = self.now();
        let known = {
            let mut values = lock(&self.values);
            let known = values.get(&key).map(|known| known.value.clone());
            if known.is_none() {
                values.insert(key, Kept { files: files.clone(), value: value.to_owned(), at });
            }
            known
        };
        if let Some(known) = known {
            return Ok(known);
        }
        if let Err(error) = self.forget().await {
            tracing::warn!(%error, "deleting old first values");
        }
        Ok(value.to_owned())
    }
}

impl Firsts for MemFirsts {
    fn settle<'a>(&'a self, repository: u64, files: &'a Commit, name: &'a str, value: &'a str) -> BoxFut<'a, Result<String, Error>> {
        Box::pin(self.settle_at(repository, files, name, value))
    }
}

#[cfg(feature = "postgres")]
mod pg {
    use super::{Firsts, MAX_FORGOTTEN, checked};
    use crate::{Commit, Error};
    use mek_core::cache::BoxFut;
    use mek_db::pg::Pool;

    /// Postgres [`Firsts`].
    pub struct PgFirsts {
        pool: Pool,
    }

    /// Waits for another that writes the same name, so that [`KNOWN`] then sees its row.
    const SETTLE: &str = "INSERT INTO mek_first_value (repository, files, name, value) VALUES ($1, $2, $3, $4)
        ON CONFLICT (repository, name) DO NOTHING";
    const KNOWN: &str = "SELECT value FROM mek_first_value WHERE repository = $1 AND name = $2";
    /// The 30 days are [`FIRST_LIFE`](super::FIRST_LIFE). Materialized, so that the rows are picked once: a plan that ran the
    /// subquery again would skip the locked ones and delete more than the limit.
    const FORGET: &str = "WITH old AS MATERIALIZED (
            SELECT f.repository, f.name FROM mek_first_value f WHERE f.created_at <= now() - interval '30 days' AND NOT EXISTS (
                SELECT 1 FROM mek_run r WHERE r.repository = f.repository AND r.files = f.files
                    AND (r.ended_at IS NULL OR r.ended_at > now() - interval '30 days'))
            ORDER BY f.created_at LIMIT $1 FOR UPDATE OF f SKIP LOCKED)
        DELETE FROM mek_first_value WHERE (repository, name) IN (SELECT repository, name FROM old)";

    fn err(e: impl std::fmt::Display) -> Error {
        Error::Store(e.to_string())
    }

    impl PgFirsts {
        pub fn new(pool: Pool) -> Self {
            PgFirsts { pool }
        }

        async fn settle_at(&self, repository: u64, files: &Commit, name: &str, value: &str) -> Result<String, Error> {
            let number = checked(repository, name, value)?;
            let c = mek_db::pg::client(&self.pool).await.map_err(err)?;
            if c.execute(SETTLE, &[&number, &files.as_str(), &name, &value]).await.map_err(err)? == 0 {
                return Ok(c.query_one(KNOWN, &[&number, &name]).await.map_err(err)?.get(0));
            }
            let most = i64::try_from(MAX_FORGOTTEN).map_err(err)?;
            if let Err(error) = c.execute(FORGET, &[&most]).await {
                tracing::warn!(%error, "deleting old first values");
            }
            Ok(value.to_owned())
        }
    }

    impl Firsts for PgFirsts {
        fn settle<'a>(&'a self, repository: u64, files: &'a Commit, name: &'a str, value: &'a str) -> BoxFut<'a, Result<String, Error>> {
            Box::pin(self.settle_at(repository, files, name, value))
        }
    }
}

#[cfg(feature = "postgres")]
pub use pg::PgFirsts;

#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    //! The [`Firsts`] contract as a suite any store runs: here on [`MemFirsts`](super::MemFirsts), in the e2e suite on
    //! [`PgFirsts`](super::PgFirsts) too.

    use super::{Firsts, MAX_FIRST_NAME, MAX_FIRST_VALUE, MAX_FORGOTTEN};
    use crate::{Commit, Ending, Held, NewRun, Opened, Repository, Scope, Store};

    fn commit(n: u8) -> Commit {
        Commit::new(&format!("{n:02x}").repeat(20)).expect("40 hex digits")
    }

    /// Every check, on one store.
    pub async fn run_all(s: &dyn Firsts) {
        let files = commit(1);
        let settle = async |repository, name: &str, value: &str| s.settle(repository, &files, name, value).await;
        assert_eq!(settle(1, "a", "first").await.as_deref(), Ok("first"));
        assert_eq!(settle(1, "a", "second").await.as_deref(), Ok("first"), "the first stands");
        assert_eq!(settle(1, "b", "").await.as_deref(), Ok(""));
        assert_eq!(settle(1, "b", "late").await.as_deref(), Ok(""), "nothing is a value too");
        assert_eq!(settle(2, "a", "other").await.as_deref(), Ok("other"), "another repository's");
        let (one, two) = tokio::join!(settle(3, "a", "one"), settle(3, "a", "two"));
        assert_eq!(one, two, "two at once agree");
        let long = "x".repeat(MAX_FIRST_VALUE);
        assert_eq!(settle(4, "long", &long).await.as_ref(), Ok(&long));
        for (repository, name, value) in
            [(u64::MAX, "a", ""), (4, "", ""), (4, &"x".repeat(MAX_FIRST_NAME + 1), ""), (4, "a", &format!("{long}x")), (4, "a\0", "")]
        {
            assert!(settle(repository, name, value).await.is_err(), "{name:.20}");
        }
    }

    /// A new value takes the oldest ones with it whose time is over, a bounded number, and never one that a run may still
    /// need. `runs` are the runs that `s` looks at, both are empty, and `later` lets so many days pass for both.
    pub async fn old_ones_go(s: &dyn Firsts, runs: &dyn Store, later: impl AsyncFn(u32)) {
        let boot = runs.boot().await.expect("boot");
        let open = async |files: u8| -> Held {
            let repository = Repository { id: 1, name: "a/b".to_owned() };
            let run = NewRun { repository, scope: Scope::Pull(1), files: commit(files), head: None, round: 1 };
            let Opened::New(held) = runs.open(boot, &run).await.expect("open") else { panic!("a new run") };
            held
        };
        let settle = async |repository, files: u8, name: &str, value: &str| {
            s.settle(repository, &commit(files), name, value).await.expect("settled")
        };
        let (_open, ends) = (open(1).await, open(2).await);
        // Another repository's run of the same commit keeps nothing.
        for (repository, files, name) in [(1, 1, "open"), (1, 2, "ends"), (2, 1, "other")] {
            settle(repository, files, name, "old").await;
        }
        later(1).await;
        let name = |n: usize| format!("unused {n:02}");
        for n in 0..MAX_FORGOTTEN + 3 {
            settle(1, 3, &name(n), "old").await;
        }
        later(28).await;
        settle(1, 4, "on day 29", "old").await;
        assert_eq!(settle(2, 1, "other", "new").await, "old", "its time isn't over");

        later(3).await;
        runs.end(ends, Ending::Done, "").await.expect("end");
        settle(1, 4, "on day 32", "old").await;
        // Those that are still there are asked first: what isn't is written, and takes others with it.
        for (files, name) in [(1, "open"), (2, "ends"), (4, "on day 29"), (4, "on day 32")] {
            assert_eq!(settle(1, files, name, "new").await, "old", "{name}");
        }
        // `other` and all but one of the bound's.
        for n in MAX_FORGOTTEN - 1..MAX_FORGOTTEN + 3 {
            assert_eq!(settle(1, 3, &name(n), "new").await, "old", "{n}: no more than the bound at once");
        }
        assert_eq!(settle(1, 3, &name(MAX_FORGOTTEN - 2), "new").await, "new", "the oldest went");
        assert_eq!(settle(2, 1, "other", "new").await, "new");

        later(31).await;
        settle(1, 4, "on day 63", "old").await;
        assert_eq!(settle(1, 1, "open", "new").await, "old", "its run is open");
        assert_eq!(settle(1, 2, "ends", "new").await, "new", "its run ended long ago");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        conformance::run_all(&MemFirsts::default()).await;
    }

    #[tokio::test]
    async fn the_memory_store_forgets_old_values() {
        let clock = Arc::new(mek_core::clock::Fake::at_unix(1_700_000_000));
        let runs = Arc::new(crate::MemStore::with_clock(clock.clone()));
        let later = async |days: u32| clock.advance(Duration::from_hours(24) * days);
        conformance::old_ones_go(&MemFirsts::new(clock.clone(), runs.clone()), &*runs, later).await;
    }
}
