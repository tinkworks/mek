//! Whether a local answer was right (#431): mek does the job itself once the verdict is posted, and takes the answer back
//! when its own run disagrees (docs/design.md, "Answers from the owner's machine").
//!
//! The run that checks is a run of its own ([`NewRun::checking`]), which posts nothing. It is open before the worker knows of
//! it, so a deploy in the middle of it is resumed. A failure in any run takes back every local answer with the same inputs
//! ([`pipeline`]'s `contradicted`), and each run that has one is looked at here.

use super::post::On;
use super::split::Part;
use super::{Pipeline, Subject, Worker};
use crate::api::{Error, Sha};
use crate::lock::{Conclusion, Verdict};
use crate::pipeline::{self, VERDICT};
use crate::queue::{Job, Kind};
use crate::stages::Stages;
use crate::time;
use mek_core::retry::{Sleeper, Verdict as Retry};
use mek_runs::{NewRun, Opened, Run, RunId, Scope};
use serde_json::json;

/// A local answer that nobody has contradicted.
fn unchecked(job: &mek_runs::Job) -> bool {
    job.local_from.is_some() && !job.taken_back
}

fn taken_back(job: &mek_runs::Job) -> bool {
    job.local_from.is_some() && job.taken_back
}

impl<S: Sleeper> Worker<S> {
    /// Opens the run that checks the local answers among `jobs`, `run`'s, and queues it. Best effort: the verdict, posted
    /// beside this, doesn't wait for it.
    pub(super) async fn check_later(&self, job: &Job, run: &Run, jobs: &[mek_runs::Job]) {
        let Some(about) = NewRun::checking(run).filter(|_| jobs.iter().any(unchecked)) else { return };
        let opened = async { self.runs.open(*self.boot.get_or_try_init(|| self.runs.boot()).await?, &about).await };
        match opened.await {
            Ok(Opened::New(_) | Opened::Mine(_)) => {
                if !self.look_at_local(job, run.id) {
                    self.end_check(run.id, "Not checked: too many others waited.").await;
                }
            }
            // It has ended, or another mek has it.
            Ok(Opened::Known(_)) => {}
            Err(error) => tracing::warn!(repository = %job.repository, run = run.id, %error, "a local answer isn't checked"),
        }
    }

    /// Queues a look at the local answers of `run`, in `job`'s repository; false when too many wait.
    pub(super) fn look_at_local(&self, job: &Job, run: RunId) -> bool {
        let queued = self.queue.push(Job { kind: Kind::Local(run), ..job.clone() });
        if !queued {
            tracing::warn!(repository = %job.repository, run, "no room to look at a run's local answers");
        }
        queued
    }

