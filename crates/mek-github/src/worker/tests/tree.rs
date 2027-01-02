//! The tree that a run's machines compare their files with, from the webhook to the machine's spec.

use super::{App, Machined, main_app, passing};
use crate::fake::{Trouble, sha};
use std::sync::Arc;

const PROGRAM: &str =
    "await lint(); await format(); await together({ checks: [[\"textLint\", {}], [\"shellLint\", {}]] }); await test({ on: \"mac\" });";

fn app() -> (App, Arc<Machined>) {
    let machines = passing();
    let (mut app, _) = main_app(&machines);
    app.worker.places.insert("mac", machines.clone());
    app.github.file_at(&sha(9), crate::pipeline::FILE, PROGRAM);
    (app, machines)
}

/// The tree that each machine of the pull request's run was told, and whether it uses git.
async fn told(app: &App, machines: &Machined) -> Vec<(Option<String>, bool)> {
    app.deliver("opened");
    app.work().await;
    let specs: Vec<_> = mek_core::clock::lock(&machines.specs).iter().map(|(_, spec)| (spec.tree.clone(), spec.git)).collect();
    assert!(specs.len() >= 3, "{}", app.summary("mek"));
    specs
}

#[tokio::test]
async fn each_machine_is_told_the_merges_tree() {
    let (app, machines) = app();
    let told = told(&app, &machines).await;
    assert!(told.iter().all(|(tree, git)| tree.as_deref() == Some(sha(9).as_str()) && !git), "{told:?}");
}

#[tokio::test]
async fn a_tree_without_an_id_is_named_by_git_on_the_machine() {
    let (app, machines) = app();
    app.github.trouble(Trouble::Broken("/repos/octo/repo/git/commits/"));
    let told = told(&app, &machines).await;
    assert!(told.iter().all(|(tree, git)| tree.is_none() && *git), "{told:?}");
}
