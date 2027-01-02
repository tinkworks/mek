//! In-memory [`Store`], for tests: the same rules as Postgres, and nothing left after a restart.

use crate::{
    Answer, Boot, Call, Commit, Contradicted, Dated, Disagreements, Ending, Error, Found, Held, Job, JobId, LOG_LIFE, Listed, LocalAnswer,
    LocalId, Log, MAX_AT_HEAD, MAX_ATTEMPTS, MAX_JOBS, MAX_RECENT, MAX_REPOSITORIES, NewRun, Opened, Outcome, Run, RunId, RunOf, Scope,
    Seen, Store, Times, Timing, Trace, cant_contradict, check_note, no_such_job, no_such_run, nothing_to_take_back, shown, stored_trace,
    verdict,
};
use mek_core::cache::BoxFut;
use mek_core::clock::{SharedClock, lock};
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

#[derive(Default)]
pub struct MemStore {
    inner: Mutex<Inner>,
    /// Gives runs and jobs their [`Times`]; without one they have none.
    clock: Option<SharedClock>,
}

impl MemStore {
    /// A store that keeps when runs and jobs began and ended, by `clock`.
    pub fn with_clock(clock: SharedClock) -> MemStore {
        MemStore { inner: Mutex::default(), clock: Some(clock) }
    }

    /// Now, in milliseconds since the Unix epoch, if the store keeps time.
    fn now(&self) -> Option<i64> {
        self.clock.as_ref().map(|clock| i64::try_from(clock.unix().as_millis()).unwrap_or(i64::MAX))
    }
}

impl MemStore {
    /// The store, without the logs that were written [`LOG_LIFE`] ago or earlier.
    fn inner(&self) -> MutexGuard<'_, Inner> {
        let mut inner = lock(&self.inner);
        let life = i64::try_from(LOG_LIFE.as_millis()).unwrap_or(i64::MAX);
        if let Some(oldest) = self.now().map(|now| now.saturating_sub(life)) {
            for entry in inner.runs.values_mut().flat_map(|row| &mut row.jobs).filter(|e| e.log_ms.is_some_and(|at| at <= oldest)) {
                if let Some(log @ Log::Text(_)) = entry.job.answer.as_mut().and_then(|answer| answer.log.as_mut()) {
                    *log = Log::Expired;
                }
            }
        }
        inner
    }
}

#[derive(Default)]
struct Inner {
    runs: BTreeMap<RunId, Row>,
    jobs: i64,
    boots: i32,
    locals: BTreeMap<LocalId, Local>,
}

/// What one signer was contradicted about.
#[derive(Default)]
struct Wrong {
    name: String,
    /// Each with its repository's number.
    inputs: std::collections::BTreeSet<(u64, [u8; 32])>,
}

struct Local {
    answer: LocalAnswer,
    taken_back: bool,
    /// The job that showed it to be wrong.
    contradicted_by: Option<JobId>,
}

struct Row {
    run: Run,
    times: Times,
    epoch: i32,
    /// In the order of the calls.
    jobs: Vec<Entry>,
    /// In the order of the attempts.
    traces: Vec<Trace>,
}

struct Entry {
    key: [u8; 32],
    /// The start of mek that last called for it.
    called: i32,
    job: Job,
    times: Times,
    /// When the log of its answer was written, by the job that ran.
    log_ms: Option<i64>,
    /// What each attempt started outside mek.
    started: BTreeMap<i16, String>,
}

impl Entry {
    /// Marks the job ended at `now` the first time it has an answer.
    fn answered(&mut self, now: Option<i64>) {
        if self.job.answer.is_some() && self.times.ended_ms.is_none() {
            self.times.ended_ms = now;
        }
    }
}

impl Inner {
    fn held(&mut self, held: Held) -> Result<&mut Row, Error> {
        let row = self.runs.get_mut(&held.run).filter(|row| row.epoch == held.epoch).ok_or(Error::Lost)?;
        if row.run.outcome.is_some() { Err(Error::Ended) } else { Ok(row) }
    }

