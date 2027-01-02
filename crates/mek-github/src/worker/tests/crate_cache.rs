//! Who may write the crates mek keeps (`crate_cache`), from the webhook to the spec each job gets.

use super::{App, Machined, lockfile, main_app, main_jobs, passing};
use crate::fake::sha;
use mek_machines::fetch::{Cache, lock_digest, manifest, manifest_of_lock};
use mek_machines::job::Spec;
use std::sync::Arc;

/// What a pull request and main's run both call: two calls with the root's crates, one of them among others on one
/// machine, one of another workspace's, one that downloads none.
const PROGRAM: &str = "await Promise.all([format(), lint(), test(), check({ workspace: \"desktop\" })]);";

/// A store with this manifest, and every part.
pub(super) struct Says(pub(super) Option<String>);
impl crate::archive::Presence for Says {
    fn present(&self, _url: String) -> futures_util::future::BoxFuture<'static, Result<bool, String>> {
        Box::pin(std::future::ready(Ok(true)))
    }

    fn text(&self, _url: String) -> futures_util::future::BoxFuture<'static, Result<Option<String>, String>> {
        Box::pin(std::future::ready(Ok(self.0.clone())))
    }
}

fn app(machines: &Arc<Machined>, program: &str, repositories: &str) -> (App, Arc<mek_runs::MemStore>) {
    let (mut app, store) = main_app(machines);
    for at in [sha(3), sha(9)] {
        app.github.file_at(&at, crate::pipeline::FILE, program);
    }
    app.github.lock_at(&sha(3), &lockfile("three"));
    app.github.file_at(&sha(3), "desktop/Cargo.lock", "version = 4\n");
    app.worker.presence = Some(Arc::new(Says(None)));
    app.worker.crate_cache = crate::crate_cache::parse(repositories).expect("names");
    (app, store)
}

/// The jobs that have crates kept or restored, and how.
fn with_crates(machines: &Machined) -> Vec<(Spec, Cache)> {
    let specs = mek_core::clock::lock(&machines.specs).clone();
    specs.into_iter().filter_map(|(_, spec)| spec.fetch.cache.clone().filter(|c| c.crates).map(|cache| (spec, cache))).collect()
}

/// The object a signed URL names.
fn object(url: &str) -> &str {
    url.split('?').next().unwrap_or_default()
}

/// A pull request's jobs have no URL that writes, and read what main's run writes: one job of it for
/// each workspace, made clean. The other calls of main's run stay left out.
#[tokio::test]
async fn mains_run_writes_crates_and_a_pull_requests_reads_them() {
    let machines = passing();
    let (app, store) = app(&machines, PROGRAM, "Octo/Repo");
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    let main = with_crates(&machines);
    let jobs = main_jobs(&store).await;
    assert_eq!(mek_core::clock::lock(&machines.specs).len(), 2, "one machine for each workspace: {jobs:?}");
    assert_eq!(main.iter().map(|(spec, _)| spec.workspace.as_str()).collect::<Vec<_>>(), ["", "desktop"]);
    let written: Vec<String> = main
        .iter()
        .map(|(spec, cache)| {
            let shallow = spec.prepare.iter().position(|argv| argv.ends_with(&["shallow-fetch".to_owned()]));
            let fetch = spec.prepare.iter().position(|argv| argv.iter().any(|word| word.contains("cargo fetch")));
            assert!(shallow.is_some() && shallow < fetch, "clones without history first: {:?}", spec.prepare);
            assert!(cache.clean && cache.levels.is_empty(), "{cache:?}");
            object(&cache.put.as_ref().expect("main writes").manifest).to_owned()
        })
        .collect();
    assert!(written.iter().all(|o| o.contains("/fetch/octo/repo/main/crates-")) && written[0] != written[1], "{written:?}");

    app.deliver("opened");
    app.work().await;
    let pull = with_crates(&machines).split_off(main.len());
    assert_eq!(pull.len(), 3, "lint, test and the other workspace's check");
    for (spec, cache) in &pull {
        assert!(cache.put.is_none() && !cache.clean, "{}: {cache:?}", spec.function);
        assert!(!spec.prepare.iter().flatten().any(|word| word == "shallow-fetch"), "{}: {:?}", spec.function, spec.prepare);
        let reads: Vec<&str> = cache.levels.iter().map(|level| object(&level.manifest)).collect();
        assert_eq!(reads, [written[usize::from(!spec.workspace.is_empty())].as_str()], "{}", spec.function);
    }
}

