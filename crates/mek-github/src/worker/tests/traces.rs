//! Each run's trace, whatever happens to the look at it (#190). Here every request to GitHub and every wait takes time on
//! the fake clock, so a moment that no stage covers is seen.

use super::*;
use mek_core::span;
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
    /// Each request, as a trace names it.
    asked: Mutex<Vec<String>>,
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
        let path = url.strip_prefix("https://api.github.com").expect("GitHub's API");
        mek_core::clock::lock(&self.asked).push(format!("github {method} {}", crate::api::template(path)));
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
        let http = Arc::new(Slow { github, clock, later: Mutex::default(), hung: Notify::new(), asked: Mutex::default() });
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
        let unheard = span::unheard();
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
        assert_eq!(span::unheard(), unheard, "{meets:?}: a call outside a span");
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
    if stages.iter().any(|span| span.name == "retry" && span.millis() == Some(0)) {
        return Some(format!("a wait that took no time:\n{trace}"));
    }
    (!chained || !known || whole.start != stages[0].start).then(|| format!("the stages aren't one chain:\n{trace}"))
}

/// The calls of a trace with this beginning of their name, in order.
fn calls<'a>(trace: &'a Trace, of: &str) -> Vec<&'a str> {
    trace.spans().filter(|(_, span)| span.name.starts_with(of)).map(|(_, span)| span.name.as_str()).collect()
}

/// A run's trace has each request in the order GitHub got them, and each query, in the stage that made it. A stage has no
/// time that they don't cover: on this clock nothing else takes any.
#[tokio::test]
async fn a_runs_trace_has_every_call_in_order() {
    let mut world = World::new(&mek_testkit::rsa_key());
    world.push(Meets::NotMade(4)).await;
    let (_, of) = world.traces().await.remove(0);
    let trace = &of[0];
    let asked = mek_core::clock::lock(&world.http.asked).clone();
    let traced = calls(trace, "github ");
    assert_eq!(traced, asked[..traced.len()], "{trace}");
    assert_eq!(traced.last(), Some(&"github POST /repos/{owner}/{repo}/check-runs"), "the verdict is the last: {trace}");
    assert_eq!(
        calls(trace, "runs."),
        ["runs.boot", "runs.end_others", "runs.open", "runs.call", "runs.finish", "runs.end", "runs.look"],
        "{trace}"
    );
    assert_eq!(calls(trace, "github.merge_wait"), ["github.merge_wait"], "{trace}");
    for (id, span) in trace.spans() {
        assert_eq!(trace.unattributed(id), Some(0), "{}: {trace}", span.name);
        if span.name.starts_with("github ") {
            assert_eq!(span.millis(), Some(30));
            for known in ["attempt", "status", "sent", "received"] {
                assert!(span.attributes.contains_key(known), "{known}: {span:?}");
            }
        }
    }
}

