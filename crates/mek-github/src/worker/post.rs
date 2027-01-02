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
use mek_core::clock::lock;
use mek_core::retry::Sleeper;
use mek_runs::posted::Turn;
use mek_runs::{Place, Posted, RunId, Timing, Trace};
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a look waits for the store to take its traces: some round trips to the database, and no more, as nobody needs
/// them for a verdict.
pub(super) const KEEP_LIMIT: Duration = Duration::from_millis(500);

/// How long each call to the record of posted checks may take: a stalled database must not hold back a finished verdict.
/// One that is given up may still be applied later. That does no harm: a late begin only makes the record forget, and a
/// late end counts only if no other post began since.
pub(super) const RECORD_LIMIT: Duration = Duration::from_millis(500);

/// The answer of the record's store, or an error if it takes longer than [`RECORD_LIMIT`].
async fn soon<T>(sleeper: &impl Sleeper, call: impl Future<Output = Result<T, mek_runs::Error>>) -> Result<T, mek_runs::Error> {
    tokio::select! {
        // The store first: one that answers at once starts no timer.
        biased;
        answer = call => answer,
        () = async { sleeper.sleep(RECORD_LIMIT).await } => Err(mek_runs::Error::Store("it took too long".to_owned())),
    }
}

/// Where a check is: mek's checks of one name on a commit.
#[derive(Clone, Copy, Debug)]
pub(super) struct On<'a> {
    /// GitHub's number for the repository.
    pub(super) repository: u64,
    pub(super) at: &'a Sha,
    pub(super) name: &'a str,
}

/// mek's own record of the checks it posted (`mek_runs::posted`).
pub(super) struct Records {
    store: Arc<dyn Posted>,
    /// Where a post couldn't be recorded before it was made: the store may still have the check before it, so until mek
    /// restarts GitHub is asked.
    unsure: Mutex<BTreeSet<Place>>,
}

impl Records {
    pub(super) fn new(store: Arc<dyn Posted>) -> Records {
        Records { store, unsure: Mutex::default() }
    }

    fn place(on: On<'_>) -> Option<Place> {
        Some(Place { repository: on.repository, commit: on.at.commit()?, name: on.name.to_owned() })
    }

    /// The id of the newest check, if the store knows.
    async fn newest(&self, sleeper: &impl Sleeper, on: On<'_>) -> Option<String> {
        let place = Records::place(on)?;
        if lock(&self.unsure).contains(&place) {
            return None;
        }
        soon(sleeper, self.store.newest(&place)).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not read which check mek posted: asking GitHub");
            None
        })
    }

    /// Best effort: a store that fails or stalls keeps no check from being posted.
    async fn begin(&self, sleeper: &impl Sleeper, on: On<'_>) -> Option<(Place, Turn)> {
        let place = Records::place(on)?;
        match soon(sleeper, self.store.begin(&place)).await {
            Ok(turn) => Some((place, turn)),
            Err(error) => {
                tracing::warn!(%error, "could not record that a check is about to be posted");
                lock(&self.unsure).insert(place);
                None
            }
        }
    }

    async fn end(&self, sleeper: &impl Sleeper, (place, turn): (Place, Turn), id: &str) {
        match soon(sleeper, self.store.end(&place, turn, id)).await {
            Ok(true) => {}
            Ok(false) => tracing::info!("another post of this check overlapped: GitHub says which is the newest"),
            Err(error) => tracing::warn!(%error, "could not record a posted check"),
        }
    }
}

impl<S: Sleeper> Worker<S> {
    /// The id of the newest check mek posted there: from its own record, else from GitHub.
    pub(super) async fn newest_check(&self, github: &InstallationApi<'_>, on: On<'_>) -> Result<Option<String>, Error> {
        if let Some(records) = &self.posted
            && let Some(id) = records.newest(self.retry.sleeper(), on).await
        {
            return Ok(Some(id));
        }
        github.newest_check(on.at, on.name).await
    }

    /// Makes `post`, which posts the check with this `id`, and records it. Every check the worker posts goes through here:
    /// one that didn't would be missed by [`Self::newest_check`]. A job's own check (`report`, `pipeline.rs`) isn't
    /// recorded, nor looked for here.
    pub(super) async fn recorded(&self, on: On<'_>, id: &str, post: impl Future<Output = Result<(), Error>>) -> Result<(), Error> {
        let Some(records) = &self.posted else { return post.await };
        let began = records.begin(self.retry.sleeper(), on).await;
        post.await?;
        if let Some(began) = began {
            records.end(self.retry.sleeper(), began, id).await;
        }
        Ok(())
    }

    /// Posts a check; a merge queue's candidate's goes where its queue reads it.
    pub(super) async fn post(&self, github: &InstallationApi<'_>, job: &Job, on: On<'_>, id: &str, verdict: &Verdict) -> Result<(), Error> {
        let (began, On { at, name, .. }) = (receipt(job), on);
        self.recorded(on, id, async {
            match &job.kind {
                Kind::Group(group) => group.queue.report(github, at, &Report { name, id, verdict, began }).await,
                Kind::Pull(_) | Kind::Run(_) | Kind::Mirror | Kind::Push | Kind::Rerun(_) | Kind::Unpushed(_) | Kind::Local(_) => {
                    github.post_check(at, name, id, verdict, began).await
                }
            }
        })
        .await
    }

    /// Posts the check unless the newest of its name has this id and nobody asked for it `again`. `None` if it is there.
    pub(super) async fn post_once(
        &self,
        github: &InstallationApi<'_>,
        job: &Job,
        on: On<'_>,
        id: &str,
        verdict: &Verdict,
        again: bool,
    ) -> Result<Option<Conclusion>, Error> {
        if !again && self.newest_check(github, on).await?.as_deref() == Some(id) {
            return Ok(None);
        }
        self.post(github, job, on, id, verdict).await?;
        Ok(Some(verdict.conclusion))
    }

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
        let on = On { repository: pull.repository_id, at: &pull.head, name };
        if let Some(id) = self.newest_check(&github, on).await?
            && self.answers_now(job, &pull.head, std::slice::from_ref(&id)).await?
        {
            return Ok(false);
        }
        // No commit in the id: the next event for this pull request is judged as if this weren't here.
        let id = format!("{JUDGE} gave up");
        self.post(&github, job, on, &id, &verdict).await?;
        // GitHub's own list: what another mek posted meanwhile may be covered by now, and the record has only the newest.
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
        self.legacy_at(github, job, &base, On { repository: pull.repository_id, at: &pull.head, name: CHECK }, again).await
    }

    /// The check on `Cargo.lock` at `on`'s commit, against `base`. `None` if it is there.
    pub(super) async fn legacy_at(
        &self,
        github: &InstallationApi<'_>,
        job: &Job,
        base: &Sha,
        on: On<'_>,
        again: bool,
    ) -> Result<Option<Conclusion>, Error> {
        // Everything the verdict depends on, besides the commit the check is on.
        let id = format!("{JUDGE} {base}");
        if !again && self.newest_check(github, on).await?.as_deref() == Some(&id) {
            return Ok(None);
        }
        let verdict = self.judge.judge(github.lockfile(base).await?, github.lockfile(on.at).await?).await?;
        self.post(github, job, on, &id, &verdict).await?;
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
            Kind::Run(_) | Kind::Mirror | Kind::Push | Kind::Rerun(_) | Kind::Unpushed(_) | Kind::Local(_) => ("pull", None),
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
                        tracing::info!(run, trace = %trace.stages(), "push to verdict");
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
