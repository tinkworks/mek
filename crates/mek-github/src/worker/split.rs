//! Finding the pull request that broke a red group of the merge queue ([`crate::split`] has the rules).

use super::post::On;
use super::{Pipeline, Subject, Worker};
use crate::api::{Error, InstallationApi, Pull, Sha};
use crate::group::queues::{Asked, Line};
use crate::lock::{Conclusion, JUDGE, Verdict};
use crate::pipeline::{self, VERDICT};
use crate::queue::{GroupJob, Job};
use crate::split::{Next, Split, failed, went};
use crate::stages::Stages;
use crate::time;
use mek_core::retry::{Sleeper, Verdict as Retry};
use mek_runs::{RunId, Scope};
use serde_json::json;
use std::collections::BTreeMap;

/// The check on the named pull request's own commit. Not `mek / <job>`, whose "Re-run" runs a job, and grey: it is no
/// answer on the pull request, whose next group may be another, and nothing would turn a red one green.
const CHECK: &str = "mek: merge queue";

/// What the runs of a group's parts have in common; also of the run that checks local answers ([`super::local`]).
pub(super) struct Part {
    /// The round of these runs, which no other has: two groups can share a part and change different files.
    pub(super) round: i32,
    /// Whether they reuse no earlier answer.
    pub(super) fresh: bool,
    /// What the whole group changes.
    pub(super) changed: Vec<String>,
    /// The inputs its jobs may have; empty: any.
    pub(super) only: Vec<mek_runs::Inputs>,
}

/// How long a split may take in all, its retries included, before no further part is judged: it keeps a place that other
/// checks of the repository wait for, and whoever wants to know has the red verdict.
const LIMIT_MS: i64 = 5 * 60 * 1000;

/// The split of one group, and what it has learned.
struct Group<'a> {
    github: &'a InstallationApi<'a>,
    repository_id: u64,
    line: &'a Line,
    source: String,
    /// The runs of the parts, and those of a part judged a second time.
    part: Part,
    again: Part,
    /// The jobs at each point judged so far; the last is the group's own run.
    jobs: BTreeMap<usize, Vec<mek_runs::Job>>,
    /// The same, of the second time.
    jobs_again: BTreeMap<usize, Vec<mek_runs::Job>>,
    /// When to stop, in milliseconds since the Unix epoch.
    until: i64,
}

/// What the split of one job came to.
enum Found {
    /// The job passes before this point and fails at it.
    Step(usize),
    BaseFails,
    NoAnswer,
    Unsure,
    OutOfTime,
}

