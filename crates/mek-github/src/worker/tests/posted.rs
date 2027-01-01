//! mek finds the checks it posted in its own record, and asks GitHub only when that doesn't know (#447).

use super::{App, app, expected, lockfile, pipeline_app};
use crate::fake::{Trouble, sha};
use crate::lock::JUDGE;
use crate::pipeline::VERDICT;
use mek_core::cache::BoxFut;
use mek_runs::posted::Turn;
use mek_runs::{Error, MemPosted, MemStore, Place, Posted, Store};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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

/// A record whose database is away.
#[derive(Default)]
struct Away {
    store: MemPosted,
    away: AtomicBool,
}

impl Away {
    fn unless_away<'a, T: Send + 'a>(&self, answer: BoxFut<'a, Result<T, Error>>) -> BoxFut<'a, Result<T, Error>> {
        if self.away.load(Ordering::SeqCst) { Box::pin(std::future::ready(Err(Error::Store("away".to_owned())))) } else { answer }
    }
}

impl Posted for Away {
    fn newest<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Option<String>, Error>> {
        self.unless_away(self.store.newest(place))
    }

    fn begin<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Turn, Error>> {
        // Not `unless_away(begin(..))`: the store in memory begins at once.
        if self.away.load(Ordering::SeqCst) { self.unless_away(Box::pin(std::future::pending())) } else { self.store.begin(place) }
    }

    fn end<'a>(&'a self, place: &'a Place, turn: Turn, id: &'a str) -> BoxFut<'a, Result<bool, Error>> {
        self.store.end(place, turn, id)
    }
}

/// The database is away: checks are posted all the same, and what the record had before that isn't believed after.
#[tokio::test]
async fn a_record_that_fails_keeps_no_check_from_being_posted() {
    let record = Arc::new(Away::default());
    let mut app = pipeline_app(PROGRAM, &lockfile("three"));
    app.worker = app.worker.with_posted(record.clone());
    app.deliver("opened");
    app.work().await;

    record.away.store(true, Ordering::SeqCst);
    app.github.file_at(&sha(8), crate::pipeline::FILE, PROGRAM);
    app.github.lock_at(&sha(8), &lockfile("three"));
    app.github.merge(5, &sha(8));
    app.deliver("synchronize");
    app.work().await;
    assert_eq!(app.checks().len(), 2, "posted without a record");

    record.away.store(false, Ordering::SeqCst);
    assert_eq!(app.lists("synchronize").await, 1, "the record still has the check before: GitHub says");
    assert_eq!(app.checks().len(), 2);
    assert!(app.github.checks().iter().all(|check| check["name"] == VERDICT));
}
