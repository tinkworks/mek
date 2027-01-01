//! Main's own run, for a push to the default branch.

use super::{Outcome, Pipeline, Subject, Worker};
use crate::api::Error;
use crate::pipeline;
use crate::queue::Job;
use crate::stages::Stages;
use mek_core::retry::{Sleeper, Verdict as Retry};
use mek_runs::Scope;
use serde_json::json;

impl<S: Sleeper> Worker<S> {
    /// Runs the jobs of the default branch's newest commit that write what pull requests read, and logs how that went.
    /// A failure is tried again when it may pass; there is nothing to post when it doesn't: main's own run is no
    /// verdict on the commit, and `ci.yml` still judges it.
    pub(super) async fn look_push(&self, job: &Job, stages: &Stages) {
        let repository = &job.repository;
        let tried =
            self.retry.run(|_| self.try_push(job, stages), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop }).await;
        match tried {
            Ok(outcome) => tracing::info!(%repository, ?outcome, "looked at a push to the default branch"),
            Err(error) => {
                tracing::error!(%repository, %error, "could not run main's jobs; the next push does");
                self.end_others(repository, Scope::Main, None, "mek gave up on it. The next push runs main's jobs.").await;
            }
        }
    }

    /// [`Worker::check_push`], and after a rate limit that ends soon, the wait for its end.
    async fn try_push(&self, job: &Job, stages: &Stages) -> Result<Outcome, Error> {
        self.timed(self.check_push(job, stages), stages).await
    }

    /// Runs the pipeline in the default branch's newest commit as main's own run. The delivery is a hint: GitHub is
    /// asked which branch is the default and what its newest commit is, so a delivery for an older commit, or for
    /// another branch, changes nothing. The pipeline is the commit's own: it is merged, and its authors have write
    /// access. What a call does there: docs/design.md, "Who may write the cache".
    async fn check_push(&self, job: &Job, stages: &Stages) -> Result<Outcome, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let repository = github.repository().await?;
        let head = github.branch_sha(&repository.default_branch).await?;
        self.end_superseded(&job.repository, Scope::Main, &head, Some(&head)).await;
        let file = github.file("reading the pipeline", &head, pipeline::FILE, pipeline::MAX_SOURCE).await?;
        let source = match pipeline::source(file) {
            None => return Ok(Outcome::NothingToRun),
            Some(Err(_)) => {
                tracing::warn!(repository = %job.repository, %head, "main's pipeline can't be read: nothing runs");
                return Ok(Outcome::NothingToRun);
            }
            Some(Ok(source)) => source,
        };
        let files = Pipeline { source, base: head.clone(), merge: head.clone() };
        let subject = Subject {
            head: &head,
            repository_id: repository.id,
            scope: Scope::Main,
            change: json!({ "number": null, "labels": [], "mergeGroup": false, "push": true }),
            own: true,
            below: None,
            proof: None,
            note: None,
            push: true,
            part: None,
        };
        self.pipeline(&github, job, &subject, &files, stages).await?;
        Ok(Outcome::Ran)
    }
}
