//! `releaseCheck()` (#467) from the webhook to the check: whose size is main's, and who gets a machine.

use super::{App, lockfile, main_app, main_jobs, passing};
use crate::fake::sha;
use mek_machines::job::{Ending, Phases, Report, Spec};
use mek_machines::provider::Pool;
use std::sync::{Arc, Mutex};

const PROGRAM: &str = "await lint(); await releaseCheck({ package: \"app\", checks: [\"test(starts)\"] });";

/// Machines whose jobs end, one after another, with these exit codes and logs; the last one's for every job after it.
struct Builds {
    ends: Mutex<Vec<(i32, String)>>,
    started: Mutex<Vec<(Spec, Option<Pool>)>>,
}

impl Builds {
    fn new(ends: &[(i32, &str)]) -> Arc<Builds> {
        let ends = ends.iter().rev().map(|(exit, json)| (*exit, format!("PASS starts\nmek release-check: {json}\nmek job: disk\n")));
        Arc::new(Builds { ends: Mutex::new(ends.collect()), started: Mutex::default() })
    }

    /// The release checks that started.
    fn started(&self) -> Vec<(Spec, Option<Pool>)> {
        let started = mek_core::clock::lock(&self.started).clone();
        started.into_iter().filter(|(spec, _)| spec.function == "releaseCheck").collect()
    }
}

impl crate::Machines for Builds {
    fn run(&self, _tenant: String, pool: Option<Pool>, _job: String, _size: mek_machines::Size, spec: Spec) -> crate::Running {
        let (exit, log) = if spec.function == "releaseCheck" {
            let mut ends = mek_core::clock::lock(&self.ends);
            if ends.len() > 1 { ends.pop() } else { ends.last().cloned() }.expect("an end")
        } else {
            (0, String::new())
        };
        mek_core::clock::lock(&self.started).push((spec, pool));
        let done = mek_machines::dispatch::Done {
            id: "job00001".to_owned(),
            machine: mek_machines::MachineId("m1".to_owned()),
            report: Some(Report {
                ending: if exit == 0 { Ending::Passed } else { Ending::Failed },
                exit: Some(exit),
                summary: "releaseCheck ended".to_owned(),
                phases: Phases::default(),
                parts: None,
                output_base: None,
                compared: true,
            }),
            log: log.into_bytes(),
            dropped: 0,
            cost: mek_machines::Cents(3),
            over: None,
            timing: mek_machines::dispatch::Timing::default(),
        };
        Box::pin(async move { Ok(done) })
    }
}

fn release_app(builds: &Arc<Builds>, program: &str) -> (App, Arc<mek_runs::MemStore>) {
    let (mut app, store) = main_app(&passing());
    for at in [sha(3), sha(9)] {
        app.github.file_at(&at, crate::pipeline::FILE, program);
    }
    app.worker.machines = Some(builds.clone());
    (app, store)
}

async fn push(app: &App) {
    app.deliver_push("refs/heads/trunk");
    app.work().await;
}

async fn pull(app: &App) -> String {
    app.deliver("opened");
    app.work().await;
    let (_, _, title, body) = app.job("mek / releaseCheck", true).expect("the job");
    format!("{title}: {body}")
}

const MIB_60: &str = r#"{"binaries":{"app":62914560}}"#;
const MIB_62: &str = r#"{"binaries":{"app":65011712}}"#;

/// Main's run of each merge builds it on a warm slot and posts nothing; a pull request's is compared with it.
#[tokio::test]
async fn a_merge_is_checked_on_main_and_a_pull_request_is_compared_with_it() {
    let builds = Builds::new(&[(0, MIB_60), (0, MIB_62)]);
    let (app, store) = release_app(&builds, PROGRAM);
    push(&app).await;
    assert_eq!(main_jobs(&store).await, ["main lint skipped", "main releaseCheck passed"]);
    assert_eq!(app.checks(), Vec::<String>::new());
    assert!(builds.started()[0].1.is_some(), "a warm slot");
    let said = pull(&app).await;
    assert!(said.starts_with("Passed: app is 62.0 MiB, 2.0 MiB more than on main"), "{said}");
    assert!(said.contains(&format!("at {}.", &sha(3).as_str()[..7])), "{said}");
}