    /// The newest answer that a job of `repository` and `scope` may use.
    fn answer(&self, call: &Call, repository: u64, scope: Scope) -> Option<(JobId, Answer)> {
        let inputs = call.inputs?;
        let runs = self.runs.values().filter(|row| row.run.about.repository.id == repository);
        let jobs = runs.flat_map(|row| row.jobs.iter().map(move |entry| (&row.run.about, &entry.job)));
        let below = |about: &NewRun| {
            call.below.as_ref().is_some_and(|b| about.scope == Scope::Pull(b.number) && about.head.as_ref() == Some(&b.head))
        };
        jobs.filter(|(about, job)| {
            let first = job.answer_from.is_none() && job.local_from.is_none() && !job.taken_back;
            let whose = about.scope;
            job.inputs == Some(inputs) && first && (!job.machine || whose == Scope::Main || whose == scope || below(about))
        })
        .filter_map(|(_, job)| Some((job.id, job.answer.clone().filter(|a| a.outcome == Outcome::Passed)?)))
        .max_by_key(|(id, _)| *id)
    }

    /// The answer that the call's proof run has for it, for a group of that pull request ([`Call::proved_by`]).
    fn proved(&self, call: &Call, repository: u64, scope: Scope) -> Option<(JobId, Answer)> {
        let (Scope::Group(number), Some(proof)) = (scope, call.proof) else { return None };
        let row = self.runs.get(&proof)?;
        let about = &row.run.about;
        if about.repository.id != repository || about.scope != Scope::Pull(number) || row.run.outcome != Some(Outcome::Passed) {
            return None;
        }
        let entry = row.jobs.iter().find(|e| e.key == call.key)?;
        let job = &entry.job;
        let first = job.answer_from.is_none() && job.local_from.is_none() && !job.taken_back;
        let answer = job.answer.clone().filter(|a| a.outcome == Outcome::Passed)?;
        (first && job.machine && job.inputs == call.inputs).then_some((job.id, answer))
    }

    /// The newest local answer that passed and that a job of `repository` and `scope` may use.
    fn local(&self, call: &Call, repository: u64, scope: Scope) -> Option<(LocalId, Answer)> {
        let inputs = call.inputs.filter(|_| call.local && scope != Scope::Main)?;
        let fits = |(_, Local { answer: local, taken_back, .. }): &(&LocalId, &Local)| {
            !taken_back
                && local.repository.id == repository
                && local.scope == scope
                && local.inputs == inputs
                && local.answer.outcome == Outcome::Passed
                && !self.locals.values().any(|other| {
                    let same = other.answer.signer == local.signer && other.answer.inputs == inputs;
                    same && other.answer.repository.id == repository && self.stands(other)
                })
        };
        self.locals.iter().rev().find(fits).map(|(id, local)| (*id, local.answer.answer.clone()))
    }

    /// Whether `local` was contradicted, and is still not [`Self::confirmed`].
    fn stands(&self, local: &Local) -> bool {
        local.contradicted_by.is_some() && !self.confirmed(local.answer.repository.id, local.answer.inputs)
    }

    /// Whether a machine's own answer for these inputs passed, in the repository.
    fn confirmed(&self, repository: u64, inputs: crate::Inputs) -> bool {
        let here = self.runs.values().filter(|row| row.run.about.repository.id == repository);
        here.flat_map(|row| &row.jobs).map(|e| &e.job).any(|job| {
            let own = job.machine && job.answer_from.is_none() && job.local_from.is_none() && !job.taken_back;
            own && job.inputs == Some(inputs) && job.answer.as_ref().is_some_and(|a| a.outcome == Outcome::Passed)
        })
    }

