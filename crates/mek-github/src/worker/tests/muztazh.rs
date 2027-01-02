//! Which jobs get their crates through muztazh (`mek_machines::muztazh`), from the webhook to the spec.

use super::{Machined, main_app, passing};
use crate::fake::sha;
use mek_machines::job::Spec;
use mek_machines::muztazh::{Crates, URL};
use std::sync::Arc;

/// Two that fetch the root's crates, one that fetches none, one that looks at the lockfile alone, and one that fetches another
/// workspace's too.
const PROGRAM: &str = "await Promise.all([format(), lint(), test(), check({ locked: true }), \
    clippy({ sets: [{ name: \"a\" }, { name: \"b\", workspace: \"desktop\" }] })]);";

async fn specs(repositories: &str, fork: bool) -> Vec<Spec> {
    let machines: Arc<Machined> = passing();
    let (mut app, _) = main_app(&machines);
    app.github.file_at(&sha(9), crate::pipeline::FILE, PROGRAM);
    app.github.file_at(&sha(3), crate::pipeline::FILE, PROGRAM);
    app.worker.crate_cache = crate::crate_cache::parse("octo/repo").expect("names");
    app.worker.muztazh = crate::crate_cache::parse(repositories).expect("names");
    if fork {
        app.github.fork(5);
    }
    app.deliver("opened");
    app.work().await;
    let posted = mek_core::clock::lock(&machines.specs);
    posted.iter().map(|(_, spec)| spec.clone()).collect()
}

#[tokio::test]
async fn the_jobs_of_a_named_repository_get_their_crates_through_muztazh() {
    let specs_on = specs("Octo/Repo", false).await;
    let through: Vec<&str> = specs_on.iter().filter(|s| s.fetch.muztazh.is_some()).map(|s| s.function.as_str()).collect();
    assert_eq!(through, ["lint", "test"], "of {:?}", specs_on.iter().map(|s| &s.function).collect::<Vec<_>>());
    let off = specs("octo/other", false).await;
    assert!(off.iter().all(|s| s.fetch.muztazh.is_none()) && off.len() == specs_on.len());
    let of = |specs: &[Spec]| specs.iter().find(|s| s.function == "lint").expect("lint").clone();
    let (on, off) = (of(&specs_on), of(&off));
    assert_eq!(on.fetch.muztazh, Some(Crates::at(URL, "octo/repo")));
    let key = |spec: &Spec| spec.fetch.cache.as_ref().expect("crates").key.clone();
    assert_ne!(key(&on), key(&off), "crates kept from crates.io are of no use to a job that goes through muztazh");
    assert_eq!(on.prepare, off.prepare);
}

#[tokio::test]
async fn a_forks_change_gets_none() {
    let specs = specs("octo/repo", true).await;
    assert!(specs.iter().all(|s| s.fetch.muztazh.is_none()), "{specs:?}");
}

/// Cargo names its directories by the index, so main's run keeps a copy for each source that jobs fetch from, by the same
/// source: with the first call alone as the writer, the jobs that go through muztazh would find none.
#[tokio::test]
async fn mains_run_keeps_what_the_jobs_fetch_by_the_same_source() {
    const PROGRAM: &str = "await clippy({ sets: [{ name: \"a\" }, { name: \"b\", workspace: \"desktop\" }] }); await lint(); await test();";
    let machines = passing();
    let (mut app, _) = main_app(&machines);
    for at in [sha(3), sha(9)] {
        app.github.file_at(&at, crate::pipeline::FILE, PROGRAM);
    }
    app.github.lock_at(&sha(3), &super::lockfile("three"));
    app.worker.presence = Some(Arc::new(super::crate_cache::Says(None)));
    app.worker.crate_cache = crate::crate_cache::parse("octo/repo").expect("names");
    app.worker.muztazh = app.worker.crate_cache.clone();
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    let main = mek_core::clock::lock(&machines.specs).len();
    app.deliver("opened");
    app.work().await;
    let specs: Vec<Spec> = mek_core::clock::lock(&machines.specs).iter().map(|(_, spec)| spec.clone()).collect();
    let (written, read) = specs.split_at(main);
    let of = |spec: &Spec| (spec.fetch.muztazh.is_some(), spec.fetch.cache.as_ref().expect("crates").key.clone());
    let kept: std::collections::BTreeSet<(bool, String)> = written.iter().map(of).collect();
    assert_eq!((written.len(), kept.len()), (2, 2), "{written:?}");
    assert!(written.iter().all(|s| s.fetch.cache.as_ref().is_some_and(|c| c.put.is_some())));
    assert!(read.len() == 3 && read.iter().all(|spec| kept.contains(&of(spec))), "{read:?}");
}