/// Another pull request's size, or main's of another build, is never shown as main's.
#[tokio::test]
async fn mains_size_is_of_mains_own_run_of_the_same_build() {
    let builds = Builds::new(&[(0, MIB_60)]);
    let (app, _) = release_app(&builds, PROGRAM);
    let said = pull(&app).await;
    assert!(said.starts_with("Passed: app is 60.0 MiB:") && said.contains("No recent run of main"), "{said}");
    app.github.pull(6, &sha(4), &sha(3), &sha(1));
    app.github.merge(6, &sha(0x69));
    app.github.lock_at(&sha(0x69), &lockfile("three"));
    app.github.file_at(&sha(0x69), crate::pipeline::FILE, PROGRAM);
    app.github.file_at(&sha(3), crate::pipeline::FILE, "await releaseCheck({ package: \"app\", features: [\"x\"] });");
    push(&app).await;
    app.deliver_for("opened", 6);
    app.work().await;
    assert_eq!(builds.started().len(), 3);
    let checks = app.github.checks();
    let six = checks.iter().rev().find(|c| c["head_sha"] == sha(4).as_str()).expect("the check of 6")["output"]["summary"].to_string();
    assert!(six.contains("app is 60.0 MiB") && six.contains("No recent run of main"), "{six}");
}

/// Main's newest run may not be done: then the size is an earlier commit's, which the check names.
#[tokio::test]
async fn without_a_run_at_the_base_the_newest_run_of_main_is_used() {
    let builds = Builds::new(&[(0, MIB_62), (0, MIB_60)]);
    let (app, _) = release_app(&builds, PROGRAM);
    app.github.move_branch("trunk", &sha(0x31));
    app.github.file_at(&sha(0x31), crate::pipeline::FILE, PROGRAM);
    push(&app).await;
    app.github.move_branch("trunk", &sha(3));
    let said = pull(&app).await;
    assert!(said.starts_with("Passed: app is 60.0 MiB, 2.0 MiB less than on main"), "{said}");
    assert!(said.contains(&format!("at {}.", &sha(0x31).as_str()[..7])), "{said}");
}

#[tokio::test]
async fn a_failure_says_what_failed_and_is_red() {
    for (log, title) in [
        (r#"{"broken":true}"#, "The release build failed"),
        (r#"{"binaries":{"app":5},"empty":[1]}"#, "Check 1 of 1 matched no test"),
        (r#"{"binaries":{"app":5},"failed":[1]}"#, "Check 1 of 1 failed on the release build"),
    ] {
        let (app, _) = release_app(&Builds::new(&[(1, log)]), PROGRAM);
        let said = pull(&app).await;
        assert!(said.starts_with(title), "{said}");
        assert!(app.named().contains(&"mek failure".to_owned()), "{:?}", app.named());
    }
}

#[tokio::test]
async fn a_forks_release_check_has_no_machine() {
    let builds = Builds::new(&[(0, MIB_60)]);
    let (app, _) = release_app(&builds, PROGRAM);
    app.github.fork(5);
    let said = pull(&app).await;
    assert!(said.contains("no machine for this change") && builds.started().is_empty(), "{said}");
}

/// Where main keeps the crates, the release check reads them and never writes them, so it still runs at every push and on
/// a slot, and the crates are another call's to keep.
#[tokio::test]
async fn a_release_check_runs_at_each_push_and_keeps_no_crates() {
    let builds = Builds::new(&[(0, MIB_60)]);
    let (mut app, _) = release_app(&builds, "await releaseCheck({ package: \"app\" }); await lint();");
    app.worker.presence = Some(Arc::new(super::crate_cache::Says(None)));
    app.worker.crate_cache = crate::crate_cache::parse("octo/repo").expect("names");
    for at in [sha(3), sha(0x31)] {
        app.github.move_branch("trunk", &at);
        app.github.lock_at(&at, &lockfile("three"));
        app.github.file_at(&at, crate::pipeline::FILE, "await releaseCheck({ package: \"app\" }); await lint();");
        push(&app).await;
    }
    let started = builds.started();
    assert_eq!(started.len(), 2, "each push");
    for (spec, pool) in started {
        let cache = spec.fetch.cache.expect("the crates");
        assert!(cache.crates && cache.put.is_none() && !cache.clean && !cache.levels.is_empty() && pool.is_some(), "{cache:?}");
    }
    let all = mek_core::clock::lock(&builds.started).clone();
    assert!(all.iter().any(|(spec, _)| spec.function == "lint" && spec.fetch.cache.as_ref().is_some_and(|c| c.put.is_some())));
}