    fn contradict(&mut self, id: JobId) -> Result<Contradicted, Error> {
        let mut jobs = self.runs.values().flat_map(|row| row.jobs.iter().map(move |e| (&row.run.about, &e.job)));
        let (about, job) = jobs.find(|(_, job)| job.id == id).ok_or_else(|| no_such_job(id))?;
        let own = job.machine && job.answer_from.is_none() && job.local_from.is_none();
        let passed = job.answer.as_ref().is_some_and(|a| a.outcome == Outcome::Passed);
        let inputs = job.inputs.filter(|_| own && !passed).ok_or_else(|| cant_contradict(id))?;
        let (repository, scope) = (about.repository.id, about.scope);
        let confirmed = self.confirmed(repository, inputs);
        let (mut signers, mut wrong) = (std::collections::BTreeSet::new(), Vec::new());
        for (local, row) in &mut self.locals {
            let same = row.answer.repository.id == repository && row.answer.inputs == inputs;
            if !same || row.answer.answer.outcome != Outcome::Passed {
                continue;
            }
            if !row.taken_back && !confirmed {
                (row.taken_back, row.contradicted_by) = (true, Some(id));
            }
            if row.contradicted_by == Some(id) {
                wrong.push(*local);
            }
            if row.contradicted_by.is_some() && row.answer.scope == scope {
                signers.insert(row.answer.name().to_owned());
            }
        }
        let mut runs = Vec::new();
        for (run, row) in &mut self.runs {
            for job in row.jobs.iter_mut().map(|e| &mut e.job).filter(|j| j.local_from.is_some_and(|l| wrong.contains(&l))) {
                job.taken_back = true;
                runs.push(*run);
            }
        }
        runs.dedup();
        Ok(Contradicted { signers: signers.into_iter().collect(), runs })
    }

    fn disagreements(&self) -> Vec<Disagreements> {
        let mut by: BTreeMap<[u8; 32], Wrong> = BTreeMap::new();
        for local in self.locals.values().filter(|local| self.stands(local)) {
            let Wrong { name, inputs } = by.entry(local.answer.signer).or_default();
            local.answer.name().clone_into(name);
            inputs.insert((local.answer.repository.id, local.answer.inputs.0));
        }
        let count = |inputs: usize| i64::try_from(inputs).unwrap_or(i64::MAX);
        let mut all: Vec<_> =
            by.into_iter().map(|(signer, Wrong { name, inputs })| Disagreements { signer, name, inputs: count(inputs.len()) }).collect();
        all.sort_by_key(|d| std::cmp::Reverse(d.inputs));
        all
    }

    fn report_local(&mut self, answer: &LocalAnswer) -> Result<LocalId, Error> {
        answer.check()?;
        if let Some((id, known)) = self.locals.iter().find(|(_, known)| known.answer.receipt == answer.receipt) {
            return if known.answer.says_the_same(answer) { Ok(*id) } else { Err(crate::same_receipt_other_answer()) };
        }
        let id = self.locals.last_key_value().map_or(1, |(id, _)| id + 1);
        self.locals.insert(id, Local { answer: answer.clone(), taken_back: false, contradicted_by: None });
        Ok(id)
    }

    fn open(&mut self, boot: Boot, run: &NewRun, now: Option<i64>) -> Opened {
        let same = |row: &&Row| {
            let about = &row.run.about;
            (about.repository.id, about.scope, &about.files, about.round) == (run.repository.id, run.scope, &run.files, run.round)
        };
        if let Some(row) = self.runs.values().find(same) {
            let held = Held { run: row.run.id, epoch: row.epoch };
            let mine = row.run.outcome.is_none() && held.epoch == boot.0;
            return if mine { Opened::Mine(held) } else { Opened::Known(held.run) };
        }
        let id = self.runs.last_key_value().map_or(1, |(id, _)| id + 1);
        let run = Run { id, about: run.clone(), outcome: None, summary: None, timing: None };
        let row = Row { run, times: Times { started_ms: now, ended_ms: None }, epoch: boot.0, jobs: Vec::new(), traces: Vec::new() };
        self.runs.insert(id, row);
        Opened::New(Held { run: id, epoch: boot.0 })
    }

