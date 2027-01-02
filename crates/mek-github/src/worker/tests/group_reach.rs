//! A merge group runs the jobs of the crates it reaches, and no others (#422): `plan({ reach: true })` judges it by what
//! changed from the queue's base to the group's commit.

use super::{App, REACH_LOCK, Scripted, archiving_app};
use crate::fake::sha;
use std::sync::Arc;

/// One job for each crate that the change reaches. `shellTest`, because a group takes no earlier answer for it: what
/// starts for the group is what the group itself was judged to need.
const ONE_EACH: &str = "const p = await plan({ nothing: ['docs/**'], check: { rust: { paths: ['crates/**', 'apps/**'] } }, reach: true }); \
     await Promise.all(['api', 'cli', 'core', 'other'].map((name) => \
       shellTest({ paths: [`${name}.sh`], when: p.reach.crates.includes(name) })));";

/// Pull request 5, judged on `sha(9)`, and the queue's group `sha(0x30)` of it alone, made on main at `sha(3)`. Both
/// change `files`. Main's commit before, `sha(1)`, differs from the group in `crates/other` too, which main changed since.
async fn queued(files: &[&str]) -> (App, Arc<Scripted>) {
    let (app, machines) = archiving_app(ONE_EACH, false, |_| Some(mek_machines::job::Ending::Passed));
    let github = &app.github;
    github.file_at(&sha(3), crate::pipeline::FILE, ONE_EACH);
    // `api` uses `core`, `cli` uses `api`, and `other` uses none.
    for at in [sha(9), sha(0x30)] {
        github.lock_at(&at, REACH_LOCK);
        github.file_at(&at, "Cargo.toml", "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n");
        for (dir, name) in [("crates/api", "api"), ("apps/cli", "cli"), ("crates/core", "core"), ("crates/other", "other")] {
            github.file_at(&at, &format!("{dir}/Cargo.toml"), &format!("[package]\nname = \"{name}\"\n"));
        }
    }
    github.same_tree(&sha(9), &sha(0x30));
    github.main_line(&[sha(1), sha(3), sha(0x30)]);
    let pairs: Vec<(&str, Option<&str>)> = files.iter().map(|file| (*file, None)).collect();
    github.changed(5, &pairs);
    github.changed_between(&sha(3), &sha(0x30), files);
    let since_before: Vec<&str> = files.iter().copied().chain(["crates/other/src/lib.rs"]).collect();
    github.changed_between(&sha(1), &sha(0x30), &since_before);
    app.deliver("opened");
    app.work().await;
    (app, machines)
}

/// The crates whose job started a machine for the group that changes `files`, sorted.
async fn ran(files: &[&str]) -> Vec<&'static str> {
    let (app, machines) = queued(files).await;
    let started = app.machines_for_group_of(&machines, 5).await;
    assert!(app.named().contains(&format!("mek success on {}", sha(0x30))), "{:?}: {}", app.named(), app.group_summary());
    let crates: Vec<&str> = ["api", "cli", "core", "other"]
        .into_iter()
        .filter(|name| started.iter().any(|argv| argv.contains(&format!("{name}.sh"))))
        .collect();
    assert_eq!(started.len(), crates.len(), "one machine for each crate: {started:?}");
    crates
}

#[tokio::test]
async fn a_group_runs_only_the_crates_it_changes_and_those_that_use_them() {
    assert_eq!(ran(&["crates/core/src/lib.rs"]).await, ["api", "cli", "core"], "not `other`, which main changed before the group");
    assert_eq!(ran(&["apps/cli/src/main.rs"]).await, ["cli"], "nothing uses it");
    assert!(ran(&["docs/guide.md"]).await.is_empty(), "no crate");
}

/// A file that is in no crate could be read by any of them.
#[tokio::test]
async fn a_group_runs_every_crate_when_its_reach_cant_be_told() {
    assert_eq!(ran(&["apps/cli/src/main.rs", "scripts/build.sh"]).await, ["api", "cli", "core", "other"]);
}
