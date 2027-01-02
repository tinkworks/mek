//! What `repoRules()` holds: no run that waits for its turn holds a tree, and one call reads so much from GitHub's API.

use super::*;
use crate::trees::Trees;
use crate::turns::{PATIENCE, RULES};

const RULES_FILE: &str = "[[forbid]]\nid = \"no\"\nwhy = \"w\"\nfiles = [\"Cargo.lock\", \"big/**\"]\npattern = \"forbidden_call\"\n";

/// Pull requests 5 and on, each with a merge of its own that has over a thousand files, in the mirror.
fn with_trees(scratch: &mek_testkit::Scratch, pulls: std::ops::Range<u8>) -> App {
    let source = scratch.join("remote");
    std::fs::create_dir(&source).expect("dir");
    let input = scratch.join("input");
    let git = |given: &str, args: &[&str]| {
        std::fs::write(&input, given).expect("write");
        #[expect(clippy::disallowed_methods, reason = "a real repository for the mirror to fetch")]
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(&source).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args);
        command.stdin(std::fs::File::open(&input).expect("open"));
        let output = command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().expect("git");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    git("", &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(source.join("Cargo.lock"), lockfile("three")).expect("write");
    std::fs::write(source.join("repo-rules.toml"), RULES_FILE).expect("write");
    git("", &["add", "."]);
    git("", &["commit", "--quiet", "-m", "base"]);
    let base = git("", &["rev-parse", "HEAD"]);
    let lock = format!("100644 blob {}", git("", &["rev-parse", "HEAD:Cargo.lock"]));
    let rules = format!("100644 blob {}", git("", &["rev-parse", "HEAD:repo-rules.toml"]));
    // Folders of ten entries each, one in the other, so that the test makes few objects.
    let mut files = lock.clone();
    for _ in 0..3 {
        let folder: String = (0..10).map(|n| format!("{files}\t{n}\n")).collect();
        files = format!("040000 tree {}", git(&folder, &["mktree"]));
    }
    let mut app = app();
    for n in pulls {
        let tree = git(&format!("{lock}\tCargo.lock\n{files}\tfiles\n{lock}\tof-{n}\n{rules}\trepo-rules.toml\n"), &["mktree"]);
        let merge = git("", &["commit-tree", &tree, "-p", &base, "-m", "merge"]);
        git("", &["update-ref", &format!("refs/heads/topic-{n}"), &merge]);
        app.github.pull(u64::from(n), &sha(n.saturating_add(100)), &base, &base);
        app.github.file_at(&merge, crate::pipeline::FILE, "await repoRules();");
        app.github.merge(u64::from(n), &merge);
    }
    let store = mek_git::Store::new(scratch.join("mirror"));
    let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
    store.fetch(&System, &name, source.to_str().expect("UTF-8"), None).expect("mirror");
    app.worker = app.worker.with_mirror(store);
    app
}

/// The limit is two trees here. Every run has listed its own and waits; then each has its turn and its answer.
#[tokio::test]
async fn runs_that_wait_for_their_turn_hold_no_tree() {
    const RUNS: u8 = 10;
    const MOST: usize = 160_000;
    let scratch = mek_testkit::Scratch::new("many-trees");
    let mut app = with_trees(&scratch, 5..5 + RUNS);
    let trees = Arc::new(Trees::of(MOST));
    app.worker.trees = trees.clone();
    for n in 5..5 + RUNS {
        app.deliver_for("opened", u64::from(n));
    }
    let turn = RULES.turn("another/one", true, PATIENCE).await.expect("free");
    let here = std::thread::current().id();
    let github = app.github.clone();
    let verdicts = move || {
        let checks = github.checks();
        let ended = checks.iter().filter(|check| check["name"] == "mek" && check["status"] == "completed");
        ended.map(|check| check["conclusion"].as_str().unwrap_or_default().to_owned()).collect::<Vec<_>>()
    };
    let ended = verdicts.clone();
    let listed = trees.clone();
    let stop = async move {
        until("every run to wait for its turn", move || RULES.waiting_on(here).len() == usize::from(RUNS)).await;
        assert!(listed.listings() >= usize::from(RUNS), "each run has a tree of its own");
        let (count, bytes) = listed.held();
        assert!(count <= 2 && bytes <= MOST, "{count} trees of {bytes} bytes are held");
        drop(turn);
        until("every run to end", move || ended().len() == usize::from(RUNS)).await;
    };
    app.worker.run(stop).await;
    assert_eq!(verdicts(), vec!["success"; usize::from(RUNS)], "{:?}", app.github.checks());
    let (count, bytes) = trees.held();
    assert!(count <= 2 && bytes <= MOST, "{count} trees of {bytes} bytes are held");
}

/// Without a mirror the files come from GitHub's API, and the text of one call has a limit: past it nothing is judged.
#[tokio::test]
async fn repo_rules_read_so_much_text_from_the_api() {
    let text = "fine\n".repeat((7 << 20) / 5);
    for (files, conclusion) in [(4, "success"), (5, "failure")] {
        let app = pipeline_app("await repoRules();", &lockfile("three"));
        app.github.file_at(&sha(9), "repo-rules.toml", RULES_FILE);
        for n in 0..files {
            app.github.file_at(&sha(9), &format!("big/{n}"), &text);
        }
        app.deliver("opened");
        app.work().await;
        let (_, ended, summary) = app.started("mek / repoRules");
        assert_eq!(ended, conclusion, "{summary}");
        assert_eq!(summary.contains("the files are over 32 MiB"), conclusion == "failure", "{summary}");
        let jobs = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        let outcome = job_of(&jobs, "repoRules").answer.as_ref().map(|answer| answer.outcome);
        let expected = if conclusion == "success" { mek_runs::Outcome::Passed } else { mek_runs::Outcome::NoAnswer };
        assert_eq!(outcome, Some(expected), "that mek read too little says nothing of the files");
    }
}
