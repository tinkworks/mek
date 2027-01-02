//! Who makes main's compiled dependencies and who tries them (`built_deps`), from the webhook to the spec each job gets.

use super::crate_cache::Says;
use super::{App, Machined, lockfile, main_app, main_jobs, passing};
use crate::fake::{blob_id, sha};
use mek_machines::built::{Built, Files, Machine, Made, Manifest, PartOf};
use mek_machines::job::{Ending, Spec};
use std::sync::Arc;

/// Two coverages that compile the same and run other tests, one that compiles something else, and a call with no set.
const PROGRAM: &str = "await Promise.all([coverage({ floor: 5, filter: \"test(a)\", report: \"a\" }), coverage({ floor: 9, report: \"b\" }), \
                       coverage({ floor: 5, profile: \"ci\", report: \"c\" }), lint()]);";

const ONE: &str = "await coverage({ floor: 5 });";

fn app(machines: &Arc<Machined>, program: &str, repositories: &str, kept: Option<String>) -> (App, Arc<mek_runs::MemStore>) {
    let (mut app, store) = main_app(machines);
    for at in [sha(3), sha(9)] {
        app.github.file_at(&at, crate::pipeline::FILE, program);
    }
    app.github.lock_at(&sha(3), &lockfile("three"));
    app.worker.presence = Some(Arc::new(Says(kept)));
    app.worker.built_deps = crate::crate_cache::parse(repositories).expect("names");
    (app, store)
}

fn specs(machines: &Machined) -> Vec<Spec> {
    mek_core::clock::lock(&machines.specs).iter().map(|(_, spec)| spec.clone()).collect()
}

fn sets(specs: &[Spec]) -> Vec<&Built> {
    specs.iter().filter_map(|spec| spec.fetch.built.as_ref()).collect()
}

/// Lets what a job's end started go on. A trial waits for nothing but these fakes.
async fn settled() {
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
}

/// A set's manifest as main's job would leave it, for the lockfile `lock` and the image of `built`.
fn manifest(lock: &str, built: &Built) -> String {
    let files = Files::of([("Cargo.lock".to_owned(), blob_id(lock.as_bytes()))]);
    let of = |name: &str| name.to_owned();
    let machine = Machine { system: of("s"), compiler: of("r"), place: of("p"), cpu: of("u"), source: of("c") };
    let made = Made { files, image: built.image.clone(), machine };
    Manifest { made, by: "1".to_owned(), parts: vec![PartOf { packed: 1, unpacked: 1, sha256: of("5a") }] }.text()
}

/// What main's run asks a job to keep for [`ONE`].
async fn built() -> Built {
    let machines = passing();
    let (app, _) = app(&machines, ONE, "octo/repo", None);
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    sets(&specs(&machines))[0].clone()
}

/// Main's run has one job for each set, which compiles and runs nothing, and its answer is no pass.
#[tokio::test]
async fn mains_run_makes_each_set_once_and_says_nothing_of_the_code() {
    for ending in [Ending::Passed, Ending::Failed] {
        let machines = Arc::new(Machined { ending: Some(ending), specs: std::sync::Mutex::default() });
        let (app, store) = app(&machines, PROGRAM, "Octo/Repo", None);
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        settled().await;
        let specs = specs(&machines);
        let made = sets(&specs);
        assert!(specs.len() == 2 && made.len() == 2 && made[0].name != made[1].name, "{specs:?}");
        for spec in &specs {
            assert!(spec.argv.contains(&"--build-only".to_owned()) && !spec.argv.contains(&"--floor".to_owned()), "{:?}", spec.argv);
        }
        assert!(made.iter().all(|b| b.put.is_some() && b.get.is_none()), "{made:?}");
        let jobs = main_jobs(&store).await;
        assert!(!jobs.is_empty() && jobs.iter().all(|job| job.ends_with("skipped")), "{jobs:?}");
    }
}

