//! The next step of the bisect of a red run on main (#40), from main's Actions runs that mek recorded
//! (`mek_runs::main_runs`) and the state machine in `mek_runs::bisect`.
//!
//! The group is the merges after the newest run before the red one that passed, through the red run's
//! head, as GitHub's compare lists them on main's line of first parents. The job to rerun is the first
//! one GitHub lists as failed, other than `ci`, the job that only needs the others ([`AGGREGATE_JOB`]).
//! Until mek has machines (#49), a test is `ci.yml` started with `job`, `ref` and `test` inputs, which
//! needs a token that may write to Actions: the bisect asks for one of its own ([`PERMISSIONS`]), so the
//! App's other tokens don't change. Those runs are `workflow_dispatch` runs, never recorded as main's
//! (the webhook keeps `push` runs only).
//!
//! **It starts by itself and goes on by itself** ([`advance`]): when a run of main ends red, and each time
//! a test it started ends. In between mek keeps nothing and asks nothing. What a bisect has done so far is
//! read from GitHub's list of the runs the App's bot started: `ci.yml` names each one with its inputs
//! ([`title`]), which say the red run, the group's base, the job and the merge. So a restart or a deploy
//! loses nothing, and the group and the job are pinned at the first test: a run before the red one that
//! later goes green (a rerun) doesn't move the group. A run someone else started is never a result. A test
//! that ended with no verdict (cancelled, or no such job) is not started again, and the bisect stops there;
//! running it again on GitHub goes on with it.
//!
//! While main stays red each push makes another red run. Once a test was started for a base and a job,
//! another red run with the same two starts nothing.
//!
//! [`step`] is one step, for a caller that keeps its own [`Progress`]. A test is started only when the
//! caller doesn't list it as started already, so the same step asked twice starts nothing more; one lost
//! between the start and GitHub listing it is started again.
//!
//! **A repository opts in through its `ci.yml`**: it takes the inputs `bisect`, `job`, `ref` and `test`, and
//! has the `run-name` of this repository's. GitHub refuses inputs a workflow doesn't have, so elsewhere
//! nothing runs.
//!
//! The red run's failure is the head's result, never flaky here: mek keeps each run's latest attempt
//! (`mek_runs::main_runs`), and a job that failed and then passed on a retry leaves no failed job in it.
//! A caller that retests the head records that result like any other.

use crate::api::{ActionsRun, Error, Github, InstallationApi, Sha};
use crate::lock::{Conclusion, Verdict};
use crate::red_main::{self, Cause, RedMain, code, linked, name, result_text};
use crate::settings::Repository;
use mek_runs::bisect::{Bisect, Dispatch, RedJob, Step, Tested, WORKFLOW};
use mek_runs::{Commit, MainRuns, RunConclusion};
use serde_json::json;

/// What the bisect's token may do: list main's merges, read a run's jobs and start `ci.yml`.
pub(crate) const PERMISSIONS: &[(&str, &str)] = &[("actions", "write"), ("contents", "read")];

/// The job of `ci.yml` that only needs the others (`needs: [rust, lint, policy]`): it fails when they do, so
/// it is never the one bisected.
pub(crate) const AGGREGATE_JOB: &str = "ci";

/// The check on the red run's head that says which merge broke main. Not `mek / <job>`, whose "Re-run" runs a job.
pub(crate) const CHECK: &str = "mek: red main";

/// How the name of a run the bisect started begins (`run-name` in `ci.yml`).
const TITLE: &str = "mek bisect ";

/// What the caller keeps of one bisect between its steps.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// The group's base, as the first step's answer gave it; `None` before the first step.
    pub base: Option<Commit>,
    /// The job the tests so far reran; `None` for the first one of the red run that failed.
    pub job: Option<String>,
    /// How the failed job went at each merge tested so far.
    pub tested: Vec<(Commit, Tested)>,
    /// The merges whose test was started and has no result yet.
    pub started: Vec<Commit>,
}

/// What the bisect of a run of main came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bisected {
    /// The run isn't recorded, hasn't ended, or didn't fail: there is nothing to bisect.
    NotRed,
    /// No run before it passed, so no merge is known to be good.
    NoGreenBefore,
    /// The red run is on the last green run's head: no merge is between them, so the job is flaky.
    NoMerge,
    /// GitHub lists no job of the run that failed, other than `ci`, which only needs the others.
    NoFailedJob,
    /// The next step, and the group's `base` for [`Progress::base`]. `started` when this call started the
    /// step's test; a test the caller lists as started isn't started again.
    Step { base: Commit, step: Step, started: bool },
}

