//! The newest check mek posted of each name on a commit, so that "is it there already" needs no read of GitHub (#447).
//!
//! What a store says must be what GitHub shows, or nothing. So a post has two writes around it: [`Posted::begin`]
//! forgets the check before, and [`Posted::end`] says which one is there now. Between them, and after a post that failed
//! or was cut off, the store knows nothing, and the caller asks GitHub. When two posts of one name overlap, as two meks'
//! can, GitHub may have taken them in either order: then the store never knows again for that commit.
//!
//! **Versions before this record** post without it, during the deploy that brings it and after a rollback. If such a mek
//! covers a recorded verdict with its "gave up" and doesn't put the verdict back, the record still has the verdict, and
//! the commit stays red until someone presses "Re-run" or pushes.
//!
//! [`MemPosted`] is the store for tests, and [`PgPosted`] (feature `postgres`) the real one. All meks that post to the
//! same repositories must share one.

use crate::{Commit, Error};
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// The checks of one name on a commit.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    /// GitHub's number for the repository.
    pub repository: u64,
    pub commit: Commit,
    pub name: String,
}

impl Place {
    fn number(&self) -> Result<i64, Error> {
        i64::try_from(self.repository).map_err(|_| Error::Refused(format!("{} is not a repository's number", self.repository)))
    }
}

/// A post that began.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Turn(i64);

/// Which check mek posted last. Each call happens whole or not at all.
pub trait Posted: Send + Sync {
    /// The id of the newest check, or `None` if the store doesn't know: there may be one, and GitHub knows.
    fn newest<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Option<String>, Error>>;

    /// A post begins: from now on the store doesn't know the newest check. To be stored before GitHub is asked.
    fn begin<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Turn, Error>>;

    /// GitHub took the check with this `id`. False, and nothing is stored, if another post overlapped it.
    fn end<'a>(&'a self, place: &'a Place, turn: Turn, id: &'a str) -> BoxFut<'a, Result<bool, Error>>;
}

/// In-memory [`Posted`], for tests: the same rules as Postgres, and nothing left after a restart.
#[derive(Default)]
pub struct MemPosted {
    rows: Mutex<BTreeMap<Place, Row>>,
}

#[derive(Default)]
struct Row {
    turn: i64,
    id: Option<String>,
    contested: bool,
}

impl MemPosted {
    fn begin_now(&self, place: &Place) -> Result<Turn, Error> {
        place.number()?;
        let mut rows = lock(&self.rows);
        let row = rows.entry(place.clone()).or_default();
        row.contested |= row.turn > 0 && row.id.is_none();
        row.turn = row.turn.saturating_add(1);
        row.id = None;
        Ok(Turn(row.turn))
    }

    fn end_now(&self, place: &Place, turn: Turn, id: &str) -> bool {
        let mut rows = lock(&self.rows);
        let Some(row) = rows.get_mut(place).filter(|row| row.turn == turn.0 && !row.contested) else { return false };
        row.id = Some(id.to_owned());
        true
    }
}

fn ready<'a, T: Send + 'a>(value: T) -> BoxFut<'a, T> {
    Box::pin(std::future::ready(value))
}

impl Posted for MemPosted {
    fn newest<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Option<String>, Error>> {
        ready(Ok(lock(&self.rows).get(place).and_then(|row| row.id.clone())))
    }

    fn begin<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Turn, Error>> {
        ready(self.begin_now(place))
    }

    fn end<'a>(&'a self, place: &'a Place, turn: Turn, id: &'a str) -> BoxFut<'a, Result<bool, Error>> {
        ready(Ok(self.end_now(place, turn, id)))
    }
}

#[cfg(feature = "postgres")]
mod pg {
    use super::{Place, Posted, Turn};
    use crate::Error;
    use mek_core::cache::BoxFut;
    use mek_db::pg::{Pool, PooledClient};

    /// Postgres [`Posted`].
    pub struct PgPosted {
        pool: Pool,
    }

