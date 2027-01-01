//! A red group of the merge queue: pull requests 6, 7, 8 and 9 as `sha(0x31)` to `sha(0x34)` on main at `sha(3)`, each
//! squashed to one commit. `repoRules` passes on a commit where `a.toml` and `b.toml` have one version.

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
    for ((n, own), pair) in [(6u8, 0x46), (7, 0x47), (8, 0x48), (9, 0x49)].into_iter().zip(line.windows(2)) {
        let file = format!("{n}.rs");
        app.github.pull(n.into(), &sha(own), &sha(3), &sha(1));
        app.github.changed_between(&sha(3), &sha(own), &[&file, "docs/also.md"]);
        app.github.changed_between(&pair[0], &pair[1], &[&file]);
        app.github.message(&pair[1], &format!("Change {n} (#{n})\n\nThe body (#99)"));
    }
    app
}

impl App {
    async fn judge_group(&self) {
        self.deliver_group(&sha(0x34), &sha(3), "refs/heads/trunk");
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
    for (broke, judged) in [(1usize, vec![0, 1, 2]), (2, vec![1, 2]), (3, vec![2, 3]), (4, vec![2, 3])] {
        let app = red_group(PROGRAM, std::array::from_fn(|point| point < broke));
        app.judge_group().await;
        let number = broke + 5;
        let group = (sha(0x34), "failure".to_owned());
        let (verdicts, summary) = app.checks_named("mek");
        assert_eq!(verdicts, [group.clone(), group.clone()], "red at once, then with the name");
        assert!(summary.starts_with(&format!("**#{number} broke this group:** `repoRules`")), "{summary}");
        assert!(summary.contains("Pull requests in this group:") && summary.contains("## Jobs"), "{summary}");
        assert_eq!(app.checks_named("mek / rules").0, [group], "{number}: no part's job has a check");

        let (named, text) = app.checks_named(NAMED);
        assert_eq!(named, [(sha(0x46 + u8::try_from(broke).expect("small") - 1), "neutral".to_owned())]);
        assert!(text.contains(&sha(0x34)) && text.contains("`repoRules`"), "{text}");
        assert_eq!(app.points_judged().await, judged, "{number}");

        let posted = app.github.checks().len();
        app.judge_group().await;
        assert_eq!(app.github.checks().len(), posted, "a replayed delivery says nothing");
    }
}

/// Main red by itself is no pull request's doing.
#[tokio::test]
async fn nobody_is_named_when_the_base_is_red_too() {
    let app = red_group(PROGRAM, [false; 5]);
    app.judge_group().await;
    let (verdicts, summary) = app.checks_named("mek");
    assert_eq!(verdicts.len(), 2);
    assert!(summary.starts_with("No pull request of this group is named: `repoRules` fails without them too"), "{summary}");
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

    let app = red_group("await Promise.all([shellTest(), repoRules()]);", [true, true, false, false, false]);
    app.judge_group().await;
    assert!(app.checks_named("mek").1.starts_with("**#7 broke this group:** `repoRules`"), "{}", app.checks_named("mek").1);
}

/// A part whose job had no answer ends that job's split, and the next job that failed is asked.
#[tokio::test]
async fn the_next_failed_job_is_asked_when_the_first_names_nobody() {
    let app = red_group("await Promise.all([repoRules(), lockRules()]);", [false; 5]);
    for at in [0x33, 0x34] {
        app.github.lock_at(&sha(at), &lockfile("two"));
    }
    app.judge_group().await;
    let (_, summary) = app.checks_named("mek");
    assert!(summary.starts_with("**#8 broke this group:** `lockRules`"), "{summary}");
}

/// The commit's message is a hint: a pull request that it can't be names the commit alone, and gets no check.
#[tokio::test]
async fn a_pull_request_the_commit_cant_be_is_not_named() {
    type Change = fn(&App);
    let cases: [(&str, Change); 6] = [
        ("no number", |app| app.github.message(&sha(0x32), "Change 7")),
        ("no such pull request", |app| app.github.message(&sha(0x32), "Change 7 (#77)")),
        ("another's number", |app| app.github.message(&sha(0x32), "Change 7 (#6)")),
        ("closed", |app| app.github.close(7)),
        ("a merge of an older commit", |app| app.github.parents_of(&sha(0x32), &[sha(0x31), sha(0x50)])),
        ("no permission to read it", |app| app.github.trouble(Trouble::Forbidden("/repos/octo/repo/pulls/7"))),
    ];
    for (name, change) in cases {
        let app = red_group(PROGRAM, [true, true, false, false, false]);
        change(&app);
        app.judge_group().await;
        let (_, summary) = app.checks_named("mek");
        assert!(summary.starts_with(&format!("**{} broke this group:**", sha(0x32))), "{name}: {summary}");
        assert!(app.checks_named(NAMED).0.is_empty(), "{name}");
    }
}

/// A queue that merges rather than squashes: the commit's second parent is the pull request's newest commit.
#[tokio::test]
async fn a_merge_of_the_pull_requests_newest_commit_names_it() {
    let app = red_group(PROGRAM, [true, true, false, false, false]);
    app.github.message(&sha(0x32), "Merge pull request #7 from octo/seven");
    app.github.parents_of(&sha(0x32), &[sha(0x31), sha(0x47)]);
    app.judge_group().await;
    assert!(app.checks_named("mek").1.starts_with("**#7 broke this group:**"), "{}", app.checks_named("mek").1);
    assert_eq!(app.checks_named(NAMED).0, [(sha(0x47), "neutral".to_owned())]);
}

/// GitHub failing in the middle leaves the group red, as it was, with nobody named; failing once is tried again.
#[tokio::test]
async fn a_split_that_fails_leaves_the_verdict() {
    let app = red_group(PROGRAM, [true, true, false, false, false]);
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