    fn call(&mut self, held: Held, call: &Call, now: Option<i64>) -> Result<Job, Error> {
        let row = self.held(held)?;
        if row.jobs.iter().filter(|e| e.called == held.epoch && e.key != call.key).count() >= MAX_JOBS {
            return Err(Error::TooManyJobs);
        }
        let (repository, scope) = (row.run.about.repository.id, row.run.about.scope);
        let known = row.jobs.iter().position(|e| e.key == call.key);
        if let Some(entry) = known.map(|n| &mut row.jobs[n]) {
            entry.called = held.epoch;
            if entry.job.answer.is_none() && entry.job.machine && entry.job.inputs != call.inputs {
                entry.job.inputs = None;
            }
            if entry.job.answer.is_some() || entry.job.machine {
                return Ok(entry.job.clone());
            }
        }
        let (answer_from, answer) = self.answer(call, repository, scope).or_else(|| self.proved(call, repository, scope)).unzip();
        let (local_from, answer) = match answer {
            Some(answer) => (None, Some(answer)),
            None => self.local(call, repository, scope).unzip(),
        };
        let log_ms = answer_from.and_then(|from| self.runs.values().flat_map(|row| &row.jobs).find(|e| e.job.id == from)?.log_ms);
        let next = self.jobs + 1;
        let row = self.held(held)?;
        let n = known.unwrap_or(row.jobs.len());
        if known.is_none() {
            let job = Job {
                id: next,
                function: call.function.clone(),
                arguments: call.arguments.clone(),
                machine: call.machine,
                inputs: call.inputs,
                attempt: 1,
                answer: None,
                answer_from: None,
                local_from: None,
                taken_back: false,
            };
            row.jobs.push(Entry {
                key: call.key,
                called: held.epoch,
                job,
                times: Times { started_ms: now, ended_ms: None },
                log_ms: None,
                started: BTreeMap::new(),
            });
        }
        let entry = &mut row.jobs[n];
        entry.log_ms = log_ms;
        let job = &mut entry.job;
        (job.machine, job.inputs, job.answer, job.answer_from, job.local_from) =
            (call.machine, call.inputs, answer, answer_from, local_from);
        entry.answered(now);
        let job = entry.job.clone();
        self.jobs = self.jobs.max(job.id);
        Ok(job)
    }

    fn finish(&mut self, held: Held, job: JobId, attempt: i16, answer: &Answer, now: Option<i64>) -> Result<Job, Error> {
        let row = self.held(held)?;
        let entry = row.jobs.iter_mut().find(|e| e.job.id == job).ok_or_else(|| no_such_job(job))?;
        let job = &mut entry.job;
        if job.answer.is_none() && job.attempt == attempt {
            if answer.outcome == Outcome::NoAnswer && attempt < MAX_ATTEMPTS {
                job.attempt += 1;
            } else {
                job.answer = Some(answer.clone());
                entry.log_ms = now;
            }
        }
        entry.answered(now);
        Ok(entry.job.clone())
    }

    fn note_started(&mut self, held: Held, job: JobId, attempt: i16, note: &str) -> Result<String, Error> {
        check_note(note)?;
        let row = self.held(held)?;
        let entry = row.jobs.iter_mut().find(|e| e.job.id == job).ok_or_else(|| no_such_job(job))?;
        Ok(entry.started.entry(attempt).or_insert_with(|| note.to_owned()).clone())
    }

    fn started(&self, job: JobId, attempt: i16) -> Option<String> {
        self.runs.values().flat_map(|row| &row.jobs).find(|e| e.job.id == job).and_then(|e| e.started.get(&attempt).cloned())
    }

    fn end(&mut self, held: Held, ending: Ending, summary: &str, now: Option<i64>) -> Result<Run, Error> {
        match self.held(held) {
            Ok(row) => {
                let called = row.jobs.iter().filter(|e| e.called == held.epoch);
                let jobs: Vec<_> = called.map(|e| (e.job.answer.as_ref().map(|a| a.outcome), e.job.taken_back, e.job.advisory())).collect();
                for entry in &mut row.jobs {
                    entry.job.answer.get_or_insert_with(Answer::cancelled);
                    entry.answered(now);
                }
                (row.run.outcome, row.run.summary) = (Some(verdict(ending, &jobs)), Some(shown(summary)));
                row.times.ended_ms = now;
                Ok(row.run.clone())
            }
            Err(Error::Ended) => Ok(self.runs[&held.run].run.clone()),
            Err(e) => Err(e),
        }
    }

