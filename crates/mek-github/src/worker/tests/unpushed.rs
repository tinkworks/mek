//! Work that isn't pushed (#45): from the daemon's files to the push that takes their answers, on the fake GitHub and a
//! real mirror.

use super::{App, NeverCounted, app, job_of, jobs_of, lockfile, sha};
use crate::pipeline::{FILE, VERDICT};
use crate::unpushed::{Blobs, Unpushed};
use mek_core::cache::BoxFut;
use mek_runs::{Listed, MemStore, NewRun, Opened, Outcome, Scope, Store};
use mek_testkit::Scratch;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const PIPELINE: &str = "const all = [repoRules(), lockRules(), test(), actions({ workflow: 'ci.yml' })]; await Promise.all(all);";
const RULES: &str = "[[forbid]]\nid = \"calls\"\nwhy = \"no\"\nfiles = [\"**/*.rs\"]\npattern = 'forbidden_call'\n";

/// Contents by a name that stands for their hash.
struct Contents(BTreeMap<String, Vec<u8>>);

impl Blobs for Contents {
    fn blob<'a>(&'a self, sha256: &'a str) -> BoxFut<'a, Result<Option<Vec<u8>>, String>> {
        Box::pin(std::future::ready(Ok(self.0.get(sha256).cloned())))
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    #[expect(clippy::disallowed_methods, reason = "a real repository for the mirror to fetch")]
    let mut command = std::process::Command::new("git");
    command.arg("-C").arg(dir).args(args);
    command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
    for who in ["AUTHOR", "COMMITTER"] {
        command.env(format!("GIT_{who}_NAME"), "t").env(format!("GIT_{who}_EMAIL"), "t@example.com");
    }
    let output = command.output().expect("git");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A repository whose default branch has the pipeline, its mirror, and an App that reads from it.
struct World {
    app: App,
    runs: Arc<MemStore>,
    machines: Arc<NeverCounted>,
    source: PathBuf,
    mirror: mek_git::Store,
    base: String,
    _scratch: Scratch,
}

impl World {
    fn new(tag: &str) -> World {
        let scratch = Scratch::new(tag);
        let source = scratch.join("remote");
        std::fs::create_dir_all(source.join("src")).expect("dir");
        std::fs::create_dir_all(source.join("mek")).expect("dir");
        git(&source, &["init", "--quiet", "--initial-branch=trunk"]);
        let files =
            [(FILE, PIPELINE), ("repo-rules.toml", RULES), ("Cargo.lock", &lockfile("three")), ("src/lib.rs", "fn a() {}\n"), ("b", "1\n")];
        for (path, text) in files {
            std::fs::write(source.join(path), text).expect("write");
        }
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "base"]);
        let base = git(&source, &["rev-parse", "HEAD"]);
        let (runs, machines) = (Arc::new(MemStore::default()), Arc::new(NeverCounted::default()));
        let mirror = mek_git::Store::new(scratch.join("mirror"));
        let mut app = app();
        app.worker = app.worker.with_runs(runs.clone()).with_mirror(mirror.clone()).with_machines(machines.clone());
        app.github.move_branch("trunk", &base);
        let world = World { app, runs, machines, source, mirror, base, _scratch: scratch };
        world.fetch();
        world
    }

    fn fetch(&self) {
        let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
        self.mirror.fetch(&mek_core::clock::System, &name, self.source.to_str().expect("UTF-8"), None).expect("mirror");
    }

    /// What the daemon sends of worktree `w1`, on `topic`.
    fn change(&self, files: &[(&str, Option<&str>)]) -> Unpushed {
        let blobs = files.iter().filter_map(|(path, text)| Some(((*path).to_owned(), text.as_ref()?.as_bytes().to_vec())));
        Unpushed {
            repository: crate::fake::REPOSITORY.to_owned(),
            base: self.base.clone(),
            branch: "topic".to_owned(),
            worktree: "w1".to_owned(),
            files: files.iter().map(|(path, text)| ((*path).to_owned(), text.map(|_| ("100644", (*path).to_owned())))).collect(),
            blobs: Arc::new(Contents(blobs.collect())),
        }
    }

    async fn send(&self, change: Unpushed) {
        assert!(self.app.receiver.check_unpushed(change));
        self.app.work().await;
    }

    async fn listed(&self) -> Vec<Listed> {
        self.runs.recent(None).await.expect("runs")
    }
}

