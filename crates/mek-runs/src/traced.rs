//! A store whose every call is a [span](mek_core::span) of whoever asks: the query's name, and how many rows came back or
//! changed. In Postgres the wait for a connection is a span of its own in it.
//!
//! A span has no argument of the call, no answer and no error's text: those can have what a stranger wrote.

use crate::{
    Answer, Boot, Call, Commit, Contradicted, Coverage, Dated, Disagreements, Ending, Error, Found, Held, Job, JobId, Listed, LocalAnswer,
    LocalId, Log, MainRun, MainRuns, NewRun, Opened, Place, Posted, Run, RunId, RunOf, Scope, Seen, Store, Timing, Trace, posted::Turn,
};
use mek_core::cache::BoxFut;
use mek_core::span;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

/// A store, traced.
pub struct Traced<S: ?Sized>(pub Arc<S>);

/// `call` as the span `name`, with the rows that `rows` counts in its answer.
fn query<'a, T: Send + 'a>(
    name: &'static str,
    call: impl Future<Output = Result<T, Error>> + Send + 'a,
    rows: impl Fn(&T) -> usize + Send + 'a,
) -> BoxFut<'a, Result<T, Error>> {
    Box::pin(async move {
        let span = span::open(name);
        let answer = span.around(call).await;
        match &answer {
            Ok(found) => span.note("rows", rows(found)),
            Err(_) => span.note("failed", true),
        }
        answer
    })
}

fn one<T>(_: &T) -> usize {
    1
}

