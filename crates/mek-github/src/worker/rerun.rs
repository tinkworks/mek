//! Acting on "Re-run" (`crate::rerun` has the rules): finds the pull request, and has it looked at again.

use super::{Outcome, Worker};
use crate::api::{Error, MAX_WAIT, Sha};
use crate::queue::{Job, Kind, PullJob};
use crate::rerun::{Again, RerunJob, What, is_running, running, with_round, without_round};
use mek_core::retry::{Sleeper, Verdict as Retry};
use mek_runs::{Listed, NewRun, Scope};

/// What became of a re-run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rerun {
    /// The commit isn't the newest of an open pull request.
    OldHead,
    /// A newer check of its name covers the one that was pressed.
    Covered,
    /// The run that is going on answers it.
    Running,
    /// It waits for the end of the look that is under way.
    Waits,
    /// The pull request is looked at again.
    Queued,
    /// The queue is full or closed.
    Busy,
}

impl<S: Sleeper> Worker<S> {
    pub(super) async fn look_rerun(&self, job: &Job, rerun: &RerunJob) {
        let (repository, head) = (&job.repository, rerun.head.as_str());
        let tried =
            self.retry.run(|_| self.try_rerun(job, rerun), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop }).await;
        match tried {
            Ok((_, Rerun::OldHead)) => {
                tracing::info!(%repository, head, "re-run ignored: the commit isn't the newest of an open pull request");
            }
            Ok((number, became)) => tracing::info!(%repository, head, number, ?became, "looked at a re-run"),
            Err(error) => tracing::error!(%repository, head, %error, "could not act on a re-run"),
        }
    }

    async fn try_rerun(&self, job: &Job, rerun: &RerunJob) -> Result<(Option<u64>, Rerun), Error> {
        let became = self.rerun(job, rerun).await;
        if let Err(Error::RateLimited { wait, .. }) = &became
            && *wait <= MAX_WAIT
        {
            self.retry.sleeper().sleep(*wait).await;
        }
        became
    }

    async fn rerun(&self, job: &Job, rerun: &RerunJob) -> Result<(Option<u64>, Rerun), Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let (name, head) = (job.repository.to_string(), Sha::of(&rerun.head));
        let runs = self.runs.at_head(&name, &rerun.head).await.map_err(Error::Runs)?;
        let mut numbers: Vec<u64> = Vec::new();
        for listed in &runs {
            if let Scope::Pull(number) = listed.run.about.scope
                && !numbers.contains(&number)
            {
                numbers.push(number);
            }
        }
        // mek has no run of it when it gave up, found no pipeline, or keeps its runs in memory and restarted.
        if numbers.is_empty() {
            numbers = github.pulls_at(&head).await?;
        }
        let mut found = None;
        for number in numbers {
            let pull = github.pull(number).await?;
            if pull.open && pull.head == head {
                found = Some(number);
                break;
            }
        }
        let Some(number) = found else { return Ok((None, Rerun::OldHead)) };
        let mut id = None;
        let what = match &rerun.pressed {
            None => What::All,
            Some(pressed) => {
                let newest = github.newest_posted(&head, &pressed.name).await?;
                let Some((_, newest)) = newest.filter(|(newest, _)| *newest == pressed.id) else {
                    return Ok((Some(number), Rerun::Covered));
                };
                id = Some(newest);
                What::of(&pressed.name).unwrap_or(What::All)
            }
        };
        if let Some(doing) = self.reruns.looking(&name, number, &head)
            && let Some(open) = runs.iter().find(|l| l.run.about.scope == Scope::Pull(number)).filter(|l| l.run.outcome.is_none())
        {
            // A check of the round that is going on is an answer already: that round won't give another.
            let this = crate::pipeline::external_id(open.run.about.files.as_str());
            let answered = id.is_some_and(|id| {
                id.starts_with(&format!("{this} ")) && !is_running(&id) && with_round(without_round(&id), open.run.about.round) == id
            });
            if !answered && doing.covers(&what) {
                return Ok((Some(number), Rerun::Running));
            }
        }
        if self.reruns.ask(&name, number, head, what) {
            return Ok((Some(number), Rerun::Waits));
        }
        let queued = self.look_again(job, number, rerun.receipt);
        Ok((Some(number), if queued { Rerun::Queued } else { Rerun::Busy }))
    }

    /// Queues a look at the pull request for what was asked of it; false when the queue takes no more.
    pub(super) fn look_again(&self, job: &Job, number: u64, receipt: i64) -> bool {
        let pull = PullJob { number, push_time: None, receipt };
        let queued = self.queue.push(Job { kind: Kind::Pull(pull), ..job.clone() });
        if !queued {
            self.reruns.forget(&job.repository.to_string(), number);
            tracing::warn!(repository = %job.repository, number, "no room for a re-run: it is dropped");
        }
        queued
    }

    /// What was asked of this look at `head` and has no answer yet: then a check that is there is no reason to stop.
    pub(super) fn wanted(&self, job: &Job, head: &Sha) -> bool {
        let Kind::Pull(pull) = &job.kind else { return false };
        self.reruns.asked(&job.repository.to_string(), pull.number, head).is_some_and(|asked| asked.round.is_none())
    }

    /// The round of `about`'s files to run, when there is a first one already, and what it keeps of the one before:
    /// the newest, or with a question that has no answer yet and the newest at its end, the next.
    pub(super) async fn round(&self, repository: &str, number: u64, head: &Sha, about: &NewRun) -> Result<(i32, Option<Again>), Error> {
        let Some(at) = &about.head else { return Ok((1, None)) };
        let same = |l: &Listed| l.run.about.scope == about.scope && l.run.about.files == about.files;
        let runs = self.runs.at_head(repository, at).await.map_err(Error::Runs)?;
        let runs: Vec<Listed> = runs.into_iter().filter(same).collect();
        let newest = runs.iter().max_by_key(|l| l.run.about.round);
        let last = newest.map_or(1, |l| l.run.about.round);
        let ended = newest.is_some_and(|l| l.run.outcome.is_some());
        let asked = self.reruns.asked(repository, number, head);
        let round = match &asked {
            Some(asked) => match asked.round {
                Some(round) => round,
                None if ended => last.checked_add(1).unwrap_or(last),
                None => last,
            },
            None => last,
        };
        if asked.is_some() {
            self.reruns.answers(repository, number, round);
        }
        // Resumed after a restart, nobody knows any more what was asked: all that didn't pass.
        let what = asked.map_or(What::All, |asked| asked.what);
        let before = runs.into_iter().filter(|l| l.run.about.round < round).max_by_key(|l| l.run.about.round);
        Ok((round, before.map(|l| Again { what, before: l.jobs.into_iter().map(|(job, _)| job).collect() })))
    }

    /// Covers the verdict of the round before by one that says the run goes on again. Best effort: it only shows.
    pub(super) async fn show_running(&self, github: &crate::api::InstallationApi<'_>, head: &Sha, id: &str, round: i32, began: i64) {
        let shown = crate::lock::Verdict::new(
            crate::lock::Conclusion::Neutral,
            "Running again",
            "Someone asked for this again. mek runs the jobs that were asked for and keeps the other answers.",
        );
        if let Err(error) = github.post_running(head, crate::pipeline::VERDICT, &running(id, round), &shown, Some(began)).await {
            tracing::warn!(%error, "could not show that a run goes on again");
        }
    }

    /// The look is at its end: what was asked meanwhile gets the next.
    pub(super) fn looked(&self, job: &Job, number: u64, look: crate::rerun::Looking<'_>, outcome: Option<Outcome>) {
        if !look.done() {
            return;
        }
        if outcome == Some(Outcome::Closed) {
            self.reruns.forget(&job.repository.to_string(), number);
        } else {
            self.look_again(job, number, crate::time::unix_ms(&*self.clock));
        }
    }
}
