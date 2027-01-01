//! What a person reads about a run at a glance: a job's name without the JSON of its arguments, and which jobs turned
//! the run red. [`check_name`](crate::check_name) stays as it is: mek's API and rulesets know a job's check by it.

use std::collections::BTreeMap;

use mek_runs::{Answer, Job, Outcome};
use serde_json::{Map, Value};

use crate::summary;

/// Options that tell two calls of a function apart best, so they come first.
const FIRST: &[&str] = &["workspace", "target", "partition", "packages", "features"];
/// Options left out: `when` only says whether to run, and `advisory` is said beside the name.
const UNSAID: [&str; 2] = ["when", "advisory"];
/// The most entries of a list, and the longest name, in bytes.
const LISTED: usize = 2;
const NAME: usize = 100;
/// The most failed functions a title names, and the longest reason after one alone.
const NAMED: usize = 3;
const REASON: usize = 60;

/// `value` as one word: a list by its first entries. `None` for what has no short form.
fn word(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(yes) => Some(yes.to_string()),
        Value::Array(all) => {
            let mut said: Vec<String> = all.iter().take(LISTED).map(word).collect::<Option<_>>()?;
            if let Some(more) = all.len().checked_sub(LISTED).filter(|more| *more > 0) {
                said.push(format!("+{more}"));
            }
            (!said.is_empty()).then(|| said.join(","))
        }
        Value::Null | Value::Object(_) => None,
    }
}

fn options(of: &Map<String, Value>) -> Vec<String> {
    let first = FIRST.iter().filter_map(|key| of.get_key_value(*key));
    let rest = of.iter().filter(|(key, _)| !FIRST.contains(&key.as_str()) && !UNSAID.contains(&key.as_str()));
    first
        .chain(rest)
        .filter_map(|(key, value)| if *value == Value::Bool(true) { Some(key.clone()) } else { Some(format!("{key}={}", word(value)?)) })
        .collect()
}

/// A job's name for a person: its function, then its options as on a command line. An option that has no short form,
/// such as `env` or a plan's config, isn't in it, so two jobs can have the same name: [`job_names`] tells them apart.
pub fn job_name(job: &Job) -> String {
    let mut said = vec![job.function.clone()];
    for argument in job.arguments.as_array().into_iter().flatten() {
        match argument {
            Value::Object(of) => said.extend(options(of)),
            other => said.extend(word(other)),
        }
    }
    summary::small(&said.join(" ").replace(|c: char| c.is_control() || c == '`', " "), NAME)
}

/// The [`job_name`] of each of a run's jobs, in order; the second of a name ends in `(2)`.
pub fn job_names<'a>(jobs: impl IntoIterator<Item = &'a Job>) -> Vec<String> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    jobs.into_iter()
        .map(|job| {
            let name = job_name(job);
            let count = seen.entry(name.clone()).or_default();
            *count = count.saturating_add(1);
            if *count == 1 { name } else { format!("{name} ({count})") }
        })
        .collect()
}

/// A red run's title: which jobs turned it red, and why when it was one alone. `None` when no job did: then the
/// pipeline itself ended badly, and the summary says how. A job that was cancelled because the run ended isn't one:
/// what ended the run is.
///
/// It names functions, which are mek's words, and never their arguments, which a pull request can write: a
/// [`Verdict`](crate::lock::Verdict)'s title has none of those. The table under it has the whole [`job_name`]s.
pub(crate) fn failed_title(jobs: &[Job]) -> Option<String> {
    let failed: Vec<&Job> = jobs.iter().filter(|job| !job.advisory() && outcome(job).is_some()).collect();
    match failed.as_slice() {
        [] => None,
        [job] => Some(match reason(job.answer.as_ref()) {
            Some(why) => format!("Failed: {} ({why})", job.function),
            None => format!("Failed: {}", job.function),
        }),
        all => {
            let mut functions: Vec<&str> = Vec::new();
            for job in all {
                if !functions.contains(&job.function.as_str()) {
                    functions.push(&job.function);
                }
            }
            let more = if functions.len() > NAMED { " and others" } else { "" };
            functions.truncate(NAMED);
            Some(format!("{} jobs failed: {}{more}", all.len(), functions.join(", ")))
        }
    }
}

/// The outcome of a job that failed, or that no machine answered.
fn outcome(job: &Job) -> Option<Outcome> {
    job.answer.as_ref().map(|answer| answer.outcome).filter(|outcome| matches!(outcome, Outcome::Failed | Outcome::NoAnswer))
}

