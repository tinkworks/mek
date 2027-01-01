//! Values that are decided once for a repository and then stand: the first one written under a name wins, whoever asks
//! later, in another round of the run, after a restart or from another mek.
//!
//! The split of a partitioned `test()` is one (#407): every share of a commit runs its tests by the same split, or a test
//! would run twice and another never, so no later look may decide it again.
//!
//! [`MemFirsts`] is the store for tests and for a mek without a database, and [`PgFirsts`] (feature `postgres`) the real
//! one.

use crate::Error;
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// The longest name, and the longest value, in bytes.
pub const MAX_FIRST_NAME: usize = 512;
pub const MAX_FIRST_VALUE: usize = 256 << 10;

/// What was decided first.
pub trait Firsts: Send + Sync {
    /// The value under `name` in the repository with GitHub's number `repository`: `value` if there was none, which then
    /// stands, or the one there was.
    fn settle<'a>(&'a self, repository: u64, name: &'a str, value: &'a str) -> BoxFut<'a, Result<String, Error>>;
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

/// In-memory [`Firsts`]: nothing is left after a restart.
#[derive(Default)]
pub struct MemFirsts {
    values: Mutex<BTreeMap<(i64, String), String>>,
}

impl Firsts for MemFirsts {
    fn settle<'a>(&'a self, repository: u64, name: &'a str, value: &'a str) -> BoxFut<'a, Result<String, Error>> {
        let settled = checked(repository, name, value)
            .map(|number| lock(&self.values).entry((number, name.to_owned())).or_insert_with(|| value.to_owned()).clone());
        Box::pin(std::future::ready(settled))
    }
}

#[cfg(feature = "postgres")]
mod pg {
    use super::{Firsts, checked};
    use crate::Error;
    use mek_core::cache::BoxFut;
    use mek_db::pg::Pool;

    /// Postgres [`Firsts`].
    pub struct PgFirsts {
        pool: Pool,
    }

    /// An update that changes nothing, so that the row comes back whoever wrote it.
    const SETTLE: &str = "INSERT INTO mek_first_value AS f (repository, name, value) VALUES ($1, $2, $3)
        ON CONFLICT (repository, name) DO UPDATE SET value = f.value RETURNING value";

    fn err(e: impl std::fmt::Display) -> Error {
        Error::Store(e.to_string())
    }

    impl PgFirsts {
        pub fn new(pool: Pool) -> Self {
            PgFirsts { pool }
        }

        async fn settle_at(&self, repository: u64, name: &str, value: &str) -> Result<String, Error> {
            let number = checked(repository, name, value)?;
            let c = mek_db::pg::client(&self.pool).await.map_err(err)?;
            let row = c.query_one(SETTLE, &[&number, &name, &value]).await.map_err(err)?;
            Ok(row.get(0))
        }
    }

    impl Firsts for PgFirsts {
        fn settle<'a>(&'a self, repository: u64, name: &'a str, value: &'a str) -> BoxFut<'a, Result<String, Error>> {
            Box::pin(self.settle_at(repository, name, value))
        }
    }
}

#[cfg(feature = "postgres")]
pub use pg::PgFirsts;

#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    //! The [`Firsts`] contract as a suite any store runs: here on [`MemFirsts`](super::MemFirsts), in the e2e suite on
    //! [`PgFirsts`](super::PgFirsts) too.

    use super::{Firsts, MAX_FIRST_NAME, MAX_FIRST_VALUE};

    /// Every check, on one store.
    pub async fn run_all(s: &dyn Firsts) {
        let settle = async |repository, name: &str, value: &str| s.settle(repository, name, value).await;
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        conformance::run_all(&MemFirsts::default()).await;
    }
}
