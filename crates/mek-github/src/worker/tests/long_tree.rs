//! A merge with more files than mek lists: every function that needs the listing says so, once.

use super::{app, job_of, jobs_of, lockfile, sha};
use mek_runs::Outcome;

#[tokio::test]
async fn a_tree_longer_than_mek_lists_fails_every_function_that_needs_it() {
    let scratch = mek_testkit::Scratch::new("long-tree");
    let source = scratch.join("remote");
    std::fs::create_dir(&source).expect("dir");
    let input = scratch.join("input");
    std::fs::write(&input, "").expect("write");
    let git = |args: &[&str]| {
        #[expect(clippy::disallowed_methods, reason = "a real repository for the mirror to fetch")]
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(&source).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args);
        command.stdin(std::fs::File::open(&input).expect("open"));
        let output = command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().expect("git");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    git(&["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(source.join("Cargo.lock"), lockfile("three")).expect("write");
    let rules = "[[forbid]]\nid = \"no\"\nwhy = \"w\"\nfiles = [\"*.md\"]\npattern = \"x\"\n";
    std::fs::write(source.join("repo-rules.toml"), rules).expect("write");
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    // Folders of ten entries each, one in the other, so that the test makes few objects.
    let mut entry = format!("100644 blob {}", git(&["rev-parse", "HEAD:Cargo.lock"]));
    for _ in 0..6 {
        std::fs::write(&input, (0..10).map(|n| format!("{entry}\t{n}\n")).collect::<String>()).expect("write");
        entry = format!("040000 tree {}", git(&["mktree"]));
    }
    let rules = git(&["rev-parse", "HEAD:repo-rules.toml"]);
    std::fs::write(&input, format!("{entry}\tfiles\n100644 blob {rules}\trepo-rules.toml\n")).expect("write");
    let tree = git(&["mktree"]);
    let merge = git(&["commit-tree", &tree, "-p", &base, "-m", "merge"]);
    git(&["update-ref", "refs/heads/topic", &merge]);

    let store = mek_git::Store::new(scratch.join("mirror"));
    let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
    store.fetch(&mek_core::clock::System, &name, source.to_str().expect("UTF-8"), None).expect("mirror");
    let mut app = app();
    app.github.pull(5, &sha(2), &base, &base);
    let program = "await Promise.all([nagz(), repoRules(), plan({ check: { a: { paths: ['**'] } } })]);";
    app.github.file_at(&merge, crate::pipeline::FILE, program);
    app.github.merge(5, &merge);
    app.worker = app.worker.with_mirror(store);
    app.deliver("opened");
    app.work().await;

    let why = "couldn't check: the tree has more than 100000 files";
    let jobs = jobs_of(&app, 5, &merge, &sha(2)).await;
    for function in ["nagz", "repoRules", "plan"] {
        let job = job_of(&jobs, function);
        assert_eq!(job.answer.as_ref().map(|answer| answer.outcome), Some(Outcome::Failed), "{function}");
        assert_eq!(job.attempt, 1, "{function}: another attempt finds the same");
        assert!(job.answer.as_ref().is_some_and(|answer| answer.summary.contains(why)), "{function}: {:?}", job.answer);
    }
    assert!(app.named().iter().any(|check| check == "mek failure"), "{:?}", app.named());
    let reads = app.github.reads();
    assert!(!reads.iter().any(|read| read.contains("tree") || read.contains("compare")), "the API isn't asked instead: {reads:?}");
}