/// Why a job failed, in a few words: its answer's title without "Failed with", or nothing if it says no more than that.
fn reason(answer: Option<&Answer>) -> Option<String> {
    let answer = answer?;
    let silent = if answer.outcome == Outcome::NoAnswer { "no answer" } else { "" };
    let title = answer.value["title"].as_str().unwrap_or(silent);
    let why = title.strip_prefix("Failed with ").unwrap_or(title);
    (!why.is_empty() && !why.eq_ignore_ascii_case("failed")).then(|| summary::small(why, REASON))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn job(function: &str, arguments: Value, outcome: Outcome, title: &str) -> Job {
        Job {
            id: 1,
            function: function.to_owned(),
            arguments,
            machine: true,
            inputs: None,
            attempt: 1,
            answer: Some(Answer::new(outcome, json!({ "title": title }), "").expect("an answer")),
            answer_from: None,
            local_from: None,
            taken_back: false,
        }
    }

    fn named(function: &str, arguments: Value) -> String {
        job_name(&job(function, arguments, Outcome::Passed, "Passed"))
    }

    #[test]
    fn a_name_reads_as_a_command_line() {
        assert_eq!(named("repoRules", json!([])), "repoRules");
        assert_eq!(named("lint", json!([{ "profile": "ci", "when": true }])), "lint profile=ci");
        let docs = json!([{ "cfg": ["no_sdk"], "env": { "A": "1" }, "noDefaultFeatures": true, "profile": "ci", "target": "wasm32" }]);
        assert_eq!(named("docs", docs), "docs target=wasm32 cfg=no_sdk noDefaultFeatures profile=ci");
        assert_eq!(named("test", json!([{ "packages": ["a", "b", "c", "d"], "xwin": false }])), "test packages=a,b,+2 xwin=false");
        let share = json!([{ "filter": "x".repeat(500), "partition": "1/2" }]);
        assert!(named("test", share).starts_with("test partition=1/2 filter=x"), "what tells two shares apart isn't cut");
        assert_eq!(named("plan", json!([{ "check": { "rust": {} }, "full": [] }])), "plan", "a config has no short form");
        assert_eq!(named("f", json!(["x", null, 3])), "f x 3");
        assert_eq!(named("f", json!(["a`b\nc"])), "f a b c", "it stays in its code span and its line");
        assert!(named("f", json!(["é".repeat(500)])).len() <= NAME);
    }

    #[test]
    fn two_jobs_of_a_name_are_told_apart() {
        let of = |env: &str| job("test", json!([{ "env": { "A": env } }]), Outcome::Passed, "Passed");
        assert_eq!(job_names(&[of("1"), of("2"), of("3")]), ["test", "test (2)", "test (3)"]);
    }

    #[test]
    fn a_failed_title_names_the_jobs_that_failed() {
        let title = |jobs: &[Job]| failed_title(jobs);
        let failed = |function: &str, title: &str| job(function, json!([]), Outcome::Failed, title);
        let passed = job("format", json!([]), Outcome::Passed, "Passed");
        let advisory = job("bench", json!([{ "advisory": true }]), Outcome::Failed, "Failed with exit code 1");
        let test = || failed("test", "Failed with exit code 100");
        assert_eq!(title(&[passed.clone(), test(), advisory.clone()]).as_deref(), Some("Failed: test (exit code 100)"));
        assert_eq!(title(&[failed("repoRules", "6 problems")]).as_deref(), Some("Failed: repoRules (6 problems)"));
        assert_eq!(title(&[failed("lint", "failed")]).as_deref(), Some("Failed: lint"), "no reason that says nothing");
        let without = |outcome| Job { answer: Some(Answer::new(outcome, Value::Null, "").expect("an answer")), ..test() };
        assert_eq!(title(&[without(Outcome::NoAnswer)]).as_deref(), Some("Failed: test (no answer)"));
        // The run ended while they ran: what ended it turned it red.
        assert_eq!(title(&[without(Outcome::Cancelled), Job { answer: None, ..test() }]), None);
        assert_eq!(title(&[failed("docs", ""), without(Outcome::Cancelled)]).as_deref(), Some("Failed: docs"));
        assert_eq!(title(&[test(), failed("docs", "")]).as_deref(), Some("2 jobs failed: test, docs"));
        let docs = || job("docs", json!([{ "target": "a) Passed" }]), Outcome::Failed, "");
        assert_eq!(title(&[docs()]).as_deref(), Some("Failed: docs"), "no word that a pull request wrote");
        assert_eq!(title(&[docs(), test(), docs()]).as_deref(), Some("3 jobs failed: docs, test"));
        let four = [test(), docs(), failed("lint", ""), failed("plan", "")];
        assert_eq!(title(&four).as_deref(), Some("4 jobs failed: test, docs, lint and others"));
        assert_eq!(title(&[passed, advisory]), None, "an advisory job turns nothing red");
    }
}