/// The issue's "done when", for what needs no machine: the push takes each answer, though main moved on meanwhile. Before
/// it nothing is posted, no machine starts, and GitHub is never asked about the unpushed commits.
#[tokio::test]
async fn the_push_takes_the_answers_of_the_same_files() {
    let world = World::new("unpushed-push");
    let (app, edited) = (&world.app, "fn a() { b(); }\n");
    // Main has a commit that the work isn't on.
    std::fs::write(world.source.join("b"), "2\n").expect("write");
    git(&world.source, &["commit", "--quiet", "-am", "main moves"]);
    let main = git(&world.source, &["rev-parse", "HEAD"]);
    app.github.move_branch("trunk", &main);
    world.fetch();

    world.send(world.change(&[("src/lib.rs", Some(edited))])).await;
    let listed = world.listed().await;
    let [Listed { run, jobs, .. }] = listed.as_slice() else { panic!("one run: {listed:?}") };
    assert!(matches!(run.about.scope, Scope::Unpushed(_)) && run.about.head.is_none(), "{run:?}");
    assert_eq!(run.outcome, Some(Outcome::Passed), "{:?}", run.summary);
    let outcome = |function: &str| {
        let (job, _) = jobs.iter().find(|(job, _)| job.function == function).expect("the job");
        (job.id, job.answer.as_ref().expect("an answer").outcome)
    };
    assert_eq!((outcome("test").1, outcome("actions").1), (Outcome::Skipped, Outcome::Skipped));
    let made = [outcome("repoRules"), outcome("lockRules")];
    assert!(made.iter().all(|(_, outcome)| *outcome == Outcome::Passed), "{jobs:?}");
    assert!(app.github.checks().is_empty() && app.github.dispatches().is_empty(), "nothing is posted or started");
    assert_eq!(world.machines.0.load(Ordering::SeqCst), 0, "no machine");
    let files = run.about.files.as_str().to_owned();
    assert!(!app.github.reads().iter().any(|read| read.contains(&files)), "{:?}", app.github.reads());
    assert!(!world.mirror.has(&mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name"), &[&files]).expect("has"));

    // The push: GitHub's own merge of the same files, with other ids.
    git(&world.source, &["checkout", "--quiet", "-b", "topic", &world.base]);
    std::fs::write(world.source.join("src/lib.rs"), edited).expect("write");
    git(&world.source, &["commit", "--quiet", "-am", "the work"]);
    let head = git(&world.source, &["rev-parse", "HEAD"]);
    git(&world.source, &["checkout", "--quiet", "-b", "merged", &main]);
    git(&world.source, &["merge", "--quiet", "--no-ff", "-m", "merge", "topic"]);
    let merge = git(&world.source, &["rev-parse", "HEAD"]);
    world.fetch();
    app.github.pull(5, &head, &main, &world.base);
    app.github.file_at(&merge, FILE, "await repoRules(); await lockRules();");
    app.github.merge(5, &merge);
    app.deliver("opened");
    app.work().await;
    assert!(app.named().last().is_some_and(|last| last.starts_with("mek success")), "{:?}", app.named());
    let jobs = jobs_of(app, 5, &merge, &head).await;
    for (function, (id, _)) in ["repoRules", "lockRules"].into_iter().zip(made) {
        assert_eq!(job_of(&jobs, function).answer_from, Some(id), "{function} is the unpushed run's");
    }
    assert!(app.github.checks().iter().any(|check| check["name"] == VERDICT));
}

/// The same files again are the same run, other files are another one, and a worktree's newest files take the place of
/// those that still wait.
#[tokio::test]
async fn a_worktrees_newest_files_are_checked_once() {
    let world = World::new("unpushed-newest");
    for text in ["fn old() {}\n", "fn new() { forbidden_call(); }\n"] {
        assert!(world.app.receiver.check_unpushed(world.change(&[("src/lib.rs", Some(text))])));
    }
    world.app.work().await;
    let listed = world.listed().await;
    assert_eq!(listed.len(), 1, "the older files were replaced");
    assert_eq!(listed[0].run.outcome, Some(Outcome::Failed), "the newest files break a rule");
    world.send(world.change(&[("src/lib.rs", Some("fn new() { forbidden_call(); }\n"))])).await;
    assert_eq!(world.listed().await.len(), 1, "the same files");
    world.send(world.change(&[("src/lib.rs", None)])).await;
    assert_eq!(world.listed().await.len(), 2);
}

/// Many paths may name one stored content. Each counts toward the limit on a change's size, and nothing more is read
/// once it is reached; a few such paths are judged as any.
#[tokio::test]
async fn a_repeated_content_counts_for_each_file() {
    /// One content of 4 MiB, whatever is asked, and how often it was.
    #[derive(Default)]
    struct Same(AtomicUsize);
    impl Blobs for Same {
        fn blob<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<Vec<u8>>, String>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(Some(vec![b'x'; 4 << 20]))))
        }
    }
    let world = World::new("unpushed-repeated");
    // 32 MiB: eight fit, and the ninth is the one that doesn't.
    for (files, read, runs) in [(1_000, 9, 0), (9, 9, 0), (8, 8, 1)] {
        let blobs = Arc::new(Same::default());
        let files = (0..files).map(|n| (format!("big/{n}"), Some(("100644", "ab".repeat(32))))).collect();
        world.send(Unpushed { files, blobs: blobs.clone(), ..world.change(&[]) }).await;
        assert_eq!((blobs.0.load(Ordering::SeqCst), world.listed().await.len()), (read, runs));
    }
}

