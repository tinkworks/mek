//! A red group of the merge queue: pull requests 6, 7, 8 and 9 as `sha(0x31)` to `sha(0x34)` on main at `sha(3)`, each
//! squashed to one commit; or merged, where a test says ([`merged`]). `repoRules` passes on a commit where `a.toml` and `b.toml` have one version.

use super::*;
use mek_runs::Listed;

const RULES: &str = "[[agree]]\nid = \"v\"\nwhy = \"same version\"\nat = [\n\
                     { file = \"a.toml\", pattern = '^v = \"(.+)\"' },\n\
                     { file = \"b.toml\", pattern = '^v = \"(.+)\"' },\n]\n";
const PROGRAM: &str = "await repoRules({ report: \"rules\" });";
/// The check on the named pull request.
const NAMED: &str = "mek: merge queue";

/// The group, where `repoRules` passes at each point as `passes` says: the base first, then the four.
fn red_group(program: &str, passes: [bool; 5]) -> App {
    let app = app();
    let line = [3, 0x31, 0x32, 0x33, 0x34].map(sha);
    app.github.main_line(&line);
    app.github.file_at(&line[0], crate::pipeline::FILE, program);
    for (at, passes) in line.iter().zip(passes) {
        app.github.lock_at(at, &lockfile("three"));
        app.github.file_at(at, "repo-rules.toml", RULES);
        app.github.file_at(at, "a.toml", "v = \"1\"\n");
        app.github.file_at(at, "b.toml", if passes { "v = \"1\"\n" } else { "v = \"2\"\n" });
    }
    app.github.changed_between(&line[0], &line[4], &["6.rs", "7.rs", "8.rs", "9.rs"]);
    for (n, own) in [(6, 0x46), (7, 0x47), (8, 0x48), (9, 0x49)] {
        app.github.pull(n, &sha(own), &sha(3), &sha(1));
    }
    app
}

/// The queue merges: the second parent of each of the group's commits is its pull request's newest commit.
fn merged(app: App) -> App {
    for (before, at, own) in [(3, 0x31, 0x46), (0x31, 0x32, 0x47), (0x32, 0x33, 0x48), (0x33, 0x34, 0x49)] {
        app.github.parents_of(&sha(at), &[sha(before), sha(own)]);
    }
    app
}

/// Every read of `path` at commit `at` fails from now on.
fn unreadable(app: &App, path: &str, at: u8) {
    app.github.trouble(Trouble::Broken(format!("/repos/octo/repo/contents/{path}?ref={}", sha(at)).leak()));
}

impl App {
    fn deliver_four(&self) {
        let body = group_delivery_of(&sha(0x34), &sha(3), 9);
        let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
        assert_eq!(self.receiver.receive(&signature, Some(b"merge_group"), &body), Answer::Queued);
    }

    async fn judge_group(&self) {
        self.deliver_four();
        self.work().await;
    }

    /// The checks of this name as commit and conclusion, and the last one's summary.
    fn checks_named(&self, name: &str) -> (Vec<(String, String)>, String) {
        let checks: Vec<_> = self.github.checks().into_iter().filter(|c| c["name"] == name).collect();
        let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_owned();
        let last = checks.last().map_or_else(String::new, |c| text(&c["output"]["summary"]));
        (checks.iter().map(|c| (text(&c["head_sha"]), text(&c["conclusion"]))).collect(), last)
    }

    /// Which points of the group have a run, the whole group's own included.
    async fn points_judged(&self) -> Vec<usize> {
        let boot = self.worker.runs.boot().await.expect("boot");
        let mut judged = Vec::new();
        for (point, at) in [3, 0x31, 0x32, 0x33].into_iter().enumerate() {
            let about = NewRun {
                repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
                scope: Scope::Group(0),
                files: commit(&sha(at)),
                head: None,
                // The group's run is the store's first.
                round: 2,
            };
            match self.worker.runs.open(boot, &about).await.expect("open") {
                Opened::Known(_) => judged.push(point),
                Opened::New(held) | Opened::Mine(held) => {
                    self.worker.runs.end(held, mek_runs::Ending::Cancelled, "").await.expect("end");
                }
            }
        }
        judged
    }
}

