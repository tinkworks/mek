//! `together({ checks: [...] })`: several quick checks on one machine, side by side. A machine costs at least a cent and
//! some seconds of boot, and a check such as `textLint` takes less than either.
//!
//! - **Each check stays a job of its own:** its name, `report`, `when`, `advisory`, log and answer are what they would be
//!   if the program had called the function itself, and so is what it may reuse. One with an earlier answer isn't on the
//!   machine, and when all have one, no machine starts.
//! - **One machine:** those without an answer are the [`Part`]s of one [`Spec`]. `mek job` runs them in stages
//!   ([`commands::stage`]), side by side within one: the checks whose answers a later run may reuse end before anything
//!   that can run code of the repository's starts.
//! - **One that got no answer** is tried once more, as any machine job is: the ones of a call that got none go together
//!   again.
//! - **The cost** is the first check's; the machine's times are the same on each, and each says how long its own took.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use mek_machines::dispatch::Done;
use mek_machines::job::{ALL_PARTS, Ending, MAX_PARTS, NOT_THE_COMMITS, Parts, Report, part_line};
use mek_machines::money::Cents;
use mek_runs::JobId;
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;

use crate::commands;

/// The function's name in a pipeline.
pub(crate) const NAME: &str = "together";

/// A machine that several jobs wait for.
pub(crate) type Machine = Shared<BoxFuture<'static, Result<Arc<Done>, String>>>;

/// The jobs of one call that went to a machine, in the order of its parts.
pub(crate) struct Group {
    pub jobs: Vec<JobId>,
    pub machine: Machine,
    /// The second machine's jobs, once one of them asked for it: each takes its own.
    pub again: Option<BTreeMap<JobId, JoinHandle<Result<Done, String>>>>,
}

impl Group {
    /// The jobs the first machine gave no answer, once it ended; none while it runs.
    pub(crate) fn unanswered(&self) -> Vec<JobId> {
        let Some(ended) = self.machine.peek() else { return Vec::new() };
        let answered = |at: usize| match ended {
            Ok(done) => answer_of(done, at, self.jobs.len())
                .is_ok_and(|done| done.report.is_some_and(|r| matches!(r.ending, Ending::Passed | Ending::Failed | Ending::TimedOut))),
            Err(_) => false,
        };
        self.jobs.iter().enumerate().filter(|(at, _)| !answered(*at)).map(|(_, id)| *id).collect()
    }
}

/// The checks of a call, `together`'s one argument: for each, the function and the arguments it would be called with.
pub(crate) fn checks(given: Option<&Value>) -> Result<Vec<(&'static str, Value)>, String> {
    let refuse = |why: &str| Err(format!("{NAME}: {why}"));
    let Some([Value::Object(fields)]) = given.and_then(Value::as_array).map(Vec::as_slice) else {
        return refuse("takes one object, { checks: [...] }");
    };
    if let Some(key) = fields.keys().find(|key| *key != "checks") {
        return refuse(&format!("there is no option `{key:.100}`: `when`, `report` and `advisory` are each check's own"));
    }
    let Some(checks) = fields.get("checks").and_then(Value::as_array) else {
        return refuse("`checks` is a list of objects");
    };
    if checks.is_empty() || checks.len() > MAX_PARTS {
        return refuse(&format!("`checks` has 1 to {MAX_PARTS} checks"));
    }
    checks.iter().map(check).collect()
}

/// One entry: `function`, and that function's own options beside it.
fn check(entry: &Value) -> Result<(&'static str, Value), String> {
    let Some(fields) = entry.as_object() else { return Err(format!("{NAME}: each check is an object")) };
    let Some(named) = fields.get("function").and_then(Value::as_str) else {
        return Err(format!("{NAME}: each check names its `function`"));
    };
    let mut options: Map<String, Value> = fields.clone();
    options.remove("function");
    let Some(function) = commands::runs_together(named, &options) else {
        return Err(format!("{NAME}: `{named:.100}` isn't one of {}", commands::TOGETHER_TEXT));
    };
    if options.contains_key("on") {
        return Err(format!("{NAME}: {function}: takes no `on`: the checks run on one of mek's machines"));
    }
    Ok((function, if options.is_empty() { json!([]) } else { json!([options]) }))
}