/// Main's run starts a machine for the crates only when what is kept is of another `Cargo.lock`, or isn't there.
#[tokio::test]
async fn mains_run_keeps_crates_again_only_for_another_lockfile() {
    let of = |lock: &str| Some(manifest_of_lock(5, &lock_digest(lock.as_bytes()), "5a"));
    let no_sha256 = of(&lockfile("three")).map(|text| text.replace(" 5a", ""));
    for (kept, machines_started) in
        [(of(&lockfile("three")), 0), (of(&lockfile("two")), 1), (no_sha256, 1), (Some(manifest(&[5])), 1), (None, 1)]
    {
        let machines = passing();
        let (mut app, _) = app(&machines, "await lint(); await test();", "octo/repo");
        app.worker.presence = Some(Arc::new(Says(kept.clone())));
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        assert_eq!(mek_core::clock::lock(&machines.specs).len(), machines_started, "{kept:?}");
        // The next push, with the store as it was: the save failed, and isn't tried again for the same lockfile.
        app.github.move_branch("trunk", &sha(0x31));
        app.github.file_at(&sha(0x31), crate::pipeline::FILE, "await lint(); await test();");
        app.github.lock_at(&sha(0x31), &lockfile("three"));
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        assert_eq!(mek_core::clock::lock(&machines.specs).len(), machines_started, "{kept:?}: the push after");
    }
}

/// A merge group's job reads main's crates and has no URL that writes.
#[tokio::test]
async fn a_merge_group_reads_mains_crates_and_writes_none() {
    let machines = passing();
    let (app, _) = app(&machines, "await shellTest();", "octo/repo");
    // The group runs the base's pipeline: it asks for what the pull request's run has no answer to.
    app.github.file_at(&sha(3), crate::pipeline::FILE, "await lint();");
    app.github.main_line(&[sha(3), sha(0x30)]);
    app.github.lock_at(&sha(0x30), &lockfile("three"));
    app.github.same_tree(&sha(9), &sha(0x30));
    app.deliver("opened");
    app.work().await;
    app.deliver_group_of(5);
    app.work().await;
    let group = with_crates(&machines);
    assert_eq!(group.len(), 1, "the group's lint");
    assert!(group[0].1.put.is_none() && !group[0].1.clean, "{:?}", group[0].1);
    assert!(object(&group[0].1.levels[0].manifest).contains("/fetch/octo/repo/main/crates-"));
}

/// A check that `together` would run beside others gets a machine of its own when main keeps its crates: theirs saves none.
#[tokio::test]
async fn a_check_of_together_that_keeps_crates_has_its_own_machine() {
    let machines = passing();
    let (app, _) = app(
        &machines,
        "await together({ checks: [{ function: \"format\" }, { function: \"features\", runs: [{ function: \"lint\" }, { function: \"test\" }] }] });",
        "octo/repo",
    );
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    let specs = mek_core::clock::lock(&machines.specs).clone();
    assert_eq!(specs.len(), 1);
    assert!(specs[0].1.parts.is_empty() && with_crates(&machines).len() == 1, "{:?}", specs[0].1);
}

/// Off for a repository `MEK_CRATE_CACHE` doesn't name: main's run starts nothing and no job has a cache.
#[tokio::test]
async fn a_repository_that_isnt_named_keeps_no_crates() {
    for repositories in ["", "octo/other"] {
        let machines = passing();
        let (app, _) = app(&machines, PROGRAM, repositories);
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        assert_eq!(mek_core::clock::lock(&machines.specs).len(), 0, "{repositories:?}");
        app.deliver("opened");
        app.work().await;
        assert!(with_crates(&machines).is_empty(), "{repositories:?}");
    }
}
