//! The stages of a push-to-verdict time, as the spans of a run's [`Trace`] on mek's clock (#190).
//!
//! A look at a pull request, a merge group or a push to main is in one stage at a time, from the delivery accepted
//! (`receipt`, which is also when it was queued) to the verdict posted: in the queue, then the run opened with its
//! files read (the plan), the program's jobs, and the checks. Those four are `mek_telemetry::metrics::Part`. Between a
//! try that failed and the next it is in [`RETRY`]. One stage begins where the one before ends, so the stages sum to
//! the root, and [`observe`] makes the metrics from them.

use crate::time;
use mek_core::clock::{Clock, lock};
use mek_runs::RunId;
use mek_runs::trace::{SpanId, Trace};
use mek_telemetry::metrics::{Metrics, Part};
use std::sync::Mutex;

/// The stage between a try that failed and the next one: the wait that the retry or GitHub's rate limit asks for.
pub(crate) const RETRY: &str = "retry";

/// The note on a run's jobs stage that says why it read from GitHub's API although mek keeps mirrors (#542).
pub const MIRROR_FALLBACK: &str = "mirror_fallback";

/// One look's trace while it goes on.
pub(crate) struct Stages(Mutex<State>);

struct State {
    root: &'static str,
    trace: Trace,
    /// The stage that goes on, or the last one after a failure.
    stage: SpanId,
    /// When the last try failed, until something follows it: the wait since then is a stage only if it took time.
    failed: Option<i64>,
    /// The run the look is about, once it is known.
    run: Option<RunId>,
    tries: u32,
    /// When the trace was finished: nothing more goes into it.
    finished: Option<i64>,
    /// The finished traces of runs that no store has yet.
    unkept: Vec<(RunId, Trace)>,
}

impl State {
    fn enter(&mut self, name: &str, now: i64) {
        if self.finished.is_some() {
            return;
        }
        if self.failed.is_some() {
            self.waited(now);
        } else if self.trace.span(self.stage).is_some_and(|stage| stage.name == name) {
            return;
        } else {
            self.trace.close(self.stage, now);
        }
        self.stage = self.trace.open(self.trace.root(), name, now);
    }

    /// Ends the wait after a failed try, if there is one.
    fn waited(&mut self, now: i64) {
        if let Some(failed) = self.failed.take().filter(|failed| *failed < now) {
            self.trace.record(self.trace.root(), RETRY, failed, now);
        }
    }
}

impl Stages {
    /// Starts when the worker takes the job up. `root` names the whole; `receipt` is `None` for a job that has no
    /// delivery time, whose trace then starts here.
    pub(crate) fn picked(root: &'static str, receipt: Option<i64>, clock: &dyn Clock) -> Self {
        let now = time::unix_ms(clock);
        let mut trace = Trace::new(root, receipt.unwrap_or(now));
        if let Some(receipt) = receipt {
            trace.record(trace.root(), Part::Queue.as_str(), receipt, now);
        }
        let stage = trace.open(trace.root(), Part::Plan.as_str(), now);
        Stages(Mutex::new(State { root, trace, stage, failed: None, run: None, tries: 0, finished: None, unkept: Vec::new() }))
    }

    /// Another try begins: it reads the pull request and its files from the start.
    pub(crate) fn tries(&self, clock: &dyn Clock) {
        let mut state = lock(&self.0);
        state.tries = state.tries.saturating_add(1);
        if state.failed.is_some() {
            state.enter(Part::Plan.as_str(), time::unix_ms(clock));
        }
    }

    /// The try failed: what follows is the wait for the next, if there is one.
    pub(crate) fn failed(&self, clock: &dyn Clock) {
        let now = time::unix_ms(clock);
        let mut state = lock(&self.0);
        if state.finished.is_none() && state.failed.is_none() {
            let stage = state.stage;
            state.trace.close(stage, now);
            state.failed = Some(now);
        }
    }

