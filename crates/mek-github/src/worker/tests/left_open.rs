//! Every way a look can leave its run open, and that the run ends all the same: as cancelled, with why, and never as the
//! answer for what it didn't get to.

use super::*;
use mek_runs::{Listed, Outcome};
use std::sync::atomic::Ordering;

const PROGRAM: &str = "await Promise.all([lockRules(), test()]);";

/// An event's action, and what happens on GitHub just before it.
type Then<'a> = (&'a str, &'a (dyn Fn(&FakeGithub) + Sync));

/// Each job's function and outcome.
type Jobs = Vec<(String, Option<Outcome>)>;

/// [`PROGRAM`] on a pull request, with machines that never answer, and the store its runs are in.
fn waiting_app() -> (App, Arc<NeverCounted>, Arc<MemStore>) {
    let mut app = pipeline_app(PROGRAM, &lockfile("three"));
    let (machines, store) = (Arc::new(NeverCounted::default()), Arc::new(MemStore::default()));
    app.worker = app.worker.with_runs(store.clone()).with_machines(machines.clone());
    (app, machines, store)
}

/// Runs the worker over these deliveries of pull request 5: each `then` happens, and its event comes, once the machine of
/// the look before has started. It stops when `done` says so of the runs.
async fn deliver_during(
    app: App,
    machines: &NeverCounted,
    store: &MemStore,
    then: &[Then<'_>],
    done: impl Fn(&[Listed]) -> bool,
) -> Vec<Listed> {
    let App { github, receiver, worker, .. } = app;
    let send = |action: &str| {
        let body = delivery(action, 5);
        let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
        assert_eq!(receiver.receive(&signature, Some(b"pull_request"), &body), Answer::Queued);
    };
    let stop = async {
        send("opened");
        for (n, (action, change)) in then.iter().enumerate() {
            while machines.0.load(Ordering::SeqCst) <= n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            change(&github);
            send(action);
        }
        while !done(&store.recent(None).await.expect("runs")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), worker.run(stop)).await.expect("it came to that");
    store.recent(None).await.expect("runs")
}

/// A push of `sha(head)`, which GitHub merges as `sha(merge)`.
fn push_of(github: &FakeGithub, head: u8, merge: u8) {
    github.pull(5, &sha(head), &sha(3), &sha(1));
    github.file_at(&sha(merge), crate::pipeline::FILE, PROGRAM);
    github.lock_at(&sha(merge), &lockfile("three"));
    github.merge(5, &sha(merge));
}

/// The run's outcome and summary, and its jobs' outcomes.
fn shown(listed: &Listed) -> (Option<Outcome>, String, Jobs) {
    let jobs = listed.jobs.iter().map(|(job, _)| (job.function.clone(), job.answer.as_ref().map(|a| a.outcome)));
    (listed.run.outcome, listed.run.summary.clone().unwrap_or_default(), jobs.collect())
}

fn jobs(locks: Option<Outcome>, test: Option<Outcome>) -> Jobs {
    vec![("lockRules".to_owned(), locks), ("test".to_owned(), test)]
}

/// The bug of 2027-01-01: the run stayed open until the next deploy, 7 to 13 hours later.
#[tokio::test(start_paused = true)]
async fn a_newer_push_ends_the_run_it_stopped() {
    let (app, machines, store) = waiting_app();
    let push = |github: &FakeGithub| push_of(github, 0x40, 0x50);
    let answered =
        |runs: &[Listed]| runs.len() == 2 && runs[1].run.outcome.is_some() && runs[0].jobs.iter().any(|(job, _)| job.answer.is_some());
    let github = app.github.clone();
    let runs = deliver_during(app, &machines, &store, &[("synchronize", &push)], answered).await;
    let why = format!("Superseded by {}, merged as {}.", sha(0x40), sha(0x50));
    assert_eq!(shown(&runs[1]), (Some(Outcome::Cancelled), why, jobs(Some(Outcome::Passed), Some(Outcome::Cancelled))));
    assert_eq!(shown(&runs[0]), (None, String::new(), jobs(Some(Outcome::Passed), None)), "the newer one goes on");
    assert_eq!(runs[0].jobs[0].0.answer_from, Some(runs[1].jobs[0].0.id), "what the old run answered is reused");
    assert!(!github.checks().iter().any(|c| c["name"] == VERDICT && c["status"] == "completed"), "no verdict on either");
}

/// The branch is set back to the commit whose run was ended: the job it didn't get to runs, in a round of its own.
#[tokio::test(start_paused = true)]
async fn a_superseded_run_is_no_answer_when_its_files_come_back() {
    let (app, machines, store) = waiting_app();
    let (push, back) = (|github: &FakeGithub| push_of(github, 0x40, 0x50), |github: &FakeGithub| push_of(github, 2, 9));
    let then: [Then<'_>; 2] = [("synchronize", &push), ("synchronize", &back)];
    let runs = deliver_during(app, &machines, &store, &then, |runs| {
        machines.0.load(Ordering::SeqCst) == 3 && runs.len() == 3 && runs[1].run.outcome.is_some()
    });
    let runs = runs.await;
    assert_eq!((runs[0].run.about.files.as_str(), runs[0].run.about.round), (sha(9).as_str(), 2));
    assert_eq!(shown(&runs[0]).2, jobs(Some(Outcome::Passed), None));
    assert_eq!(runs[1].run.outcome, Some(Outcome::Cancelled));
}

/// A pull request is closed while its run waits, and opened again: the run ends, and the files get another.
#[tokio::test(start_paused = true)]
async fn closing_ends_the_run_and_opening_again_starts_another() {
    let (app, machines, store) = waiting_app();
    let close = |github: &FakeGithub| github.close(5);
    let other = app.another();
    let runs = deliver_during(app, &machines, &store, &[("edited", &close)], |runs| runs[0].run.outcome.is_some()).await;
    let cancelled = (Some(Outcome::Cancelled), "The pull request was closed.".to_owned());
    assert_eq!(shown(&runs[0]), (cancelled.0, cancelled.1, jobs(Some(Outcome::Passed), Some(Outcome::Cancelled))));

    push_of(&other.github, 2, 9);
    let mut other = other;
    other.worker = other.worker.with_runs(store.clone()).with_machines(machines.clone());
    let runs = deliver_during(other, &machines, &store, &[], |_| machines.0.load(Ordering::SeqCst) == 2).await;
    assert_eq!(runs.iter().map(|l| (l.run.about.round, l.run.outcome)).collect::<Vec<_>>(), [(2, None), (1, Some(Outcome::Cancelled))]);
}

/// GitHub fails until mek gives up, after the run was opened: it ends, and the next event judges the files.
#[tokio::test]
async fn giving_up_ends_the_run_and_the_next_event_judges_it() {
    let app = pipeline_app("await lockRules();", &lockfile("three"));
    app.github.trouble(Trouble::Broken("/repos/octo/repo/check-runs"));
    app.deliver("opened");
    app.work().await;
    let outcomes = async || -> Vec<_> {
        let runs = app.worker.runs.recent(None).await.expect("runs");
        runs.iter().map(|l| (l.run.about.round, l.run.outcome)).collect()
    };
    assert_eq!(outcomes().await, [(1, Some(Outcome::Passed))], "a run that came to its end keeps it");

    let app = pipeline_app("await lockRules();", &lockfile("three"));
    app.github.trouble(Trouble::Broken("/repos/octo/repo/contents/Cargo.lock"));
    app.deliver("opened");
    app.work().await;
    let runs = app.worker.runs.recent(None).await.expect("runs");
    assert_eq!(shown(&runs[0]), (Some(Outcome::Cancelled), GAVE_UP.to_owned(), vec![("lockRules".to_owned(), Some(Outcome::Cancelled))]));
    app.github.unbreak();
    app.deliver("edited");
    app.work().await;
    let runs = app.worker.runs.recent(None).await.expect("runs");
    assert_eq!((runs[0].run.about.round, runs[0].run.outcome), (2, Some(Outcome::Passed)));
    assert!(posted_in(&app.github, VERDICT).last().expect("a verdict").starts_with("completed success "));
}

/// Runs that an earlier start left and no look goes on with end at the start: a merge group's, and those of a repository
/// that mek no longer acts on. If its queue asks for the group again, it is judged.
#[tokio::test]
async fn what_no_look_goes_on_with_ends_at_the_start() {
    let (app, machines) = queued_app("await shellTest();").await;
    let store = app.worker.runs.clone();
    let earlier = store.boot().await.expect("a boot");
    let group = NewRun {
        repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
        scope: Scope::Group(5),
        files: commit(&sha(0x30)),
        head: Some(commit(&sha(0x30))),
        round: 1,
    };
    let gone = NewRun { repository: mek_runs::Repository { id: 99, name: "octo/gone".to_owned() }, scope: Scope::Pull(1), ..group.clone() };
    let mut left = Vec::new();
    for about in [&group, &gone] {
        let Ok(Opened::New(held)) = store.open(earlier, about).await else { panic!("a new run") };
        left.push(held.run());
    }
    let mut later = app.another();
    later.worker = later.worker.with_runs(store.clone()).with_machines(machines.clone());
    let again = later.another();
    later.worker.run(std::future::ready(())).await;
    for run in left {
        assert_eq!(store.look(run).await.expect("look").expect("the run").0.outcome, Some(Outcome::Cancelled));
    }

    let mut app = again;
    app.worker = app.worker.with_runs(store.clone()).with_machines(machines.clone());
    assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 1);
    let newest = store.recent(None).await.expect("runs").remove(0).run;
    assert_eq!((newest.about.scope, newest.about.round, newest.outcome), (Scope::Group(5), 2, Some(Outcome::Passed)));
    assert!(app.named().contains(&format!("mek success on {}", sha(0x30))), "{:?}", app.named());
}

/// Panics the first time it is asked.
#[derive(Default)]
struct PanicsOnce(std::sync::atomic::AtomicBool);

impl crate::trust::Trust for PanicsOnce {
    fn local<'a>(&'a self, _: &'a str) -> mek_core::cache::BoxFut<'a, Result<bool, String>> {
        assert!(self.0.swap(true, Ordering::SeqCst), "a bug");
        Box::pin(std::future::ready(Ok(false)))
    }
}

/// A panic in one look used to end the worker, and with it every look until the next start.
#[tokio::test(start_paused = true)]
async fn a_look_that_panics_ends_its_run_and_not_the_worker() {
    let (mut app, machines, store) = waiting_app();
    app.worker = app.worker.with_trust(Arc::new(PanicsOnce::default()));
    let App { receiver, worker, .. } = app;
    let send = || {
        let body = delivery("edited", 5);
        let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
        assert_eq!(receiver.receive(&signature, Some(b"pull_request"), &body), Answer::Queued);
    };
    let stop = async {
        send();
        while store.recent(None).await.expect("runs").first().is_none_or(|l| l.run.outcome.is_none()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        send();
        while machines.0.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), worker.run(stop)).await.expect("the next look started a machine");
    let runs = store.recent(None).await.expect("runs");
    assert_eq!(runs.iter().map(|l| (l.run.about.round, l.run.outcome)).collect::<Vec<_>>(), [(2, None), (1, Some(Outcome::Cancelled))]);
}

/// Only GitHub's word that the App is gone ends a run that the start could go on with. One error is tried again, and
/// while GitHub doesn't say, the run stays open for the next event.
#[tokio::test]
async fn a_run_is_not_ended_because_github_didnt_answer_at_the_start() {
    let unanswered = || Trouble::Broken("/repos/octo/repo/installation");
    let cases = [
        ("one error", Trouble::Status(500), false, Some(Outcome::Passed)),
        ("no answer, and no event", unanswered(), false, None),
        ("no answer, and an event", unanswered(), true, Some(Outcome::Passed)),
        ("the App is gone", Trouble::Status(404), false, Some(Outcome::Cancelled)),
    ];
    for (name, trouble, event, outcome) in cases {
        let app = pipeline_app("await lockRules();", &lockfile("three"));
        let store = Arc::new(MemStore::default());
        let about = NewRun {
            repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: Scope::Pull(5),
            files: commit(&sha(9)),
            head: Some(commit(&sha(2))),
            round: 1,
        };
        let earlier = store.boot().await.expect("a boot");
        assert!(matches!(store.open(earlier, &about).await, Ok(Opened::New(_))));
        app.github.trouble(trouble);
        if event {
            app.deliver("edited");
        }
        app.worker.with_runs(store.clone()).run(std::future::ready(())).await;
        let runs = store.recent(None).await.expect("runs");
        assert_eq!(runs.iter().map(|l| (l.run.about.round, l.run.outcome)).collect::<Vec<_>>(), [(1, outcome)], "{name}");
    }
}

/// Machines whose bookkeeping panics once a job has asked for a machine.
#[derive(Default)]
struct PanicsAfterAJob(std::sync::atomic::AtomicBool);

impl crate::Machines for PanicsAfterAJob {
    fn run(
        &self,
        _: String,
        _: Option<mek_machines::provider::Pool>,
        _: String,
        _: mek_machines::Size,
        _: mek_machines::job::Spec,
    ) -> crate::Running {
        self.0.store(true, Ordering::SeqCst);
        Box::pin(std::future::ready(Err("no machine".to_owned())))
    }

    /// Asked in the look itself, once its run is over and before the verdict.
    fn unsettled(&self) -> bool {
        assert!(!self.0.swap(false, Ordering::SeqCst), "a bug");
        false
    }
}

/// A look at a merge group panics: the queue gets the red check at once, not its own time limit.
#[tokio::test]
async fn a_panic_in_a_merge_groups_look_gives_the_queue_a_red_check() {
    let (mut app, _) = queued_app("await shellTest();").await;
    app.worker = app.worker.with_machines(Arc::new(PanicsAfterAJob::default()));
    app.deliver_group_of(5);
    let github = app.github.clone();
    app.worker.run(std::future::ready(())).await;
    let checks = github.checks();
    let check = checks.iter().rev().find(|c| c["name"] == VERDICT && c["head_sha"] == sha(0x30).as_str()).expect("the group's check");
    assert_eq!((&check["conclusion"], &check["external_id"]), (&json!("failure"), &json!(format!("{} gave up", crate::lock::JUDGE))));
}

/// A try that failed took the group for another pull request's: once a later try has judged it, that run ends too.
#[tokio::test]
async fn a_group_judged_again_in_another_scope_leaves_no_run_open() {
    let (app, machines) = queued_app("await shellTest();").await;
    let store = app.worker.runs.clone();
    let boot = *app.worker.boot.get_or_try_init(|| store.boot()).await.expect("a boot");
    let about = NewRun {
        repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
        scope: Scope::Group(0),
        files: commit(&sha(0x30)),
        head: Some(commit(&sha(0x30))),
        round: 1,
    };
    let Ok(Opened::New(held)) = store.open(boot, &about).await else { panic!("a new run") };
    app.github.trouble(Trouble::Status(502));
    assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 1);
    assert_eq!(store.look(held.run()).await.expect("look").expect("the run").0.outcome, Some(Outcome::Cancelled));
    let newest = store.recent(None).await.expect("runs").remove(0).run;
    assert_eq!((newest.about.scope, newest.outcome), (Scope::Group(5), Some(Outcome::Passed)));
}

