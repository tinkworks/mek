//! A merge with more files than mek lists: every function that needs the listing says so, once.

use super::{app, git, job_of, jobs_of, lockfile, sha};
use mek_runs::Outcome;

#[tokio::test]
async fn a_tree_longer_than_mek_lists_fails_every_function_that_needs_it() {
    let scratch = mek_testkit::Scratch::new("long-tree");
    let source = scratch.join("remote");
    std::fs::create_dir(&source).expect("dir");
    let git = |given: &str, args: &[&str]| git(&source, given, args);
    git("", &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(source.join("Cargo.lock"), lockfile("three")).expect("write");
    let rules = "[[forbid]]\nid = \"no\"\nwhy = \"w\"\nfiles = [\"*.md\"]\npattern = \"x\"\n";
    std::fs::write(source.join("repo-rules.toml"), rules).expect("write");
    git("", &["add", "."]);
    git("", &["commit", "--quiet", "-m", "base"]);
    let base = git("", &["rev-parse", "HEAD"]);
    // Folders of ten entries each, one in the other, so that the test makes few objects.
    let mut entry = format!("100644 blob {}", git("", &["rev-parse", "HEAD:Cargo.lock"]));
    for _ in 0..6 {
        let folder: String = (0..10).map(|n| format!("{entry}\t{n}\n")).collect();
        entry = format!("040000 tree {}", git(&folder, &["mktree"]));
    }
    let rules = git("", &["rev-parse", "HEAD:repo-rules.toml"]);
    let tree = git(&format!("{entry}\tfiles\n100644 blob {rules}\trepo-rules.toml\n"), &["mktree"]);
    let merge = git("", &["commit-tree", &tree, "-p", &base, "-m", "merge"]);
    git("", &["update-ref", "refs/heads/topic", &merge]);

    let store = mek_git::Store::new(scratch.join("mirror"));
    let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
    store.fetch(&mek_core::clock::System, &name, source.to_str().expect("UTF-8"), None).expect("mirror");
    let mut app = app();
    app.github.pull(5, &sha(2), &base, &base);
    let program = "await Promise.all([nagz(), repoRules(), plan({ check: { a: { paths: ['**'] } } })]); await pgmigLint({ dir: '0' });";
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
    assert!(app.summary("mek").contains(&format!("pgmigLint: {why}")), "refused, with no job: {}", app.summary("mek"));
    let reads = app.github.reads();
    assert!(!reads.iter().any(|read| read.contains("tree") || read.contains("compare")), "the API isn't asked instead: {reads:?}");
}
