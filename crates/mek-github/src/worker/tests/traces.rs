//! Each run's trace, whatever happens to the look at it (#190). Here every request to GitHub and every wait takes time on
//! the fake clock, so a moment that no stage covers is seen.

use super::*;
use mek_runs::trace::{Span, Trace};
use std::sync::Mutex;
use tear_pbt::prelude::*;
use tear_pbt::property;
use tokio::sync::Notify;

/// How long each request takes.
const REQUEST: Duration = Duration::from_millis(30);

/// GitHub, a request at a time on the clock.
struct Slow {
    github: Arc<FakeGithub>,
    clock: Fake,
    /// What happens at a request to come, and how many come before it.
    later: Mutex<Option<(usize, Later)>>,
    hung: Notify,
}

#[derive(Clone, Copy, Debug)]
enum Later {
    /// GitHub has made the merge commit.
    Merged(u8),
    /// No answer comes.
    Hangs,
}

impl Http for Slow {
    fn send<'a>(
        &'a self,
        method: http::Method,
        url: &'a str,
        headers: &'a [(http::HeaderName, http::HeaderValue)],
        body: Option<bytes::Bytes>,
    ) -> mek_core::cache::BoxFut<'a, Result<mek_client::Response, mek_client::Error>> {
        self.clock.advance(REQUEST);
        let due = {
            let mut later = mek_core::clock::lock(&self.later);
            match later.take() {
                Some((0, what)) => Some(what),
                Some((before, what)) => {
                    *later = Some((before.saturating_sub(1), what));
                    None
                }
                None => None,
            }
        };
        match due {
            Some(Later::Hangs) => {
                self.hung.notify_one();
                return Box::pin(std::future::pending());
            }
            Some(Later::Merged(merge)) => self.github.merge(5, &sha(merge)),
            None => {}
        }
        self.github.send(method, url, headers, body)
    }
}

/// Waits by moving the clock.
struct Naps(Fake);

impl Sleeper for Naps {
    fn sleep(&self, wait: Duration) -> impl Future<Output = ()> + Send {
        self.0.advance(wait);
        std::future::ready(())
    }
}

struct World {
    http: Arc<Slow>,
    store: Arc<dyn Store>,
    pem: String,
    /// The last commit a push had: each has its own, and so has its merge.
    pushed: u8,
}

/// What a push meets.
#[derive(Clone, Copy, Debug)]
enum Meets {
    Nothing,
    Conflict,
    /// The merge commit is there only after this many requests.
    NotMade(usize),
    /// After this many requests, this many fail.
    Fails(usize, usize),
    /// A newer delivery stops the look after this many requests.
    Stopped(usize),
    /// mek dies after this many requests, and the next one starts.
    Restart(usize),
}

impl World {
    fn new(pem: &str) -> World {
        let clock = Fake::at_unix(1_700_000_000);
        let github = Arc::new(FakeGithub::new(pem, Arc::new(clock.clone())));
        github.lock_at(&sha(1), &lockfile("one"));
        github.lock_at(&sha(3), &lockfile("three"));
        github.file_at(&sha(3), crate::pipeline::FILE, "await lockRules();");
        let http = Arc::new(Slow { github, clock, later: Mutex::default(), hung: Notify::new() });
        World { http, store: Arc::new(MemStore::default()), pem: pem.to_owned(), pushed: 10 }
    }

    fn worker(&self) -> Worker<Naps> {
        let clock = self.http.clock.clone();
        let settings = FakeGithub::settings(&self.pem, "https://api.github.com");
        let (_, worker) = start(settings, self.http.clone(), Arc::new(clock.clone()), Naps(clock));
        worker.with_runs(self.store.clone())
    }