/// A cancelled run says nothing of the code, so it doesn't hide the pass before it from the merge queue.
#[tokio::test]
async fn a_cancelled_run_hides_no_older_pass_from_a_group() {
    let (app, machines) = queued_app("await shellTest();").await;
    let store = app.worker.runs.clone();
    let boot = *app.worker.boot.get_or_try_init(|| store.boot()).await.expect("a boot");
    let about = NewRun {
        repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
        scope: Scope::Pull(5),
        files: commit(&sha(10)),
        head: Some(commit(&sha(2))),
        round: 1,
    };
    let Ok(Opened::New(held)) = store.open(boot, &about).await else { panic!("a new run") };
    store.end(held, mek_runs::Ending::Cancelled, "").await.expect("end");
    assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 1);
}

/// `MEK_CHECKS=off`: the next start ends what an earlier one left of pull requests and main, and looks at none of it.
#[tokio::test]
async fn with_checks_off_a_run_left_open_is_ended_and_not_resumed() {
    let (mut app, _, store) = waiting_app();
    app.worker.checks = false;
    let boot = store.boot().await.expect("boot");
    for (scope, head, round) in [(mek_runs::Scope::Pull(5), Some(2), 1), (mek_runs::Scope::Main, None, mek_runs::PUSH_ROUND)] {
        let commit = |n| mek_runs::Commit::new(&sha(n)).expect("a commit");
        let about = mek_runs::NewRun {
            repository: mek_runs::Repository { id: crate::fake::REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope,
            files: commit(9),
            head: head.map(commit),
            round,
        };
        assert!(matches!(store.open(boot, &about).await.expect("open"), mek_runs::Opened::New(_)));
    }
    app.worker.resume().await;
    assert!(app.worker.queue.take(false).is_none(), "nothing to look at");
    let runs = store.recent(None).await.expect("runs");
    assert_eq!(runs.iter().map(|l| l.run.outcome).collect::<Vec<_>>(), [Some(Outcome::Cancelled); 2]);
}