    /// The look is about `run`. After a verdict the same look can find newer files, and open their run: that one's trace
    /// starts where the one before ended.
    pub(crate) fn opened(&self, run: RunId) {
        let mut state = lock(&self.0);
        state.run = Some(run);
        if let Some(before) = state.finished.take() {
            let mut trace = Trace::new(state.root, before);
            state.stage = trace.open(trace.root(), Part::Plan.as_str(), before);
            state.trace = trace;
            state.tries = 1;
        }
    }

    /// Says more of the stage that goes on.
    pub(crate) fn note(&self, name: &str, value: impl std::fmt::Display) {
        let mut state = lock(&self.0);
        let stage = state.stage;
        if state.finished.is_none() {
            state.trace.note(stage, name, value);
        }
    }

    /// The run is open and its files are read: the program is about to start.
    pub(crate) fn planned(&self, clock: &dyn Clock) {
        lock(&self.0).enter(Part::Jobs.as_str(), time::unix_ms(clock));
    }

    /// The program has ended and its jobs are answered, or what is posted was known before.
    pub(crate) fn answered(&self, clock: &dyn Clock) {
        lock(&self.0).enter(Part::Checks.as_str(), time::unix_ms(clock));
    }

    /// The verdict is posted: closes the run's trace there, and returns it unless it was finished before.
    pub(crate) fn finish(&self, clock: &dyn Clock) -> Option<Trace> {
        let now = time::unix_ms(clock);
        let mut state = lock(&self.0);
        if state.finished.is_some() {
            return None;
        }
        state.waited(now);
        state.finished = Some(now);
        let (root, tries) = (state.trace.root(), state.tries);
        state.trace.note(root, "tries", tries);
        state.trace.close_all(now);
        let (run, trace) = (state.run?, state.trace.clone());
        state.unkept.push((run, trace.clone()));
        Some(trace)
    }

    /// A finished trace that no store has yet, with its run. It stays here until [`Stages::kept`], so a look that is
    /// stopped while the store writes it doesn't lose it.
    pub(crate) fn unkept(&self) -> Option<(RunId, Trace)> {
        lock(&self.0).unkept.first().cloned()
    }

    /// The store has what [`Stages::unkept`] returned, or won't take it.
    pub(crate) fn kept(&self) {
        let mut state = lock(&self.0);
        if !state.unkept.is_empty() {
            state.unkept.remove(0);
        }
    }
}

/// Observes every span, and the time no child covers in those that have children. Span names are mek's own, never a path
/// or an id: what varies is in a span's attributes.
pub(crate) fn observe(metrics: &Metrics, trace: &Trace) {
    for (id, span) in trace.spans() {
        if let Some(millis) = span.millis() {
            metrics.observe_span(&span.name, millis);
        }
        if let Some(gap) = trace.unattributed(id).filter(|_| trace.children(id).next().is_some()) {
            metrics.observe_unattributed(&span.name, gap);
        }
    }
}