    pub(super) async fn look_local(&self, job: &Job, run: RunId) {
        let repository = &job.repository;
        let try_once = |_| async {
            let stages = Stages::picked("local answers", None, &*self.clock);
            self.timed(self.check_local(job, run, &stages), &stages).await
        };
        let why = match self.retry.run(try_once, |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop }).await {
            Ok(became) => {
                tracing::info!(%repository, run, became, "looked at a run's local answers");
                "Not checked: the answers were taken back before."
            }
            Err(error) => {
                tracing::warn!(%repository, run, %error, "could not check a run's local answers");
                "Not checked: GitHub or mek's store failed too often."
            }
        };
        // Whatever came of it: nothing else ends this run.
        self.end_check(run, why).await;
    }

    /// Ends the run that checks `run`, unless it has ended or another mek has it.
    pub(super) async fn end_check(&self, run: RunId, why: &str) {
        let held = async {
            let boot = *self.boot.get_or_try_init(|| self.runs.boot()).await?;
            let Some(about) = self.runs.look(run).await?.and_then(|(run, _)| NewRun::checking(&run)) else { return Ok(None) };
            Ok::<_, mek_runs::Error>(match self.runs.open(boot, &about).await? {
                Opened::New(held) | Opened::Mine(held) => Some(held),
                Opened::Known(_) => None,
            })
        };
        match held.await {
            Ok(Some(held)) => self.end_left(held, why).await,
            Ok(None) => {}
            Err(error) => tracing::warn!(run, %error, "couldn't end the check of a run's local answers"),
        }
    }

    async fn check_local(&self, job: &Job, run: RunId, stages: &Stages) -> Result<&'static str, Error> {
        let Some((about, jobs)) = self.runs.look(run).await.map_err(Error::Runs)? else { return Ok("there is no such run") };
        let local: Vec<&mek_runs::Job> = jobs.iter().filter(|job| unchecked(job)).collect();
        let checked = if local.is_empty() { None } else { self.run_again(job, &about, &local, stages).await? };
        let jobs = self.runs.look(run).await.map_err(Error::Runs)?.map_or_else(Vec::new, |(_, jobs)| jobs);
        let wrong: Vec<&mek_runs::Job> = jobs.iter().filter(|job| taken_back(job)).collect();
        if wrong.is_empty() {
            return Ok("nothing contradicts them");
        }
        self.tell(job, &about, &wrong, checked.unwrap_or(run)).await
    }

    /// Runs `local`, jobs of `run` with a local answer, on mek's machines: together where that can be, as in a pipeline.
    async fn run_again(&self, job: &Job, run: &Run, local: &[&mek_runs::Job], stages: &Stages) -> Result<Option<RunId>, Error> {
        let (Some(about), Scope::Pull(number), Some(head)) = (NewRun::checking(run), run.about.scope, &run.about.head) else {
            return Ok(None);
        };
        let github = self.github.installation(job.installation, &job.repository).await?;
        let (head, merge) = (Sha::of(head), Sha::of(&run.about.files));
        // These functions read the merge's files only, so the target's commit is none of their inputs.
        let files = Pipeline { source: program(local), base: merge.clone(), merge };
        let part =
            Part { round: about.round, fresh: false, changed: Vec::new(), only: local.iter().filter_map(|job| job.inputs).collect() };
        let subject = Subject {
            head: &head,
            repository_id: run.about.repository.id,
            scope: run.about.scope,
            change: json!({ "number": number, "labels": [] }),
            // Only a pull request from the repository itself takes a local answer.
            own: true,
            below: None,
            proof: None,
            note: None,
            push: false,
            part: Some(&part),
        };
        let mirror = self.run_mirror(&github, job, &files).await;
        let (checked, _, _) = self.open_and_run(&github, job, &subject, (&files, &mirror), None, stages).await?;
        Ok(Some(checked))
    }

    /// The answers of `wrong`, jobs of `run`, were taken back. An open pull request is looked at again: the next round of its
    /// files does these jobs on mek's machines, and its verdict takes the place of the one that counted them. On a closed one
    /// nothing can be done but to say so. `checked` is the run to read about it.
    async fn tell(&self, job: &Job, run: &Run, wrong: &[&mek_runs::Job], checked: RunId) -> Result<&'static str, Error> {
        let (Scope::Pull(number), Some(at)) = (run.about.scope, &run.about.head) else { return Ok("no pull request") };
        let listed = self.runs.at_head(&job.repository.to_string(), at).await.map_err(Error::Runs)?;
        let newest = listed.iter().map(|l| &l.run).filter(|r| r.about.scope == run.about.scope).map(|r| r.id).max();
        if newest != Some(run.id) {
            return Ok("taken back, and a newer run speaks for the commit");
        }
        let github = self.github.installation(job.installation, &job.repository).await?;
        let (pull, head) = (github.pull(number).await?, Sha::of(at));
        if pull.head != head {
            return Ok("taken back, and the pull request has a newer commit");
        }
        if pull.open {
            self.look_again(job, number, time::unix_ms(&*self.clock));
            return Ok("taken back: the pull request is looked at again");
        }
        let counted: Vec<&mek_runs::Job> = wrong.iter().filter(|job| !job.advisory()).copied().collect();
        if counted.is_empty() {
            return Ok("taken back, and only advisory jobs had them");
        }
        let id = format!("{} taken back", pipeline::external_id(run.about.files.as_str()));
        let mut verdict = after_the_end(&counted);
        verdict.details = self.run_page(&job.repository.to_string(), checked);
        let on = On { repository: run.about.repository.id, at: &head, name: VERDICT };
        self.post_once(&github, job, on, &id, &verdict, false).await?;
        Ok("taken back after the pull request was closed")
    }
}

/// The pipeline that calls `local`'s functions as they were called.
fn program(local: &[&mek_runs::Job]) -> String {
    let (mut checks, mut calls) = (Vec::new(), Vec::new());
    for job in local {
        let options = pipeline::options_of(&job.arguments).cloned().unwrap_or_default();
        if options.contains_key("on") {
            calls.push(format!("{}({})", job.function, serde_json::Value::Object(options)));
        } else {
            let mut check = options;
            check.insert("function".to_owned(), json!(job.function));
            checks.push(serde_json::Value::Object(check));
        }
    }
    let machines = checks.chunks(mek_machines::job::MAX_PARTS).map(|checks| format!("together({})", json!({ "checks": checks })));
    let calls: Vec<String> = machines.chain(calls).collect();
    format!("await Promise.all([{}]);", calls.join(", "))
}

/// What a closed pull request's commit says: whether it was merged or not, nothing judges it again.
fn after_the_end(wrong: &[&mek_runs::Job]) -> Verdict {
    let mut functions: Vec<&str> = wrong.iter().map(|job| job.function.as_str()).collect();
    functions.sort_unstable();
    functions.dedup();
    let lines: Vec<String> = wrong
        .iter()
        .map(|job| {
            let signer = job.answer.as_ref().and_then(|answer| answer.value["signer"].as_str()).unwrap_or("a key without a name");
            format!("- `{}`: passed by a local answer that `{}` signed.", job.function, signer.replace('`', "'"))
        })
        .collect();
    Verdict::new(
        Conclusion::Failure,
        format!("Taken back after the pull request was closed: {}", functions.join(", ")),
        format!(
            "This commit was green by an answer that mek's own run on the same files contradicts:\n\n{}\n\nIf the pull request was \
             merged, its change is in the target with this failure: mek undoes nothing. The signer's next answers for these files \
             don't count until mek's own run passes.",
            lines.join("\n")
        ),
    )
}