impl<S: Sleeper> Worker<S> {
    /// Names the pull request that broke a group of several whose red verdict was just posted: in that verdict, and on
    /// the pull request. Best effort: the group is red whatever comes of this, and a mek that stops in the middle of it
    /// leaves it at that.
    pub(super) async fn split_group(&self, job: &Job, group: &GroupJob) {
        let (repository, head) = (&job.repository, group.candidate.head.as_str());
        let until = time::unix_ms(&*self.clock).saturating_add(LIMIT_MS);
        let tried = self
            .retry
            .run(
                |_| async {
                    let stages = Stages::picked("split", None, &*self.clock);
                    self.timed(self.try_split(job, group, until, &stages), &stages).await
                },
                |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop },
            )
            .await;
        match tried {
            Ok(None) => {}
            Ok(Some(said)) => tracing::info!(%repository, head, said, "split a red merge group"),
            Err(error) => {
                tracing::warn!(%repository, head, %error, "could not split a red merge group");
                self.end_group(repository, &group.candidate.head, super::GAVE_UP).await;
            }
        }
    }

    /// What the group's verdict now says of it; `None` when there is nothing to split. Safe to repeat: the runs of the
    /// parts that were judged are found again.
    pub(super) async fn try_split(&self, job: &Job, group: &GroupJob, until: i64, stages: &Stages) -> Result<Option<String>, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let repository = github.repository().await?;
        let (queue, candidate) = (&group.queue, &group.candidate);
        let name = job.repository.to_string();
        let asked = Asked { github: &github, runs: &*self.runs, repository: &name, default_branch: &repository.default_branch };
        let Some(line) = queue.confirm(&asked, candidate).await? else { return Ok(None) };
        let (several, head) = (line.merges.len(), Sha::of(&candidate.head));
        if Split::new(several).is_none() {
            return Ok(None);
        }
        let runs = self.runs.at_head(&name, &candidate.head).await.map_err(Error::Runs)?;
        let red = runs.into_iter().map(|listed| listed.run).find(|run| {
            matches!(run.about.scope, Scope::Group(_))
                && run.about.files == candidate.head
                && run.outcome.is_some_and(|outcome| outcome != mek_runs::Outcome::Cancelled)
        });
        // None for the check on `Cargo.lock` alone, which has no run.
        let Some(red) = red else { return Ok(None) };
        let Some((_, jobs)) = self.runs.look(red.id).await.map_err(Error::Runs)? else { return Ok(None) };
        let suspects: Vec<mek_runs::Job> = failed(&jobs).cloned().collect();
        let Some((round, second)) = rounds(red.id).filter(|_| !suspects.is_empty()) else { return Ok(None) };
        let file = github.file("reading the pipeline", &line.base, pipeline::FILE, pipeline::MAX_SOURCE).await?;
        let Some(Ok(source)) = pipeline::source(file) else { return Ok(None) };
        let changed = github.changed_files(&line.base, &head).await?;
        let mut split = Group {
            github: &github,
            repository_id: repository.id,
            line: &line,
            source,
            part: Part { round, fresh: false, changed: changed.clone(), only: Vec::new() },
            again: Part { round: second, fresh: true, changed, only: Vec::new() },
            jobs: BTreeMap::from([(several, jobs.clone())]),
            jobs_again: BTreeMap::new(),
            until,
        };

        // One job is enough to name one: the next is asked only where the one before named nobody.
        let mut said = None;
        for like in &suspects {
            let function = &like.function;
            let text = match self.find(job, &mut split, like, stages).await? {
                Found::Step(point) => {
                    said = Some(self.name_it(&split, &head, queue.newest(candidate), function, point).await?);
                    break;
                }
                Found::BaseFails => format!(
                    "Nothing in this group is named: `{function}` fails without it too, on {}, which the group was made on.",
                    line.base
                ),
                Found::NoAnswer => {
                    format!("Nothing in this group is named: `{function}` had no answer on a part of the group.")
                }
                Found::Unsure => {
                    format!("Nothing in this group is named: `{function}` failed, and didn't when mek judged the same files again.")
                }
                Found::OutOfTime => {
                    said.get_or_insert_with(|| {
                        format!("Nothing in this group is named: looking for what broke `{function}` took too long.")
                    });
                    break;
                }
            };
            said.get_or_insert(text);
        }
        let Some(said) = said else { return Ok(None) };
        let note = format!("{said}\n\n{}", queue.members(&asked, candidate, &line).await?.summary());
        let verdict = pipeline::run_verdict_with_jobs(&red, &jobs, Some(&note));
        let on = On { repository: repository.id, at: &head, name: VERDICT };
        // Last, so that a try that fails before it is made again whole.
        self.post(&github, job, on, &pipeline::external_id(&head.to_string()), &verdict).await?;
        Ok(Some(said))
    }

    /// Splits the group for the job `like`.
    async fn find(&self, job: &Job, group: &mut Group<'_>, like: &mek_runs::Job, stages: &Stages) -> Result<Found, Error> {
        let Some(mut split) = Split::new(group.line.merges.len()) else { return Ok(Found::NoAnswer) };
        loop {
            let (point, again) = match split.next() {
                Next::Test(point) => (point, false),
                Next::Again(point) => (point, true),
                Next::Named(point) => return Ok(Found::Step(point)),
                Next::BaseFails => return Ok(Found::BaseFails),
                Next::Unsure => return Ok(Found::Unsure),
            };
            let known = if again { &group.jobs_again } else { &group.jobs };
            if !known.contains_key(&point) {
                if time::unix_ms(&*self.clock) >= group.until {
                    return Ok(Found::OutOfTime);
                }
                let part = if again { &group.again } else { &group.part };
                let run = self.judge_part(job, group, part, point, stages).await?;
                let jobs = self.runs.look(run).await.map_err(Error::Runs)?.map_or_else(Vec::new, |(_, jobs)| jobs);
                if again { &mut group.jobs_again } else { &mut group.jobs }.insert(point, jobs);
            }
            let known = if again { &group.jobs_again } else { &group.jobs };
            match known.get(&point).and_then(|jobs| went(jobs, like)) {
                Some(passed) if again => split.record_again(passed),
                Some(passed) => split.record(point, passed),
                None => return Ok(Found::NoAnswer),
            }
        }
    }

    /// Runs the pipeline on a part of the group: with no machine, as for any group of several, and no check.
    async fn judge_part(&self, job: &Job, group: &Group<'_>, part: &Part, point: usize, stages: &Stages) -> Result<RunId, Error> {
        let at = group.line.at(point);
        let files = Pipeline { source: group.source.clone(), base: group.line.base.clone(), merge: at.clone() };
        let subject = Subject {
            head: at,
            repository_id: group.repository_id,
            scope: Scope::Group(0),
            change: json!({ "number": null, "labels": [], "mergeGroup": true }),
            own: false,
            below: None,
            proof: None,
            note: None,
            push: false,
            part: Some(part),
        };
        let mirror = self.run_mirror(group.github, job, &files).await;
        let (run, _, _) = self.open_and_run(group.github, job, &subject, (&files, &mirror), None, stages).await?;
        Ok(run)
    }

    /// What to say of the step at `point`, which broke `function`; its pull request gets a check that says so. `newest` is
    /// the pull request that the queue says the group's own commit is.
    async fn name_it(&self, group: &Group<'_>, head: &Sha, newest: Option<u64>, function: &str, point: usize) -> Result<String, Error> {
        let (at, before) = (group.line.at(point), group.line.at(point.saturating_sub(1)));
        let newest = newest.filter(|_| at == head);
        let Some((number, pull)) = pull_of(group.github, at, newest).await? else {
            return Ok(format!(
                "**{at} broke this group:** `{function}` passes on the commit before it and fails with it. GitHub doesn't say which pull request that commit is."
            ));
        };
        let text = format!(
            "The merge queue tested this pull request in a group with others, as {head}, and `{function}` failed there. mek judged parts of \
             the group to see why: `{function}` passes on {before}, and fails on the commit after it, {at}, which is this pull request's.\n\n\
             The check `{VERDICT}` on {head} has what the job said."
        );
        let verdict = Verdict::new(Conclusion::Neutral, format!("Broke a merge group: {function}"), text);
        let (on, id) = (On { repository: group.repository_id, at: &pull.head, name: CHECK }, format!("{JUDGE} split {head}"));
        if self.newest_check(group.github, on).await?.as_deref() != Some(&id) {
            // Not where the queue reads: that is the group's commit.
            self.recorded(on, &id, group.github.post_check(on.at, on.name, &id, &verdict, None)).await?;
        }
        Ok(format!("**#{number} broke this group:** `{function}` passes on the part of the group before it and fails with it ({at})."))
    }
}