/// What can't be merged or read makes no run, and its push is judged as any.
#[tokio::test]
async fn what_cannot_be_judged_makes_no_run() {
    let world = World::new("unpushed-cannot");
    // No pipeline, a content that is gone, and a repository that isn't mek's.
    world.send(world.change(&[(FILE, None)])).await;
    world.send(Unpushed { blobs: Arc::new(Contents(BTreeMap::new())), ..world.change(&[("b", Some("3\n"))]) }).await;
    assert!(!world.app.receiver.check_unpushed(Unpushed { repository: "o/other".to_owned(), ..world.change(&[("b", None)]) }));
    // A conflict with main.
    std::fs::write(world.source.join("b"), "2\n").expect("write");
    git(&world.source, &["commit", "--quiet", "-am", "main moves"]);
    world.app.github.move_branch("trunk", &git(&world.source, &["rev-parse", "HEAD"]));
    world.fetch();
    world.send(world.change(&[("b", Some("3\n"))])).await;
    assert_eq!(world.listed().await, []);
}

/// A run that a deploy cut off is ended by the next start, which has none of its files.
#[tokio::test]
async fn a_run_left_open_is_ended_at_the_next_start() {
    let world = World::new("unpushed-resume");
    let boot = world.runs.boot().await.expect("boot");
    let about = NewRun {
        repository: mek_runs::Repository { id: crate::fake::REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
        scope: Scope::Unpushed(1),
        files: mek_runs::Commit::new(&sha(9)).expect("a commit"),
        head: None,
        round: 1,
    };
    assert!(matches!(world.runs.open(boot, &about).await.expect("open"), Opened::New(_)));
    world.app.worker.resume().await;
    assert_eq!(world.listed().await[0].run.outcome, Some(Outcome::Cancelled));
}

/// Nothing that names an unpushed commit leaves mek, whoever asks, and nothing is written.
#[tokio::test]
async fn github_is_never_asked_about_unpushed_commits() {
    let app = app();
    let read_only = &app.worker.unpushed;
    let repository = crate::fake::repository();
    let id = read_only.github.installation_of(&repository).await.expect("the installation");
    let api = read_only.github.installation(id, &repository).await.expect("a token");
    let (one, two) = (crate::api::Sha::of(&mek_runs::Commit::new(&sha(1)).expect("a commit")), sha(2));
    let hidden = read_only.hide([one.as_str(), &two]);
    let before = app.github.requests();
    assert!(api.lockfile(&one).await.is_err(), "not \"no such file\"");
    assert!(api.tree_entries(&one).await.is_err());
    assert!(api.comment(1, "text").await.is_err(), "a write");
    assert_eq!(app.github.requests(), before, "none reached GitHub");
    drop(hidden);
    assert!(api.lockfile(&one).await.is_ok());
}

/// `mek check` names each neutral job's inputs on a developer's machine as the pull request's own run does (#430): else no
/// answer of its would be taken. The `shellLint` here reads fewer files than `format` does.
#[tokio::test]
async fn a_developers_machine_names_the_inputs_the_push_has() {
    const NEUTRAL: &str = "const plans = await plan({ nothing: ['mek/**', '.yamllint', '*.toml'], check: { rust: { paths: ['**/*.rs'] }, go: { paths: ['**/*.go'] } } });\n\
        await Promise.all([repoRules(), format({ when: plans.rust, report: 'fmt' }), goFormat({ when: plans.go }), format(),\n\
        together({ checks: [{ function: 'shellLint' }, { function: 'textLint', tools: ['typos'], advisory: true }] })]);";
    let mut world = World::new("unpushed-check");
    let machines = super::passing();
    world.app.worker = world.app.worker.with_machines(machines);
    let app = &world.app;
    git(&world.source, &["checkout", "--quiet", "-b", "topic"]);
    for (path, text) in [
        (FILE, NEUTRAL),
        ("src/lib.rs", "fn a() { b(); }\n"),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.101.0\"\n"),
        (".yamllint", "extends: default\n"),
    ] {
        std::fs::write(world.source.join(path), text).expect("write");
    }
    git(&world.source, &["add", "."]);
    git(&world.source, &["commit", "--quiet", "-m", "the work"]);
    let head = git(&world.source, &["rev-parse", "HEAD"]);
    git(&world.source, &["checkout", "--quiet", "-b", "merged", &world.base]);
    git(&world.source, &["merge", "--quiet", "--no-ff", "-m", "merge", "topic"]);
    let merge = git(&world.source, &["rev-parse", "HEAD"]);
    world.fetch();

    let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
    let planned = crate::local::plan(world.mirror.clone(), name, &world.base, &merge, None).await.expect("planned").expect("a pipeline");
    assert_eq!(planned.broken, None);
    assert_eq!(planned.elsewhere.iter().collect::<Vec<_>>(), ["repoRules"]);
    assert_eq!(planned.not_needed.iter().collect::<Vec<_>>(), ["goFormat"]);

    app.github.pull(5, &head, &world.base, &world.base);
    app.github.file_at(&merge, FILE, NEUTRAL);
    app.github.merge(5, &merge);
    app.deliver("opened");
    app.work().await;
    let jobs = jobs_of(app, 5, &merge, &head).await;
    for function in ["format", "shellLint", "textLint"] {
        let here = planned.jobs.iter().find(|job| job.function == function).expect("planned");
        assert_eq!(here.refused, None, "{function}");
        assert_eq!(job_of(&jobs, function).inputs.map(|inputs| inputs.digest()), Some(here.inputs), "{function}");
    }
    let needs = |function: &str| planned.jobs.iter().find(|job| job.function == function).expect("planned").needs.clone();
    assert_eq!(needs("format"), [crate::local::Need::Rust("1.101.0".to_owned())]);
    let tools: Vec<_> = needs("shellLint").into_iter().map(|need| matches!(need, crate::local::Need::Tool { .. })).collect();
    assert_eq!(tools, [true; 3], "shellcheck, shfmt and yamllint, and nothing for workflows that aren't there");
}