/// Main makes a set again only when its own is of other files or another image, and once for the same ones.
#[tokio::test]
async fn mains_run_makes_a_set_again_only_for_other_files_or_another_image() {
    let built = built().await;
    let other_image = Built { image: "other".to_owned(), ..built.clone() };
    for (kept, started) in [
        (Some(manifest(&lockfile("three"), &built)), 0),
        (Some(manifest(&lockfile("two"), &built)), 1),
        (Some(manifest(&lockfile("three"), &other_image)), 1),
        (Some("mek built 0\n".to_owned()), 1),
        (None, 1),
    ] {
        let machines = passing();
        let (app, _) = app(&machines, ONE, "octo/repo", kept.clone());
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        assert_eq!(specs(&machines).len(), started, "{kept:?}");
        // The next push, with the store as it was: making the set failed, and isn't tried again for the same files.
        app.github.move_branch("trunk", &sha(0x31));
        app.github.file_at(&sha(0x31), crate::pipeline::FILE, ONE);
        app.github.lock_at(&sha(0x31), &lockfile("three"));
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        assert_eq!(specs(&machines).len(), started, "{kept:?}: the push after");
    }
}

/// A pull request's job has no set and counts. Then it runs again with main's, with no URL that writes, and the checks are
/// those of the first alone. No machine starts for a set of other files.
#[tokio::test]
async fn a_pull_requests_job_counts_without_a_set_and_is_tried_with_it() {
    let built = built().await;
    for (kept, runs) in [
        (Some(manifest(&lockfile("three"), &built)), 2),
        (Some(manifest(&lockfile("two"), &built)), 1),
        (Some("a manifest".to_owned()), 1),
        (None, 1),
    ] {
        let machines = passing();
        let (app, _) = app(&machines, "await format(); await coverage({ floor: 5, report: \"cover\" });", "octo/repo", kept.clone());
        app.deliver("opened");
        app.work().await;
        let checks = app.github.checks();
        settled().await;
        // `format` is there to have the run list its files, which a build alone doesn't.
        let mut specs = specs(&machines);
        specs.retain(|spec| spec.function == "coverage");
        assert_eq!(specs.len(), runs, "{kept:?}");
        assert!(specs[0].fetch.built.is_none() && specs[0].argv.contains(&"--floor".to_owned()), "{:?}", specs[0]);
        if let Some(trial) = specs.get(1) {
            let set = trial.fetch.built.as_ref().expect("a set");
            assert!(set.get.is_some() && set.put.is_none(), "{set:?}");
            assert_eq!((&trial.argv, &trial.env, &trial.prepare), (&specs[0].argv, &specs[0].env, &specs[0].prepare));
        }
        assert_eq!(app.github.checks(), checks, "the trial posts nothing");
    }
}

/// A merge group's job makes no set and tries none.
#[tokio::test]
async fn a_merge_group_neither_makes_nor_tries_a_set() {
    let machines = passing();
    let (app, _) = app(&machines, "await shellTest();", "octo/repo", Some("a manifest".to_owned()));
    app.github.file_at(&sha(3), crate::pipeline::FILE, ONE);
    app.github.main_line(&[sha(3), sha(0x30)]);
    app.github.lock_at(&sha(0x30), &lockfile("three"));
    app.github.same_tree(&sha(9), &sha(0x30));
    app.deliver("opened");
    app.work().await;
    let before = specs(&machines).len();
    app.deliver_group_of(5);
    app.work().await;
    settled().await;
    let group = specs(&machines).split_off(before);
    assert!(group.len() == 1 && sets(&group).is_empty(), "{group:?}");
}

/// Off for a repository `MEK_BUILT_DEPS_TRIAL` doesn't name.
#[tokio::test]
async fn a_repository_that_isnt_named_has_no_sets() {
    for repositories in ["", "octo/other"] {
        let machines = passing();
        let (app, _) = app(&machines, ONE, repositories, Some("a manifest".to_owned()));
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        assert!(specs(&machines).is_empty(), "{repositories:?}");
        app.deliver("opened");
        app.work().await;
        settled().await;
        assert!(specs(&machines).len() == 1 && sets(&specs(&machines)).is_empty(), "{repositories:?}");
    }
}
