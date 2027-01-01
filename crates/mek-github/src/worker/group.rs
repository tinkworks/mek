//! Judging a group of the merge queue ([`crate::group`] has the rules).

use super::post::On;
use super::{Outcome, Pipeline, Subject, Worker};
use crate::api::{CHECK, Error, File, InstallationApi, Sha};
use crate::group::queues::Asked;
use crate::lock::{Conclusion, JUDGE, Verdict};
use crate::pipeline::{self, VERDICT};
use crate::queue::{GroupJob, Job};
use crate::stages::Stages;
use mek_core::retry::{Sleeper, Verdict as Retry};
use serde_json::json;

impl<S: Sleeper> Worker<S> {
    /// Judges a group of the merge queue, and posts a red "not judged" if that fails, so that the queue
    /// doesn't wait for a check that never comes.
    pub(super) async fn look_group(&self, job: &Job, group: &GroupJob, stages: &Stages) {
        let repository = &job.repository;
        let head = group.candidate.head.as_str();
        let retried = std::sync::atomic::AtomicBool::new(false);
        let tried = self
            .retry
            .run(
                |attempt| {
                    retried.store(attempt > 0, std::sync::atomic::Ordering::Relaxed);
                    self.try_group(job, group, stages)
                },
                |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop },
            )
            .await;
        match tried {
            Ok(outcome) => {
                tracing::info!(%repository, head, ?outcome, "looked at a merge group");
                // A try that failed can have taken the group for another pull request's, whose scope has a run of its own.
                if retried.into_inner() {
                    self.end_group(repository, &group.candidate.head, "Judged again after an error.").await;
                }
                // The queue has its answer; who broke the group is said once it is found.
                if outcome == Outcome::Posted(Conclusion::Failure) {
                    self.split_group(job, group).await;
                }
            }
            Err(error) => {
                tracing::error!(%repository, head, %error, "could not check a merge group");
                stages.answered(&*self.clock);
                self.end_group(repository, &group.candidate.head, super::GAVE_UP).await;
                match self.give_up_group(job, group).await {
                    Ok(posted) => tracing::warn!(%repository, head, posted, "gave up on a merge group"),
                    Err(error) => tracing::error!(%repository, head, %error, "could not settle what the merge group shows"),
                }
            }
        }
    }

    /// [`Worker::check_group`], and after a rate limit that ends soon, the wait for its end.
    pub(super) async fn try_group(&self, job: &Job, group: &GroupJob, stages: &Stages) -> Result<Outcome, Error> {
        self.timed(self.check_group(job, group, stages), stages).await
    }

    /// Judges the group's commit against the queue's base, as a pull request's merge is judged against its
    /// target, and posts the checks on that commit unless they are there.
    ///
    /// The delivery is a hint: the group's queue confirms what it was made on
    /// ([`MergeQueue::confirm`](crate::group::queues::MergeQueue::confirm)), or nothing is judged. The pipeline is the
    /// base's, never one that a pull request of the group brings: a fork's pull request can be in a group. A pull
    /// request that changes the pipeline is judged by its own pipeline on the pull request, and by it in the queue once
    /// it has landed.
    ///
    /// What the group may start and take is [`crate::group`]'s rule: a machine only for a group that is one of the
    /// repository's own pull requests alone, with the code that passed; its machine answers are its own, in
    /// `Scope::Group`, and it takes the passed machine answers of that pull request's run. Nothing is asked of GitHub
    /// when the verdict is there already.
    async fn check_group(&self, job: &Job, group: &GroupJob, stages: &Stages) -> Result<Outcome, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let repository = github.repository().await?;
        let (queue, candidate) = (&group.queue, &group.candidate);
        let asked = Asked {
            github: &github,
            runs: &*self.runs,
            repository: &job.repository.to_string(),
            default_branch: &repository.default_branch,
        };
        let Some(line) = queue.confirm(&asked, candidate).await? else { return Ok(Outcome::OtherTarget) };
        let (head, base) = (Sha::of(&candidate.head), &line.base);
        let file = github.file("reading the pipeline", base, pipeline::FILE, pipeline::MAX_SOURCE).await?;
        let on = |name| On { repository: repository.id, at: &head, name };
        let conclusion = match pipeline::source(file) {
            None => self.legacy_at(&github, job, base, on(CHECK), false).await?,
            Some(Err(verdict)) => self.post_once(&github, job, on(VERDICT), &format!("{JUDGE} unread {head}"), &verdict, false).await?,
            Some(Ok(source)) => {
                if self.verdict_stands(&github, job, on(VERDICT)).await? {
                    return Ok(Outcome::AlreadyPosted);
                }
                let members = queue.members(&asked, candidate, &line).await?;
                let files = Pipeline { source, base: base.clone(), merge: head.clone() };
                let subject = Subject {
                    head: &head,
                    repository_id: repository.id,
                    scope: members.scope(),
                    change: json!({ "number": null, "labels": [], "mergeGroup": true }),
                    // A group can hold a fork's pull request: a machine only when GitHub says whose it holds.
                    own: members.own(),
                    below: None,
                    proof: members.alone().map(|member| member.proof),
                    note: Some(members.summary()),
                    push: false,
                    part: None,
                };
                self.pipeline(&github, job, &subject, &files, stages).await?
            }
        };
        Ok(conclusion.map_or(Outcome::AlreadyPosted, Outcome::Posted))
    }

    /// Whether the group's verdict is on its commit already and nobody asks for it again.
    async fn verdict_stands(&self, github: &InstallationApi<'_>, job: &Job, on: On<'_>) -> Result<bool, Error> {
        let id = crate::pipeline::external_id(&on.at.to_string());
        let shown = self.newest_check(github, on).await?;
        Ok(shown.is_some_and(|shown| crate::rerun::without_round(&shown) == id) && !self.wanted(job, on.at))
    }

    /// Posts a red "not judged" on the group's commit, once, unless a check of that name is there.
    pub(super) async fn give_up_group(&self, job: &Job, group: &GroupJob) -> Result<bool, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let head = Sha::of(&group.candidate.head);
        // Only for which check is due: where the delivery doesn't say the base, the group's own files tell.
        let base = group.candidate.base.as_ref().map_or_else(|| head.clone(), Sha::of);
        let pipeline =
            !matches!(github.file("reading the pipeline", &base, pipeline::FILE, pipeline::MAX_SOURCE).await, Ok(File::Missing) | Err(_));
        let (name, verdict) = if pipeline { (VERDICT, pipeline::gave_up()) } else { (CHECK, Verdict::gave_up()) };
        let on = On { repository: github.repository().await?.id, at: &head, name };
        if self.newest_check(&github, on).await?.is_some() {
            return Ok(false);
        }
        self.post(&github, job, on, &format!("{JUDGE} gave up"), &verdict).await?;
        Ok(true)
    }
}
