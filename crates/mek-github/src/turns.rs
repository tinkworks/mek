//! Whose turn it is to parse. One parse goes at a time in the process, `nagz()`'s or `a11yLint()`'s, so that what they
//! take doesn't add up, and none goes without its turn.
//!
//! A turn goes to the repository that had its last one the longest ago, and within a repository to the call that came
//! first: a repository with many calls doesn't keep the others waiting for all of them. Its own changes and its merge
//! queue go before the pull requests from forks.

use mek_core::clock::lock;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::oneshot;

/// How long a call waits for its turn. A call whose turn hasn't come by then says [`BUSY`].
pub(crate) const PATIENCE: Duration = Duration::from_mins(30);

/// What a job says when its turn didn't come.
pub(crate) const BUSY: &str = "mek is busy: the turn of these files to be parsed didn't come in time";

/// The process's one place to parse.
pub(crate) static PARSING: Turns = Turns::new();

/// The one place of `repoRules()` and of `plan()`'s scan of the sources: they wait for each other, so that what they take
/// doesn't add up, and not for a parse, which may take most of a minute.
pub(crate) static RULES: Turns = Turns::new();

pub(crate) struct Turns(Mutex<State>);

struct State {
    taken: bool,
    /// Counts calls and turns, to tell which was before which.
    count: u64,
    /// Who waits, by when they came.
    waiting: BTreeMap<u64, Waiting>,
    /// When each repository had its last turn.
    last: BTreeMap<String, u64>,
}

struct Waiting {
    repository: String,
    /// Whether it goes before the repository's other calls.
    first: bool,
    /// The thread it waits on, as every test has its own and they share [`PARSING`].
    #[cfg(test)]
    on: std::thread::ThreadId,
    tell: oneshot::Sender<Turn>,
}

/// The turn, until it is dropped.
pub(crate) struct Turn(&'static Turns);

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.pass_on();
    }
}

