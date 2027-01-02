//! A merge with more files than mek lists: every function that needs the listing says so, once.

use super::{app, job_of, lockfile, sha};
use mek_runs::Outcome;

#[tokio::test]
async fn a_tree_longer_than_mek_lists_fails_every_function_that_needs_it() {
    let scratch = mek_testkit::Scratch::new("long-tree");
    let source = scratch.join("remote");
    std::fs::create_dir(&source).expect("dir");
    let git = |args: &[&str]| {
        #[expect(clippy::disallowed_methods, reason = "a real repository for the mirror to fetch")]
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(&source).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args);
        let output = command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().expect("git");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    git(&["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(source.join("Cargo.lock"), lockfile("three")).expect("write");
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&["checkout", "--quiet", "-b", "topic"]);
    // Folders of ten entries each, one in the other, so that the test makes few objects.
    let mut entry = format!("100644,{}", git(&["rev-parse", "HEAD:Cargo.lock"]));
    for level in 0..7 {
        git(&["read-tree", "--empty"]);
        for n in 0..10 {
            if level == 0 {
                git(&["update-index", "--add", "--cacheinfo", &format!("{entry},{n}")]);
            } else {
                git(&["read-tree", &format!("--prefix={n}/"), &entry]);
            }
            if level > 3 && n == 1 {
                break;
            }
        }
        entry = git(&["write-tree"]);
    }
    let merge = git(&["commit-tree", &entry, "-p", &base, "-m", "merge"]);
    git(&["update-ref", "refs/heads/topic", &merge]);

    let store = mek_git::Store::new(scratch.join("mirror"));
    let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
    store.fetch(&mek_core::clock::System, &name, source.to_str().expect("UTF-8"), None).expect("mirror");
    let mut app = app();
    app.github.pull(5, &sha(2), &base, &base);
    let program = "await Promise.all([nagz(), plan({ check: { a: { paths: ['**'] } } })]);";
    app.github.file_at(&merge, crate::pipeline::FILE, program);
    app.github.merge(5, &merge);
    app.worker = app.worker.with_mirror(store);
    app.deliver("opened");
    app.work().await;

    let why = "couldn't check: the tree has more than 100000 files";
    let run = app.runs().await.pop().expect("a run");
    for function in ["nagz", "plan"] {
        let job = job_of(&run, function);
        assert_eq!(job.answer.as_ref().map(|answer| answer.outcome), Some(Outcome::Failed), "{function}");
        assert_eq!(job.attempt, 1, "{function}: another attempt finds the same");
        assert!(job.answer.as_ref().is_some_and(|answer| answer.summary.contains(why)), "{function}: {:?}", job.answer);
    }
    assert!(app.named().iter().any(|check| check == "mek failure"), "{:?}", app.named());
    let reads = app.github.reads();
    assert!(!reads.iter().any(|read| read.contains("tree") || read.contains("compare")), "the API isn't asked instead: {reads:?}");
}