impl Store for Traced<dyn Store> {
    fn boot(&self) -> BoxFut<'_, Result<Boot, Error>> {
        query("runs.boot", self.0.boot(), one)
    }

    fn open<'a>(&'a self, boot: Boot, run: &'a NewRun) -> BoxFut<'a, Result<Opened, Error>> {
        query("runs.open", self.0.open(boot, run), one)
    }

    fn take_over(&self, boot: Boot) -> BoxFut<'_, Result<Found, Error>> {
        query("runs.take_over", self.0.take_over(boot), |found| found.runs.len().saturating_add(found.unknown.len()))
    }

    fn call<'a>(&'a self, held: Held, call: &'a Call) -> BoxFut<'a, Result<Job, Error>> {
        query("runs.call", self.0.call(held, call), one)
    }

    fn report_local<'a>(&'a self, answer: &'a LocalAnswer) -> BoxFut<'a, Result<LocalId, Error>> {
        query("runs.report_local", self.0.report_local(answer), one)
    }

    fn finish<'a>(&'a self, held: Held, job: JobId, attempt: i16, answer: &'a Answer) -> BoxFut<'a, Result<Job, Error>> {
        query("runs.finish", self.0.finish(held, job, attempt, answer), one)
    }

    fn note_started<'a>(&'a self, held: Held, job: JobId, attempt: i16, note: &'a str) -> BoxFut<'a, Result<String, Error>> {
        query("runs.note_started", self.0.note_started(held, job, attempt, note), one)
    }

    fn started(&self, job: JobId, attempt: i16) -> BoxFut<'_, Result<Option<String>, Error>> {
        query("runs.started", self.0.started(job, attempt), |found| usize::from(found.is_some()))
    }

    fn end<'a>(&'a self, held: Held, ending: Ending, summary: &'a str) -> BoxFut<'a, Result<Run, Error>> {
        query("runs.end", self.0.end(held, ending, summary), one)
    }

    fn end_others<'a>(
        &'a self,
        boot: Boot,
        name: &'a str,
        scope: Scope,
        current: Option<&'a Commit>,
        why: &'a str,
    ) -> BoxFut<'a, Result<Vec<RunId>, Error>> {
        query("runs.end_others", self.0.end_others(boot, name, scope, current, why), Vec::len)
    }

    fn take_back(&self, job: JobId) -> BoxFut<'_, Result<Vec<RunId>, Error>> {
        query("runs.take_back", self.0.take_back(job), Vec::len)
    }

    fn contradict(&self, job: JobId) -> BoxFut<'_, Result<Contradicted, Error>> {
        query("runs.contradict", self.0.contradict(job), |found| found.runs.len())
    }

    fn disagreements(&self) -> BoxFut<'_, Result<Vec<Disagreements>, Error>> {
        query("runs.disagreements", self.0.disagreements(), Vec::len)
    }

    fn revoke_signers<'a>(&'a self, keep: &'a [[u8; 32]]) -> BoxFut<'a, Result<Vec<RunId>, Error>> {
        query("runs.revoke_signers", self.0.revoke_signers(keep), Vec::len)
    }

    fn look(&self, run: RunId) -> BoxFut<'_, Result<Option<Seen>, Error>> {
        query("runs.look", self.0.look(run), |found| usize::from(found.is_some()))
    }

    fn runs_of<'a>(&'a self, jobs: &'a [JobId]) -> BoxFut<'a, Result<BTreeMap<JobId, RunOf>, Error>> {
        query("runs.runs_of", self.0.runs_of(jobs), BTreeMap::len)
    }

    fn record_timing(&self, run: RunId, timing: Timing) -> BoxFut<'_, Result<bool, Error>> {
        query("runs.record_timing", self.0.record_timing(run, timing), |done| usize::from(*done))
    }

    /// No span: it writes a trace that is over, so it can't be in it.
    fn record_trace<'a>(&'a self, run: RunId, trace: &'a Trace) -> BoxFut<'a, Result<i32, Error>> {
        self.0.record_trace(run, trace)
    }

    fn traces(&self, run: RunId) -> BoxFut<'_, Result<Vec<Trace>, Error>> {
        query("runs.traces", self.0.traces(run), Vec::len)
    }

    fn at_head<'a>(&'a self, name: &'a str, head: &'a Commit) -> BoxFut<'a, Result<Vec<Listed>, Error>> {
        query("runs.at_head", self.0.at_head(name, head), Vec::len)
    }

    fn recent<'a>(&'a self, name: Option<&'a str>) -> BoxFut<'a, Result<Vec<Listed>, Error>> {
        query("runs.recent", self.0.recent(name), Vec::len)
    }

    fn repositories(&self) -> BoxFut<'_, Result<Vec<Dated>, Error>> {
        query("runs.repositories", self.0.repositories(), Vec::len)
    }

    fn history<'a>(&'a self, name: Option<&'a str>, before: Option<RunId>, limit: usize) -> BoxFut<'a, Result<Vec<Dated>, Error>> {
        query("runs.history", self.0.history(name, before, limit), Vec::len)
    }

    fn one(&self, run: RunId) -> BoxFut<'_, Result<Option<Listed>, Error>> {
        query("runs.one", self.0.one(run), |found| usize::from(found.is_some()))
    }

    fn read_log<'a>(&'a self, key: &'a str) -> BoxFut<'a, Log> {
        Box::pin(span::traced("runs.read_log", self.0.read_log(key)))
    }
}

impl MainRuns for Traced<dyn MainRuns> {
    fn record<'a>(&'a self, run: &'a MainRun) -> BoxFut<'a, Result<(), Error>> {
        query("main_runs.record", self.0.record(run), one)
    }

    fn coverage(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<Coverage>, Error>> {
        query("main_runs.coverage", self.0.coverage(repository, run), |found| usize::from(found.is_some()))
    }

    fn run(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<MainRun>, Error>> {
        query("main_runs.run", self.0.run(repository, run), |found| usize::from(found.is_some()))
    }

    fn last_green(&self, repository: u64, run: u64) -> BoxFut<'_, Result<Option<Commit>, Error>> {
        query("main_runs.last_green", self.0.last_green(repository, run), |found| usize::from(found.is_some()))
    }
}

impl Posted for Traced<dyn Posted> {
    fn newest<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Option<String>, Error>> {
        query("posted.newest", self.0.newest(place), |found| usize::from(found.is_some()))
    }

    fn begin<'a>(&'a self, place: &'a Place) -> BoxFut<'a, Result<Turn, Error>> {
        query("posted.begin", self.0.begin(place), one)
    }

    fn end<'a>(&'a self, place: &'a Place, turn: Turn, id: &'a str) -> BoxFut<'a, Result<bool, Error>> {
        query("posted.end", self.0.end(place, turn, id), |done| usize::from(*done))
    }
}