    fn end_others(&mut self, boot: Boot, name: &str, scope: Scope, current: Option<&Commit>, why: &str, now: Option<i64>) -> Vec<RunId> {
        let left = |row: &&mut Row| {
            let about = &row.run.about;
            let its = about.repository.name.eq_ignore_ascii_case(name) && about.scope == scope;
            row.run.outcome.is_none() && row.epoch <= boot.0 && its && about.checks().is_none() && current != Some(&about.files)
        };
        let end = |row: &mut Row| {
            for entry in &mut row.jobs {
                entry.job.answer.get_or_insert_with(|| Answer::cancelled_for(why));
                entry.answered(now);
            }
            (row.run.outcome, row.run.summary) = (Some(Outcome::Cancelled), Some(shown(why)));
            (row.epoch, row.times.ended_ms) = (boot.0, now);
            row.run.id
        };
        self.runs.values_mut().filter(left).map(end).collect()
    }

    fn take_back(&mut self, id: JobId) -> Result<Vec<RunId>, Error> {
        let passed = |job: &&Job| job.id == id && job.answer.as_ref().is_some_and(|a| a.outcome == Outcome::Passed);
        let job =
            self.runs.values().flat_map(|row| row.jobs.iter().map(|e| &e.job)).find(passed).ok_or_else(|| nothing_to_take_back(id))?;
        if let Some(local) = job.local_from {
            if let Some(local) = self.locals.get_mut(&local) {
                local.taken_back = true;
            }
            let mut runs = Vec::new();
            for (run, row) in &mut self.runs {
                for job in row.jobs.iter_mut().map(|e| &mut e.job).filter(|j| j.local_from == Some(local)) {
                    job.taken_back = true;
                    runs.push(*run);
                }
            }
            runs.dedup();
            return Ok(runs);
        }
        let first = job.answer_from.unwrap_or(job.id);
        let mut runs = Vec::new();
        for (run, row) in &mut self.runs {
            for job in row.jobs.iter_mut().map(|e| &mut e.job).filter(|j| j.id == first || j.answer_from == Some(first)) {
                job.taken_back = true;
                runs.push(*run);
            }
        }
        runs.dedup();
        Ok(runs)
    }

    fn revoke_signers(&mut self, keep: &[[u8; 32]]) -> Vec<RunId> {
        let mut revoked = Vec::new();
        for (id, local) in &mut self.locals {
            if !keep.contains(&local.answer.signer) {
                local.taken_back = true;
                revoked.push(*id);
            }
        }
        let mut ended = Vec::new();
        for (run, row) in &mut self.runs {
            let open = row.run.outcome.is_none();
            for entry in row.jobs.iter_mut().filter(|e| e.job.local_from.is_some_and(|local| revoked.contains(&local))) {
                let job = &mut entry.job;
                if open {
                    (job.answer, job.local_from, job.taken_back) = (None, None, false);
                    entry.times.ended_ms = None;
                } else if !job.taken_back {
                    job.taken_back = true;
                    ended.push(*run);
                }
            }
        }
        ended.dedup();
        ended
    }

    fn take_over(&mut self, boot: Boot) -> Found {
        let open = self.runs.values_mut().filter(|row| row.run.outcome.is_none() && row.epoch <= boot.0);
        let take = |row: &mut Row| {
            row.epoch = boot.0;
            (Held { run: row.run.id, epoch: row.epoch }, row.run.clone())
        };
        Found { runs: open.map(take).collect(), unknown: Vec::new() }
    }

    fn at_head(&self, name: &str, head: &Commit) -> Vec<Listed> {
        let here = |row: &&Row| row.run.about.head.as_ref() == Some(head) && row.run.about.repository.name.eq_ignore_ascii_case(name);
        let listed = |row: &Row| Listed {
            run: row.run.clone(),
            times: row.times,
            jobs: row.jobs.iter().map(|e| (e.job.clone(), e.times)).collect(),
        };
        self.runs.values().rev().filter(here).take(MAX_AT_HEAD).map(listed).collect()
    }

