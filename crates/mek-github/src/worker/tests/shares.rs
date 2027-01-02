//! A partitioned `test()` whose shares are split by the times main's run recorded (#407): who records them, who reads
//! them, and that every share of a commit runs by one split.

use super::*;
use mek_machines::job::{Ending, Spec};

/// A store that has a split for every build that asks, and no archive yet.
struct Made(&'static str);

impl crate::archive::Presence for Made {
    fn present(&self, _url: String) -> futures_util::future::BoxFuture<'static, Result<bool, String>> {
        Box::pin(std::future::ready(Ok(false)))
    }

    fn text(&self, url: String) -> futures_util::future::BoxFuture<'static, Result<Option<String>, String>> {
        let made = url.contains(".split?").then(|| self.0.to_owned());
        Box::pin(std::future::ready(Ok(made)))
    }
}

/// The app of [`archiving_app`] on a store that has `made`, keeping what is decided in `firsts`.
fn splitting(
    made: &'static str,
    firsts: &Arc<mek_runs::MemFirsts>,
    ending: fn(&Spec) -> Option<Ending>,
    program: &str,
) -> (App, Arc<Scripted>) {
    let (mut app, machines) = archiving_app(program, true, ending);
    app.worker.presence = Some(Arc::new(Made(made)));
    app.worker.firsts = firsts.clone();
    (app, machines)
}

/// What each machine ran, as the option that picks its tests, without the build.
fn picked(machines: &Scripted) -> Vec<String> {
    let specs = mek_core::clock::lock(&machines.specs);
    let picks = |spec: &Spec| {
        assert_eq!(spec.argv.iter().filter(|a| *a == "-E" || *a == "--partition").count(), 1, "{:?}", spec.argv);
        spec.argv.iter().skip_while(|a| *a != "-E" && *a != "--partition").nth(1).expect("a share").clone()
    };
    let mut picked: Vec<String> = specs.iter().filter(|s| !is_build(s)).map(picks).collect();
    picked.sort();
    picked
}

const SPLIT: &str = r#"["test(=slow)","all() - (test(=slow))"]"#;

/// Every share runs by the split the build's machine made, and so does one of a later look at the commit, whatever that
/// one's build made: another split would lose a test.
#[tokio::test]
async fn every_share_of_a_commit_runs_by_the_split_that_was_first() {
    let firsts = Arc::new(mek_runs::MemFirsts::default());
    for made in [SPLIT, r#"["test(=other)","all() - (test(=other))"]"#, ""] {
        let (app, machines) = splitting(made, &firsts, |_| Some(Ending::Passed), TWO_SHARES);
        app.deliver("opened");
        app.work().await;
        assert_eq!(picked(&machines), ["all() - (test(=slow))", "test(=slow)"], "after {made}");
    }
    // The other way too: once by count, always by count.
    let firsts = Arc::new(mek_runs::MemFirsts::default());
    for made in ["not a split", SPLIT] {
        let (app, machines) = splitting(made, &firsts, |_| Some(Ending::Passed), TWO_SHARES);
        app.deliver("opened");
        app.work().await;
        assert_eq!(picked(&machines), ["count:1/2", "count:2/2"], "after {made}");
    }
}

/// A share that can't get the archive builds for itself and takes the tests it would have run from it.
#[tokio::test]
async fn a_share_that_builds_for_itself_runs_by_the_same_split() {
    let lost = |spec: &Spec| {
        let share = spec.argv.iter().any(|a| a == "--archive-file") && !is_build(spec);
        Some(if share { Ending::Broken } else { Ending::Passed })
    };
    let (app, machines) = splitting(SPLIT, &Arc::default(), lost, TWO_SHARES);
    app.deliver("opened");
    app.work().await;
    let (rest, slow) = ("all() - (test(=slow))", "test(=slow)");
    assert_eq!(picked(&machines), [rest, rest, slow, slow], "each from the archive, then for itself");
}

/// With no archive there is no split either, whatever lies in the store: both shares count, in each way they run.
#[tokio::test]
async fn a_build_that_handed_nothing_over_splits_nothing() {
    let (app, machines) =
        splitting(SPLIT, &Arc::default(), |s| Some(if is_build(s) { Ending::Broken } else { Ending::Passed }), TWO_SHARES);
    app.deliver("opened");
    app.work().await;
    assert_eq!(picked(&machines), ["count:1/2", "count:2/2"]);
}

