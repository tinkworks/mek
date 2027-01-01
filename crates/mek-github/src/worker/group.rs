//! Judging a group of the merge queue ([`crate::group`] has the rules).

use super::post::post_once;
use super::{Outcome, Pipeline, Subject, Worker, receipt};
use crate::api::{CHECK, Error, File, InstallationApi, MAX_WAIT, Sha};
use crate::group;
use crate::lock::{JUDGE, Verdict};
use crate::pipeline::{self, VERDICT};
use crate::queue::{GroupJob, Job};
use crate::stages::Stages;
use mek_core::retry::{Sleeper, Verdict as Retry};
use serde_json::json;

impl<S: Sleeper> Worker<S> {
    /// Judges a group of the merge queue, and posts a red "not judged" if that fails, so that the queue
    /// doesn't wait for a check that never comes.
    pub(super) async fn look_group(&self, job: &Job, group: &GroupJob) {
        let repository = &job.repository;
        let head = group.head.as_str();
        let stages = Stages::picked(Some(group.receipt), &*self.clock);
        let tried = self
            .retry
            .run(|_| self.try_group(job, group, &stages), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop })
            .await;
        match tried {
            Ok(outcome) => tracing::info!(%repository, head, ?outcome, "looked at a merge group"),
            Err(error) => {
                tracing::error!(%repository, head, %error, "could not check a merge group");
                match self.give_up_group(job, group).await {
                    Ok(posted) => tracing::warn!(%repository, head, posted, "gave up on a merge group"),
                    Err(error) => tracing::error!(%repository, head, %error, "could not settle what the merge group shows"),
                }
            }
        }
    }

    /// [`Worker::check_group`], and after a rate limit that ends soon, the wait for its end.
    async fn try_group(&self, job: &Job, group: &GroupJob, stages: &Stages) -> Result<Outcome, Error> {
        let outcome = self.check_group(job, group, stages).await;
        if let Err(Error::RateLimited { wait, .. }) = &outcome
            && *wait <= MAX_WAIT
        {
            self.retry.sleeper().sleep(*wait).await;
        }
        outcome
    }

    /// Judges the group's commit against the queue's base, as a pull request's merge is judged against its
    /// target, and posts the checks on that commit unless they are there.
    ///
    /// The delivery is a hint: the queue must be on the default branch as GitHub says now, and the base on the
    /// group's line of first parents, or nothing is judged. The pipeline is the base's, never one that a pull
    /// request of the group brings: a fork's pull request can be in a group. A pull request that changes the
    /// pipeline is judged by its own pipeline on the pull request, and by it in the queue once it has landed.
    ///
    /// What the group may start and take is [`crate::group`]'s rule: a machine only for a group that is one of the
    /// repository's own pull requests alone, with the code that passed; its machine answers are its own, in
    /// `Scope::Group`, and it takes the passed machine answers of that pull request's run. Nothing is asked of GitHub
    /// when the verdict is there already.
    async fn check_group(&self, job: &Job, group: &GroupJob, stages: &Stages) -> Result<Outcome, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let repository = github.repository().await?;
        if group.base_ref != format!("refs/heads/{}", repository.default_branch) {
            return Ok(Outcome::OtherTarget);
        }
        let (head, base) = (Sha::of(&group.head), Sha::of(&group.base));
        // Errs unless the base is on the head's line of first parents.
        let merges = github.merges(&base, &head).await?;
        let file = github.file("reading the pipeline", &base, pipeline::FILE, pipeline::MAX_SOURCE).await?;
        let conclusion = match pipeline::source(file) {
            None => self.legacy_at(&github, &base, &head, receipt(job), false).await?,
            Some(Err(verdict)) => {
                post_once(&github, &head, VERDICT, &format!("{JUDGE} unread {head}"), &verdict, receipt(job), false).await?
            }
            Some(Ok(source)) => {
                if self.verdict_stands(&github, job, &head).await? {
                    return Ok(Outcome::AlreadyPosted);
                }
                let members = group::name(&github, &*self.runs, &job.repository.to_string(), &head, &group.head_ref, &merges).await?;
                let files = Pipeline { source, base, merge: head.clone() };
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
                };
                self.pipeline(&github, job, &subject, &files, stages).await?
            }
        };
        Ok(conclusion.map_or(Outcome::AlreadyPosted, Outcome::Posted))
    }

    /// Whether the group's verdict is on its commit already and nobody asks for it again.
    async fn verdict_stands(&self, github: &InstallationApi<'_>, job: &Job, head: &Sha) -> Result<bool, Error> {
        let id = crate::pipeline::external_id(&head.to_string());
        let newest = github.newest_checks(head).await?;
        let shown = newest.iter().find(|(name, _)| name == VERDICT).map(|(_, id)| id.as_str());
        Ok(shown.is_some_and(|shown| crate::rerun::without_round(shown) == id) && !self.wanted(job, head))
    }

    /// Posts a red "not judged" on the group's commit, once, unless a check of that name is there.
    async fn give_up_group(&self, job: &Job, group: &GroupJob) -> Result<bool, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let (head, base) = (Sha::of(&group.head), Sha::of(&group.base));
        let pipeline =
            !matches!(github.file("reading the pipeline", &base, pipeline::FILE, pipeline::MAX_SOURCE).await, Ok(File::Missing) | Err(_));
        let (name, verdict) = if pipeline { (VERDICT, pipeline::gave_up()) } else { (CHECK, Verdict::gave_up()) };
        if github.newest_check(&head, name).await?.is_some() {
            return Ok(false);
        }
        github.post_check(&head, name, &format!("{JUDGE} gave up"), &verdict, Some(group.receipt)).await?;
        Ok(true)
    }
}