/// What the machine's end is for the check at `at` of the `of` it ran: its own report and log. An error is no answer.
pub(crate) fn answer_of(done: &Done, at: usize, of: usize) -> Result<Done, String> {
    let cost = if at == 0 { done.cost } else { Cents::ZERO };
    let Some(report) = &done.report else { return Ok(Done { cost, ..done.clone() }) };
    let Some(parts) = &report.parts else {
        // It ended before the checks: the source didn't fetch, or isn't the commit's. Anything else is a `mek job` that
        // knows no parts.
        if report.ending == Ending::Broken || report.summary.starts_with(NOT_THE_COMMITS) {
            return Ok(Done { cost, ..done.clone() });
        }
        return Err("the machine's `mek job` ran none of the checks: it is of another version of mek".to_owned());
    };
    let Some(part) = parts.ended.get(at).filter(|_| parts.ended.len() == of) else {
        return Err("the machine reported on other checks than mek asked for".to_owned());
    };
    let summary = if of == 1 {
        part.summary.clone()
    } else {
        format!(
            "{}\n\nThis machine ran {of} checks side by side. This one's command took {}.{:02} s of the command's time below.",
            part.summary,
            part.run_ms / 1000,
            part.run_ms % 1000 / 10
        )
    };
    let report = Report {
        ending: part.ending,
        exit: part.exit,
        summary,
        phases: report.phases,
        parts: None,
        output_base: None,
        compared: report.compared,
    };
    let (log, lost) = log_of(&done.log, parts, at);
    let dropped = usize::try_from(part.dropped).unwrap_or(usize::MAX).saturating_add(usize::from(lost));
    Ok(Done { report: Some(report), log, dropped, cost, ..done.clone() })
}

/// The part of a job's log that is about the check at `at`: its own, and what is said of all. Whether its own end never
/// came, as when the job's log was longer than mek keeps.
fn log_of(log: &[u8], parts: &Parts, at: usize) -> (Vec<u8>, bool) {
    let next = at.checked_add(1).filter(|next| *next < parts.ended.len()).map_or_else(|| ALL_PARTS.to_owned(), |next| next.to_string());
    let line = |label: &str| find(log, part_line(&parts.mark, label).as_bytes());
    let all = line(ALL_PARTS).and_then(|(_, after)| log.get(after..)).unwrap_or_default();
    let Some((_, from)) = line(&at.to_string()) else {
        return ([b"mek: this check's log didn't arrive\n", all].concat(), false);
    };
    let (to, lost) = line(&next).map_or((log.len(), true), |(before, _)| (before, false));
    let own = log.get(from..to).unwrap_or_default();
    // What was cut off at the log's end stays last, where a cut line isn't shown.
    if lost { ([all, own].concat(), true) } else { ([own, all].concat(), false) }
}

/// Where the whole line `line` starts and ends in `log`.
fn find(log: &[u8], line: &[u8]) -> Option<(usize, usize)> {
    let mut start = 0usize;
    for piece in log.split_inclusive(|b| *b == b'\n') {
        let end = start.saturating_add(piece.len());
        if piece == line {
            return Some((start, end));
        }
        start = end;
    }
    None
}

/// The task a job of the group waits on: its own answer from the machine all share.
pub(crate) fn wait_for(machine: Machine, at: usize, of: usize) -> JoinHandle<Result<Done, String>> {
    tokio::spawn(async move { answer_of(&*machine.await?, at, of) })
}

/// A machine that several wait for, from the task that runs it.
pub(crate) fn shared(running: JoinHandle<Result<Done, String>>) -> Machine {
    async move { running.await.unwrap_or_else(|e| Err(format!("the machine's task ended: {e}"))).map(Arc::new) }.boxed().shared()
}

#[cfg(test)]
mod tests {
    use mek_machines::MachineId;
    use mek_machines::dispatch::Timing;
    use mek_machines::job::{PartReport, Phases};

    use super::*;

    fn done(log: &str, endings: &[Ending]) -> Done {
        let part = |ending: &Ending| PartReport {
            ending: *ending,
            exit: Some(i32::from(*ending != Ending::Passed)),
            summary: format!("{ending:?}"),
            run_ms: 1_234,
            dropped: 0,
        };
        let parts = Parts { mark: "m1".to_owned(), ended: endings.iter().map(part).collect() };
        Done {
            id: "job".to_owned(),
            machine: MachineId("m".to_owned()),
            report: Some(Report {
                ending: Ending::Failed,
                exit: None,
                summary: "the job's".to_owned(),
                phases: Phases::default(),
                parts: Some(parts),
                output_base: None,
                compared: true,
            }),
            log: log.as_bytes().to_vec(),
            dropped: 0,
            cost: Cents(2),
            over: None,
            timing: Timing::default(),
        }
    }