/// Whoever broke it, the group's verdict and the pull request say so, and nothing is posted on the group's parts.
#[tokio::test]
async fn a_red_group_names_the_pull_request_that_broke_it() {
    for (broke, number, own, judged) in
        [(1usize, 6, 0x46, vec![0, 1, 2]), (2, 7, 0x47, vec![1, 2]), (3, 8, 0x48, vec![2, 3]), (4, 9, 0x49, vec![2, 3])]
    {
        let app = merged(red_group(PROGRAM, std::array::from_fn(|point| point < broke)));
        app.judge_group().await;
        let group = (sha(0x34), "failure".to_owned());
        let (verdicts, summary) = app.checks_named("mek");
        assert_eq!(verdicts, [group.clone(), group.clone()], "red at once, then with the name");
        assert!(summary.starts_with(&format!("**#{number} broke this group:** `repoRules`")), "{summary}");
        assert!(summary.contains("Pull requests in this group:") && summary.contains("## Jobs"), "{summary}");
        assert_eq!(app.checks_named("mek / rules").0, [group], "{number}: no part's job has a check");

        let (named, text) = app.checks_named(NAMED);
        assert_eq!(named, [(sha(own), "neutral".to_owned())]);
        assert!(text.contains(&sha(0x34)) && text.contains("`repoRules`"), "{text}");
        assert_eq!(app.points_judged().await, judged, "{number}");

        let posted = app.github.checks().len();
        app.judge_group().await;
        assert_eq!(app.github.checks().len(), posted, "a replayed delivery says nothing");
    }
}

/// Of a squash GitHub says whose it is only for the group's own commit, in the delivery: another is named alone.
#[tokio::test]
async fn a_squash_has_a_name_only_as_the_groups_own_commit() {
    let app = red_group(PROGRAM, [true, true, true, true, false]);
    app.judge_group().await;
    assert!(app.checks_named("mek").1.starts_with("**#9 broke this group:**"), "{}", app.checks_named("mek").1);
    assert_eq!(app.checks_named(NAMED).0, [(sha(0x49), "neutral".to_owned())]);

    let app = red_group(PROGRAM, [true, true, false, false, false]);
    app.judge_group().await;
    assert!(app.checks_named("mek").1.starts_with(&format!("**{} broke this group:**", sha(0x32))), "{}", app.checks_named("mek").1);
    assert_eq!(app.checks_named(NAMED).0, []);
}

/// Regression (review of mek#673): GitHub failing on a file that the rules read counted as the code's failure, in the
/// group's own run and in a part's, and named whoever was next to it.
#[tokio::test]
async fn a_file_that_cant_be_read_names_nobody() {
    let app = merged(red_group(PROGRAM, [true; 5]));
    unreadable(&app, "b.toml", 0x34);
    app.judge_group().await;
    assert_eq!(app.checks_named("mek").0, [(sha(0x34), "failure".to_owned())], "no answer: red, and nothing to split");
    assert_eq!(app.points_judged().await, [0usize; 0]);

    // Pull request 9 broke it; the part before pull request 8 can't be read.
    let app = merged(red_group(PROGRAM, [true, true, true, true, false]));
    unreadable(&app, "b.toml", 0x32);
    app.judge_group().await;
    let (_, summary) = app.checks_named("mek");
    assert!(summary.starts_with("Nothing in this group is named: `repoRules` had no answer"), "{summary}");
    assert_eq!(app.checks_named(NAMED).0, []);
}

/// A failure that isn't there when the same files are judged again names nobody, whatever made it.
#[tokio::test]
async fn a_failure_that_doesnt_come_again_names_nobody() {
    let app = merged(red_group(PROGRAM, [true, true, true, true, false]));
    app.deliver_four();
    let job = app.worker.queue.take(false).expect("the group");
    let Kind::Group(group) = &job.kind else { panic!("a group") };
    // The group is judged, and not split yet.
    let stages = Stages::picked("group", None, &*app.clock);
    app.worker.try_group(&job, group, &stages).await.expect("judged");
    assert_eq!(app.checks_named("mek").0.len(), 1);
    app.github.file_at(&sha(0x34), "b.toml", "v = \"1\"\n");
    Box::pin(app.worker.split_group(&job, group)).await;
    let (_, summary) = app.checks_named("mek");
    assert!(summary.starts_with("Nothing in this group is named: `repoRules` failed, and didn't when"), "{summary}");
    assert_eq!(app.checks_named(NAMED).0, []);
}

/// Past its time a split judges no further part, and says so.
#[tokio::test]
async fn a_split_stops_when_its_time_is_over() {
    let app = merged(red_group(PROGRAM, [true, true, false, false, false]));
    app.deliver_four();
    let job = app.worker.queue.take(false).expect("the group");
    unreadable(&app, "repo-rules.toml", 0x32);
    app.worker.look_all(&job).await;
    app.github.unbreak();
    let Kind::Group(group) = &job.kind else { panic!("a group") };
    let stages = Stages::picked("split", None, &*app.clock);
    let now = crate::time::unix_ms(&*app.clock);
    let said = app.worker.try_split(&job, group, now, &stages).await.expect("an answer");
    assert_eq!(said.as_deref(), Some("Nothing in this group is named: looking for what broke `repoRules` took too long."));
}