/// A call that runs some of the tests counts, as the times of all of them don't say how to split it.
#[tokio::test]
async fn a_call_with_a_filter_or_ignored_tests_counts() {
    for option in ["filter: \"test(x)\"", "ignored: \"only\""] {
        let program = TWO_SHARES.replace("archive: true", &format!("archive: true, {option}"));
        let (app, machines) = splitting(SPLIT, &Arc::default(), |_| Some(Ending::Passed), &program);
        app.deliver("opened");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs);
        let counted = specs.iter().filter(|s| s.argv.iter().any(|a| a.starts_with("count:"))).count();
        assert_eq!(counted, 2, "{option}");
    }
}

/// Where the machines of `specs` put their tests' times, without the signatures.
fn recorded(specs: &[Spec]) -> Vec<String> {
    let urls = specs.iter().filter_map(|s| s.handoff.as_ref()?.record.clone());
    let mut names: Vec<String> = urls.map(|u| u.split('?').next().unwrap_or_default().to_owned()).collect();
    names.sort();
    names
}

/// Two calls that differ only in `packages` have other tests: each has times of its own, and one doesn't write over the
/// other's.
#[tokio::test]
async fn calls_of_other_packages_record_their_own_times() {
    let calls = ["", ", packages: [\"a\"]", ", packages: [\"b\"]"]
        .map(|packages| TWO_SHARES.replace("archive: true", &format!("archive: true{packages}")))
        .join("\n");
    let (app, machines) = splitting("", &Arc::default(), |_| Some(Ending::Passed), &calls);
    app.github.file_at(&sha(3), crate::pipeline::FILE, &calls);
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    let mut names = recorded(&mek_core::clock::lock(&machines.specs));
    assert_eq!(names.len(), 6, "{names:?}");
    names.dedup();
    assert_eq!(names.len(), 6, "{names:?}");
}

/// Main's own run records the times, once a week, on machines that no pull request's job left anything on. A pull request
/// reads main's and is given nothing to write them with.
#[tokio::test]
async fn only_mains_run_records_times_and_once_a_week() {
    let (app, machines) = splitting("", &Arc::default(), |_| Some(Ending::Passed), TWO_SHARES);
    app.github.file_at(&sha(3), crate::pipeline::FILE, TWO_SHARES);
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    let specs = std::mem::take(&mut *mek_core::clock::lock(&machines.specs));
    assert_eq!(specs.len(), 3, "a build and two shares");
    assert!(mek_core::clock::lock(&machines.pools).iter().all(Option::is_none), "no warm slot");
    let names = recorded(&specs);
    assert!(names.len() == 2 && names[0].contains("/times/octo/repo/main/"), "{names:?}");
    assert!(names[0].ends_with("/1") && names[1].ends_with("/2"), "{names:?}");
    assert_eq!(app.checks(), Vec::<String>::new(), "nothing is posted on main's commit");

    // The pull request's build gets what main's run put, and its shares put nothing.
    app.deliver("opened");
    app.work().await;
    let specs = std::mem::take(&mut *mek_core::clock::lock(&machines.specs));
    assert_eq!(specs.len(), 3);
    assert_eq!(recorded(&specs), Vec::<String>::new());
    let splitting = specs.iter().find_map(|s| s.handoff.as_ref()?.split.clone()).expect("the build's");
    let read: Vec<&str> = splitting.times[0].iter().map(|u| u.split('?').next().unwrap_or_default()).collect();
    assert_eq!(read, names);
    assert!(splitting.put.contains("/handoff/octo/repo/") && !splitting.put.contains("/times/"), "{}", splitting.put);

    // The next push of the week starts nothing.
    app.github.file_at(&sha(4), crate::pipeline::FILE, TWO_SHARES);
    app.github.lock_at(&sha(4), &lockfile("three"));
    app.github.move_branch("trunk", &sha(4));
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    assert_eq!(mek_core::clock::lock(&machines.specs).len(), 0);
}