/// The next step of the bisect of main's run `run`, given the caller's [`Progress`]; a test to run that
/// isn't started yet is started.
pub(crate) async fn step(
    github: &Github,
    main_runs: &dyn MainRuns,
    installation: u64,
    repository: &Repository,
    run: u64,
    progress: &Progress,
) -> Result<Bisected, Error> {
    let refused = |why: String| Error::Runs(mek_runs::Error::Refused(why));
    if progress.base.is_none() && !(progress.tested.is_empty() && progress.started.is_empty()) {
        return Err(refused("a bisect's results without its group's base".to_owned()));
    }
    let api = github.installation_with(installation, repository, PERMISSIONS).await?;
    let repo = api.repository().await?;
    let red = main_runs.run(repo.id, run).await.map_err(Error::Runs)?;
    let Some(red) = red.filter(|red| matches!(red.conclusion, Some(RunConclusion::Failure | RunConclusion::TimedOut))) else {
        return Ok(Bisected::NotRed);
    };
    let base = match &progress.base {
        Some(base) => base.clone(),
        None => match main_runs.last_green(repo.id, run).await.map_err(Error::Runs)? {
            Some(green) => green,
            None => return Ok(Bisected::NoGreenBefore),
        },
    };
    let what = "listing main's merges";
    let merges = api.merges(&Sha::of(&base), &Sha::of(&red.head_sha)).await?;
    let merges: Vec<Commit> = merges.iter().map(Sha::commit).collect::<Option<_>>().ok_or(Error::Answer { what })?;
    let Some(mut bisect) = Bisect::new(merges, false) else { return Ok(Bisected::NoMerge) };
    let job = match &progress.job {
        Some(job) => Some(job.clone()),
        None => failed_job(&api, run).await?,
    };
    let Some(job) = job else { return Ok(Bisected::NoFailedJob) };
    for (at, result) in &progress.tested {
        bisect.record(at, *result).map_err(|e| refused(e.to_string()))?;
    }
    let step = bisect.step(&RedJob { branch: repo.default_branch, job, test: None });
    let mut started = false;
    if let Step::Dispatch(dispatch) = &step
        && !progress.started.contains(&dispatch.at)
    {
        api.dispatch(dispatch.workflow, &dispatch.branch, inputs(run, &base, dispatch)).await?;
        started = true;
    }
    Ok(Bisected::Step { base, step, started })
}

/// The first job of `run` that failed, other than the one that only needs the others.
async fn failed_job(api: &InstallationApi<'_>, run: u64) -> Result<Option<String>, Error> {
    Ok(api.failed_jobs(run).await?.into_iter().find(|job| job != AGGREGATE_JOB))
}

/// `ci.yml`'s inputs for one test of the bisect of the red run `red`, whose group starts after `base`: GitHub
/// takes them as text, and `test` only when it is known.
fn inputs(red: u64, base: &Commit, dispatch: &Dispatch) -> serde_json::Value {
    let bisect = format!("{red}/{}", base.as_str());
    let mut inputs = json!({"bisect": bisect, "job": dispatch.job, "ref": dispatch.at.as_str()});
    if let Some(test) = &dispatch.test {
        inputs["test"] = json!(test);
    }
    inputs
}

/// A test the bisect started, as GitHub lists its run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Test {
    run: u64,
    page: Option<String>,
    of: Title,
    /// `None` while it runs, and when it ended with no verdict on the merge.
    result: Option<Tested>,
}

/// What the name of a test's run says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Title {
    /// The red run that is bisected.
    pub(crate) red: u64,
    base: Commit,
    job: String,
    at: Commit,
}

/// The name `ci.yml`'s `run-name` gives a run the bisect started, read back:
/// `mek bisect <red run>/<base>: <job> at <merge>`. `None` for any other run's.
pub(crate) fn title(text: &str) -> Option<Title> {
    let (of, rest) = text.strip_prefix(TITLE)?.split_once(": ")?;
    let (red, base) = of.split_once('/')?;
    let (job, at) = rest.rsplit_once(" at ")?;
    if job.is_empty() {
        return None;
    }
    Some(Title { red: red.parse().ok()?, base: Commit::new(base)?, job: job.to_owned(), at: Commit::new(at)? })
}

