//! What `shellLint` reuses: its narrowed inputs, and main's own answer for every pull request that leaves them as main
//! has them. From the webhook to the machines that start, on the fake GitHub.

use super::{App, Machined, lockfile, main_app, main_jobs, passing};
use crate::fake::sha;
use mek_machines::job::Ending;
use mek_runs::MemStore;
use std::sync::Arc;

const LINT: &str = "await shellLint();";

/// Files that every commit of these tests has.
const FILES: &[(&str, &str)] =
    &[(".yamllint", "extends: default\n"), ("README.md", "text"), ("scripts/a.sh", "echo a\n"), ("src/lib.rs", "one")];

/// Main at `sha(3)`, pull request 5's merge `sha(9)` and 6's `sha(0x69)`, all with [`FILES`] and `program`.
fn app_with(machines: &Arc<Machined>, program: &str) -> (App, Arc<MemStore>) {
    let (app, store) = main_app(machines);
    app.github.pull(6, &sha(4), &sha(3), &sha(1));
    app.github.merge(6, &sha(0x69));
    for at in [sha(3), sha(9), sha(0x69)] {
        app.github.lock_at(&at, &lockfile("three"));
        app.github.file_at(&at, ".bazelversion", "9.3.3\n");
        app.github.file_at(&at, "MODULE.bazel", "module(name = \"x\")\n");
        app.github.file_at(&at, crate::pipeline::FILE, program);
        for (path, text) in FILES {
            app.github.file_at(&at, path, text);
        }
    }
    (app, store)
}

/// How many machines started for `shellLint` when main was pushed, then pull request 5 opened with `changes`.
async fn started(changes: &[(&str, &str)]) -> (usize, usize) {
    let machines = passing();
    let (app, _) = app_with(&machines, LINT);
    for (path, text) in changes {
        app.github.file_at(&sha(9), path, text);
    }
    let count = || mek_core::clock::lock(&machines.specs).len();
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    let main = count();
    app.deliver("opened");
    app.work().await;
    assert!(app.named().iter().any(|n| n.starts_with("mek success")), "{:?}", app.named());
    (main, count().saturating_sub(main))
}

#[tokio::test]
async fn a_pull_request_takes_mains_answer_when_no_input_changed() {
    for changes in [&[][..], &[("src/lib.rs", "two")], &[("src/new.rs", "new"), ("README.md", "other"), ("docs/deep/x.json", "{}")]] {
        assert_eq!(started(changes).await, (1, 0), "{changes:?}");
    }
}

#[tokio::test]
async fn any_input_that_changed_runs_it_again() {
    for change in [
        ("scripts/a.sh", "echo b\n"),
        ("scripts/new", "#!/bin/sh\n"),
        (".editorconfig", "root = true\n"),
        (".gitignore", "x\n"),
        (".shellcheckrc", "external-sources=true\n"),
        ("scripts/.shellcheckrc", "disable=SC1091\n"),
        (".github/workflows/ci.yml", "on: push\n"),
        (".github/actionlint.yaml", "{}\n"),
        (".github/zizmor.yml", "{}\n"),
        (".github/actions/x/action.yml", "name: x\n"),
        (".github/actions/x/index.js", "x\n"),
        (".yamllint", "extends: relaxed\n"),
        ("docs/values.yaml", "a: 1\n"),
        ("notes.txt", "sourced or a list of files to ignore\n"),
    ] {
        assert_eq!(started(&[change]).await, (1, 1), "{change:?}");
    }
}

/// yamllint's configuration can send it to any file: then every file is an input.
#[tokio::test]
async fn a_configuration_that_widens_makes_every_file_an_input() {
    let machines = passing();
    let (app, _) = app_with(&machines, LINT);
    for at in [sha(3), sha(9), sha(0x69)] {
        app.github.file_at(&at, ".yamllint", "yaml-files: ['*.md', '*.yml']\n");
    }
    app.github.file_at(&sha(9), "README.md", "other");
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    app.deliver("opened");
    app.work().await;
    assert_eq!(mek_core::clock::lock(&machines.specs).len(), 2, "README.md is one of them");
    app.deliver_for("opened", 6);
    app.work().await;
    assert_eq!(mek_core::clock::lock(&machines.specs).len(), 2, "the same tree as main's");
}

/// The trust rule is what it was: a pull request's machine answers for that pull request alone, and main's run doesn't
/// take its answer either.
#[tokio::test]
async fn a_pull_requests_own_answer_reaches_neither_another_nor_main() {
    let machines = passing();
    let (app, store) = app_with(&machines, LINT);
    for number in [5, 6] {
        app.deliver_for("opened", number);
        app.work().await;
    }
    assert_eq!(mek_core::clock::lock(&machines.specs).len(), 2, "the same inputs, a machine for each");
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    assert_eq!(mek_core::clock::lock(&machines.specs).len(), 3, "and main's own");
    assert_eq!(main_jobs(&store).await.last().map(String::as_str), Some("main shellLint passed"));
}

/// A failure is never an answer another run takes, main's included.
#[tokio::test]
async fn a_failure_on_main_is_not_reused() {
    let machines = Arc::new(Machined { ending: Some(Ending::Failed), specs: std::sync::Mutex::default() });
    let (app, _) = app_with(&machines, LINT);
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    assert_eq!(app.checks(), Vec::<String>::new(), "main's run judges nothing");
    app.deliver("opened");
    app.work().await;
    assert_eq!(mek_core::clock::lock(&machines.specs).len(), 2);
}

/// A runner's `mek job` may be of another version: a call there has every file as an input, and main's run gives it none.
#[tokio::test]
async fn a_call_on_a_runner_keeps_every_file() {
    let machines = passing();
    let (mut app, store) = app_with(&machines, "await shellLint({ on: \"mac\" });");
    app.worker = app.worker.with_machines_on("mac", machines.clone());
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    assert_eq!(main_jobs(&store).await, ["main shellLint skipped"]);
    app.deliver("opened");
    app.work().await;
    app.github.file_at(&sha(10), crate::pipeline::FILE, "await shellLint({ on: \"mac\" });");
    app.github.file_at(&sha(10), "src/lib.rs", "two");
    for (path, text) in FILES.iter().filter(|(path, _)| *path != "src/lib.rs") {
        app.github.file_at(&sha(10), path, text);
    }
    app.github.merge(5, &sha(10));
    app.deliver("synchronize");
    app.work().await;
    assert_eq!(mek_core::clock::lock(&machines.specs).len(), 2, "src/lib.rs is an input there");
}