/// Main red by itself is no pull request's doing.
#[tokio::test]
async fn nobody_is_named_when_the_base_is_red_too() {
    let app = red_group(PROGRAM, [false; 5]);
    app.judge_group().await;
    let (verdicts, summary) = app.checks_named("mek");
    assert_eq!(verdicts.len(), 2);
    assert!(summary.starts_with("Nothing in this group is named: `repoRules` fails without it too"), "{summary}");
    assert_eq!(app.checks_named(NAMED).0, []);
}

/// A group of several gets no machine, so a machine's job has no answer: that says nothing of anyone's code, and a job
/// that did fail beside it still names.
#[tokio::test]
async fn a_job_without_an_answer_names_nobody() {
    let app = red_group("await shellTest();", [true; 5]);
    app.judge_group().await;
    assert_eq!(app.checks_named("mek").0.len(), 1, "red, and nothing to split");
    assert_eq!(app.points_judged().await, [0usize; 0]);

    let app = merged(red_group("await Promise.all([shellTest(), repoRules()]);", [true, true, false, false, false]));
    app.judge_group().await;
    assert!(app.checks_named("mek").1.starts_with("**#7 broke this group:** `repoRules`"), "{}", app.checks_named("mek").1);
}

/// A part whose job had no answer ends that job's split, and the next job that failed is asked.
#[tokio::test]
async fn the_next_failed_job_is_asked_when_the_first_names_nobody() {
    let app = merged(red_group("await Promise.all([repoRules(), lockRules()]);", [false; 5]));
    for at in [0x33, 0x34] {
        app.github.lock_at(&sha(at), &lockfile("two"));
    }
    app.judge_group().await;
    let (_, summary) = app.checks_named("mek");
    assert!(summary.starts_with("**#8 broke this group:** `lockRules`"), "{summary}");
}

/// A merge that isn't of an open pull request's newest commit, or of one pull request's, names the commit alone.
#[tokio::test]
async fn a_merge_that_is_no_one_pull_requests_is_named_alone() {
    type Change = fn(&App);
    let cases: [(&str, Change); 4] = [
        ("closed", |app| app.github.close(7)),
        ("an older commit", |app| app.github.parents_of(&sha(0x32), &[sha(0x31), sha(0x50)])),
        ("two pull requests'", |app| app.github.pull(17, &sha(0x47), &sha(3), &sha(1))),
        ("no permission to read it", |app| app.github.trouble(Trouble::Forbidden("/repos/octo/repo/pulls/7"))),
    ];
    for (name, change) in cases {
        let app = merged(red_group(PROGRAM, [true, true, false, false, false]));
        change(&app);
        app.judge_group().await;
        let (_, summary) = app.checks_named("mek");
        assert!(summary.starts_with(&format!("**{} broke this group:**", sha(0x32))), "{name}: {summary}");
        assert_eq!(app.checks_named(NAMED).0, [], "{name}");
    }
}

/// GitHub failing in the middle leaves the group red, as it was, with nobody named; failing once is tried again.
#[tokio::test]
async fn a_split_that_fails_leaves_the_verdict() {
    let app = merged(red_group(PROGRAM, [true, true, false, false, false]));
    app.github.trouble(Trouble::Broken("/repos/octo/repo/pulls/7"));
    app.judge_group().await;
    assert_eq!(app.checks_named("mek").0, [(sha(0x34), "failure".to_owned())]);
    assert_eq!(app.checks_named(NAMED).0, []);
}

/// The parts' runs have no commit that gets their checks, so nothing shows them as a commit's own: a part can be main's.
#[tokio::test]
async fn a_parts_run_is_not_shown_on_its_commit() {
    let app = red_group(PROGRAM, [true, false, false, false, false]);
    app.judge_group().await;
    for at in [3, 0x31, 0x32] {
        let shown: Vec<Listed> = app.worker.runs.at_head(crate::fake::REPOSITORY, &commit(&sha(at))).await.expect("runs");
        assert!(shown.is_empty(), "{at:x}");
    }
}

/// GitHub fails for good on a file of a part, in the middle of that part's run: no run of the group or its parts is left
/// open.
#[tokio::test]
async fn a_split_that_fails_leaves_no_run_open() {
    let app = merged(red_group("await Promise.all([lockRules(), repoRules()]);", [true, true, false, false, false]));
    unreadable(&app, "Cargo.lock", 0x32);
    app.judge_group().await;
    let runs = app.worker.runs.recent(None).await.expect("runs");
    let parts: Vec<_> = runs.iter().filter(|l| l.run.about.head.is_none()).map(|l| l.run.outcome).collect();
    assert!(parts.contains(&Some(mek_runs::Outcome::Cancelled)), "a part's run was stopped: {parts:?}");
    assert!(runs.iter().all(|l| l.run.outcome.is_some()), "{runs:?}");
}
