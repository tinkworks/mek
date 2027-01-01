//! mek finds the checks it posted in its own record, and asks GitHub only when that doesn't know (#447).

use super::{App, app, expected, lockfile, pipeline_app};
use crate::api::Sha;
use crate::fake::{Trouble, sha};
use crate::lock::JUDGE;
use crate::pipeline::VERDICT;
use crate::worker::post::{On, RECORD_LIMIT};
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use mek_runs::posted::Turn;
use mek_runs::{Error, MemPosted, MemStore, Place, Posted, Store};
use std::sync::{Arc, Mutex};

const PROGRAM: &str = "await lockRules();";

impl App {
    /// How often GitHub listed the commit's checks while mek worked off one more delivery.
    async fn lists(&self, action: &str) -> usize {
        let before = self.github.checks_listed();
        self.deliver(action);
        self.work().await;
        self.github.checks_listed().saturating_sub(before)
    }
}

/// The saving: GitHub is asked once for a commit mek never posted on, and not again. Without a record it is asked at
/// every look, two for the first event.
#[tokio::test]
async fn github_lists_a_commits_checks_only_while_mek_has_no_record_of_one() {
    for (app, what) in [(app(), "Cargo.lock alone"), (pipeline_app(PROGRAM, &lockfile("three")), "a pipeline")] {
        assert_eq!(app.lists("opened").await, 1, "{what}");
        assert_eq!(app.lists("synchronize").await, 0, "{what}");
        assert_eq!(app.checks().len(), 1, "{what}");
    }
    for (mut app, what) in [(app(), "Cargo.lock alone"), (pipeline_app(PROGRAM, &lockfile("three")), "a pipeline")] {
        app.worker.posted = None;
        assert_eq!(app.lists("opened").await, 2, "{what}");
        assert_eq!(app.lists("synchronize").await, 1, "{what}");
        assert_eq!(app.checks().len(), 1, "{what}");
    }
}

/// mek restarts: the next start finds the check in the record, and one from before there was a record at GitHub.
#[tokio::test]
async fn a_restart_posts_no_check_again() {
    for recorded in [true, false] {
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app(PROGRAM, &lockfile("three"));
        app.worker = app.worker.with_runs(store.clone());
        if !recorded {
            app.worker.posted = None;
        }
        app.deliver("opened");
        app.work().await;
        let mut later = app.another();
        later.worker = later.worker.with_runs(store);
        assert_eq!(later.lists("synchronize").await, usize::from(!recorded));
        assert_eq!(app.checks().len(), 1, "recorded: {recorded}");
    }
}

/// The answer to the post is lost, and mek restarts before it tries again: the record knows that it doesn't know.
#[tokio::test]
async fn a_post_cut_off_half_way_is_looked_for_at_github() {
    let app = app();
    app.deliver("opened");
    app.work().await;
    let place = Place {
        repository: crate::fake::REPOSITORY_ID,
        commit: mek_runs::Commit::new(&sha(2)).expect("a commit"),
        name: crate::api::CHECK.to_owned(),
    };
    app.posted.begin(&place).await.expect("begin");
    let later = app.another();
    assert_eq!(later.lists("synchronize").await, 1);
    assert_eq!(app.checks(), [expected(2, "failure", 1)]);
}

/// mek's "not judged" is recorded too, so the next event judges the commit as if it weren't there.
#[tokio::test]
async fn a_not_judged_covers_the_record_as_it_covers_the_check() {
    let app = app();
    app.github.trouble(Trouble::Status(401));
    app.deliver("opened");
    app.work().await;
    let gave_up = format!("{} failure {JUDGE} gave up", sha(2));
    assert_eq!(app.checks(), std::slice::from_ref(&gave_up));
    assert_eq!(app.lists("opened").await, 0);
    assert_eq!(app.checks(), [gave_up, expected(2, "failure", 1)]);
}

/// How the record's database does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Database {
    Well,
    Fails,
    /// It takes a statement and never answers.
    Stalls,
}

struct Record {
    store: MemPosted,
    database: Mutex<Database>,
}

impl Record {
    /// `call` is made only if the database is well.
    fn ask<'a, T: Send + 'a>(&self, call: impl FnOnce() -> BoxFut<'a, Result<T, Error>>) -> BoxFut<'a, Result<T, Error>> {
        match *lock(&self.database) {
            Database::Well => call(),
            Database::Fails => Box::pin(std::future::ready(Err(Error::Store("away".to_owned())))),
            Database::Stalls => Box::pin(std::future::pending()),
        }
    }
}

impl Posted for Record {
    fn newest<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Option<String>, Error>> {
        self.ask(|| self.store.newest(place))
    }

    fn begin<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Turn, Error>> {
        self.ask(|| self.store.begin(place))
    }

    fn end<'a>(&'a self, place: &'a Place, turn: Turn, id: &'a str) -> BoxFut<'a, Result<bool, Error>> {
        self.ask(|| self.store.end(place, turn, id))
    }
}

/// The database fails or stalls: checks are posted all the same, each call waits no longer than its limit, and what the
/// record had before that isn't believed after.
#[tokio::test]
async fn a_record_that_fails_or_stalls_keeps_no_check_from_being_posted() {
    for (trouble, waits) in [(Database::Fails, 0), (Database::Stalls, 2)] {
        let record = Arc::new(Record { store: MemPosted::default(), database: Mutex::new(Database::Well) });
        let mut app = pipeline_app(PROGRAM, &lockfile("three"));
        app.worker = app.worker.with_posted(record.clone());
        app.deliver("opened");
        app.work().await;
        assert!(app.worker.retry.sleeper().recorded().is_empty(), "no timer while the database is well");

        *lock(&record.database) = trouble;
        app.github.file_at(&sha(8), crate::pipeline::FILE, PROGRAM);
        app.github.lock_at(&sha(8), &lockfile("three"));
        app.github.merge(5, &sha(8));
        app.deliver("synchronize");
        app.work().await;
        assert_eq!(app.checks().len(), 2, "{trouble:?}: posted without a record");
        // The newest and the begin. The look after the post knows that the record is no use.
        assert_eq!(app.worker.retry.sleeper().recorded(), vec![RECORD_LIMIT; waits], "{trouble:?}");

        *lock(&record.database) = Database::Well;
        assert_eq!(app.lists("synchronize").await, 1, "{trouble:?}: the record still has the check before: GitHub says");
        assert_eq!(app.checks().len(), 2);
        assert!(app.github.checks().iter().all(|check| check["name"] == VERDICT));
    }
}

/// The database stalls after GitHub took the check: the look goes on, and the record doesn't know the check.
#[tokio::test]
async fn an_end_that_stalls_leaves_the_check_to_github() {
    let record = Record { store: MemPosted::default(), database: Mutex::new(Database::Well) };
    let record = Arc::new(record);
    let app = app();
    let worker = app.another().worker.with_posted(record.clone());
    let at = Sha::of(&mek_runs::Commit::new(&sha(2)).expect("a commit"));
    let on = On { repository: crate::fake::REPOSITORY_ID, at: &at, name: VERDICT };
    let post = async {
        *lock(&record.database) = Database::Stalls;
        Ok(())
    };
    worker.recorded(on, "an id", post).await.expect("posted");
    assert_eq!(worker.retry.sleeper().recorded(), [RECORD_LIMIT]);
    *lock(&record.database) = Database::Well;
    let place = Place { repository: on.repository, commit: at.commit().expect("a commit"), name: VERDICT.to_owned() };
    assert_eq!(record.newest(&place).await, Ok(None));
}
