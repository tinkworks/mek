//! "Re-run" from the webhook to the checks, with the fake GitHub.

use super::{App, Machined, app, expected, lockfile, pipeline_app, posted_in};
use crate::fake::{FakeGithub, Trouble, delivery, rerun_delivery, sha, sign, suite_delivery};
use crate::pipeline::VERDICT;
use crate::webhook::{Answer, Receiver, Signature};
use mek_core::clock::lock;
use mek_machines::job::{Ending, Phases, Report, Spec};
use mek_runs::{MemStore, Outcome, Store};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;

/// `test` and `docs` are on machines and have no inputs, so nothing but a round keeps their answers; `lockRules` has.
const PROGRAM: &str = r#"await Promise.all([test({ report: "tests" }), docs({ report: "docs" }), lockRules({ report: "locks" })]);"#;

/// Machines that end each job as `plan` says for its function, passed when it says nothing more, and wait for a permit.
struct Planned {
    plan: Mutex<Vec<(&'static str, VecDeque<Ending>)>>,
    ran: Mutex<Vec<String>>,
    permits: Arc<Semaphore>,
}

impl Planned {
    fn new(plan: &[(&'static str, &[Ending])], permits: usize) -> Arc<Planned> {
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
                report: Some(Report { ending, exit: Some(1), summary: "it ran".to_owned(), phases: Phases::default() }),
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
    assert_eq!(app.jobs(), ["test passed", "docs failed", "lockRules passed"]);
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
    assert_eq!(app.jobs(), ["test passed", "docs passed", "lockRules failed"]);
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
    app.github.forget_checks();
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
    app.worker.look(&asked).await;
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
        assert!(app.summary("mek / test").contains("a fork's code gets no machine"), "{}", app.summary("mek / test"));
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

/// While the first run goes on: a click on a check it is about to answer needs nothing, and one on a job that has
/// ended in it waits for its end. Both without stopping the run.
#[tokio::test(start_paused = true)]
async fn a_rerun_during_the_run_waits_for_its_end() {
    let machines = Planned::new(&[("test", &[Ending::Failed])], 0);
    let mut app = pipeline_app(PROGRAM, &lockfile("two"));
    app.worker.machines = Some(machines.clone());
    app.deliver("opened");
    let (github, receiver, worker) = (app.github.clone(), app.receiver, app.worker);
    let posted = async |name: &'static str, n: usize| {
        while posted_in(&github, name).len() < n {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let stop = async {
        machines.started(2).await;
        posted("mek / locks", 1).await;
        // All checks: the run judges all of them anyway. The red job has ended in this run: it waits.
        assert_eq!(receive(&receiver, "check_suite", &suite_delivery(&sha(2), "t")), Answer::Queued);
        press(&receiver, &github, "mek / locks");
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(machines.ran().len(), 2, "the run goes on, once");
        assert!(posted_in(&github, VERDICT).is_empty(), "no round yet");
        machines.permits.add_permits(MANY);
        posted(VERDICT, 3).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    tokio::time::timeout(Duration::from_secs(60), worker.run(stop)).await.expect("the worker stopped");
    let verdicts = posted_in(&github, VERDICT);
    assert!(verdicts.len() == 3 && verdicts[2].ends_with(" round 2"), "one round more: {verdicts:?}");
    assert_eq!(machines.ran(), Vec::<String>::new(), "only the job asked for, which needs no machine");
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
    assert_eq!(lock(&machines.specs).iter().map(|(_, s)| s.function.clone()).collect::<Vec<_>>(), ["test"]);
    let runs = store.recent(None).await.expect("runs");
    let rounds: Vec<_> = runs.iter().map(|l| (l.run.about.round, l.run.outcome)).collect();
    assert_eq!(rounds, [(2, Some(Outcome::Passed)), (1, Some(Outcome::Failed))]);
    let verdict = posted_in(&app.github, VERDICT).pop().expect("a verdict");
    assert!(verdict.starts_with("completed success ") && verdict.ends_with(" round 2"), "{verdict}");
}
