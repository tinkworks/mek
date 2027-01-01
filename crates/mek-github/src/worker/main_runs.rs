//! Main's Actions runs: recorded as they come, and what is done about a red one.

use super::Worker;
use crate::api::Error;
use crate::queue::{Job, RunEvent};
use mek_core::retry::{Sleeper, Verdict as Retry};
use mek_runs::MainRun;

impl<S: Sleeper> Worker<S> {
    /// Records a run of the repository's default branch, if this run is on it, and logs what came of it.
    pub(super) async fn look_run(&self, job: &Job, run: &RunEvent) {
        let result =
            self.retry.run(|_| self.record_run(job, run), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop }).await;
        match result {
            Ok(recorded) => tracing::info!(repository = %job.repository, run = run.run, recorded, "looked at a run"),
            Err(error) => tracing::error!(repository = %job.repository, run = run.run, %error, "could not record a run"),
        }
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
    /// started as `ci.yml` there (`bisect.rs`). Nothing calls it on its own yet: `ci.yml` has no inputs
    /// to take, and the App may not write to Actions.
    pub async fn bisect(
        &self,
        installation: u64,
        repository: &crate::Repository,
        run: u64,
        progress: &crate::Progress,
    ) -> Result<crate::Bisected, Error> {
        crate::bisect::step(&self.github, &*self.main_runs, installation, repository, run, progress).await
    }

    /// Opens an issue for main's red run with the evidence, or comments on the one open for its cause
    /// (`red_main.rs`). Nothing calls it on its own yet: the App may not write to Issues.
    pub async fn report_red_main(
        &self,
        installation: u64,
        repository: &crate::Repository,
        red: &crate::RedMain,
    ) -> Result<crate::Reported, Error> {
        crate::red_main::report(&self.github, installation, repository, red).await
    }
}