/// `run` as a test of the bisect; `None` if it isn't one that `login`, the App's bot, started. The name alone
/// proves nothing: anyone who may write to the repository can start `ci.yml` with the same inputs.
fn test(run: ActionsRun, login: &str) -> Option<Test> {
    let of = title(&run.display_title)?;
    let ours = run.event == "workflow_dispatch" && run.actor.is_some_and(|actor| actor.login == login);
    let result = match run.conclusion.as_deref() {
        Some("success") => Some(Tested::Passed),
        Some("failure" | "timed_out") => Some(Tested::Failed),
        _ => None,
    };
    ours.then_some(Test { run: run.id, page: run.html_url, of, result })
}

/// What [`advance`] came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Advanced {
    /// The run that ended isn't a test the App started.
    NotOurs,
    /// A bisect from the same base and for the same job was started for an earlier red run.
    Already { base: Commit, job: String },
    /// As [`step`] answered, with the job and the tests so far.
    To { bisected: Bisected, job: Option<String>, tests: Vec<Test> },
}

/// Starts the bisect of main's red run `red`, or goes on with it after its test `ended`.
pub(crate) async fn advance(
    github: &Github,
    main_runs: &dyn MainRuns,
    installation: u64,
    repository: &Repository,
    red: u64,
    ended: Option<u64>,
) -> Result<Advanced, Error> {
    let api = github.installation_with(installation, repository, PERMISSIONS).await?;
    let login = github.bot_login().await?;
    let listed = api.dispatched_runs(WORKFLOW, &login).await?;
    let mut tests: Vec<Test> = listed.into_iter().filter_map(|run| test(run, &login)).collect();
    if let Some(ended) = ended {
        // Read by its number: the list may be older than the event, and without this result the same test would
        // be started again.
        let Some(now) = test(api.actions_run(ended).await?, &login).filter(|now| now.of.red == red) else {
            return Ok(Advanced::NotOurs);
        };
        tests.retain(|test| test.run != ended);
        tests.push(now);
    }
    // Oldest first: the first test pinned the group's base and the job.
    tests.sort_by_key(|test| test.run);
    let (base, job) = if let Some(first) = tests.iter().find(|test| test.of.red == red) {
        (first.of.base.clone(), first.of.job.clone())
    } else {
        let id = api.repository().await?.id;
        let nothing = |bisected| Ok(Advanced::To { bisected, job: None, tests: Vec::new() });
        let Some(base) = main_runs.last_green(id, red).await.map_err(Error::Runs)? else { return nothing(Bisected::NoGreenBefore) };
        let Some(job) = failed_job(&api, red).await? else { return nothing(Bisected::NoFailedJob) };
        if tests.iter().any(|test| test.of.base == base && test.of.job == job) {
            return Ok(Advanced::Already { base, job });
        }
        (base, job)
    };
    tests.retain(|test| test.of.red == red && test.of.base == base && test.of.job == job);
    let progress = Progress {
        base: Some(base),
        job: Some(job.clone()),
        tested: tests.iter().filter_map(|test| Some((test.of.at.clone(), test.result?))).collect(),
        started: tests.iter().map(|test| test.of.at.clone()).collect(),
    };
    let bisected = step(github, main_runs, installation, repository, red, &progress).await?;
    Ok(Advanced::To { bisected, job: Some(job), tests })
}

/// What an issue about the red run `red` says, as far as the bisect came; `None` while it has no answer, and for
/// results that disagree: a flaky job has no merge to fix.
pub(crate) fn evidence(red: u64, advanced: &Advanced) -> Option<RedMain> {
    match advanced {
        Advanced::Already { base, job } => {
            Some(RedMain { run: red, base: Some(base.clone()), job: Some(job.clone()), cause: Cause::Earlier, tested: Vec::new() })
        }
        Advanced::To { bisected: Bisected::NoGreenBefore, .. } => {
            Some(RedMain { run: red, base: None, job: None, cause: Cause::NoGreenBefore, tested: Vec::new() })
        }
        Advanced::To { bisected: Bisected::Step { base, step: Step::Found { merge, flaky, red_run_only }, .. }, job, tests } => {
            let tested =
                |test: &Test| Some(red_main::Step { at: test.of.at.clone(), result: test.result?, run: test.run, page: test.page.clone() });
            Some(RedMain {
                run: red,
                base: Some(base.clone()),
                job: job.clone(),
                cause: Cause::Merge { merge: merge.clone(), flaky: *flaky, red_run_only: *red_run_only },
                tested: tests.iter().filter_map(tested).collect(),
            })
        }
        _ => None,
    }
}