/// Observes the parts of a push-to-verdict time (#147), each once: a part that a failed try began is there again in the
/// next, and counts as one.
pub(crate) fn observe_parts(metrics: &Metrics, trace: &Trace) {
    for part in Part::ALL {
        let spans = trace.children(trace.root()).filter(|(_, span)| span.name == part.as_str());
        let total = spans.filter_map(|(_, span)| span.millis()).reduce(i64::saturating_add);
        if let Some(millis) = total {
            metrics.observe_part(*part, millis);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_core::clock::Fake;
    use std::time::Duration;

    /// Everything a look leaves for the store.
    fn over(stages: &Stages, clock: &Fake) -> Vec<(RunId, Trace)> {
        stages.finish(clock);
        let mut traces = Vec::new();
        while let Some(trace) = stages.unkept() {
            assert_eq!(stages.unkept().as_ref(), Some(&trace), "until it is kept");
            stages.kept();
            traces.push(trace);
        }
        traces
    }

    fn wait(fake: &Fake, ms: u64) {
        fake.advance(Duration::from_millis(ms));
    }

    #[test]
    fn the_stages_cover_the_trace_with_nothing_unattributed() {
        let fake = Fake::at_unix(1_700_000_000);
        let receipt = time::unix_ms(&fake);
        wait(&fake, 15);
        let stages = Stages::picked("push to verdict", Some(receipt), &fake);
        stages.tries(&fake);
        wait(&fake, 200);
        stages.opened(7);
        stages.planned(&fake);
        wait(&fake, 40);
        stages.answered(&fake);
        wait(&fake, 90);
        let trace = stages.finish(&fake).expect("a run's trace");
        assert_eq!(trace.unattributed(trace.root()), Some(0));
        assert_eq!(trace.to_string(), "push to verdict  345 ms\n  queue  15 ms\n  plan  200 ms\n  jobs  40 ms\n  checks  90 ms\n");
        assert_eq!(stages.finish(&fake), None, "once");
        wait(&fake, 10);
        assert_eq!(over(&stages, &fake), [(7, trace)], "what comes after the verdict isn't in it");
    }

    #[test]
    fn the_wait_after_a_failed_try_is_a_stage_and_a_part_counts_once() {
        let fake = Fake::at_unix(1_700_000_000);
        let stages = Stages::picked("push to verdict", None, &fake);
        stages.tries(&fake);
        stages.opened(7);
        wait(&fake, 100);
        stages.failed(&fake);
        wait(&fake, 1_000);
        stages.tries(&fake);
        wait(&fake, 300);
        stages.planned(&fake);
        stages.answered(&fake);
        let trace = stages.finish(&fake).expect("a run's trace");
        assert_eq!(trace.unattributed(trace.root()), Some(0));
        assert_eq!(
            trace.to_string(),
            "push to verdict  1400 ms\n  plan  100 ms\n  retry  1000 ms\n  plan  300 ms\n  jobs  0 ms\n  checks  0 ms\n"
        );
        let metrics = Metrics::new("mek", "test");
        observe(&metrics, &trace);
        observe_parts(&metrics, &trace);
        let text = metrics.render();
        for line in [
            r#"mek_push_to_verdict_part_seconds_sum{part="plan"} 0.4"#,
            r#"mek_push_to_verdict_part_seconds_count{part="plan"} 1"#,
            r#"mek_span_seconds_count{name="plan"} 2"#,
            r#"mek_span_seconds_sum{name="retry"} 1.0"#,
            r#"mek_unattributed_seconds_sum{span="push to verdict"} 0.0"#,
        ] {
            assert!(text.contains(line), "{line}: {text}");
        }
        assert!(!text.contains(r#"part="queue""#), "no receipt, no queue: {text}");
    }

    #[test]
    fn a_failure_that_nothing_waits_for_has_no_retry() {
        let fake = Fake::at_unix(1_700_000_000);
        let stages = Stages::picked("push to verdict", None, &fake);
        stages.tries(&fake);
        stages.opened(7);
        wait(&fake, 100);
        stages.failed(&fake);
        stages.answered(&fake);
        wait(&fake, 20);
        let trace = stages.finish(&fake).expect("a run's trace");
        assert_eq!(trace.to_string(), "push to verdict  120 ms\n  plan  100 ms\n  checks  20 ms\n");
    }

    #[test]
    fn a_second_run_in_one_look_starts_where_the_first_ended() {
        let fake = Fake::at_unix(1_700_000_000);
        let stages = Stages::picked("push to verdict", None, &fake);
        stages.opened(7);
        wait(&fake, 10);
        stages.finish(&fake);
        wait(&fake, 30);
        stages.planned(&fake);
        stages.note("late", 1);
        stages.opened(8);
        stages.planned(&fake);
        wait(&fake, 5);
        let traces: Vec<(RunId, String)> = over(&stages, &fake).into_iter().map(|(run, trace)| (run, trace.to_string())).collect();
        let (first, second) = ("push to verdict  10 ms\n  plan  10 ms\n", "push to verdict  35 ms\n  plan  30 ms\n  jobs  5 ms\n");
        assert_eq!(traces, [(7, first.to_owned()), (8, second.to_owned())]);
    }

    #[test]
    fn a_look_without_a_run_has_no_trace_to_keep() {
        let fake = Fake::at_unix(1_700_000_000);
        assert_eq!(over(&Stages::picked("push to verdict", None, &fake), &fake), []);
    }
}