    /// A push to pull request 5, and mek's look at it, 40 ms after the delivery. Whether a run was surely judged.
    async fn push(&mut self, meets: Meets) -> bool {
        let (head, merge) = (self.pushed.saturating_add(1), self.pushed.saturating_add(2));
        self.pushed = merge;
        let github = &self.http.github;
        for commit in [head, merge] {
            github.lock_at(&sha(commit), &lockfile("three"));
            github.file_at(&sha(commit), crate::pipeline::FILE, "await lockRules();");
        }
        github.pull(5, &sha(head), &sha(3), &sha(1));
        if !matches!(meets, Meets::Conflict | Meets::NotMade(_)) {
            github.merge(5, &sha(merge));
        }
        let later = match meets {
            Meets::NotMade(after) => Some((after, Later::Merged(merge))),
            Meets::Stopped(after) | Meets::Restart(after) => Some((after, Later::Hangs)),
            Meets::Nothing | Meets::Conflict | Meets::Fails(..) => None,
        };
        *mek_core::clock::lock(&self.http.later) = later;
        match meets {
            Meets::Conflict => github.conflict(5),
            Meets::Fails(after, times) => github.refuse(false, after, times),
            _ => {}
        }

        let pull = PullJob { number: 5, push_time: None, receipt: time::unix_ms(&self.http.clock) };
        let job = Job { repository: crate::fake::repository(), kind: Kind::Pull(pull), installation: crate::fake::INSTALLATION };
        self.http.clock.advance(Duration::from_millis(40));
        let worker = self.worker();
        let (handle, stop) = futures_util::future::AbortHandle::new_pair();
        let hung = {
            let mut look = std::pin::pin!(worker.look_until(&job, stop));
            tokio::select! {
                () = &mut look => false,
                () = self.http.hung.notified() => {
                    if matches!(meets, Meets::Stopped(_)) {
                        handle.abort();
                        look.await;
                    }
                    true
                }
            }
        };
        *mek_core::clock::lock(&self.http.later) = None;
        github.unbreak();
        if hung && matches!(meets, Meets::Restart(_)) {
            let next = self.worker();
            next.resume().await;
            while let Some(job) = next.queue.take(false) {
                next.look_all(&job).await;
            }
        }
        match meets {
            Meets::Nothing | Meets::NotMade(_) => true,
            Meets::Conflict | Meets::Fails(..) | Meets::Stopped(_) | Meets::Restart(_) => false,
        }
    }

    /// Every trace of every run, the newest run's first.
    async fn traces(&self) -> Vec<(mek_runs::Run, Vec<Trace>)> {
        let mut traces = Vec::new();
        for listed in self.store.recent(None).await.expect("the runs") {
            let of = self.store.traces(listed.run.id).await.expect("its traces");
            traces.push((listed.run, of));
        }
        traces
    }
}

/// Why this isn't a whole trace: the stages sum to the root, one after the other, with nothing left over.
fn wrong(trace: &Trace) -> Option<String> {
    let root = trace.root();
    let stages: Vec<&Span> = trace.children(root).map(|(_, span)| span).collect();
    let whole = trace.span(root)?;
    let sum: i64 = stages.iter().filter_map(|span| span.millis()).sum();
    if trace.unattributed(root) != Some(0) || Some(sum) != whole.millis() {
        return Some(format!("the stages sum to {sum}:\n{trace}"));
    }
    let chained = stages.windows(2).all(|pair| pair[0].end == Some(pair[1].start));
    let known = stages.iter().all(|span| ["queue", "plan", "jobs", "checks", "retry"].contains(&span.name.as_str()));
    (!chained || !known || whole.start != stages[0].start).then(|| format!("the stages aren't one chain:\n{trace}"))
}

fn names(trace: &Trace) -> Vec<&str> {
    trace.children(trace.root()).map(|(_, span)| span.name.as_str()).collect()
}

/// The model: any pushes, each meeting anything, leave every run with whole traces, and every run whose verdict was
/// posted has one, also when mek died just after.
#[test]
fn every_run_has_a_whole_trace() {
    let pem = mek_testkit::rsa_key();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
    let step = gens::tuple((gens::usize_range(0..=5), gens::usize_range(0..=30), gens::usize_range(1..=6)));
    property(gens::vec(step, 1..=6), |_cx, steps: Vec<(usize, usize, usize)>| {
        let ran: Result<(), String> = runtime.block_on(async {
            let mut world = World::new(&pem);
            for (what, after, times) in &steps {
                let meets = match what {
                    0 => Meets::Nothing,
                    1 => Meets::Conflict,
                    2 => Meets::NotMade(*after),
                    3 => Meets::Fails(*after, *times),
                    4 => Meets::Stopped(*after),
                    _ => Meets::Restart(*after),
                };
                let judged = world.push(meets).await;
                let traces = world.traces().await;
                let merge = sha(world.pushed);
                let newest = traces.iter().find(|(run, _)| run.about.files.as_str() == merge);
                if judged && newest.is_none_or(|(run, of)| run.outcome.is_none() || of.len() != 1) {
                    return Err(format!("{meets:?}: {newest:?}"));
                }
                for (run, of) in &traces {
                    if run.timing.is_some() && of.is_empty() {
                        return Err(format!("{meets:?}: a judged run has no trace: {run:?}"));
                    }
                    if let Some(why) = of.iter().find_map(wrong) {
                        return Err(format!("{meets:?}: {why}"));
                    }
                }
            }
            Ok(())
        });
        prop_assert!(ran.is_ok(), "{steps:?}: {ran:?}");
    })
    .check();
}

