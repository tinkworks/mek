//! `a11yLint()`: from the webhook to the check, with the files from a real mirror.

use super::{App, app, lockfile, pipeline_app};

const PROGRAM: &str = "await a11yLint({ root: 'app' });";
/// The job's check: its name has the call's arguments.
const JOB: &str = r#"mek / a11yLint [{"root":"app"}]"#;
const UNNAMED: &str = "fn view() -> El {\n    col().child(row().on_press(save))\n}\n";

/// Pull request 5 adds `app/src/ui.rs`, a control without a name, and `other/ui.rs`, which is outside the root.
fn mirrored(scratch: &mek_testkit::Scratch) -> (App, String, String) {
    let source = scratch.join("remote");
    std::fs::create_dir(&source).expect("dir");
    let git = |args: &[&str]| {
        #[expect(clippy::disallowed_methods, reason = "a real repository for the mirror to fetch")]
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(&source).args(args);
        command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
        command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
        command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
        let output = command.output().expect("git");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    git(&["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(source.join("Cargo.lock"), lockfile("three")).expect("write");
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&["checkout", "--quiet", "-b", "topic"]);
    for path in ["app/src/ui.rs", "other/ui.rs"] {
        let path = source.join(path);
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("dir");
        std::fs::write(path, UNNAMED).expect("write");
    }
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", "merge"]);
    let merge = git(&["rev-parse", "HEAD"]);
    let store = mek_git::Store::new(scratch.join("mirror"));
    let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
    store.fetch(&mek_core::clock::System, &name, source.to_str().expect("UTF-8"), None).expect("mirror");

    let mut app = app();
    app.github.pull(5, &crate::fake::sha(2), &base, &base);
    app.github.file_at(&merge, crate::pipeline::FILE, PROGRAM);
    app.github.merge(5, &merge);
    app.worker = app.worker.with_mirror(store);
    (app, base, merge)
}

#[tokio::test]
async fn a_finding_under_the_root_fails_and_is_named() {
    let scratch = mek_testkit::Scratch::new("a11y-mirror");
    let (app, _, merge) = mirrored(&scratch);
    app.deliver("opened");
    app.work().await;
    assert_eq!(app.named(), [format!("{JOB} failure"), "mek failure".to_owned()]);
    let found = app.started(JOB).2;
    assert!(found.contains("app/src/ui.rs:2:17: unnamed-control") && !found.contains("other/"), "{found}");
    let reads = app.github.reads();
    let from_api: Vec<&String> =
        reads.iter().filter(|read| read.contains(merge.as_str()) && !read.starts_with(crate::pipeline::FILE)).collect();
    assert!(from_api.is_empty(), "nothing of the merge but the pipeline from the API: {from_api:?}");
}

#[tokio::test]
async fn without_a_mirror_the_job_is_neutral() {
    let app = pipeline_app(PROGRAM, &lockfile("three"));
    app.deliver("opened");
    app.work().await;
    assert_eq!(app.started(JOB).1, "neutral", "{:?}", app.named());
}

#[tokio::test]
async fn a_forks_files_are_not_judged() {
    let scratch = mek_testkit::Scratch::new("a11y-fork");
    let (app, base, _) = mirrored(&scratch);
    app.github.fork(5);
    // A fork runs the target's pipeline.
    app.github.file_at(&base, crate::pipeline::FILE, PROGRAM);
    app.deliver("opened");
    app.work().await;
    let (_, conclusion, said) = app.started(JOB);
    assert_eq!(conclusion, "neutral", "{said}");
    assert!(said.contains("fork") && !said.contains("unnamed-control"), "{said}");
}