    const NEWEST: &str = "SELECT external_id FROM mek_posted_check WHERE repository = $1 AND commit_sha = $2 AND name = $3";
    /// One statement, so the row's lock puts two meks' posts in an order.
    const BEGIN: &str = "INSERT INTO mek_posted_check AS c (repository, commit_sha, name) VALUES ($1, $2, $3)
        ON CONFLICT (repository, commit_sha, name) DO UPDATE SET turn = c.turn + 1,
            contested = c.contested OR c.external_id IS NULL, external_id = NULL, updated_at = now()
        RETURNING turn";
    const END: &str = "UPDATE mek_posted_check SET external_id = $5, updated_at = now()
        WHERE repository = $1 AND commit_sha = $2 AND name = $3 AND turn = $4 AND NOT contested";

    fn err(e: impl std::fmt::Display) -> Error {
        Error::Store(e.to_string())
    }

    impl PgPosted {
        pub fn new(pool: Pool) -> Self {
            PgPosted { pool }
        }

        async fn client(&self) -> Result<PooledClient, Error> {
            mek_db::pg::client(&self.pool).await.map_err(err)
        }

        async fn newest_of(&self, place: &Place) -> Result<Option<String>, Error> {
            let repository = place.number()?;
            let c = self.client().await?;
            let row = c.query_opt(NEWEST, &[&repository, &place.commit.as_str(), &place.name]).await.map_err(err)?;
            Ok(row.and_then(|row| row.get(0)))
        }

        async fn begin_at(&self, place: &Place) -> Result<Turn, Error> {
            let repository = place.number()?;
            let c = self.client().await?;
            let row = c.query_one(BEGIN, &[&repository, &place.commit.as_str(), &place.name]).await.map_err(err)?;
            Ok(Turn(row.get(0)))
        }

        async fn end_at(&self, place: &Place, turn: Turn, id: &str) -> Result<bool, Error> {
            let repository = place.number()?;
            let c = self.client().await?;
            let stored = c.execute(END, &[&repository, &place.commit.as_str(), &place.name, &turn.0, &id]).await.map_err(err)?;
            Ok(stored > 0)
        }
    }

    impl Posted for PgPosted {
        fn newest<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Option<String>, Error>> {
            Box::pin(self.newest_of(place))
        }

        fn begin<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Turn, Error>> {
            Box::pin(self.begin_at(place))
        }

        fn end<'a>(&'a self, place: &'a Place, turn: Turn, id: &'a str) -> BoxFut<'a, Result<bool, Error>> {
            Box::pin(self.end_at(place, turn, id))
        }
    }
}

#[cfg(feature = "postgres")]
pub use pg::PgPosted;