/// Takes a call off the list when it stops waiting, also when its run is dropped.
struct Listed(&'static Turns, u64);

impl Drop for Listed {
    fn drop(&mut self) {
        lock(&self.0.0).waiting.remove(&self.1);
    }
}

impl State {
    fn next_count(&mut self) -> u64 {
        self.count = self.count.saturating_add(1);
        self.count
    }

    fn give(&mut self, repository: String) {
        self.taken = true;
        let now = self.next_count();
        self.last.insert(repository, now);
    }
}

impl Turns {
    pub(crate) const fn new() -> Turns {
        Turns(Mutex::new(State { taken: false, count: 0, waiting: BTreeMap::new(), last: BTreeMap::new() }))
    }

    /// Waits at most `patience` for the turn of a call for `repository`; `None` when it didn't come. Calls that go `first`
    /// have theirs before the repository's others.
    pub(crate) async fn turn(&'static self, repository: &str, first: bool, patience: Duration) -> Option<Turn> {
        let (listed, told) = {
            let mut state = lock(&self.0);
            if !state.taken {
                state.give(repository.to_owned());
                return Some(Turn(self));
            }
            let (tell, told) = oneshot::channel();
            let at = state.next_count();
            let call = Waiting {
                repository: repository.to_owned(),
                first,
                #[cfg(test)]
                on: std::thread::current().id(),
                tell,
            };
            state.waiting.insert(at, call);
            (Listed(self, at), told)
        };
        let turn = tokio::time::timeout(patience, told).await.ok().and_then(Result::ok);
        drop(listed);
        if turn.is_none() {
            tracing::warn!(repository, "a parse's turn didn't come in time");
            crate::parser::count_busy();
        }
        turn
    }

    /// The calls that wait on the thread `on`, by when they came.
    #[cfg(test)]
    pub(crate) fn waiting_on(&self, on: std::thread::ThreadId) -> Vec<u64> {
        lock(&self.0).waiting.iter().filter(|(_, call)| call.on == on).map(|(at, _)| *at).collect()
    }

    fn pass_on(&'static self) {
        let next = {
            let mut state = lock(&self.0);
            let next = state.waiting.iter().min_by_key(|(at, call)| (state.last.get(&call.repository).copied(), !call.first, **at));
            let next = next.map(|(at, _)| *at).and_then(|at| state.waiting.remove(&at));
            match &next {
                Some(call) => state.give(call.repository.clone()),
                None => state.taken = false,
            }
            next
        };
        if let Some(call) = next {
            // Refused by a call that just gave up, or never received by it: the turn is dropped and goes on to the next.
            drop(call.tell.send(Turn(self)));
        }
    }
}

/// Does `work` on a task of its own, so that it goes on, and a turn it was given isn't left unused, while the run is at
/// another job. It ends with the run. `None` when it stopped before its answer.
pub(crate) async fn with_run<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> Option<T> {
    // Ends its task when it is dropped.
    let mut task = tokio::task::JoinSet::new();
    task.spawn(work);
    task.join_next().await?.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn turns() -> &'static Turns {
        Box::leak(Box::new(Turns::new()))
    }

    /// Calls for `repositories`, in that order, each on a task that notes its turn and ends it. One that ends in `?` is a
    /// fork's.
    async fn order_of(turns: &'static Turns, repositories: &[&'static str]) -> Vec<String> {
        let first = turns.turn(repositories[0], true, PATIENCE).await.expect("free");
        let had = Arc::new(Mutex::new(Vec::new()));
        let calls: Vec<_> = repositories[1..]
            .iter()
            .enumerate()
            .map(|(n, &repository)| {
                let had = Arc::clone(&had);
                tokio::spawn(async move {
                    let _turn = turns.turn(repository.trim_end_matches('?'), !repository.ends_with('?'), PATIENCE).await.expect("its turn");
                    lock(&had).push(format!("{repository}{n}"));
                })
            })
            .collect();
        // Each is on the list, in this order: the test's one thread runs them as they were spawned.
        while lock(&turns.0).waiting.len() < calls.len() {
            tokio::task::yield_now().await;
        }
        drop(first);
        for call in calls {
            call.await.expect("no panic");
        }
        std::mem::take(&mut *lock(&had))
    }

    #[tokio::test(start_paused = true)]
    async fn one_repository_goes_first_come_first_served() {
        assert_eq!(order_of(turns(), &["a", "a", "a", "a"]).await, ["a0", "a1", "a2"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_repository_with_many_calls_does_not_take_every_turn() {
        let turns = turns();
        assert_eq!(order_of(turns, &["a", "a", "a", "a", "b", "c", "b"]).await, ["b3", "c4", "a0", "b5", "a1", "a2"]);
        assert!(!lock(&turns.0).taken, "free again");
    }

    #[tokio::test(start_paused = true)]
    async fn own_changes_go_before_those_of_forks() {
        assert_eq!(order_of(turns(), &["a", "a?", "a?", "a", "b?", "a"]).await, ["b?3", "a2", "a4", "a?0", "a?1"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_gives_up_and_its_place_goes_to_nobody() {
        let turns = turns();
        let first = turns.turn("a", true, PATIENCE).await.expect("free");
        let began = tokio::time::Instant::now();
        assert!(turns.turn("b", true, PATIENCE).await.is_none(), "no second parse starts beside the first");
        assert_eq!(began.elapsed(), PATIENCE);
        // A run that is dropped while it waits.
        let waits = tokio::spawn(turns.turn("c", true, PATIENCE));
        while lock(&turns.0).waiting.is_empty() {
            tokio::task::yield_now().await;
        }
        waits.abort();
        assert!(waits.await.is_err_and(|error| error.is_cancelled()));
        assert!(lock(&turns.0).waiting.is_empty());
        drop(first);
        drop(turns.turn("b", true, PATIENCE).await.expect("free"));
    }

    /// The turn was given to a call whose run ended before it took it.
    #[tokio::test(start_paused = true)]
    async fn a_turn_that_nobody_took_goes_on() {
        let turns = turns();
        let first = turns.turn("a", true, PATIENCE).await.expect("free");
        let mut gone = Box::pin(turns.turn("b", true, PATIENCE));
        assert!(gone.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())).is_pending());
        drop(first);
        drop(gone);
        drop(turns.turn("a", true, Duration::ZERO).await.expect("free"));
    }
}
