//! What mek posts on a commit, and what it records once the verdict is there.

use super::files::has_pipeline;
use super::{Worker, receipt};
use crate::api::{CHECK, Error, InstallationApi, Pull, Sha};
use crate::group::queues::Report;
use crate::lock::{Conclusion, JUDGE, Verdict};
use crate::pipeline::{self, VERDICT};
use crate::queue::{Job, Kind};
use crate::stages::{self, Stages};
use crate::time;
use mek_core::retry::Sleeper;
use mek_runs::{RunId, Timing, Trace};
use std::time::Duration;

/// How long a look waits for the store to take its traces: some round trips to the database, and no more, as nobody needs
/// them for a verdict.
pub(super) const KEEP_LIMIT: Duration = Duration::from_millis(500);

/// Posts a check; a merge queue's candidate's goes where its queue reads it.
pub(super) async fn post(github: &InstallationApi<'_>, job: &Job, at: &Sha, name: &str, id: &str, verdict: &Verdict) -> Result<(), Error> {
    let began = receipt(job);
    match &job.kind {
        Kind::Group(group) => group.queue.report(github, at, &Report { name, id, verdict, began }).await,
        Kind::Pull(_) | Kind::Run(_) | Kind::Mirror | Kind::Push | Kind::Rerun(_) | Kind::Unpushed(_) => {
            github.post_check(at, name, id, verdict, began).await
        }
    }
}

/// Posts the check unless the newest of its name has this id and nobody asked for it `again`. `None` if it is there.
pub(super) async fn post_once(
    github: &InstallationApi<'_>,
    job: &Job,
    at: &Sha,
    name: &str,
    id: &str,
    verdict: &Verdict,
    again: bool,
) -> Result<Option<Conclusion>, Error> {
    if !again && github.newest_check(at, name).await?.as_deref() == Some(id) {
        return Ok(None);
    }
    post(github, job, at, name, id, verdict).await?;
    Ok(Some(verdict.conclusion))
}