#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    //! The [`Posted`] contract as a suite any store runs: here on [`MemPosted`](super::MemPosted), in the e2e suite on
    //! [`PgPosted`](super::PgPosted) too.

    use super::{Place, Posted};
    use crate::Commit;

    fn place(repository: u64, commit: u8, name: &str) -> Place {
        Place { repository, commit: Commit::new(&format!("{commit:02x}").repeat(20)).expect("40 hex digits"), name: name.to_owned() }
    }

    /// Every check, on one store: each has a repository of its own.
    pub async fn run_all(s: &dyn Posted) {
        tokio::join!(
            the_newest_check_is_known_once_its_post_ended(s),
            a_post_that_never_ended_leaves_the_newest_unknown(s),
            posts_that_overlap_leave_the_newest_unknown(s),
            each_place_is_its_own(s),
            a_repository_the_store_cant_number_is_refused(s),
        );
    }

    pub async fn the_newest_check_is_known_once_its_post_ended(s: &dyn Posted) {
        let at = place(1, 1, "mek");
        assert_eq!(s.newest(&at).await, Ok(None));
        for id in ["first", "second"] {
            let turn = s.begin(&at).await.expect("begin");
            assert_eq!(s.newest(&at).await, Ok(None), "GitHub may have it already, or not yet");
            assert_eq!(s.end(&at, turn, id).await, Ok(true));
            assert_eq!(s.newest(&at).await, Ok(Some(id.to_owned())));
        }
    }

    /// A restart, or an answer lost on the way: GitHub may have that check, and may yet take it after the next one.
    pub async fn a_post_that_never_ended_leaves_the_newest_unknown(s: &dyn Posted) {
        let at = place(2, 1, "mek");
        s.begin(&at).await.expect("begin");
        let next = s.begin(&at).await.expect("begin");
        assert_eq!(s.end(&at, next, "next").await, Ok(false));
        assert_eq!(s.newest(&at).await, Ok(None));
    }

    pub async fn posts_that_overlap_leave_the_newest_unknown(s: &dyn Posted) {
        for (commit, swapped) in [(1, false), (2, true)] {
            let at = place(3, commit, "mek");
            let one = s.begin(&at).await.expect("begin");
            let two = s.begin(&at).await.expect("begin");
            let order = if swapped { [(two, "two"), (one, "one")] } else { [(one, "one"), (two, "two")] };
            for (turn, id) in order {
                assert_eq!(s.end(&at, turn, id).await, Ok(false));
            }
            // A third can overlap the first too, for all the store knows.
            let three = s.begin(&at).await.expect("begin");
            assert_eq!(s.end(&at, three, "three").await, Ok(false));
            assert_eq!(s.newest(&at).await, Ok(None));
        }
    }

    pub async fn each_place_is_its_own(s: &dyn Posted) {
        let places = [place(4, 1, "mek"), place(4, 1, "mek / Cargo.lock"), place(4, 2, "mek"), place(5, 1, "mek")];
        for (n, at) in places.iter().enumerate() {
            let turn = s.begin(at).await.expect("begin");
            assert_eq!(s.end(at, turn, &n.to_string()).await, Ok(true));
        }
        for (n, at) in places.iter().enumerate() {
            assert_eq!(s.newest(at).await, Ok(Some(n.to_string())));
        }
    }

    pub async fn a_repository_the_store_cant_number_is_refused(s: &dyn Posted) {
        assert!(s.begin(&place(u64::MAX, 1, "mek")).await.is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        conformance::run_all(&MemPosted::default()).await;
    }

    /// Model (tear-pbt): some meks post to one place, each step one of begin, GitHub taking the check, and end, in any
    /// order between them. Any of them may stop half way, and GitHub may take its check much later. What the store says is
    /// what GitHub shows, or nothing; and after posts that all ended and didn't overlap it isn't nothing.
    mod model {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        enum Step {
            Began(Turn),
            Taken(Turn, String),
        }

        #[test]
        fn what_the_store_says_is_what_github_shows() {
            let step = gens::tuple((gens::u64_range(0..=2), gens::u64_range(0..=9)));
            property(gens::vec(step, 0..=60), move |_cx, steps: Vec<(u64, u64)>| {
                let place = Place { repository: 1, commit: Commit::new(&"a".repeat(40)).expect("a commit"), name: "mek".to_owned() };
                let store = MemPosted::default();
                let mut meks: BTreeMap<u64, Step> = BTreeMap::new();
                let (mut github, mut clean, mut posts) = (None, true, 0_u32);
                let mut late: Vec<String> = Vec::new();
                for (mek, dies) in steps {
                    match meks.remove(&mek) {
                        Some(Step::Began(_)) if dies == 0 => {
                            clean = false;
                            posts += 1;
                            late.push(format!("check {posts}"));
                        }
                        Some(Step::Taken(..)) if dies == 0 => clean = false,
                        None if dies == 1 && !late.is_empty() => github = late.pop(),
                        None => {
                            clean &= meks.is_empty();
                            meks.insert(mek, Step::Began(store.begin_now(&place).expect("begin")));
                        }
                        Some(Step::Began(turn)) => {
                            posts += 1;
                            let id = format!("check {posts}");
                            github = Some(id.clone());
                            meks.insert(mek, Step::Taken(turn, id));
                        }
                        Some(Step::Taken(turn, id)) => {
                            store.end_now(&place, turn, &id);
                        }
                    }
                    let says = lock(&store.rows).get(&place).and_then(|row| row.id.clone());
                    if says.is_some() {
                        prop_assert_eq!(&says, &github);
                    }
                    if clean && meks.is_empty() {
                        prop_assert_eq!(&says, &github);
                    }
                }
            })
            .check();
        }
    }
}