/// Found by the model when a trace was kept only at the look's end: mek died between the verdict and the last look at what
/// the pull request shows, and the run had no trace.
#[tokio::test]
async fn a_mek_that_dies_just_after_the_verdict_kept_its_trace() {
    let mut world = World::new(&mek_testkit::rsa_key());
    for after in 0..30 {
        world.push(Meets::Restart(after)).await;
        let judged = world.traces().await.into_iter().filter(|(run, _)| run.timing.is_some());
        let without: Vec<mek_runs::Run> = judged.filter(|(_, of)| of.is_empty()).map(|(run, _)| run).collect();
        assert_eq!(without, [], "after {after} requests");
    }
}

#[tokio::test]
async fn the_wait_for_githubs_merge_is_in_the_plan() {
    let mut world = World::new(&mek_testkit::rsa_key());
    world.push(Meets::NotMade(12)).await;
    let (_, of) = world.traces().await.remove(0);
    let trace = &of[0];
    assert_eq!(names(trace), ["queue", "plan", "jobs", "checks"]);
    let (_, plan) = trace.children(trace.root()).nth(1).expect("the plan");
    let polls: u32 = plan.attributes["merge_polls"].parse().expect("a number");
    assert!(polls > 0 && plan.millis() > Some(i64::from(polls) * 250), "{trace}");
}

/// The first try ran the program and failed to post: its stages are there, then the wait, then the try that posted.
#[tokio::test]
async fn a_try_that_failed_stays_in_the_trace() {
    let mut world = World::new(&mek_testkit::rsa_key());
    world.http.github.refuse(true, 0, 1);
    world.push(Meets::Nothing).await;
    let (run, of) = world.traces().await.remove(0);
    assert_eq!(run.outcome, Some(mek_runs::Outcome::Passed));
    assert_eq!(of.len(), 1);
    assert_eq!(names(&of[0]), ["queue", "plan", "jobs", "checks", "retry", "plan", "checks"]);
    assert_eq!(of[0].span(of[0].root()).expect("the root").attributes["tries"], "2");
    assert_eq!(wrong(&of[0]), None);
}

/// A newer delivery stops the look: what the run took until then is kept, and so is the run's next attempt.
#[tokio::test]
async fn a_stopped_look_keeps_its_trace() {
    let world = &mut World::new(&mek_testkit::rsa_key());
    let mut kept = 0;
    for after in 0..30 {
        world.push(Meets::Stopped(after)).await;
        let traces = world.traces().await;
        kept += traces.iter().filter(|(run, of)| run.outcome.is_none() && !of.is_empty()).count();
    }
    assert!(kept > 0, "some look was stopped in the middle of its run");
}

/// Main's own run posts no verdict, and has a trace all the same.
#[tokio::test]
async fn mains_run_has_a_trace() {
    let world = World::new(&mek_testkit::rsa_key());
    world.http.github.move_branch("trunk", &sha(3));
    world
        .worker()
        .look_all(&Job { repository: crate::fake::repository(), kind: Kind::Push, installation: crate::fake::INSTALLATION })
        .await;
    let (run, of) = world.traces().await.remove(0);
    assert!(run.about.is_push());
    assert_eq!((of.len(), names(&of[0])), (1, vec!["plan", "jobs", "checks"]));
    assert_eq!(of[0].span(of[0].root()).expect("the root").name, "main");
    assert_eq!(wrong(&of[0]), None);
}
