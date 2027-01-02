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