/// What a pipeline does wrong is said, and what it called before is still planned.
#[tokio::test]
async fn a_pipeline_that_stops_is_planned_up_to_there() {
    let world = World::new("unpushed-check-stops");
    let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
    for (program, why, jobs) in [
        ("await textLint(); await format({ nothing: 1 });", "there is no option `nothing`", 1),
        ("await textLint(); undefinedThing();", "ReferenceError", 1),
        // `when` from a plan with `reach`, whose crates are every one here.
        ("const p = await plan({ reach: true, check: { a: { paths: ['x'] } } }); await textLint({ when: p.reach.everything });", "", 1),
        ("await test();", "", 0),
    ] {
        std::fs::write(world.source.join(FILE), program).expect("write");
        git(&world.source, &["commit", "--quiet", "-am", "a pipeline"]);
        world.fetch();
        let head = git(&world.source, &["rev-parse", "HEAD"]);
        let planned =
            crate::local::plan(world.mirror.clone(), name.clone(), &world.base, &head, None).await.expect("planned").expect("a pipeline");
        assert_eq!(planned.jobs.len(), jobs, "{program}: {planned:?}");
        assert!(planned.broken.as_deref().unwrap_or_default().contains(why), "{program}: {planned:?}");
        assert_eq!(planned.broken.is_none(), why.is_empty(), "{program}: {planned:?}");
    }
}
