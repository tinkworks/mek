//! "Re-run" from the webhook to the checks, with the fake GitHub.

use super::{App, Machined, app, expected, lockfile, pipeline_app, posted_in, until};
use crate::fake::{FakeGithub, REPOSITORY, REPOSITORY_ID, Trouble, delivery, rerun_delivery, sha, sign, suite_delivery};
use crate::lock::Judge;
use crate::pipeline::VERDICT;
use crate::webhook::{Answer, Receiver, Signature};
use mek_core::clock::lock;
use mek_machines::job::{Ending, Phases, Report, Spec};
use mek_runs::{Call, Commit, Inputs, MemStore, NewRun, Opened, Outcome, Repository, Scope, Store};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;

/// `test` and `docs` are on machines and have no inputs, so nothing but a round keeps their answers; `lockRules` has.
const PROGRAM: &str = r#"await Promise.all([test({ report: "tests" }), docs({ report: "docs" }), lockRules({ report: "locks" })]);"#;

/// Machines that end each job as `plan` says for its function, passed when it says nothing more, and wait for a permit.
pub(super) struct Planned {
    plan: Mutex<Vec<(&'static str, VecDeque<Ending>)>>,
    ran: Mutex<Vec<String>>,
    pub(super) permits: Arc<Semaphore>,
}

impl Planned {
    pub(super) fn new(plan: &[(&'static str, &[Ending])], permits: usize) -> Arc<Planned> {
        let plan = plan.iter().map(|(function, endings)| (*function, endings.iter().copied().collect())).collect();
        Arc::new(Planned { plan: Mutex::new(plan), ran: Mutex::default(), permits: Arc::new(Semaphore::new(permits)) })
    }

    /// The functions that ran since the last call, sorted.
    fn ran(&self) -> Vec<String> {
        let mut ran = std::mem::take(&mut *lock(&self.ran));
        ran.sort();
        ran
    }

    async fn started(&self, jobs: usize) {
        while lock(&self.ran).len() < jobs {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

impl crate::Machines for Planned {
    fn run(
        &self,
        _tenant: String,
        _pool: Option<mek_machines::provider::Pool>,
        _job: String,
        _size: mek_machines::Size,
        spec: Spec,
    ) -> crate::Running {
        let next = lock(&self.plan).iter_mut().find(|(f, _)| *f == spec.function).and_then(|(_, endings)| endings.pop_front());
        let ending = next.unwrap_or(Ending::Passed);
        lock(&self.ran).push(spec.function);
        let permits = self.permits.clone();
        Box::pin(async move {
            permits.acquire_owned().await.map_err(|e| e.to_string())?.forget();
            Ok(mek_machines::dispatch::Done {
                id: "job00001".to_owned(),
                machine: mek_machines::MachineId("m1".to_owned()),
                report: Some(Report {
                    ending,
                    exit: Some(1),
                    summary: "it ran".to_owned(),
                    phases: Phases::default(),
                    parts: None,
                    output_base: None,
                    compared: true,
                }),
                log: Vec::new(),
                dropped: 0,
                cost: mek_machines::Cents(3),
                timing: mek_machines::dispatch::Timing::default(),
                over: None,
            })
        })
    }
}

const MANY: usize = 1000;

fn receive(receiver: &Receiver, event: &str, body: &[u8]) -> Answer {
    receiver.receive(&Signature::parse(sign(body).as_bytes()).expect("a signature"), Some(event.as_bytes()), body)
}

/// The number of the newest check named `name`, as the fake numbers them.
fn newest(github: &FakeGithub, name: &str) -> u64 {
    let at = github.checks().iter().rposition(|c| c["name"] == name).expect("the check");
    u64::try_from(at).expect("small").saturating_add(1)
}

/// Someone presses "Re-run" on the newest check named `name` of the pull request's commit.
fn press(receiver: &Receiver, github: &FakeGithub, name: &str) {
    let body = rerun_delivery(&sha(2), newest(github, name), name);
    assert_eq!(receive(receiver, "check_run", &body), Answer::Queued);
}

impl App {
    async fn press(&self, name: &str) {
        press(&self.receiver, &self.github, name);
        self.work().await;
    }

    /// Each job of the newest verdict as `function result`.
    fn jobs(&self) -> Vec<String> {
        let verdict = self.github.checks().into_iter().rev().find(|c| c["name"] == VERDICT && c["status"] == "completed");
        let summary = verdict.expect("a verdict")["output"]["summary"].as_str().unwrap_or_default().to_owned();
        let rows = summary.lines().filter_map(|row| row.strip_prefix("| `")?.split_once("` | "));
        rows.map(|(job, rest)| format!("{job} {}", rest.split(' ').next().unwrap_or_default())).collect()
    }

    fn verdict(&self) -> String {
        self.posted(VERDICT).pop().unwrap_or_default()
    }
}

/// An App whose first run of [`PROGRAM`] has ended, with what `plan` says of its machines.
async fn ran(plan: &[(&'static str, &[Ending])], merged_lock: &str) -> (App, Arc<Planned>) {
    let machines = Planned::new(plan, MANY);
    let mut app = pipeline_app(PROGRAM, &lockfile(merged_lock));
    app.worker.machines = Some(machines.clone());
    app.deliver("opened");
    app.work().await;
    assert_eq!(machines.ran(), ["docs", "test"]);
    (app, machines)
}

#[tokio::test]
async fn a_rerun_of_one_job_runs_that_job_and_the_verdict() {
    let (app, machines) = ran(&[("test", &[Ending::Failed]), ("docs", &[Ending::Failed])], "three").await;
    assert!(app.verdict().starts_with("completed failure "), "{}", app.verdict());
    app.press("mek / tests").await;
    assert_eq!(machines.ran(), ["test"], "nothing else, though `docs` failed too");
    assert_eq!(app.jobs(), ["docs failed", "test passed", "lockRules passed"]);
    let verdict = app.verdict();
    assert!(verdict.starts_with("completed failure ") && verdict.ends_with(" round 2"), "one green job isn't all: {verdict}");
    let shown = app.posted(VERDICT);
    assert!(shown.len() == 3 && shown[1].starts_with("in_progress none ") && shown[1].ends_with(" running round 2"), "{shown:?}");
    let tests = app.posted("mek / tests");
    assert!(tests.len() == 3 && tests[2].starts_with("completed success ") && tests[2].ends_with(" passed round 2"), "{tests:?}");
    assert_eq!((app.posted("mek / docs").len(), app.posted("mek / locks").len()), (1, 1), "theirs stand");
    assert!(app.summary("mek / docs").contains("Kept from the run before"), "{}", app.summary("mek / docs"));

    app.press("mek / docs").await;
    assert_eq!(machines.ran(), ["docs"], "`test` passed in round 2 and keeps it");
    assert!(app.verdict().starts_with("completed success ") && app.verdict().ends_with(" round 3"), "{}", app.verdict());
}

#[tokio::test]
async fn a_rerun_of_mek_or_of_all_runs_every_job_that_didnt_pass() {
    for suite in [false, true] {
        let (app, machines) = ran(&[("docs", &[Ending::Failed])], "three").await;
        if suite {
            assert_eq!(receive(&app.receiver, "check_suite", &suite_delivery(&sha(2), "t")), Answer::Queued);
            app.work().await;
        } else {
            app.press(VERDICT).await;
        }
        assert_eq!(machines.ran(), ["docs"], "`test` passed");
        assert_eq!(app.jobs(), ["test passed", "docs passed", "lockRules passed"]);
        assert!(app.verdict().starts_with("completed success "), "{}", app.verdict());
        assert_eq!(app.posted("mek / tests").len(), 1, "its check stands");
    }
}

/// A job that fails again says so again: its check is a new one, and its old failure isn't its answer.
#[tokio::test]
async fn a_job_that_fails_again_is_posted_again() {
    let (app, machines) = ran(&[("test", &[Ending::Failed, Ending::Failed])], "three").await;
    app.press("mek / tests").await;
    assert_eq!(machines.ran(), ["test"]);
    let tests = app.posted("mek / tests");
    assert!(tests[2].starts_with("completed failure ") && tests[2].ends_with(" failed round 2"), "{tests:?}");
    assert!(app.verdict().starts_with("completed failure "), "{}", app.verdict());
}

/// A job that mek answers itself, red because of the files, is judged again and is as red.
#[tokio::test]
async fn a_failure_is_judged_again_not_reused() {
    let (app, machines) = ran(&[], "two").await;
    let read = app.github.files_read().len();
    app.press("mek / locks").await;
    assert!(app.github.files_read().len() > read, "the lockfiles were read again");
    assert_eq!(machines.ran(), Vec::<String>::new());
    assert_eq!(app.jobs(), ["lockRules failed", "test passed", "docs passed"]);
}

/// The second round's answer stays, whatever event comes after it.
#[tokio::test]
async fn a_later_event_never_brings_the_first_rounds_answer_back() {
    let (app, machines) = ran(&[("test", &[Ending::Failed])], "three").await;
    app.press(VERDICT).await;
    machines.ran();
    let checks = app.github.checks();
    for action in ["edited", "reopened"] {
        app.deliver(action);
        app.work().await;
    }
    assert_eq!((app.github.checks(), machines.ran()), (checks, vec![]));
    // Also when the check isn't there any more.
    app.never_posted().await;
    app.deliver("edited");
    app.work().await;
    assert!(app.verdict().starts_with("completed success ") && app.verdict().ends_with(" round 2"), "{}", app.verdict());
    assert_eq!(machines.ran(), Vec::<String>::new());
}

#[tokio::test]
async fn the_same_delivery_twice_is_one_round() {
    let (app, machines) = ran(&[("test", &[Ending::Failed, Ending::Failed])], "three").await;
    for (event, body) in
        [("check_run", rerun_delivery(&sha(2), newest(&app.github, VERDICT), VERDICT)), ("check_suite", suite_delivery(&sha(2), "t"))]
    {
        for _ in 0..3 {
            receive(&app.receiver, event, &body);
            app.work().await;
        }
        assert_eq!(machines.ran(), ["test"], "{event}");
    }
}

/// Two failed checks pressed one after the other, as "Re-run failed checks" may send them, are one round.
#[tokio::test]
async fn two_jobs_pressed_together_are_one_round() {
    let (app, machines) = ran(&[("test", &[Ending::Failed]), ("docs", &[Ending::Failed])], "three").await;
    press(&app.receiver, &app.github, "mek / tests");
    press(&app.receiver, &app.github, "mek / docs");
    app.work().await;
    assert_eq!(machines.ran(), ["docs", "test"]);
    assert!(app.verdict().starts_with("completed success ") && app.verdict().ends_with(" round 2"), "{}", app.verdict());
}

#[tokio::test]
async fn a_rerun_of_an_old_commit_does_nothing() {
    let (app, machines) = ran(&[("test", &[Ending::Failed])], "three").await;
    app.github.pull(5, &sha(4), &sha(3), &sha(1));
    let checks = app.github.checks();
    app.press("mek / tests").await;
    app.press(VERDICT).await;
    assert_eq!((app.github.checks(), machines.ran()), (checks.clone(), vec![]), "nothing on either commit");
    app.github.pull(5, &sha(2), &sha(3), &sha(1));
    app.github.merge(5, &sha(9));
    app.github.close(5);
    app.press(VERDICT).await;
    assert_eq!((app.github.checks(), machines.ran()), (checks, vec![]), "nor for a closed pull request");
}

/// The push arrives after the click and before mek looks: the run is the new commit's, once.
#[tokio::test]
async fn a_push_wins_over_a_rerun() {
    let (app, machines) = ran(&[("test", &[Ending::Failed])], "three").await;
    press(&app.receiver, &app.github, "mek / tests");
    let asked = app.worker.queue.take(false).expect("the re-run");
    app.worker.look_all(&asked).await;
    app.github.pull(5, &sha(4), &sha(3), &sha(1));
    app.github.file_at(&sha(10), crate::pipeline::FILE, PROGRAM);
    app.github.lock_at(&sha(10), &lockfile("three"));
    app.github.merge(5, &sha(10));
    let before = app.github.checks().len();
    app.deliver("synchronize");
    app.work().await;
    assert_eq!(machines.ran(), ["docs", "test"], "an ordinary run");
    let new = app.github.checks().split_off(before);
    assert!(new.iter().all(|c| c["head_sha"] == sha(4).as_str()), "{new:?}");
    assert!(!app.verdict().contains(" round "), "{}", app.verdict());
}

/// Main moved since: GitHub's new merge has other files, so every job runs, as after any event.
#[tokio::test]
async fn a_rerun_on_a_new_merge_is_an_ordinary_run() {
    let (app, machines) = ran(&[("test", &[Ending::Failed]), ("docs", &[Ending::Failed])], "three").await;
    app.github.file_at(&sha(10), crate::pipeline::FILE, PROGRAM);
    app.github.lock_at(&sha(10), &lockfile("three"));
    app.github.merge(5, &sha(10));
    app.press("mek / tests").await;
    assert_eq!(machines.ran(), ["docs", "test"]);
    assert!(app.verdict().starts_with("completed success ") && app.verdict().ends_with(&sha(10)), "{}", app.verdict());
}

/// A fork's pull request gets no machine the second time either.
#[tokio::test]
async fn a_rerun_gives_a_fork_no_machine() {
    let machines = Planned::new(&[], MANY);
    let mut app = pipeline_app(PROGRAM, &lockfile("three"));
    app.github.file_at(&sha(3), crate::pipeline::FILE, PROGRAM);
    app.github.fork(5);
    app.worker.machines = Some(machines.clone());
    app.deliver("opened");
    app.work().await;
    for name in ["mek / tests", VERDICT] {
        app.press(name).await;
        assert!(app.summary("mek / test").contains("no machine for this change"), "{}", app.summary("mek / test"));
    }
    assert!(app.verdict().ends_with(" round 3"), "{}", app.verdict());
    assert_eq!(machines.ran(), Vec::<String>::new());
}

/// It was the repository's own branch when a machine answered: that answer doesn't stay for what is a fork now.
#[tokio::test]
async fn trust_is_judged_again_and_not_copied() {
    let (app, machines) = ran(&[("docs", &[Ending::Failed])], "three").await;
    app.github.file_at(&sha(3), crate::pipeline::FILE, PROGRAM);
    app.github.fork(5);
    app.press(VERDICT).await;
    assert_eq!(machines.ran(), Vec::<String>::new());
    assert_eq!(app.jobs(), ["test failed", "docs failed", "lockRules passed"]);
}

/// mek keeps no run when GitHub failed it: the pull request is found by its commit.
#[tokio::test]
async fn a_check_that_wasnt_judged_is_judged_when_asked() {
    let app = pipeline_app("await lockRules();", &lockfile("three"));
    app.github.trouble(Trouble::Status(401));
    app.deliver("opened");
    app.work().await;
    let name = app.github.checks()[0]["name"].as_str().expect("a name").to_owned();
    app.press(&name).await;
    assert!(app.verdict().starts_with("completed success "), "{:?}", app.github.checks());
}

#[tokio::test]
async fn a_repository_without_a_pipeline_gets_its_check_again() {
    let app = app();
    app.deliver("opened");
    app.work().await;
    app.press("mek / Cargo.lock").await;
    assert_eq!(app.checks(), [expected(2, "failure", 1), expected(2, "failure", 1)]);
    app.deliver("edited");
    app.work().await;
    assert_eq!(app.checks().len(), 2, "once");
}

/// While the first run goes on: a click on what has failed in it waits for its end, and those that wait are one round. Both without stopping the run.
#[tokio::test(start_paused = true)]
async fn a_rerun_during_the_run_waits_for_its_end() {
    let machines = Planned::new(&[("test", &[Ending::Failed])], 0);
    let mut app = pipeline_app(PROGRAM, &lockfile("two"));
    app.worker.machines = Some(machines.clone());
    let (judging, judged) = std::sync::mpsc::channel::<()>();
    let judged = Mutex::new(judged);
    let judge = move |_: &str, _: &str| {
        let _ = lock(&judged).recv();
        Err("a problem".to_owned())
    };
    app.worker.judge = Judge::with(judge, Duration::from_secs(10));
    app.deliver("opened");
    let (github, receiver, worker) = (app.github.clone(), app.receiver, app.worker);
    // The lockfile is judged on a thread that tokio doesn't know of, and the clock would go on to the judge's limit: each
    // wait that it may be in keeps the clock still.
    let posted = |name: &'static str, n: usize| {
        let github = github.clone();
        move || posted_in(&github, name).len() >= n
    };
    let stop = async {
        let asked = machines.clone();
        until("both machines to start", move || lock(&asked.ran).len() >= 2).await;
        let (locks, mut judging) = (posted("mek / locks", 1), Some(judging));
        until("the lockfile's answer", move || {
            let answered = locks();
            // The judge ends after this has looked once.
            drop(judging.take());
            answered
        })
        .await;
        // The red job has ended in this run, so neither all checks nor its own are answered by it: they wait.
        assert_eq!(receive(&receiver, "check_suite", &suite_delivery(&sha(2), "t")), Answer::Queued);
        press(&receiver, &github, "mek / locks");
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(machines.ran().len(), 2, "the run goes on, once");
        assert!(posted_in(&github, VERDICT).is_empty(), "no round yet");
        machines.permits.add_permits(MANY);
        until("the second round's verdict", posted(VERDICT, 3)).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    tokio::time::timeout(Duration::from_secs(60), worker.run(stop)).await.expect("the worker stopped");
    let verdicts = posted_in(&github, VERDICT);
    assert!(verdicts.len() == 3 && verdicts[2].ends_with(" round 2"), "one round more: {verdicts:?}");
    assert_eq!(machines.ran(), ["test"], "all that didn't pass, and `docs` did");
}

/// During a round for one job, a click on that job's old check is answered by the round; another job's waits.
#[tokio::test(start_paused = true)]
async fn another_job_asked_for_during_a_round_gets_the_next() {
    let (app, machines) = ran(&[("test", &[Ending::Failed]), ("docs", &[Ending::Failed])], "three").await;
    machines.permits.forget_permits(usize::MAX);
    let (github, receiver, worker) = (app.github.clone(), app.receiver, app.worker);
    let old = rerun_delivery(&sha(2), newest(&github, "mek / tests"), "mek / tests");
    let stop = async {
        assert_eq!(receive(&receiver, "check_run", &old), Answer::Queued);
        machines.started(1).await;
        assert_eq!(receive(&receiver, "check_run", &old), Answer::Queued);
        press(&receiver, &github, "mek / docs");
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(machines.ran(), ["test"]);
        machines.permits.add_permits(MANY);
        machines.started(1).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    tokio::time::timeout(Duration::from_secs(60), worker.run(stop)).await.expect("the worker stopped");
    assert_eq!(machines.ran(), ["docs"]);
    let verdict = posted_in(&github, VERDICT).pop().expect("a verdict");
    assert!(verdict.starts_with("completed success ") && verdict.ends_with(" round 3"), "{verdict}");
}

/// A push during a round stops it, and what was asked for goes with it.
#[tokio::test(start_paused = true)]
async fn a_push_during_a_round_ends_it() {
    let (app, machines) = ran(&[("test", &[Ending::Failed])], "three").await;
    machines.permits.forget_permits(usize::MAX);
    let (github, receiver, worker) = (app.github.clone(), app.receiver, app.worker);
    let stop = async {
        press(&receiver, &github, "mek / tests");
        machines.started(1).await;
        github.pull(5, &sha(4), &sha(3), &sha(1));
        github.file_at(&sha(10), crate::pipeline::FILE, PROGRAM);
        github.lock_at(&sha(10), &lockfile("three"));
        github.merge(5, &sha(10));
        assert_eq!(receive(&receiver, "pull_request", &delivery("synchronize", 5)), Answer::Queued);
        machines.started(3).await;
        machines.permits.add_permits(MANY);
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    tokio::time::timeout(Duration::from_secs(60), worker.run(stop)).await.expect("the worker stopped");
    let checks = github.checks();
    let on = |head: u8| checks.iter().rev().find(|c| c["name"] == VERDICT && c["head_sha"] == sha(head).as_str()).cloned();
    assert_eq!(on(2).expect("the old one")["status"], "in_progress", "the old commit gets no answer of the new one's");
    assert_eq!(on(4).expect("the new one")["conclusion"], "success");
}

/// mek restarts in the middle of a round: the next start goes on with that round, and keeps the first one's answers.
#[tokio::test(start_paused = true)]
async fn a_restart_goes_on_with_the_round() {
    let store: Arc<dyn Store> = Arc::new(MemStore::default());
    let first = Planned::new(&[("test", &[Ending::Failed])], 2);
    let mut app = pipeline_app(PROGRAM, &lockfile("three"));
    app.worker = app.worker.with_runs(store.clone());
    app.worker.machines = Some(first.clone());
    app.deliver("opened");
    app.work().await;
    first.ran();
    let mut later = app.another();
    press(&app.receiver, &app.github, "mek / tests");
    let stop = async { first.started(1).await };
    tokio::time::timeout(Duration::from_secs(60), app.worker.run(stop)).await.expect("the worker stopped");

    let machines = Arc::new(Machined { ending: Some(Ending::Passed), specs: Mutex::default() });
    later.worker = later.worker.with_runs(store.clone());
    later.worker.machines = Some(machines.clone());
    tokio::time::timeout(Duration::from_secs(60), later.worker.run(std::future::ready(()))).await.expect("it ended");
    let specs: Vec<_> = lock(&machines.specs).iter().map(|(_, s)| (s.function.clone(), s.round)).collect();
    assert_eq!(specs, [("test".to_owned(), 2)], "under the key of its round, so the machine that is still working is found");
    let runs = store.recent(None).await.expect("runs");
    let rounds: Vec<_> = runs.iter().map(|l| (l.run.about.round, l.run.outcome)).collect();
    assert_eq!(rounds, [(2, Some(Outcome::Passed)), (1, Some(Outcome::Failed))]);
    let verdict = posted_in(&app.github, VERDICT).pop().expect("a verdict");
    assert!(verdict.starts_with("completed success ") && verdict.ends_with(" round 2"), "{verdict}");
}

/// Round 2 is stored, and GitHub shows it: the newest `mek` is the newest round's, and so is `mek / tests`.
async fn settled(store: &Arc<dyn Store>, github: &FakeGithub, when: &str) {
    let runs = store.recent(None).await.expect("runs");
    assert!(runs.iter().all(|l| l.run.outcome.is_some()), "{when}: a round is left open");
    let word = |outcome: Outcome| if outcome == Outcome::Passed { "success" } else { "failure" };
    let newest = &runs[0];
    let id = crate::rerun::with_round(&crate::pipeline::external_id(&sha(9)), newest.run.about.round);
    let expected = format!("completed {} {id}", word(newest.run.outcome.expect("ended")));
    assert_eq!(posted_in(github, VERDICT).pop(), Some(expected), "{when}");
    let test = newest.jobs.iter().find(|(job, _)| job.function == "test").and_then(|(job, _)| job.answer.clone()).expect("an answer");
    let shown = posted_in(github, "mek / tests").pop().expect("its check");
    assert!(shown.starts_with(&format!("completed {} ", word(test.outcome))), "{when}: {shown}");
}

/// [`ran`], with its runs in a store that outlives it.
async fn ran_in(store: &Arc<dyn Store>, plan: &[(&'static str, &[Ending])]) -> (App, Arc<Planned>) {
    let machines = Planned::new(plan, MANY);
    let mut app = pipeline_app(PROGRAM, &lockfile("three"));
    app.github.file_at(&sha(3), crate::pipeline::FILE, PROGRAM);
    app.worker = app.worker.with_runs(store.clone());
    app.worker.machines = Some(machines.clone());
    app.deliver("opened");
    app.work().await;
    machines.ran();
    (app, machines)
}

/// It fails each time after the first, so a green later round was never asked of a machine.
const PASSED_THEN_FAILED: &[(&str, &[Ending])] =
    &[("test", &[Ending::Passed, Ending::Failed, Ending::Failed, Ending::Failed, Ending::Failed])];
const FAILED_THEN_PASSED: &[(&str, &[Ending])] = &[("test", &[Ending::Failed, Ending::Passed])];

/// GitHub refuses each check of a round in turn: once, as long as mek tries (so it can only say that it gave up), or
/// until it is asked again later. No old green stands over a job that failed, and the next event ends the round.
#[tokio::test]
async fn a_refused_check_never_leaves_an_earlier_rounds_answer() {
    for (plan, pressed) in [(PASSED_THEN_FAILED, "mek / tests"), (FAILED_THEN_PASSED, "mek / tests"), (FAILED_THEN_PASSED, VERDICT)] {
        // "Running again", "running" for the job, the job's answer, the verdict.
        for after in 0..4 {
            for times in [1, 4, usize::MAX] {
                let when = format!("{plan:?} {pressed}, refused {times} times after {after}");
                let store: Arc<dyn Store> = Arc::new(MemStore::default());
                let (app, machines) = ran_in(&store, plan).await;
                let green = app.verdict();
                app.github.refuse(true, after, times);
                app.press(pressed).await;
                if app.verdict() == green {
                    assert_eq!(machines.ran(), Vec::<String>::new(), "{when}: the old verdict stands, so nothing ran");
                } else {
                    assert!(times != 1 || app.verdict().ends_with(" round 2"), "{when}: {}", app.verdict());
                    assert!(!app.verdict().starts_with("completed success ") || plan == FAILED_THEN_PASSED, "{when}: {}", app.verdict());
                }
                app.github.unbreak();
                app.deliver("edited");
                app.work().await;
                settled(&store, &app.github, &when).await;
                let runs = store.recent(None).await.expect("runs");
                assert_eq!(runs[0].run.about.round, 2, "{when}: one round");
                let passes = plan == FAILED_THEN_PASSED;
                assert_eq!(
                    runs[0].run.outcome,
                    Some(if passes { Outcome::Passed } else { Outcome::Failed }),
                    "{when}: the job asked for ran"
                );
            }
        }
    }
}

/// When mek could only say that it gave up, that covers the earlier round's green.
#[tokio::test]
async fn giving_up_on_a_round_covers_the_verdict_before() {
    let (app, machines) = ran(PASSED_THEN_FAILED, "three").await;
    app.github.file_at(&sha(3), crate::pipeline::FILE, PROGRAM);
    assert!(app.verdict().starts_with("completed success "), "{}", app.verdict());
    app.github.refuse(true, 0, 4);
    app.press("mek / tests").await;
    assert!(app.verdict().starts_with("completed failure ") && app.verdict().ends_with(" gave up"), "{}", app.verdict());
    assert_eq!(machines.ran(), Vec::<String>::new());
    // Pressed again, it is the same question.
    app.press(VERDICT).await;
    assert_eq!(machines.ran(), ["test"]);
    assert!(app.verdict().starts_with("completed failure ") && app.verdict().ends_with(" round 2"), "{}", app.verdict());
}

/// mek stops after any of its requests to GitHub, before or after the machine of `test` reports: the next start ends
/// what was open, and the next event shows it. With a passed job pressed by name that fails from then on, no later
/// round is ever green.
#[tokio::test(start_paused = true)]
async fn a_restart_after_any_step_of_a_round_ends_it() {
    for (plan, reports) in
        [(PASSED_THEN_FAILED, true), (PASSED_THEN_FAILED, false), (FAILED_THEN_PASSED, true), (FAILED_THEN_PASSED, false)]
    {
        let mut states = std::collections::BTreeSet::new();
        for after in 0.. {
            let when = format!("{plan:?}, the machine reports: {reports}, stopped after {after} requests");
            let store: Arc<dyn Store> = Arc::new(MemStore::default());
            let (app, machines) = ran_in(&store, plan).await;
            if !reports {
                machines.permits.forget_permits(usize::MAX);
            }
            let before = app.github.requests();
            app.github.refuse(false, after, usize::MAX);
            // Dropped in the middle of its wait, as a stop drops it.
            let ended = tokio::time::timeout(Duration::from_secs(600), app.press("mek / tests")).await.is_ok();
            let whole = app.github.requests().saturating_sub(before) <= after;
            app.github.unbreak();
            machines.permits.add_permits(MANY);
            let runs = store.recent(None).await.expect("runs");
            let open = runs[0].run.outcome.is_none();
            let mut later = app.another();
            later.worker = later.worker.with_runs(store.clone());
            later.worker.machines = Some(machines.clone());
            tokio::time::timeout(Duration::from_secs(600), later.worker.run(std::future::ready(()))).await.expect("it ended");
            if open {
                settled(&store, &app.github, &when).await;
            }
            let mut last = app.another();
            last.worker = last.worker.with_runs(store.clone());
            last.worker.machines = Some(machines.clone());
            last.deliver("edited");
            last.work().await;
            settled(&store, &app.github, &when).await;
            let round = store.recent(None).await.expect("runs")[0].run.about.round;
            if plan == PASSED_THEN_FAILED {
                for name in [VERDICT, "mek / tests"] {
                    let shown = posted_in(&app.github, name);
                    assert!(!shown.iter().any(|c| c.starts_with("completed success ") && c.ends_with(" round 2")), "{when}: {shown:?}");
                    let newest = shown.last().expect("a check");
                    assert_eq!(newest.starts_with("completed failure "), round == 2, "{when}: {shown:?}");
                }
            }
            states.insert((open, round, ended));
            if whole {
                break;
            }
            assert!(after < 200, "it never came to its end");
        }
        assert!(states.contains(&(false, 1, true)) && states.contains(&(true, 2, true)), "{states:?}");
        assert!(states.contains(&if reports { (false, 2, true) } else { (true, 2, false) }), "{states:?}");
    }
}

/// A passed job pressed by name is working on its machine when mek stops: its result is the round's, not its old pass.
#[tokio::test(start_paused = true)]
async fn a_restart_waits_for_the_pressed_job_that_had_passed() {
    let store: Arc<dyn Store> = Arc::new(MemStore::default());
    let (app, first) = ran_in(&store, PASSED_THEN_FAILED).await;
    let mut later = app.another();
    first.permits.forget_permits(usize::MAX);
    press(&app.receiver, &app.github, "mek / tests");
    let stop = async { first.started(1).await };
    tokio::time::timeout(Duration::from_secs(60), app.worker.run(stop)).await.expect("the worker stopped");
    assert_eq!(first.ran(), ["test"]);

    let machines = Planned::new(&[("test", &[Ending::Failed])], MANY);
    later.worker = later.worker.with_runs(store.clone());
    later.worker.machines = Some(machines.clone());
    tokio::time::timeout(Duration::from_secs(60), later.worker.run(std::future::ready(()))).await.expect("it ended");
    assert_eq!(machines.ran(), ["test"]);
    settled(&store, &app.github, "restarted").await;
    let verdict = posted_in(&app.github, VERDICT).pop().expect("a verdict");
    assert!(verdict.starts_with("completed failure ") && verdict.ends_with(" round 2"), "{verdict}");
}

/// The round has `lockRules` without an answer when mek stops, and an earlier run passed with equal inputs: it does its
/// work all the same.
#[tokio::test(start_paused = true)]
async fn a_begun_job_is_not_answered_by_equal_inputs() {
    let store: Arc<dyn Store> = Arc::new(MemStore::default());
    let (app, machines) = ran_in(&store, &[]).await;
    let first = store.recent(None).await.expect("runs").remove(0);
    let locks = first.jobs.iter().map(|(job, _)| job).find(|job| job.function == "lockRules").expect("the job");
    assert!(locks.inputs.is_some() && locks.answer.as_ref().is_some_and(|a| a.outcome == Outcome::Passed), "{locks:?}");
    let about = mek_runs::NewRun { round: 2, ..first.run.about.clone() };
    let boot = store.boot().await.expect("a start");
    let mek_runs::Opened::New(held) = store.open(boot, &about).await.expect("opened") else { panic!("a new round") };
    let call = mek_runs::Call::new("lockRules", locks.arguments.clone(), false, None).expect("a call");
    assert!(store.call(held, &call).await.expect("the job").answer.is_none());

    let mut later = app.another();
    later.worker = later.worker.with_runs(store.clone());
    later.worker.machines = Some(machines.clone());
    tokio::time::timeout(Duration::from_secs(60), later.worker.run(std::future::ready(()))).await.expect("it ended");
    settled(&store, &app.github, "resumed").await;
    let round = store.recent(None).await.expect("runs").remove(0);
    let locks = round.jobs.iter().map(|(job, _)| job).find(|job| job.function == "lockRules").expect("the job");
    assert!(locks.answer.is_some() && locks.answer_from.is_none(), "{locks:?}");
}

/// The same, between the store's new round and the first check that says so.
#[tokio::test(start_paused = true)]
async fn a_round_that_no_check_shows_is_resumed() {
    let store: Arc<dyn Store> = Arc::new(MemStore::default());
    let (app, machines) = ran_in(&store, FAILED_THEN_PASSED).await;
    let mut about = store.recent(None).await.expect("runs")[0].run.about.clone();
    about.round = 2;
    let boot = store.boot().await.expect("a start");
    store.open(boot, &about).await.expect("opened");
    let mut later = app.another();
    later.worker = later.worker.with_runs(store.clone());
    later.worker.machines = Some(machines.clone());
    tokio::time::timeout(Duration::from_secs(60), later.worker.run(std::future::ready(()))).await.expect("it ended");
    assert_eq!(machines.ran(), ["docs", "test"], "nobody knows what was asked, so a passed job runs too");
    settled(&store, &app.github, "resumed").await;
}

/// A press that comes before the resumed round is looked at: the job has failed in that round already, so it gets the
/// next.
#[tokio::test(start_paused = true)]
async fn a_press_after_a_restart_waits_for_the_round_that_was_open() {
    let store: Arc<dyn Store> = Arc::new(MemStore::default());
    let plan: &[(&str, &[Ending])] =
        &[("test", &[Ending::Failed, Ending::Failed, Ending::Passed]), ("docs", &[Ending::Failed, Ending::Passed])];
    let (app, machines) = ran_in(&store, plan).await;
    // "Running again", "running" for both jobs and `test`'s failure are taken, and `docs`'s answer is refused.
    app.github.refuse(true, 4, usize::MAX);
    app.press(VERDICT).await;
    app.github.unbreak();
    assert_eq!(machines.ran(), ["docs", "test"]);
    assert!(store.recent(None).await.expect("runs")[0].run.outcome.is_none(), "round 2 is open");
    assert!(app.posted("mek / tests").pop().expect("a check").ends_with(" failed round 2"));

    let mut later = app.another();
    later.worker = later.worker.with_runs(store.clone());
    later.worker.machines = Some(machines.clone());
    press(&later.receiver, &app.github, "mek / tests");
    let stop = tokio::time::sleep(Duration::from_secs(30));
    tokio::time::timeout(Duration::from_secs(60), later.worker.run(stop)).await.expect("it ended");
    assert_eq!(machines.ran(), ["test"], "asked for once more");
    settled(&store, &app.github, "pressed after a restart").await;
}

/// Pull request 5, into main, and 7, on a stack's lower branch, have the same commit. `test` failed for 5 and passed
/// for 7. `last`: whose `mek` is the newest.
async fn two(last: u64) -> (App, Arc<Planned>) {
    let (app, machines) = ran(&[("test", &[Ending::Failed])], "three").await;
    app.github.pull(6, &sha(6), &sha(3), &sha(1));
    app.github.branch_of(6, "lower");
    app.github.pull_into("lower", 7, &sha(2), &sha(6), &sha(6));
    app.github.file_at(&sha(8), crate::pipeline::FILE, PROGRAM);
    app.github.lock_at(&sha(8), &lockfile("three"));
    app.github.lock_at(&sha(6), &lockfile("three"));
    app.github.merge(7, &sha(8));
    app.deliver_for("opened", 7);
    app.work().await;
    assert!(app.verdict().starts_with("completed success ") && app.verdict().ends_with(&sha(8)), "{}", app.verdict());
    if last == 5 {
        app.deliver_for("edited", 5);
        app.work().await;
        assert!(app.verdict().starts_with("completed failure ") && app.verdict().ends_with(&sha(9)), "{}", app.verdict());
    }
    machines.ran();
    (app, machines)
}

impl App {
    async fn press_all(&self) {
        assert_eq!(receive(&self.receiver, "check_suite", &suite_delivery(&sha(2), "t")), Answer::Queued);
        self.work().await;
    }
}

/// The red `mek` is 5's: 5's failed job runs, and 7's green isn't its answer.
#[tokio::test]
async fn a_press_goes_to_the_pull_request_whose_merge_the_check_names() {
    for all in [false, true] {
        for last in [5, 7] {
            let (app, machines) = two(last).await;
            if all {
                app.press_all().await;
            } else {
                app.press(VERDICT).await;
            }
            let (merge, ran) = if last == 5 { (9, vec!["test".to_owned()]) } else { (8, vec![]) };
            assert_eq!(machines.ran(), ran, "all: {all}, {last}");
            assert!(app.verdict().ends_with(&format!("{} round 2", sha(merge))), "all: {all}, {last}: {}", app.verdict());
        }
    }
}

/// The newest `mek / tests` is 7's, though the newest `mek` is 5's.
#[tokio::test]
async fn a_press_on_a_jobs_check_goes_to_its_own_pull_request() {
    let (app, machines) = two(5).await;
    assert!(app.posted("mek / tests").pop().expect("a check").contains(&sha(8)));
    app.press("mek / tests").await;
    assert_eq!(machines.ran(), ["test"]);
    assert!(app.posted("mek / tests").pop().expect("a check").contains(&sha(8)));
    assert!(app.verdict().ends_with(&format!("{} round 2", sha(8))), "{}", app.verdict());
}

/// One of the two is closed or has a newer commit: whichever is pressed, the press is the other's.
#[tokio::test]
async fn a_press_goes_to_the_pull_request_that_still_has_the_commit() {
    for gone in [5_u64, 7] {
        for closed in [true, false] {
            for (pressed, last) in [(None, 5), (None, 7), (Some(VERDICT), 5), (Some(VERDICT), 7), (Some("mek / tests"), 5)] {
                let (app, machines) = two(last).await;
                let others = if gone == 5 { (3, "main") } else { (6, "lower") };
                if closed {
                    app.github.close(gone);
                } else {
                    app.github.pull_into(others.1, gone, &sha(4), &sha(others.0), &sha(1));
                }
                match pressed {
                    Some(name) => app.press(name).await,
                    None => app.press_all().await,
                }
                let when = format!("{gone} gone, closed: {closed}, {pressed:?} {last}");
                let merge = if gone == 5 { 8 } else { 9 };
                assert!(app.verdict().ends_with(&format!("{} round 2", sha(merge))), "{when}: {}", app.verdict());
                assert!(app.verdict().starts_with("completed success "), "{when}: {}", app.verdict());
                // 5's failed `test` runs whatever was pressed; 7's passed one only by its own name.
                let runs = gone == 7 || pressed == Some("mek / tests");
                assert_eq!(machines.ran(), if runs { vec!["test".to_owned()] } else { vec![] }, "{when}");
                assert!(app.github.checks().iter().all(|c| c["head_sha"] == sha(2).as_str()), "{when}: nothing on another commit");
            }
        }
    }
}

/// The runs at the commit are a closed pull request's, and the one open now has none.
#[tokio::test]
async fn a_pull_request_without_a_run_is_found_beside_one_with() {
    let (app, machines) = ran(&[("test", &[Ending::Failed])], "three").await;
    app.github.close(5);
    app.github.pull(8, &sha(2), &sha(3), &sha(1));
    app.github.file_at(&sha(10), crate::pipeline::FILE, PROGRAM);
    app.github.lock_at(&sha(10), &lockfile("three"));
    app.github.merge(8, &sha(10));
    app.press(VERDICT).await;
    assert_eq!(machines.ran(), ["docs", "test"], "its first run");
    assert!(app.verdict().starts_with("completed success ") && app.verdict().ends_with(&sha(10)), "{}", app.verdict());
}

/// mek lost its runs, so only GitHub knows whose merge the check names.
#[tokio::test]
async fn without_its_runs_mek_finds_the_merge_at_github() {
    for last in [5, 7] {
        let (app, _) = two(last).await;
        let mut later = app.another();
        let machines = Planned::new(&[], MANY);
        later.worker.machines = Some(machines.clone());
        later.press(VERDICT).await;
        assert_eq!(machines.ran(), ["docs", "test"]);
        let shown = app.posted(VERDICT);
        assert!(shown.last().is_some_and(|v| v.ends_with(&sha(if last == 5 { 9 } else { 8 }))), "{shown:?}");
        assert!(shown.iter().any(|v| v.starts_with("in_progress ")), "the old verdict was covered: {shown:?}");
    }
}

/// `test` is one job, whichever of its names is pressed first in the program.
#[tokio::test]
async fn a_job_with_two_names_runs_when_the_first_is_pressed() {
    let program = r#"await Promise.all([test({ report: "a" }), test({ report: "b" })]);"#;
    for (first, then, verdict) in [(Ending::Failed, Ending::Passed, "success"), (Ending::Passed, Ending::Failed, "failure")] {
        // Called twice, it starts twice, in the first run too.
        let machines = Planned::new(&[("test", &[first, first, then, then])], MANY);
        let mut app = pipeline_app(program, &lockfile("three"));
        app.worker.machines = Some(machines.clone());
        app.deliver("opened");
        app.work().await;
        machines.ran();
        app.press("mek / a").await;
        assert_eq!(machines.ran(), ["test", "test"]);
        for name in [VERDICT, "mek / a", "mek / b"] {
            let shown = app.posted(name).pop().expect("a check");
            assert!(shown.starts_with(&format!("completed {verdict} ")), "{name}: {shown}");
        }
    }
}

/// GitHub failed, so nothing came of a press on all checks: the same event again isn't a copy.
#[tokio::test]
async fn all_checks_pressed_while_github_fails_can_be_pressed_again() {
    let (app, machines) = ran(&[("test", &[Ending::Failed])], "three").await;
    app.github.refuse(false, 0, usize::MAX);
    app.press_all().await;
    app.github.unbreak();
    assert_eq!(machines.ran(), Vec::<String>::new());
    app.press_all().await;
    assert_eq!(machines.ran(), ["test"]);
    assert_eq!(receive(&app.receiver, "check_suite", &suite_delivery(&sha(2), "t")), Answer::Ignored);
}

/// Asked for by name and with all the others in one round: the passed job that was named runs too.
#[tokio::test]
async fn a_passed_job_named_beside_all_runs() {
    let (app, machines) = ran(&[("docs", &[Ending::Failed])], "three").await;
    press(&app.receiver, &app.github, "mek / tests");
    press(&app.receiver, &app.github, VERDICT);
    app.work().await;
    assert_eq!(machines.ran(), ["docs", "test"]);
    assert!(app.verdict().ends_with(" round 2"), "{}", app.verdict());
}

/// Machines for a partitioned `test()`: they note each spec (its round and its archive's object), end the share of
/// `count:1/2` in round 1 as failed, and everything else as passed.
#[derive(Default)]
struct Archived {
    specs: Mutex<Vec<Spec>>,
}

impl crate::Machines for Archived {
    fn run(
        &self,
        _tenant: String,
        _pool: Option<mek_machines::provider::Pool>,
        _job: String,
        _size: mek_machines::Size,
        spec: Spec,
    ) -> crate::Running {
        let failing = spec.round <= 1 && spec.argv.last().is_some_and(|a| a == "count:1/2");
        lock(&self.specs).push(spec);
        let ending = if failing { Ending::Failed } else { Ending::Passed };
        Box::pin(async move {
            Ok(mek_machines::dispatch::Done {
                id: "job00001".to_owned(),
                machine: mek_machines::MachineId("m1".to_owned()),
                report: Some(Report {
                    ending,
                    exit: Some(1),
                    summary: "it ran".to_owned(),
                    phases: Phases::default(),
                    parts: None,
                    output_base: None,
                    compared: true,
                }),
                log: Vec::new(),
                dropped: 0,
                cost: mek_machines::Cents(3),
                timing: mek_machines::dispatch::Timing::default(),
                over: None,
            })
        })
    }
}

/// The store holds what its builds put: a share's `HEAD` finds an object only once some build put it.
struct Put(Arc<Archived>);

impl crate::archive::Presence for Put {
    fn present(&self, url: String) -> futures_util::future::BoxFuture<'static, Result<bool, String>> {
        let object = |u: &str| u.split('?').next().unwrap_or_default().to_owned();
        let found =
            lock(&self.0.specs).iter().filter_map(|s| s.handoff.as_ref()?.put.as_deref().map(object)).any(|put| put == object(&url));
        Box::pin(std::future::ready(Ok(found)))
    }
}

/// #477/#478 with a re-run: round 2 never takes round 1's archive from the store: it builds its own, its shares read
/// that one, and a restart inside round 2 (the store holds its archive, as the first look is made again) builds nothing.
#[tokio::test]
async fn a_rerun_builds_its_own_archive_and_its_shares_read_it() {
    let program = r#"await Promise.all([test({ partition: "1/2", archive: true }), test({ partition: "2/2", archive: true })]);"#;
    let (mut app, _) = super::archiving_app(program, true, |_| None);
    let machines = Arc::new(Archived::default());
    app.worker.machines = Some(machines.clone());
    app.worker.presence = Some(Arc::new(Put(machines.clone())));
    app.deliver("opened");
    app.work().await;
    let builds = |round: i32| -> Vec<String> {
        lock(&machines.specs)
            .iter()
            .filter(|s| s.round.max(1) == round)
            .filter_map(|s| s.handoff.as_ref()?.put.as_deref().map(|u| u.split('?').next().unwrap_or_default().to_owned()))
            .collect()
    };
    let gets = |round: i32| -> Vec<String> {
        lock(&machines.specs)
            .iter()
            .filter(|s| s.round.max(1) == round)
            .filter_map(|s| s.handoff.as_ref()?.get.as_deref().map(|u| u.split('?').next().unwrap_or_default().to_owned()))
            .collect()
    };
    assert_eq!(builds(1).len(), 1, "round 1 built once");
    app.press("mek").await;
    let (first, second) = (builds(1), builds(2));
    assert_eq!(second.len(), 1, "round 2 built its own archive though round 1's was in the store");
    assert_ne!(first, second, "another object");
    assert!(gets(2).iter().all(|g| *g == second[0]), "round 2's shares read round 2's archive: {:?}", gets(2));
    assert!(!gets(2).is_empty(), "a share ran in round 2");
    assert!(gets(1).iter().all(|g| *g == first[0]));
}

/// The run of `sha(9)` that `app` has ended, as an older mek left it, `ended` or stopped before its end: its judge had
/// another name, or none in the answer, and said `outcome` of the lockfile.
async fn left_by_another_judge(app: &App, judge: Option<&str>, outcome: Outcome, ended: bool) -> Arc<dyn Store> {
    let commit = |n| Commit::new(&sha(n)).expect("a commit");
    let mut runs = app.worker.runs.recent(None).await.expect("runs");
    let last = runs.pop().expect("the run");
    let store = MemStore::default();
    let about = NewRun {
        repository: Repository { id: REPOSITORY_ID, name: REPOSITORY.to_owned() },
        scope: Scope::Pull(5),
        files: commit(9),
        head: Some(commit(2)),
        round: 1,
    };
    let boot = store.boot().await.expect("boot");
    let Opened::New(held) = store.open(boot, &about).await.expect("open") else { panic!("a new store") };
    for (job, _) in last.jobs {
        let (mut inputs, mut answer) = (job.inputs, job.answer.expect("an answer"));
        if job.function == "lockRules" {
            // The judge is one of the inputs.
            inputs = Some(Inputs::from_digest([7; 32]));
            answer.outcome = outcome;
            let value = answer.value.as_object_mut().expect("an object");
            value.remove("judge").expect("it says who judged");
            value.extend(judge.map(|judge| ("judge".to_owned(), judge.into())));
        }
        let call = Call::new(&job.function, job.arguments, job.machine, inputs).expect("a call");
        let job = store.call(held, &call).await.expect("called");
        store.finish(held, job.id, job.attempt, &answer).await.expect("finished");
    }
    if ended {
        store.end(held, mek_runs::Ending::Done, "").await.expect("ended");
    }
    Arc::new(store)
}

/// After a deploy with a new judge, the next event judges the lockfile of a pull request whose run has ended, whatever
/// the old one said, once. The other jobs keep their answers, a red one too (#554).
#[tokio::test]
async fn a_new_judge_judges_the_lockfile_of_an_ended_run_again() {
    for (merged, now, before) in [("two", "failed", Outcome::Passed), ("three", "passed", Outcome::Failed)] {
        for judge in [Some("lock-rules-0.1.0 and git 1"), None] {
            for (after, refused) in [(0, 0), (0, 1), (0, 4), (1, 1), (1, 4), (2, 4)] {
                let (app, machines) = ran(&[("test", &[Ending::Failed])], merged).await;
                let store = left_by_another_judge(&app, judge, before, true).await;
                app.never_posted().await;
                let mut later = app.another();
                later.worker = later.worker.with_runs(store.clone());
                later.worker.machines = Some(machines.clone());
                if refused > 0 {
                    // GitHub fails after the round began: the look is tried again, or the next event goes on with it.
                    later.github.refuse(true, after, refused);
                }
                for action in ["synchronize", "edited", "edited"] {
                    later.deliver(action);
                    later.work().await;
                }
                // What failed comes first.
                let jobs = if now == "failed" {
                    ["test failed", "lockRules failed", "docs passed"]
                } else {
                    ["test failed", "docs passed", "lockRules passed"]
                };
                assert_eq!(later.jobs(), jobs);
                assert!(later.verdict().ends_with(" round 2"), "{}", later.verdict());
                // Without its check, the round's own answer is posted again and nothing is judged.
                later.never_posted().await;
                let read = later.github.files_read().len();
                later.deliver("edited");
                later.work().await;
                assert!(later.verdict().ends_with(" round 2"), "{}", later.verdict());
                assert_eq!((later.github.files_read().len(), machines.ran()), (read, vec![]), "refused {refused} after {after}");
                assert_eq!(store.recent(None).await.expect("runs").len(), 2, "one round more");
            }
        }
    }
}

/// The deploy stopped the run after the old judge had answered. The look that ends the run finds that, though the commit
/// shows its verdict by then, and judges the lockfile again.
#[tokio::test]
async fn a_new_judge_judges_again_what_a_deploy_interrupted() {
    let (app, machines) = ran(&[("test", &[Ending::Failed])], "two").await;
    let store = left_by_another_judge(&app, None, Outcome::Passed, false).await;
    app.never_posted().await;
    let mut later = app.another();
    later.worker = later.worker.with_runs(store.clone());
    later.worker.machines = Some(machines.clone());
    for _ in 0..2 {
        later.deliver("edited");
        later.work().await;
        let runs = store.recent(None).await.expect("runs");
        assert!(runs.len() == 2 && runs.iter().all(|l| l.run.outcome.is_some()), "{runs:?}");
        assert_eq!(later.jobs(), ["test failed", "lockRules failed", "docs passed"]);
    }
    assert_eq!(machines.ran(), Vec::<String>::new());
    let ended: Vec<String> = later.posted(VERDICT).into_iter().filter(|v| v.starts_with("completed ")).collect();
    assert!(ended.len() == 1 && ended[0].ends_with(" round 2"), "the old judge's answer is never the verdict: {ended:?}");
}

/// A press on another job doesn't keep what another judge said.
#[tokio::test]
async fn a_rerun_of_another_job_keeps_nothing_of_another_judge() {
    let (app, machines) = ran(&[("test", &[Ending::Failed])], "three").await;
    let store = left_by_another_judge(&app, None, Outcome::Failed, true).await;
    let mut later = app.another();
    later.worker = later.worker.with_runs(store);
    later.worker.machines = Some(machines.clone());
    later.press("mek / tests").await;
    assert_eq!(machines.ran(), ["test"]);
    assert_eq!(later.jobs(), ["test passed", "docs passed", "lockRules passed"]);
}

/// A `lockRules()` that judged nothing has no judge, so there is nothing to judge again.
#[tokio::test]
async fn a_lockfile_that_nobody_judged_gets_no_new_round() {
    let app = pipeline_app("await lockRules({ when: false }); await lockRules({ second: \"b/Cargo.lock\" });", &lockfile("three"));
    for action in ["opened", "edited", "edited"] {
        app.deliver(action);
        app.work().await;
        app.never_posted().await;
    }
    assert_eq!(app.worker.runs.recent(None).await.expect("runs").len(), 1);
}