/// Nothing that could be used, or that somebody wrote, is in a trace: no token, no name of a repository or a file, no
/// commit.
#[tokio::test]
async fn a_trace_has_no_secret_and_no_name() {
    let mut world = World::new(&mek_testkit::rsa_key());
    for meets in [Meets::Nothing, Meets::NotMade(6), Meets::Conflict, Meets::Fails(3, 2)] {
        world.push(meets).await;
    }
    let mut private = world.http.github.credentials();
    private.extend([crate::fake::repository().to_string(), "Cargo.lock".to_owned(), crate::pipeline::FILE.to_owned()]);
    private.extend((1..=world.pushed).map(sha));
    let traces = world.traces().await;
    assert!(traces.len() > 2);
    for trace in traces.iter().flat_map(|(_, of)| of) {
        let text = trace.to_json().to_string();
        assert!(private.iter().all(|secret| !text.contains(secret.as_str())), "{trace}");
    }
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

/// A store that never answers when it is given a trace.
struct HangsOnTraces(MemStore);

impl Store for HangsOnTraces {
    fn contradict(&self, job: mek_runs::JobId) -> mek_core::cache::BoxFut<'_, Result<mek_runs::Contradicted, mek_runs::Error>> {
        self.0.contradict(job)
    }

    fn disagreements(&self) -> mek_core::cache::BoxFut<'_, Result<Vec<mek_runs::Disagreements>, mek_runs::Error>> {
        self.0.disagreements()
    }

    fn revoke_signers<'a>(&'a self, keep: &'a [[u8; 32]]) -> mek_core::cache::BoxFut<'a, Result<Vec<mek_runs::RunId>, mek_runs::Error>> {
        self.0.revoke_signers(keep)
    }

    fn boot(&self) -> mek_core::cache::BoxFut<'_, Result<mek_runs::Boot, mek_runs::Error>> {
        self.0.boot()
    }

    fn open<'a>(
        &'a self,
        boot: mek_runs::Boot,
        run: &'a mek_runs::NewRun,
    ) -> mek_core::cache::BoxFut<'a, Result<mek_runs::Opened, mek_runs::Error>> {
        self.0.open(boot, run)
    }

    fn take_over(&self, boot: mek_runs::Boot) -> mek_core::cache::BoxFut<'_, Result<mek_runs::Found, mek_runs::Error>> {
        self.0.take_over(boot)
    }

    fn call<'a>(
        &'a self,
        held: mek_runs::Held,
        call: &'a mek_runs::Call,
    ) -> mek_core::cache::BoxFut<'a, Result<mek_runs::Job, mek_runs::Error>> {
        self.0.call(held, call)
    }

    fn report_local<'a>(
        &'a self,
        answer: &'a mek_runs::LocalAnswer,
    ) -> mek_core::cache::BoxFut<'a, Result<mek_runs::LocalId, mek_runs::Error>> {
        self.0.report_local(answer)
    }

    fn finish<'a>(
        &'a self,
        held: mek_runs::Held,
        job: mek_runs::JobId,
        attempt: i16,
        answer: &'a mek_runs::Answer,
    ) -> mek_core::cache::BoxFut<'a, Result<mek_runs::Job, mek_runs::Error>> {
        self.0.finish(held, job, attempt, answer)
    }

    fn note_started<'a>(
        &'a self,
        held: mek_runs::Held,
        job: mek_runs::JobId,
        attempt: i16,
        note: &'a str,
    ) -> mek_core::cache::BoxFut<'a, Result<String, mek_runs::Error>> {
        self.0.note_started(held, job, attempt, note)
    }

    fn started(&self, job: mek_runs::JobId, attempt: i16) -> mek_core::cache::BoxFut<'_, Result<Option<String>, mek_runs::Error>> {
        self.0.started(job, attempt)
    }

    fn end<'a>(
        &'a self,
        held: mek_runs::Held,
        ending: mek_runs::Ending,
        summary: &'a str,
    ) -> mek_core::cache::BoxFut<'a, Result<mek_runs::Run, mek_runs::Error>> {
        self.0.end(held, ending, summary)
    }

    fn end_others<'a>(
        &'a self,
        boot: mek_runs::Boot,
        name: &'a str,
        scope: Scope,
        current: Option<&'a mek_runs::Commit>,
        why: &'a str,
    ) -> mek_core::cache::BoxFut<'a, Result<Vec<mek_runs::RunId>, mek_runs::Error>> {
        self.0.end_others(boot, name, scope, current, why)
    }

    fn take_back(&self, job: mek_runs::JobId) -> mek_core::cache::BoxFut<'_, Result<Vec<mek_runs::RunId>, mek_runs::Error>> {
        self.0.take_back(job)
    }

    fn look(&self, run: mek_runs::RunId) -> mek_core::cache::BoxFut<'_, Result<Option<mek_runs::Seen>, mek_runs::Error>> {
        self.0.look(run)
    }

    fn runs_of<'a>(
        &'a self,
        jobs: &'a [mek_runs::JobId],
    ) -> mek_core::cache::BoxFut<'a, Result<std::collections::BTreeMap<mek_runs::JobId, mek_runs::RunOf>, mek_runs::Error>> {
        self.0.runs_of(jobs)
    }

    fn record_timing(&self, run: mek_runs::RunId, timing: mek_runs::Timing) -> mek_core::cache::BoxFut<'_, Result<bool, mek_runs::Error>> {
        self.0.record_timing(run, timing)
    }

    fn record_trace<'a>(&'a self, _: mek_runs::RunId, _: &'a mek_runs::Trace) -> mek_core::cache::BoxFut<'a, Result<i32, mek_runs::Error>> {
        Box::pin(std::future::pending())
    }

    fn traces(&self, run: mek_runs::RunId) -> mek_core::cache::BoxFut<'_, Result<Vec<mek_runs::Trace>, mek_runs::Error>> {
        self.0.traces(run)
    }

    fn at_head<'a>(
        &'a self,
        name: &'a str,
        head: &'a mek_runs::Commit,
    ) -> mek_core::cache::BoxFut<'a, Result<Vec<mek_runs::Listed>, mek_runs::Error>> {
        self.0.at_head(name, head)
    }

    fn recent<'a>(&'a self, name: Option<&'a str>) -> mek_core::cache::BoxFut<'a, Result<Vec<mek_runs::Listed>, mek_runs::Error>> {
        self.0.recent(name)
    }

    fn repositories(&self) -> mek_core::cache::BoxFut<'_, Result<Vec<mek_runs::Dated>, mek_runs::Error>> {
        self.0.repositories()
    }

    fn history<'a>(
        &'a self,
        name: Option<&'a str>,
        before: Option<mek_runs::RunId>,
        limit: usize,
    ) -> mek_core::cache::BoxFut<'a, Result<Vec<mek_runs::Dated>, mek_runs::Error>> {
        self.0.history(name, before, limit)
    }

    fn one(&self, run: mek_runs::RunId) -> mek_core::cache::BoxFut<'_, Result<Option<mek_runs::Listed>, mek_runs::Error>> {
        self.0.one(run)
    }
}

/// A look's place is free soon even if the store never takes its trace, so a newer push of the pull request gets its verdict:
/// after the older look was stopped in the middle of its run, and after a verdict.
#[tokio::test]
async fn a_store_that_hangs_on_a_trace_holds_no_newer_push_back() {
    /// A look stopped after so many requests, and how long the push after it took.
    async fn second(world: &mut World, after: usize) -> i64 {
        world.push(Meets::Stopped(after)).await;
        let verdicts = world.http.github.checks().len();
        let before = time::unix_ms(&world.http.clock);
        world.push(Meets::Nothing).await;
        assert_eq!(world.http.github.checks().len(), verdicts.saturating_add(1), "after {after} requests");
        time::unix_ms(&world.http.clock).saturating_sub(before)
    }

    let pem = mek_testkit::rsa_key();
    let (mut usual, mut world) = (World::new(&pem), World::new(&pem));
    world.store = Arc::new(HangsOnTraces(MemStore::default()));
    let limit = i64::try_from(super::super::post::KEEP_LIMIT.as_millis()).expect("small");
    let pushes = async {
        for after in 0..30 {
            let (usual, hangs) = (second(&mut usual, after).await, second(&mut world, after).await);
            assert_eq!(hangs, usual.saturating_add(limit), "one wait: what was given up on isn't tried again");
        }
    };
    // A cap on the wall clock only for a look that never ends.
    tokio::time::timeout(Duration::from_secs(20), pushes).await.expect("every look ends");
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