    fn recent(&self, name: Option<&str>) -> Vec<Listed> {
        let here = |row: &&Row| name.is_none_or(|name| row.run.about.repository.name.eq_ignore_ascii_case(name));
        let listed = |row: &Row| Listed {
            run: row.run.clone(),
            times: row.times,
            jobs: row.jobs.iter().map(|e| (e.job.clone(), e.times)).collect(),
        };
        self.runs.values().rev().filter(here).take(MAX_RECENT).map(listed).collect()
    }

    fn one(&self, run: RunId) -> Option<Listed> {
        self.runs.get(&run).map(|row| Listed {
            run: row.run.clone(),
            times: row.times,
            jobs: row.jobs.iter().map(|e| (e.job.clone(), e.times)).collect(),
        })
    }

    fn repositories(&self) -> Vec<Dated> {
        let mut newest = BTreeMap::new();
        for row in self.runs.values().rev() {
            newest.entry(row.run.about.repository.name.to_lowercase()).or_insert(row);
        }
        let mut newest: Vec<&Row> = newest.into_values().take(MAX_REPOSITORIES).collect();
        newest.sort_by_key(|row| std::cmp::Reverse(row.run.id));
        newest.into_iter().map(|row| (row.run.clone(), row.times)).collect()
    }

    fn history(&self, name: Option<&str>, before: Option<RunId>, limit: usize) -> Vec<Dated> {
        let here = |row: &&Row| name.is_none_or(|name| row.run.about.repository.name.eq_ignore_ascii_case(name));
        let older = |row: &&Row| before.is_none_or(|before| row.run.id < before);
        let dated = |row: &Row| (row.run.clone(), row.times);
        self.runs.values().rev().filter(older).filter(here).take(limit.min(MAX_RECENT)).map(dated).collect()
    }

    fn record_timing(&mut self, run: RunId, timing: Timing) -> bool {
        let Some(row) = self.runs.get_mut(&run) else { return false };
        if row.run.timing.is_some() {
            return false;
        }
        row.run.timing = Some(timing);
        true
    }

    fn record_trace(&mut self, run: RunId, trace: &Trace) -> Result<i32, Error> {
        stored_trace(trace)?;
        let traces = &mut self.runs.get_mut(&run).ok_or_else(|| no_such_run(run))?.traces;
        let at = traces.iter().position(|kept| kept == trace).unwrap_or_else(|| {
            traces.push(trace.clone());
            traces.len() - 1
        });
        i32::try_from(at + 1).map_err(|e| Error::Store(e.to_string()))
    }
}

fn ready<'a, T: Send + 'a>(value: T) -> BoxFut<'a, T> {
    Box::pin(std::future::ready(value))
}