    #[test]
    fn each_check_gets_its_own_report_and_log_and_the_first_the_cost() {
        let log = "the source\nmek part m1 0\none\nmek part m2 1\nmek part m1 1\ntwo\nmek part m1 all\nof all\n";
        let done = done(log, &[Ending::Passed, Ending::Failed]);
        let (one, two) = (answer_of(&done, 0, 2).expect("one"), answer_of(&done, 1, 2).expect("two"));
        assert_eq!(String::from_utf8_lossy(&one.log), "one\nmek part m2 1\nof all\n", "another mark is only text");
        assert_eq!(String::from_utf8_lossy(&two.log), "two\nof all\n");
        assert_eq!((one.cost, two.cost), (Cents(2), Cents::ZERO));
        let (one, two) = (one.report.expect("a report"), two.report.expect("a report"));
        assert_eq!((one.ending, two.ending, two.exit), (Ending::Passed, Ending::Failed, Some(1)));
        assert!(one.summary.starts_with("Passed\n\nThis machine ran 2 checks") && one.summary.contains("took 1.23 s"), "{}", one.summary);
    }

    #[test]
    fn a_log_that_was_cut_says_so_and_ends_where_it_was_cut() {
        let two = answer_of(&done("mek part m1 0\none\nmek part m1 1\ntw", &[Ending::Passed, Ending::Passed]), 1, 2).expect("two");
        assert_eq!((two.log.as_slice(), two.dropped), (&b"tw"[..], 1), "its last line may be half a secret");
        let gone = answer_of(&done("mek part m1 0\none\n", &[Ending::Passed, Ending::Passed]), 1, 2).expect("two");
        assert_eq!((String::from_utf8_lossy(&gone.log).as_ref(), gone.dropped), ("mek: this check's log didn't arrive\n", 0));
    }

    #[test]
    fn a_machine_that_ran_no_checks_gives_none_an_answer_of_its_own() {
        let ended = |ending: Ending| {
            let mut done = done("", &[]);
            done.report = done.report.map(|r| Report { ending, parts: None, ..r });
            done
        };
        assert_eq!(answer_of(&ended(Ending::Broken), 1, 2).expect("as it is").report.map(|r| r.ending), Some(Ending::Broken));
        assert!(answer_of(&ended(Ending::Failed), 0, 2).is_err() && answer_of(&ended(Ending::Passed), 0, 2).is_err());
        assert!(answer_of(&done("", &[Ending::Passed]), 0, 2).is_err(), "it ran other checks");
        assert!(answer_of(&Done { report: None, ..done("", &[]) }, 0, 2).expect("no report").report.is_none());
    }

    #[test]
    fn only_quick_checks_with_their_own_options_go_together() {
        let ask = |checks: Value| super::checks(Some(&json!([{ "checks": checks }])));
        assert_eq!(
            ask(json!([{"function": "textLint"}, {"function": "check", "locked": true, "workspace": "website", "report": "lock"}])),
            Ok(vec![("textLint", json!([])), ("check", json!([{"locked": true, "workspace": "website", "report": "lock"}]))])
        );
        for (function, options) in [("goFormat", "workspace"), ("goTest", "workspace"), ("pythonLint", "workspace")] {
            let given = json!([{ "function": function, options: "clients/x" }]);
            assert_eq!(ask(given), Ok(vec![(function, json!([{ options: "clients/x" }]))]));
        }
        for (bad, says) in [
            (json!([]), "1 to 16"),
            (Value::Array(vec![json!({"function": "textLint"}); 17]), "1 to 16"),
            (json!(["textLint"]), "an object"),
            (json!([{"tools": ["typos"]}]), "names its `function`"),
            (json!([{"function": "test"}]), "isn't one of"),
            (json!([{"function": "check"}]), "isn't one of"),
            (json!([{"function": "check", "locked": false}]), "isn't one of"),
            (json!([{"function": "bazel"}]), "isn't one of"),
            (json!([{"function": "together"}]), "isn't one of"),
            (json!([{"function": "format", "on": "mac"}]), "takes no `on`"),
        ] {
            let refused = ask(bad.clone()).expect_err("refused");
            assert!(refused.contains(says), "{bad}: {refused}");
        }
        assert!(super::checks(Some(&json!([{"checks": [{"function": "format"}], "when": true}]))).is_err());
        assert!(super::checks(None).is_err() && super::checks(Some(&json!([]))).is_err());
    }
}
