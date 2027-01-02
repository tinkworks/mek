//! Main's Actions runs: recorded as they come, and what is done about a red one.

use super::Worker;
use super::post::On;
use crate::api::{Error, Sha};
use crate::bisect::{self, Advanced, Bisected};
use crate::queue::{Job, RunEvent};
use crate::red_main::{self, RedMain, Reported};
use mek_core::retry::{Sleeper, Verdict as Retry};
use mek_runs::{MainRun, RunConclusion};
use std::sync::atomic::AtomicBool;

impl<S: Sleeper> Worker<S> {
    /// Records a run of the repository's default branch, if this run is on it, and logs what came of it. One that
    /// ended red starts its bisect; the end of a test of a bisect goes on with that one, and is recorded nowhere.
    /// With checks off it is recorded and no more: a bisect starts runs and posts a check.
    pub(super) async fn look_run(&self, job: &Job, run: &RunEvent) {
        if let Some(red) = run.bisects {
            if !self.checks {
                return;
            }
            return self.look_bisect(job, red, Some(run.run)).await;
        }
        let result =
            self.retry.run(|_| self.record_run(job, run), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop }).await;
        match result {
            Ok(recorded) => {
                tracing::info!(repository = %job.repository, run = run.run, recorded, "looked at a run");
                if self.checks && recorded && matches!(run.conclusion, Some(RunConclusion::Failure | RunConclusion::TimedOut)) {
                    self.look_bisect(job, run.run, None).await;
                }
            }
            Err(error) => tracing::error!(repository = %job.repository, run = run.run, %error, "could not record a run"),
        }
    }

    /// Starts the bisect of main's red run `red`, or goes on with it after its test `ended`, and logs what came of it.
    /// A repository whose `ci.yml` doesn't take the bisect's inputs ends here at each red run: GitHub refuses the start.
    async fn look_bisect(&self, job: &Job, red: u64, ended: Option<u64>) {
        let repository = &job.repository;
        let tried = self
            .retry
            .run(|_| self.go_on_with_bisect(job, red, ended), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop })
            .await;
        if let Ok(advanced) = &tried
            && let Some(evidence) = bisect::evidence(red, advanced)
        {
            self.look_red_main(job, &evidence).await;
        }
        match tried {
            Ok(Advanced::To { bisected, .. }) => tracing::info!(%repository, red, ?bisected, "bisected main's red run"),
            Ok(other) => tracing::info!(%repository, red, ?other, "nothing to bisect"),
            Err(error) => tracing::warn!(%repository, red, %error, "could not bisect main's red run (does its ci.yml take the inputs?)"),
        }
    }

    /// Reports main's red run in its issue, and logs what came of it. Nothing else waits for it or fails with it.
    async fn look_red_main(&self, job: &Job, red: &RedMain) {
        let repository = &job.repository;
        let unsaid = AtomicBool::new(false);
        let tried = self
            .retry
            .run(
                |_| self.report_red_main(job.installation, repository, red, &unsaid),
                |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop },
            )
            .await;
        match tried {
            Ok(reported) => tracing::info!(%repository, red = red.run, ?reported, "reported main's red run"),
            Err(error) => {
                tracing::warn!(%repository, red = red.run, %error, "no issue for main's red run (may the App write to Issues?)");
            }
        }
    }

    /// The next step of that bisect, and once it has an answer the check that says so on the red run's head.
    async fn go_on_with_bisect(&self, job: &Job, red: u64, ended: Option<u64>) -> Result<Advanced, Error> {
        let advanced = bisect::advance(&self.github, &*self.main_runs, job.installation, &job.repository, red, ended).await?;
        if let Advanced::To { bisected: Bisected::Step { step, .. }, job: Some(failed), tests } = &advanced
            && let Some((id, verdict)) = bisect::report(red, step, failed, tests)
        {
            let github = self.github.installation(job.installation, &job.repository).await?;
            let repository = github.repository().await?.id;
            if let Some(run) = self.main_runs.run(repository, red).await.map_err(Error::Runs)? {
                let on = On { repository, at: &Sha::of(&run.head_sha), name: bisect::CHECK };
                self.post_once(&github, job, on, &id, &verdict, false).await?;
            }
        }
        Ok(advanced)
    }

    /// Asks GitHub which branch is the repository's default, and records the run only when its
    /// `head_branch` is that branch: the event's word is never believed.
    async fn record_run(&self, job: &Job, run: &RunEvent) -> Result<bool, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let repository = github.repository().await?;
        if run.head_branch != repository.default_branch {
            return Ok(false);
        }
        let about = MainRun {
            repository: mek_runs::Repository { id: repository.id, name: job.repository.to_string() },
            run: run.run,
            head_sha: run.head_sha.clone(),
            status: run.status,
            conclusion: run.conclusion,
            attempt: run.attempt,
        };
        self.main_runs.record(&about).await.map_err(Error::Runs)?;
        Ok(true)
    }

    /// The next step of the bisect of main's red run `run`, given the caller's progress: the group's base
    /// and how the failed job went at each merge tested so far; a merge to test that isn't started yet is
    /// started as `ci.yml` there (`bisect.rs`). A red run's own event does the same without a caller.
    pub async fn bisect(
        &self,
        installation: u64,
        repository: &crate::Repository,
        run: u64,
        progress: &crate::Progress,
    ) -> Result<crate::Bisected, Error> {
        crate::bisect::step(&self.github, &*self.main_runs, installation, repository, run, progress).await
    }

    /// Opens an issue for main's red run with the evidence, or comments on the one main has since it was last green
    /// (`red_main.rs`), one at a time: two runs that end together are one issue.
    pub(crate) async fn report_red_main(
        &self,
        installation: u64,
        repository: &crate::Repository,
        red: &RedMain,
        unsaid: &AtomicBool,
    ) -> Result<Reported, Error> {
        let _alone = self.reporting.lock().await;
        red_main::report(&self.github, &*self.main_runs, installation, repository, red, unsaid).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Trouble;
    use crate::fake::{FakeGithub, run_delivery, sha, sign, test_delivery};
    use crate::start;
    use crate::webhook::{Answer, Receiver, Signature};
    use mek_core::clock::{Fake, SharedClock};
    use mek_core::retry::Instant;
    use mek_runs::{MainRuns, MemMainRuns};
    use serde_json::{Value, json};
    use std::sync::Arc;

    struct Main {
        github: Arc<FakeGithub>,
        store: Arc<MemMainRuns>,
        pem: String,
        receiver: Receiver,
        worker: Worker<Instant>,
    }

    fn mek(github: &Arc<FakeGithub>, store: &Arc<MemMainRuns>, pem: &str) -> (Receiver, Worker<Instant>) {
        let clock: SharedClock = Arc::new(Fake::default());
        let (receiver, worker) = start(FakeGithub::settings(pem, "https://api.github.com"), github.clone(), clock, Instant::default());
        (receiver, worker.with_main_runs(store.clone()))
    }

    impl Main {
        /// Main's line is `sha(1)` to `sha(line)`, and run 1 passed at `sha(1)`.
        async fn green(line: u8) -> Main {
            let pem = mek_testkit::rsa_key();
            let clock: SharedClock = Arc::new(Fake::default());
            let github = Arc::new(FakeGithub::new(&pem, clock));
            github.main_line(&(1..=line).map(sha).collect::<Vec<_>>());
            let store = Arc::new(MemMainRuns::default());
            let (receiver, worker) = mek(&github, &store, &pem);
            let main = Main { github, store, pem, receiver, worker };
            main.ends(1, 1, "success").await;
            main
        }

        /// A new start of mek: nothing of the old one's memory but the store.
        fn restart(&mut self) {
            (self.receiver, self.worker) = mek(&self.github, &self.store, &self.pem);
        }

        fn send(&self, body: &[u8]) -> Answer {
            let signature = Signature::parse(sign(body).as_bytes()).expect("a signature");
            self.receiver.receive(&signature, Some(b"workflow_run"), body)
        }

        async fn deliver(&self, body: &[u8]) {
            assert_eq!(self.send(body), Answer::Queued);
            while let Some(job) = self.worker.queue.take(false) {
                self.worker.look_all(&job).await;
            }
        }

        /// Main's run `run` at `sha(head)` ends; a red one failed in `rust`.
        async fn ends(&self, run: u64, head: u8, conclusion: &str) {
            self.github.jobs(run, &[("ci", conclusion), ("policy", "success"), ("rust", conclusion)]);
            self.deliver(&run_delivery("completed", run, "trunk", &sha(head), Some(conclusion))).await;
        }

        /// The newest test ends, and GitHub says so.
        async fn test_ends(&self, conclusion: &str) {
            let run = self.github.end_test(conclusion);
            self.deliver(&test_delivery(&run, &sha(9))).await;
        }

        /// The merge each test ran at, oldest first.
        fn tested(&self) -> Vec<Value> {
            self.github.dispatches().iter().map(|dispatch| dispatch["inputs"]["ref"].clone()).collect()
        }
    }

    /// #40's "Done when": a red main with three merges in its group names the merge that broke it, with each
    /// step's run linked, and nobody asked. mek restarts between the steps.
    #[tokio::test]
    async fn a_red_main_names_the_merge_that_broke_it_with_each_run_linked() {
        let mut main = Main::green(4).await;
        main.ends(2, 4, "failure").await;
        assert_eq!(main.tested(), [sha(3)]);
        main.restart();
        main.test_ends("failure").await;
        assert_eq!(main.tested(), [sha(3), sha(2)]);
        assert_eq!(main.github.checks(), Vec::<Value>::new(), "no answer yet");
        main.restart();
        main.test_ends("success").await;
        let checks = main.github.checks();
        let [check] = checks.as_slice() else { panic!("one check: {checks:?}") };
        assert_eq!((&check["name"], &check["head_sha"]), (&json!("mek: red main"), &json!(sha(4))));
        assert_eq!(check["conclusion"], "neutral");
        assert_eq!(check["output"]["title"], format!("{} broke main", &sha(3)[..12]));
        let summary = check["output"]["summary"].as_str().expect("a summary");
        for (test, at, result) in [(0, 3, "failed"), (1, 2, "passed")] {
            let page = main.github.tests()[test]["html_url"].as_str().expect("a page").to_owned();
            let row = summary.lines().find(|line| line.contains(&page)).expect("the test's row");
            assert!(row.contains(&sha(at)) && row.contains(result), "{row}");
        }
        assert_eq!(main.tested().len(), 2, "an answer starts nothing");
    }

    /// `MEK_CHECKS=off`: a red main is recorded, and starts, posts and reports nothing; nor does a bisect go on.
    #[tokio::test]
    async fn with_checks_off_a_red_main_is_only_recorded() {
        let mut main = Main::green(4).await;
        main.worker.checks = false;
        main.ends(2, 4, "failure").await;
        let recorded = main.store.run(crate::fake::REPOSITORY_ID, 2).await.expect("the store").expect("recorded");
        assert_eq!(recorded.conclusion, Some(RunConclusion::Failure));
        assert_eq!((main.tested().len(), main.github.checks().len()), (0, 0));

        main.worker.checks = true;
        main.ends(3, 4, "failure").await;
        assert_eq!(main.tested(), [sha(3)], "a bisect under way");
        main.worker.checks = false;
        main.test_ends("failure").await;
        assert_eq!((main.tested().len(), main.github.checks().len()), (1, 0));
    }

    #[tokio::test]
    async fn events_sent_again_start_and_post_nothing_more() {
        let main = Main::green(3).await;
        main.ends(2, 3, "failure").await;
        main.ends(2, 3, "failure").await;
        assert_eq!(main.tested(), [sha(2)]);
        main.test_ends("success").await;
        main.test_ends("success").await;
        main.ends(2, 3, "failure").await;
        assert_eq!((main.tested().len(), main.github.checks().len()), (1, 1));
    }

    /// A group of one merge needs no test; the check says what its answer rests on.
    #[tokio::test]
    async fn the_only_merge_of_a_group_is_named_without_a_test() {
        let main = Main::green(2).await;
        main.ends(2, 2, "failure").await;
        assert_eq!(main.tested(), [] as [Value; 0]);
        let checks = main.github.checks();
        let summary = checks[0]["output"]["summary"].as_str().expect("a summary");
        assert!(summary.contains(&sha(2)) && summary.contains("Only the red run's own failure names it"), "{summary}");
    }

    /// While main stays red each push makes another red run: the first bisect is the only one.
    #[tokio::test]
    async fn a_later_red_run_of_the_same_job_starts_no_second_bisect() {
        let main = Main::green(6).await;
        main.ends(2, 4, "failure").await;
        main.ends(3, 6, "failure").await;
        assert_eq!(main.tested(), [sha(3)]);
        main.test_ends("failure").await;
        assert_eq!(main.tested(), [sha(3), sha(2)], "the first goes on");
    }

    /// Anyone who may write to the repository can start `ci.yml` with the bisect's inputs: that is no result.
    #[tokio::test]
    async fn a_run_someone_else_started_is_no_result() {
        let main = Main::green(4).await;
        main.ends(2, 4, "failure").await;
        let inputs = main.github.dispatches()[0]["inputs"].clone();
        let run = main.github.test_by("octocat", &inputs, "success");
        main.deliver(&test_delivery(&run, &sha(4))).await;
        assert_eq!((main.tested().len(), main.github.checks().len()), (1, 0));
    }

    /// A test that was cancelled says nothing about its merge: it isn't started again by itself.
    #[tokio::test]
    async fn a_test_with_no_verdict_stops_the_bisect_until_it_runs_again() {
        let main = Main::green(4).await;
        main.ends(2, 4, "failure").await;
        main.test_ends("cancelled").await;
        assert_eq!((main.tested(), main.github.checks().len()), (vec![json!(sha(3))], 0));
        main.test_ends("success").await;
        assert_eq!(main.github.checks().len(), 1, "run again on GitHub, it goes on");
    }

    /// #41's "Done when": a red main gets one issue, with the merge the bisect named, and each later red run is added
    /// to it, also once it is closed. Until the bisect has its answer there is none.
    #[tokio::test]
    async fn a_red_main_gets_one_issue_and_later_red_runs_are_comments() {
        let mut main = Main::green(6).await;
        main.ends(2, 4, "failure").await;
        main.ends(3, 5, "failure").await;
        main.test_ends("failure").await;
        assert_eq!(main.github.issues(), Vec::<Value>::new(), "no answer yet");
        main.github.merged_as(&sha(3), 12);
        main.github.failed_logs(2, "2027-01-01T18:48:39.1828670Z error[E0308]: cc @someone\n");
        main.test_ends("success").await;
        let issues = main.github.issues();
        let [issue] = issues.as_slice() else { panic!("one issue: {issues:?}") };
        assert_eq!(issue["title"], format!("Main is red: rust broke at {}", &sha(3)[..12]));
        let body = issue["body"].as_str().expect("a body");
        assert!(body.contains(&format!("names the merge `{}`, from [#12]", sha(3))), "{body}");
        assert!(body.contains("\nerror[E0308]: cc ＠someone\n"), "{body}");
        for test in main.github.tests() {
            assert!(body.contains(test["html_url"].as_str().expect("a page")), "{body}");
        }
        main.restart();
        main.github.close_issue(1000);
        main.ends(4, 6, "failure").await;
        main.ends(4, 6, "failure").await;
        main.test_ends("success").await;
        let issues = main.github.issues();
        assert_eq!((issues.len(), issues[0]["comments"].as_array().map(Vec::len)), (1, Some(1)), "{issues:?}");
    }

    /// Regression (review of #41): the comment came before the edit that records the run, so each retry of a failed
    /// edit commented again.
    #[tokio::test]
    async fn a_failed_edit_or_comment_never_makes_two_comments() {
        const EDIT: &str = "PATCH /repos/octo/repo/issues/1000";
        const COMMENT: &str = "POST /repos/octo/repo/issues/1000/comments";
        let comments = |main: &Main| main.github.issues()[0]["comments"].as_array().map(Vec::len);
        let main = Main::green(6).await;
        main.ends(2, 2, "failure").await;
        main.github.trouble(Trouble::BrokenRequest(EDIT));
        main.ends(3, 2, "failure").await;
        assert_eq!(comments(&main), Some(0), "every try failed at the edit");
        main.github.unbreak();
        main.ends(3, 2, "failure").await;
        assert_eq!(comments(&main), Some(1), "the event sent again");
        main.github.trouble(Trouble::LostAfter(EDIT));
        main.ends(4, 2, "failure").await;
        assert_eq!(comments(&main), Some(2), "the edit's answer was lost, not its comment");
        main.github.trouble(Trouble::LostAfter(COMMENT));
        main.ends(5, 2, "failure").await;
        assert_eq!(comments(&main), Some(3), "the comment's answer was lost");
    }

    /// Main is red, green, then red again: two issues.
    #[tokio::test]
    async fn a_red_main_after_a_green_one_gets_an_issue_of_its_own() {
        let main = Main::green(5).await;
        main.ends(2, 2, "failure").await;
        main.ends(3, 3, "success").await;
        main.ends(2, 2, "failure").await;
        assert_eq!(main.github.issues().len(), 1);
        main.ends(4, 4, "failure").await;
        let issues = main.github.issues();
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0]["comments"], json!([]));
    }

    /// The fix passed before the bisect of the red run had its answer.
    #[tokio::test]
    async fn a_main_that_passed_meanwhile_gets_no_issue() {
        let main = Main::green(4).await;
        main.ends(2, 3, "failure").await;
        main.ends(3, 4, "success").await;
        main.test_ends("failure").await;
        assert_eq!((main.github.checks().len(), main.github.issues().len()), (1, 0));
    }

    /// An installation that hasn't accepted Issues write: GitHub gives no token for it, and the check is there.
    #[tokio::test]
    async fn without_the_permission_the_check_is_posted_and_no_issue() {
        let main = Main::green(2).await;
        main.github.refuse_issues_token();
        main.ends(2, 2, "failure").await;
        assert_eq!((main.github.checks().len(), main.github.issues().len()), (1, 0));
    }

    /// A test's run is never one of main's: it is on the default branch, at its newest commit.
    #[tokio::test]
    async fn a_test_is_not_recorded_as_a_run_of_main() {
        let main = Main::green(4).await;
        main.ends(2, 4, "failure").await;
        main.test_ends("success").await;
        let run = main.github.tests()[0]["id"].as_u64().expect("a number");
        assert_eq!(main.store.run(crate::fake::REPOSITORY_ID, run).await, Ok(None));
        let mut other = main.github.tests()[0].clone();
        other["display_title"] = json!("CI");
        assert_eq!(main.send(&test_delivery(&other, &sha(4))), Answer::Ignored, "a run by hand");
    }

    /// GitHub refuses the start, as for a `ci.yml` without the inputs: nothing else happens.
    #[tokio::test]
    async fn a_refused_start_ends_the_bisect() {
        let main = Main::green(4).await;
        main.github.trouble(Trouble::Forbidden("/repos/octo/repo/actions/workflows/ci.yml/dispatches"));
        main.ends(2, 4, "failure").await;
        assert_eq!((main.tested().len(), main.github.checks().len()), (0, 0));
    }
}