impl Store for MemStore {
    fn boot(&self) -> BoxFut<'_, Result<Boot, Error>> {
        let mut inner = self.inner();
        inner.boots += 1;
        ready(Ok(Boot(inner.boots)))
    }

    fn open<'a>(&'a self, boot: Boot, run: &'a NewRun) -> BoxFut<'a, Result<Opened, Error>> {
        ready(run.check().map(|()| self.inner().open(boot, run, self.now())))
    }

    fn take_over(&self, boot: Boot) -> BoxFut<'_, Result<Found, Error>> {
        ready(Ok(self.inner().take_over(boot)))
    }

    fn call<'a>(&'a self, held: Held, call: &'a Call) -> BoxFut<'a, Result<Job, Error>> {
        ready(self.inner().call(held, call, self.now()))
    }

    fn report_local<'a>(&'a self, answer: &'a LocalAnswer) -> BoxFut<'a, Result<LocalId, Error>> {
        ready(self.inner().report_local(answer))
    }

    fn finish<'a>(&'a self, held: Held, job: JobId, attempt: i16, answer: &'a Answer) -> BoxFut<'a, Result<Job, Error>> {
        ready(self.inner().finish(held, job, attempt, answer, self.now()))
    }

    fn end<'a>(&'a self, held: Held, ending: Ending, summary: &'a str) -> BoxFut<'a, Result<Run, Error>> {
        ready(self.inner().end(held, ending, summary, self.now()))
    }

    fn end_others<'a>(
        &'a self,
        boot: Boot,
        name: &'a str,
        scope: Scope,
        current: Option<&'a Commit>,
        why: &'a str,
    ) -> BoxFut<'a, Result<Vec<RunId>, Error>> {
        ready(Ok(self.inner().end_others(boot, name, scope, current, why, self.now())))
    }

    fn note_started<'a>(&'a self, held: Held, job: JobId, attempt: i16, note: &'a str) -> BoxFut<'a, Result<String, Error>> {
        ready(self.inner().note_started(held, job, attempt, note))
    }

    fn started(&self, job: JobId, attempt: i16) -> BoxFut<'_, Result<Option<String>, Error>> {
        ready(Ok(self.inner().started(job, attempt)))
    }

    fn take_back(&self, job: JobId) -> BoxFut<'_, Result<Vec<RunId>, Error>> {
        ready(self.inner().take_back(job))
    }

    fn contradict(&self, job: JobId) -> BoxFut<'_, Result<Contradicted, Error>> {
        ready(self.inner().contradict(job))
    }

    fn disagreements(&self) -> BoxFut<'_, Result<Vec<Disagreements>, Error>> {
        ready(Ok(self.inner().disagreements()))
    }

    fn revoke_signers<'a>(&'a self, keep: &'a [[u8; 32]]) -> BoxFut<'a, Result<Vec<RunId>, Error>> {
        ready(Ok(self.inner().revoke_signers(keep)))
    }

    fn look(&self, run: RunId) -> BoxFut<'_, Result<Option<Seen>, Error>> {
        let inner = self.inner();
        ready(Ok(inner.runs.get(&run).map(|row| (row.run.clone(), row.jobs.iter().map(|e| e.job.clone()).collect()))))
    }

    fn runs_of<'a>(&'a self, jobs: &'a [JobId]) -> BoxFut<'a, Result<BTreeMap<JobId, RunOf>, Error>> {
        let inner = self.inner();
        let of = |row: &Row| RunOf {
            run: row.run.id,
            main: row.run.about.scope == Scope::Main,
            open: row.run.outcome.is_none(),
            ended_ms: row.times.ended_ms,
        };
        let found = inner.runs.values().flat_map(|row| row.jobs.iter().map(move |e| (e.job.id, of(row))));
        ready(Ok(found.filter(|(id, _)| jobs.contains(id)).collect()))
    }

    fn record_timing(&self, run: RunId, timing: Timing) -> BoxFut<'_, Result<bool, Error>> {
        ready(Ok(self.inner().record_timing(run, timing)))
    }

    fn record_trace<'a>(&'a self, run: RunId, trace: &'a Trace) -> BoxFut<'a, Result<i32, Error>> {
        ready(self.inner().record_trace(run, trace))
    }

    fn traces(&self, run: RunId) -> BoxFut<'_, Result<Vec<Trace>, Error>> {
        ready(Ok(self.inner().runs.get(&run).map_or_default(|row| row.traces.clone())))
    }

    fn at_head<'a>(&'a self, name: &'a str, head: &'a Commit) -> BoxFut<'a, Result<Vec<Listed>, Error>> {
        ready(Ok(self.inner().at_head(name, head)))
    }

    fn recent<'a>(&'a self, name: Option<&'a str>) -> BoxFut<'a, Result<Vec<Listed>, Error>> {
        ready(Ok(self.inner().recent(name)))
    }

    fn repositories(&self) -> BoxFut<'_, Result<Vec<Dated>, Error>> {
        ready(Ok(self.inner().repositories()))
    }

    fn history<'a>(&'a self, name: Option<&'a str>, before: Option<RunId>, limit: usize) -> BoxFut<'a, Result<Vec<Dated>, Error>> {
        ready(Ok(self.inner().history(name, before, limit)))
    }

    fn one(&self, run: RunId) -> BoxFut<'_, Result<Option<Listed>, Error>> {
        ready(Ok(self.inner().one(run)))
    }
}