impl<S: Sleeper> Worker<S> {
    /// Posts a red "not judged", once, so that a pull request doesn't wait for a check that never comes: mek's
    /// verdict if the repository has a pipeline, else the check on `Cargo.lock`. False if there is nothing to say:
    /// no check is due, or an earlier one is there and stays. If GitHub doesn't say whether one is there, it posts
    /// nothing either: it could cover a right answer.
    ///
    /// Another mek can post its answer between that question and this check. Then it looks at the pull request
    /// once more, which puts an answer back on top.
    pub(super) async fn give_up(&self, job: &Job, number: u64, stages: &Stages) -> Result<bool, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let pull = github.pull(number).await?;
        if !pull.open || !pull.into_default {
            return Ok(false);
        }
        // When GitHub doesn't say, the check of a repository without a pipeline, as before pipelines.
        let pipeline = match github.branch_sha(&pull.base_branch).await {
            Ok(base) => has_pipeline(&github, &pull, &base).await.unwrap_or(false),
            Err(_) => false,
        };
        let (name, verdict) = if pipeline { (VERDICT, pipeline::gave_up()) } else { (CHECK, Verdict::gave_up()) };
        // One that only says the run goes on again isn't an answer, nor is an earlier round's.
        if let Some(id) = github.newest_check(&pull.head, name).await?
            && self.answers_now(job, &pull.head, std::slice::from_ref(&id)).await?
        {
            return Ok(false);
        }
        // No commit in the id: the next event for this pull request is judged as if this weren't here.
        let id = format!("{JUDGE} gave up");
        github.post_check(&pull.head, name, &id, &verdict, receipt(job)).await?;
        let others: Vec<String> = github.all_checks(&pull.head, name).await?.into_iter().filter(|other| *other != id).collect();
        if !others.is_empty() && self.answers_now(job, &pull.head, &others).await? {
            self.attempts(job, number, stages).await?;
        }
        Ok(true)
    }

    /// The check on `Cargo.lock`, against where the branch left its target. `None` if it is there.
    /// With `again` it is judged and posted all the same.
    pub(super) async fn legacy(
        &self,
        github: &InstallationApi<'_>,
        job: &Job,
        pull: &Pull,
        again: bool,
    ) -> Result<Option<Conclusion>, Error> {
        let base = github.merge_base(&pull.base, &pull.head).await?;
        self.legacy_at(github, job, &base, &pull.head, again).await
    }

    /// The check on `Cargo.lock` at `head`, against `base`. `None` if it is there.
    pub(super) async fn legacy_at(
        &self,
        github: &InstallationApi<'_>,
        job: &Job,
        base: &Sha,
        head: &Sha,
        again: bool,
    ) -> Result<Option<Conclusion>, Error> {
        // Everything the verdict depends on, besides the commit the check is on.
        let id = format!("{JUDGE} {base}");
        if !again && github.newest_check(head, CHECK).await?.as_deref() == Some(&id) {
            return Ok(None);
        }
        let verdict = self.judge.judge(github.lockfile(base).await?, github.lockfile(head).await?).await?;
        post(github, job, head, CHECK, &id, &verdict).await?;
        Ok(Some(verdict.conclusion))
    }

    /// Fills in the push-to-verdict time at the moment the verdict was posted, stores the run's
    /// timing (once: a verdict posted again never overwrites it), and observes the metrics. Best
    /// effort: a store that won't take the timing must not turn a posted verdict into a failure.
    ///
    /// For a merge group, push-to-verdict is from when the queue made the group's commit, and its metrics are the
    /// queue's own, apart from the pull requests'.
    pub(super) async fn record_verdict(&self, job: &Job, run: RunId, mut timing: Timing, trace: Option<&Trace>) {
        let (kind, start) = match &job.kind {
            Kind::Pull(pull) => ("pull", pull.push_time),
            Kind::Group(group) => ("group", group.candidate.made),
            Kind::Run(_) | Kind::Mirror | Kind::Push | Kind::Rerun(_) | Kind::Unpushed(_) => ("pull", None),
        };
        if let Some(start) = start {
            // A timestamp from GitHub ahead of mek's clock is no time, never a negative one.
            timing.push_to_verdict_ms = Some(time::unix_ms(&*self.clock).saturating_sub(start).max(0));
        }
        match self.runs.record_timing(run, timing.clone()).await {
            Ok(true) => {
                if let Some(metrics) = &self.metrics {
                    if kind == "group" {
                        metrics.observe_queue_verdict(timing.push_to_verdict_ms, timing.run_ms, timing.computed_ms);
                    } else {
                        metrics.observe_verdict(timing.push_to_verdict_ms, timing.webhook_ms, timing.run_ms, timing.computed_ms);
                    }
                    if let Some(calls) = timing.api_calls {
                        metrics.observe_api_calls(kind, calls);
                    }
                    if let Some(trace) = trace {
                        stages::observe_parts(metrics, trace);
                        tracing::info!(run, %trace, "push to verdict");
                    }
                }
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(run, %error, "could not record a run's timing"),
        }
    }

    /// Keeps where the time of each finished attempt at a run went, and observes its spans. Best effort, as the timing,
    /// and only for [`KEEP_LIMIT`]: the job keeps its place meanwhile, and a newer push of its pull request waits for it.
    /// What the store hasn't taken by then is dropped, not tried again.
    pub(super) async fn keep_traces(&self, stages: &Stages) {
        let kept = |trace: &Trace| {
            stages.kept();
            if let Some(metrics) = &self.metrics {
                stages::observe(metrics, trace);
            }
        };
        let writes = async {
            while let Some((run, trace)) = stages.unkept() {
                if let Err(error) = self.runs.record_trace(run, &trace).await {
                    tracing::warn!(run, %error, "could not keep a run's trace");
                }
                kept(&trace);
            }
        };
        tokio::select! {
            // The store first: one that answers at once starts no timer.
            biased;
            () = writes => {}
            () = async { self.retry.sleeper().sleep(KEEP_LIMIT).await } => {
                while let Some((run, trace)) = stages.unkept() {
                    tracing::warn!(run, "the store took too long: a run's trace is dropped");
                    kept(&trace);
                }
            }
        }
    }
}