/// The rounds of the two kinds of runs of the parts of the group whose red run is `red`: after the first, and no other
/// group's.
pub(super) fn rounds(red: RunId) -> Option<(i32, i32)> {
    let first = i32::try_from(red).ok()?.checked_mul(2)?;
    Some((first, first.checked_add(1)?))
}

impl Line {
    /// The commit at a point of a split: the base, then the group's.
    fn at(&self, point: usize) -> &Sha {
        point.checked_sub(1).and_then(|n| self.merges.get(n)).unwrap_or(&self.base)
    }
}

/// The pull request that the queue's commit `at` lands, by GitHub's own data: the one open pull request whose newest
/// commit `at` merges, as its second parent, or `newest`. The commit's message isn't asked: where the queue rebases, its
/// author wrote it. So a squash in the middle of a group, and a rebase's, has no name.
async fn pull_of(github: &InstallationApi<'_>, at: &Sha, newest: Option<u64>) -> Result<Option<(u64, Pull)>, Error> {
    let merged = match said(github.parents(at).await)?.as_deref() {
        Some([_, of]) => Some(of.clone()),
        _ => None,
    };
    let number = match &merged {
        Some(of) => match said(github.pulls_at(of).await)?.as_deref() {
            Some([one]) => Some(*one),
            _ => None,
        },
        None => newest,
    };
    let Some(number) = number else { return Ok(None) };
    let pull = said(github.pull(number).await)?;
    let pull = pull.filter(|pull| pull.open && pull.into_default && merged.is_none_or(|of| of == pull.head));
    Ok(pull.map(|pull| (number, pull)))
}

/// An answer, or `None` for an error that stays.
fn said<T>(answer: Result<T, Error>) -> Result<Option<T>, Error> {
    match answer {
        Ok(answer) => Ok(Some(answer)),
        Err(error) if error.is_transient() => Err(error),
        Err(_) => Ok(None),
    }
}
