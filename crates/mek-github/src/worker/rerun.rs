//! Acting on "Re-run" (`crate::rerun` has the rules): finds the pull request, and has it looked at again.

use super::post::On;
use super::{Outcome, Worker};
use crate::api::{Error, InstallationApi, MAX_WAIT, Sha};
use crate::pipeline::{VERDICT, external_id};
use crate::queue::{Job, Kind, PullJob};
use crate::rerun::{Again, RerunJob, What, is_running, names, of_round, outdated, running, speaks, will_answer, without_round};
use mek_core::retry::{Sleeper, Verdict as Retry};
use mek_runs::{Commit, Listed, NewRun, Scope};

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

/// The pull request that a press on the check with this `id` belongs to (docs/design.md, "Which pull request").
async fn pull_of(github: &InstallationApi<'_>, runs: &[Listed], head: &Sha, id: Option<&str>) -> Result<Option<u64>, Error> {
    let of = |listed: &Listed| if let Scope::Pull(number) = listed.run.about.scope { Some(number) } else { None };
    let mut numbers: Vec<u64> = Vec::new();
    if let Some(number) = runs.iter().find(|l| id.is_some_and(|id| names(id, &l.run.about.files))).and_then(of) {
        let pull = github.pull(number).await?;
        if pull.open && pull.head == *head {
            return Ok(Some(number));
        }
    }
    for number in runs.iter().filter_map(of).chain(github.pulls_at(head).await?) {
        if !numbers.contains(&number) {
            numbers.push(number);
        }
    }
    let mut best: Option<(u8, u64)> = None;
    for number in numbers {
        let pull = github.pull(number).await?;
        if !pull.open || pull.head != *head {
            continue;
        }
        let named = pull.merge.as_ref().is_some_and(|merge| id.is_some_and(|id| id.split(' ').any(|word| word == merge.as_str())));
        let rank = if named { 0 } else { 2_u8.saturating_sub(u8::from(pull.into_default)) };
        if best.is_none_or(|(least, _)| rank < least) {
            best = Some((rank, number));
        }
    }
    Ok(best.map(|(_, number)| number))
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
            Err(error) => {
                if let Some(signature) = &rerun.suite {
                    self.suites.forget(signature);
                }
                tracing::error!(%repository, head, %error, "could not act on a re-run");
            }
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
        let (id, what) = match &rerun.pressed {
            // "All checks" names no pull request: the commit's verdict does.
            None => (github.newest_check(&head, VERDICT).await?, What::all()),
            Some(pressed) => match github.newest_posted(&head, &pressed.name).await? {
                Some((newest, id)) if newest == pressed.id => (Some(id), What::of(&pressed.name).unwrap_or_else(What::all)),
                _ => return Ok((None, Rerun::Covered)),
            },
        };
        let runs = self.runs.at_head(&name, &rerun.head).await.map_err(Error::Runs)?;
        let Some(number) = pull_of(&github, &runs, &head, id.as_deref()).await? else { return Ok((None, Rerun::OldHead)) };
        let newest = runs.iter().find(|l| l.run.about.scope == Scope::Pull(number));
        if let Some(open) = newest.filter(|l| l.run.outcome.is_none()) {
            let (looking, doing) = self.reruns.doing(&name, number, &head);
            match (will_answer(open, &doing, &what, id.as_deref()), looking) {
                (true, true) => return Ok((Some(number), Rerun::Running)),
                // An earlier look, or an earlier start of mek, left it open: it goes on, and that is the answer.
                (true, false) => return Ok((Some(number), self.queued(job, number, rerun.receipt))),
                (false, true) => {}
                // It stopped before its first job: nothing is decided yet, so the round can run this too.
                (false, false) if open.jobs.is_empty() => {
                    self.reruns.resumes(&name, number, &head, open.run.about.round, what);
                    return Ok((Some(number), self.queued(job, number, rerun.receipt)));
                }
                (false, false) => self.reruns.resumes(&name, number, &head, open.run.about.round, What::default()),
            }
        }
        if self.reruns.ask(&name, number, head, what) {
            return Ok((Some(number), Rerun::Waits));
        }
        Ok((Some(number), self.queued(job, number, rerun.receipt)))
    }

    fn queued(&self, job: &Job, number: u64, receipt: i64) -> Rerun {
        if self.look_again(job, number, receipt) { Rerun::Queued } else { Rerun::Busy }
    }

    /// Whether one of these `ids` of `mek` is an answer that holds now: not "Running again", and of the newest round of
    /// its files, as the store has it.
    pub(super) async fn answers_now(&self, job: &Job, head: &Sha, ids: &[String]) -> Result<bool, Error> {
        let Some(at) = Commit::new(head.as_str()) else { return Ok(true) };
        let runs = self.runs.at_head(&job.repository.to_string(), &at).await.map_err(Error::Runs)?;
        Ok(ids.iter().any(|id| !is_running(id) && speaks(&runs, id)))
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

    /// Opens the run of `about`, in the newest round of a pull request's files, or in a new one ([`Self::round`]): `about`'s
    /// round is then that one. Only a pull request's files have rounds; a push to main is always its own.
    pub(super) async fn open_round(
        &self,
        boot: mek_runs::Boot,
        repository: &str,
        subject: &super::Subject<'_>,
        about: &mut NewRun,
    ) -> Result<(mek_runs::Opened, Option<Again>), Error> {
        let mut opened = self.runs.open(boot, about).await.map_err(Error::Runs)?;
        let mut again = None;
        if subject.part.is_some() {
            // Its round is its own.
        } else if let Scope::Pull(number) = subject.scope {
            if matches!(opened, mek_runs::Opened::New(_)) {
                // New files: an ordinary run, also when someone asked for it again.
                self.reruns.answers(repository, number, 1);
            } else {
                (about.round, again) = self.round(repository, number, subject.head, about).await?;
                if about.round > 1 {
                    opened = self.runs.open(boot, about).await.map_err(Error::Runs)?;
                }
            }
        } else if matches!(subject.scope, Scope::Group(_)) {
            // A group is judged once, but a run that was stopped before its end is no verdict.
            while let mek_runs::Opened::Known(run) = opened
                && let Some((seen, _)) = self.runs.look(run).await.map_err(Error::Runs)?
                && seen.outcome == Some(mek_runs::Outcome::Cancelled)
                && let Some(next) = about.round.checked_add(1)
            {
                about.round = next;
                opened = self.runs.open(boot, about).await.map_err(Error::Runs)?;
            }
        }
        Ok((opened, again))
    }

    /// The round of `about`'s files to run, when there is a first one already, and what it keeps of the one before:
    /// the newest, or the next if the newest has ended and there is a question that has no answer yet, or a lockfile that
    /// another judge answered for, or an answer that was taken back, or it was stopped before its end.
    pub(super) async fn round(&self, repository: &str, number: u64, head: &Sha, about: &NewRun) -> Result<(i32, Option<Again>), Error> {
        let Some(at) = &about.head else { return Ok((1, None)) };
        let same = |l: &Listed| l.run.about.scope == about.scope && l.run.about.files == about.files;
        let runs = self.runs.at_head(repository, at).await.map_err(Error::Runs)?;
        let runs: Vec<Listed> = runs.into_iter().filter(same).collect();
        let newest = runs.iter().max_by_key(|l| l.run.about.round);
        let last = newest.map_or(1, |l| l.run.about.round);
        let ended = newest.is_some_and(|l| l.run.outcome.is_some());
        let mut asked = self.reruns.asked(repository, number, head);
        // Nobody waited for its end, so its open jobs have no answer. Now somebody does.
        if newest.is_some_and(|l| l.run.outcome == Some(mek_runs::Outcome::Cancelled))
            && asked.as_ref().is_none_or(|asked| asked.round == Some(last))
            && let Some(next) = last.checked_add(1)
        {
            // What was asked of a later round is asked again. The first round answers for no press.
            let what = asked.map_or_default(|asked| asked.what).and(if last > 1 { What::lost() } else { What::default() });
            self.reruns.begins(repository, number, head, next, what);
            asked = self.reruns.asked(repository, number, head);
        }
        // A look that goes on with an open round has its answer once that round has ended.
        if asked.as_ref().is_none_or(|asked| asked.round == Some(last))
            && ended
            && let Some(next) = last.checked_add(1)
            && newest.is_some_and(|l| l.jobs.iter().any(|(job, _)| outdated(job)))
        {
            self.reruns.begins(repository, number, head, next, What::default());
            asked = self.reruns.asked(repository, number, head);
        }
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
        // Resumed after a restart, nobody knows any more what was asked.
        let what = asked.map_or_else(What::lost, |asked| asked.what);
        let now = runs.iter().find(|l| l.run.about.round == round).map_or_default(|l| l.jobs.clone());
        let begun = now.into_iter().map(|(job, _)| job).filter(|job| job.answer.is_none()).collect();
        let before = runs.into_iter().filter(|l| l.run.about.round < round).max_by_key(|l| l.run.about.round);
        Ok((round, before.map(|l| Again { what, before: of_round(l, crate::time::unix_ms(&*self.clock)), begun })))
    }

    /// Covers the verdict that the commit shows by one that says the run goes on again, before any job of the round
    /// starts: an error stops the look. A first run covers only a verdict of its own files, which a mek without its
    /// memory can find.
    pub(super) async fn show_running(
        &self,
        github: &InstallationApi<'_>,
        head: &Sha,
        (run, about): (mek_runs::RunId, &NewRun),
        shown: Option<&str>,
        began: Option<i64>,
    ) -> Result<(), Error> {
        let verdict = external_id(about.files.as_str());
        let id = running(&verdict, about.round);
        if shown == Some(id.as_str()) || (about.round == 1 && shown.map(without_round) != Some(&verdict)) {
            return Ok(());
        }
        let mut shown = crate::lock::Verdict::new(
            crate::lock::Conclusion::Neutral,
            "Running again",
            "Someone asked for this again, or an earlier run was stopped before its end, or mek has a new judge for `Cargo.lock`, \
             or took back a local answer that its own run contradicts. \
             mek runs the jobs this is about and keeps the other answers.",
        );
        shown.details = self.run_page(&about.repository.name, run);
        let on = On { repository: about.repository.id, at: head, name: VERDICT };
        self.recorded(on, &id, github.post_running(head, VERDICT, &id, &shown, began)).await
    }

    /// The look is at its end: what was asked meanwhile gets the next. One without an `outcome` failed: what was asked
    /// stays for the next event, rather than try a GitHub that fails again and again.
    pub(super) fn looked(&self, job: &Job, number: u64, look: crate::rerun::Looking<'_>, outcome: Option<Outcome>) {
        if outcome.is_none() || !look.done() {
            return;
        }
        if outcome == Some(Outcome::Closed) {
            self.reruns.forget(&job.repository.to_string(), number);
        } else {
            self.look_again(job, number, crate::time::unix_ms(&*self.clock));
        }
    }
}