/// The check that says what the bisect of `red` found, with each test's run linked; its id names the run and the
/// answer. `None` while there is no answer.
pub(crate) fn report(red: u64, step: &Step, job: &str, tests: &[Test]) -> Option<(String, Verdict)> {
    let short = |at: &Commit| at.as_str().get(..12).unwrap_or(at.as_str()).to_owned();
    let (at, title, mut text) = match step {
        Step::Dispatch(_) => return None,
        Step::Found { merge, red_run_only, .. } => {
            let mut text = format!("The merge {} broke the job {}.\n", merge.as_str(), code(&name(job)));
            if *red_run_only {
                text.push_str(
                    "\nOnly the red run's own failure names it: it is the run's newest merge, and the job didn't run there again.\n",
                );
            }
            (merge, format!("{} broke main", short(merge)), text)
        }
        Step::Contradicted { at } => {
            let text = format!(
                "The job {} failed at {} and passed at a later merge, so it is flaky or depends on something else. No merge is named.\n",
                code(&name(job)),
                at.as_str()
            );
            (at, "The results disagree".to_owned(), text)
        }
    };
    if !tests.is_empty() {
        text.push_str("\n| Merge | The job | Run |\n| --- | --- | --- |\n");
        for test in tests {
            let result = test.result.map_or("no result", result_text);
            text.push_str(&format!("| {} | {result} | {} |\n", test.of.at.as_str(), linked(&test.run.to_string(), test.page.as_deref())));
        }
    }
    Some((format!("bisect {red} {title} {}", at.as_str()), Verdict::new(Conclusion::Neutral, title, text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeGithub, INSTALLATION, REPOSITORY_ID, repository, sha};
    use crate::{Worker, start};
    use mek_core::clock::{Fake, SharedClock};
    use mek_core::retry::Instant;
    use mek_runs::{MainRun, MemMainRuns, RunStatus};
    use std::sync::Arc;

    fn commit(n: u8) -> Commit {
        Commit::new(&sha(n)).expect("a commit")
    }

    fn main_run(run: u64, head: u8, conclusion: RunConclusion, attempt: i32) -> MainRun {
        MainRun {
            repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            run,
            head_sha: commit(head),
            status: RunStatus::Completed,
            conclusion: Some(conclusion),
            attempt,
        }
    }

    /// Run `red`'s jobs: the aggregate `ci` listed first, then more than a page of jobs that passed, then
    /// `rust`, which failed.
    fn red_jobs(github: &FakeGithub, red: u64) {
        let names: Vec<String> = (0..120).map(|i| format!("matrix ({i})")).collect();
        let mut jobs = vec![("ci", "failure"), ("policy", "success")];
        jobs.extend(names.iter().map(|name| (name.as_str(), "success")));
        jobs.push(("rust", "failure"));
        github.jobs(red, &jobs);
    }

    /// Main's line is `sha(1)` to `sha(line)`, with these completed runs, the last of them red.
    async fn main_with(line: u8, runs: &[(u64, u8, RunConclusion)]) -> (Arc<FakeGithub>, Worker<Instant>, Arc<MemMainRuns>) {
        let pem = mek_testkit::rsa_key();
        let clock: SharedClock = Arc::new(Fake::default());
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        github.main_line(&(1..=line).map(sha).collect::<Vec<_>>());
        let store = Arc::new(MemMainRuns::default());
        for &(run, head, conclusion) in runs {
            store.record(&main_run(run, head, conclusion, 1)).await.expect("record");
            red_jobs(&github, run);
        }
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (_, worker) = start(settings, github.clone(), clock, Instant::default());
        (github, worker.with_main_runs(store.clone()), store)
    }

    /// Main's line is `sha(1)` to `sha(4)`. Run 1 at `sha(1)` passed; run 2 at `sha(4)` failed in `rust`,
    /// so its group is the three merges `sha(2)`, `sha(3)` and `sha(4)`.
    async fn red_main() -> (Arc<FakeGithub>, Worker<Instant>) {
        let (github, worker, _) = main_with(4, &[(1, 1, RunConclusion::Success), (2, 4, RunConclusion::Failure)]).await;
        (github, worker)
    }

    fn dispatched(at: u8) -> serde_json::Value {
        dispatched_for(2, at)
    }

    fn dispatched_for(red: u64, at: u8) -> serde_json::Value {
        let bisect = format!("{red}/{}", sha(1));
        json!({"workflow": "ci.yml", "ref": "trunk", "inputs": {"bisect": bisect, "job": "rust", "ref": sha(at)}})
    }

    fn progress(base: Option<u8>, tested: &[(u8, Tested)], started: &[u8]) -> Progress {
        Progress {
            base: base.map(commit),
            job: None,
            tested: tested.iter().map(|(at, result)| (commit(*at), *result)).collect(),
            started: started.iter().copied().map(commit).collect(),
        }
    }

    fn dispatch_of(answer: Bisected) -> (Commit, Dispatch, bool) {
        let Bisected::Step { base, step: Step::Dispatch(dispatch), started } = answer else { panic!("a dispatch: {answer:?}") };
        (base, dispatch, started)
    }

    /// A red main with three merges in its group starts `ci.yml` at the middle one, then halves to the
    /// merge that broke it.
    #[tokio::test]
    async fn a_red_main_group_starts_ci_at_its_middle_merge_and_names_the_one_that_broke_it() {
        let (github, worker) = red_main().await;
        let step = |progress: Progress| {
            let worker = &worker;
            async move { worker.bisect(INSTALLATION, &repository(), 2, &progress).await.expect("a step") }
        };
        let (base, first, started) = dispatch_of(step(Progress::default()).await);
        assert_eq!(
            (base, first.at.clone(), first.job.as_str(), first.branch.as_str(), started),
            (commit(1), commit(3), "rust", "trunk", true)
        );
        assert_eq!(github.dispatches(), [dispatched(3)]);

        let (_, second, _) = dispatch_of(step(progress(Some(1), &[(3, Tested::Failed)], &[])).await);
        assert_eq!(second.at, commit(2));
        assert_eq!(github.dispatches(), [dispatched(3), dispatched(2)]);

        let found = step(progress(Some(1), &[(3, Tested::Failed), (2, Tested::Passed)], &[])).await;
        let named = Step::Found { merge: commit(3), flaky: false, red_run_only: false };
        assert_eq!(found, Bisected::Step { base: commit(1), step: named, started: false });
        assert_eq!(github.dispatches().len(), 2, "an answer starts nothing");
    }

    /// Regression (review of #40): the job bisected was the first failed one GitHub listed, which may be
    /// the aggregate `ci`, and only the first page of jobs was read.
    #[tokio::test]
    async fn the_job_bisected_is_not_the_aggregate_ci_and_may_be_on_a_later_page() {
        let (_, worker) = red_main().await;
        let (_, first, _) = dispatch_of(worker.bisect(INSTALLATION, &repository(), 2, &Progress::default()).await.expect("a step"));
        assert_eq!(first.job, "rust");
    }

    /// Regression (review of #40): asking for the same step twice started `ci.yml` twice.
    #[tokio::test]
    async fn a_test_already_started_is_not_started_again() {
        let (github, worker) = red_main().await;
        let (base, first, started) =
            dispatch_of(worker.bisect(INSTALLATION, &repository(), 2, &Progress::default()).await.expect("a step"));
        assert!(started);
        let again = Progress { base: Some(base), started: vec![first.at.clone()], ..Progress::default() };
        let (_, same, started) = dispatch_of(worker.bisect(INSTALLATION, &repository(), 2, &again).await.expect("a step"));
        assert_eq!((same.at, started), (first.at, false));
        assert_eq!(github.dispatches(), [dispatched(3)], "started once");
    }

    /// Regression (review of #40): the group's base was read again at each step, so an earlier red run
    /// rerun to green moved it, and the results already recorded fell outside the group.
    #[tokio::test]
    async fn a_bisect_keeps_its_base_when_an_earlier_run_goes_green() {
        let runs = [(1, 1, RunConclusion::Success), (2, 3, RunConclusion::Failure), (3, 5, RunConclusion::Failure)];
        let (github, worker, store) = main_with(5, &runs).await;
        let (base, first, _) = dispatch_of(worker.bisect(INSTALLATION, &repository(), 3, &Progress::default()).await.expect("a step"));
        assert_eq!((base.clone(), first.at.clone()), (commit(1), commit(3)), "the group is sha(2) to sha(5)");
        store.record(&main_run(2, 3, RunConclusion::Success, 2)).await.expect("record");
        assert_eq!(store.last_green(REPOSITORY_ID, 3).await, Ok(Some(commit(3))), "the last green run moved");
        let next = progress(Some(1), &[(3, Tested::Failed)], &[]);
        let (base, second, _) = dispatch_of(worker.bisect(INSTALLATION, &repository(), 3, &next).await.expect("a step"));
        assert_eq!((base, second.at), (commit(1), commit(2)));
        assert_eq!(github.dispatches().len(), 2);
    }

    #[tokio::test]
    async fn results_without_the_groups_base_are_refused() {
        let (github, worker) = red_main().await;
        let answer = worker.bisect(INSTALLATION, &repository(), 2, &progress(None, &[(3, Tested::Failed)], &[])).await;
        assert!(matches!(answer, Err(Error::Runs(mek_runs::Error::Refused(_)))), "{answer:?}");
        assert_eq!(github.dispatches(), Vec::<serde_json::Value>::new());
    }

    #[tokio::test]
    async fn only_a_red_run_after_a_green_one_is_bisected() {
        let (github, worker) = red_main().await;
        let none = Progress::default();
        assert_eq!(worker.bisect(INSTALLATION, &repository(), 1, &none).await.expect("an answer"), Bisected::NotRed, "it passed");
        assert_eq!(worker.bisect(INSTALLATION, &repository(), 9, &none).await.expect("an answer"), Bisected::NotRed, "no such run");
        assert_eq!(github.dispatches(), Vec::<serde_json::Value>::new());
    }

    #[tokio::test]
    async fn a_result_for_a_commit_outside_the_group_is_refused() {
        let (github, worker) = red_main().await;
        let outside = worker.bisect(INSTALLATION, &repository(), 2, &progress(Some(1), &[(1, Tested::Passed)], &[])).await;
        assert!(matches!(outside, Err(Error::Runs(mek_runs::Error::Refused(_)))), "{outside:?}");
        assert_eq!(github.dispatches(), Vec::<serde_json::Value>::new());
    }

    #[test]
    fn a_dispatch_names_the_job_the_merge_and_the_test_when_known() {
        let at = Commit::new(&"a".repeat(40)).expect("a commit");
        let mut dispatch = Dispatch { workflow: "ci.yml", branch: "main".to_owned(), job: "rust".to_owned(), at, test: None };
        let bisect = format!("7/{}", sha(1));
        assert_eq!(inputs(7, &commit(1), &dispatch), json!({"bisect": bisect, "job": "rust", "ref": "a".repeat(40)}));
        dispatch.test = Some("a_test".to_owned());
        assert_eq!(inputs(7, &commit(1), &dispatch), json!({"bisect": bisect, "job": "rust", "ref": "a".repeat(40), "test": "a_test"}));
    }

    #[test]
    fn a_runs_name_is_read_back_and_any_other_name_is_not_a_test() {
        let (base, at) = (sha(1), sha(3));
        let of = Title { red: 7, base: commit(1), job: "test (a at b: c)".to_owned(), at: commit(3) };
        assert_eq!(title(&format!("mek bisect 7/{base}: test (a at b: c) at {at}")), Some(of));
        for other in [
            String::new(),
            "Fix the bisect (#40)".to_owned(),
            format!("mek bisect 7/{base}: at {at}"),
            format!("mek bisect 7/{base}:  at {at}"),
            format!("mek bisect x/{base}: rust at {at}"),
            format!("mek bisect 7/{}: rust at {at}", &base[..39]),
            format!("mek bisect 7/{base}: rust at main"),
            format!("mek bisect 7: rust at {at}"),
            format!("a mek bisect 7/{base}: rust at {at}"),
        ] {
            assert_eq!(title(&other), None, "{other}");
        }
    }
}
