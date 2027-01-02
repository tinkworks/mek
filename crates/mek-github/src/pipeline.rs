//! A repository's pipeline: the psychoscript program in [`FILE`], run on the files as they would be on the
//! target branch after the merge (docs/design.md, "From a push to a result").
//!
//! Each call of one of mek's functions is a job in [`mek_runs`], with a check of its own. The check [`VERDICT`] is
//! mek's, not the program's: it is green only when the program ended well, no call was refused, and every job it
//! called for passed, but for an `advisory: true` one's, which is shown and never counted. A program that ignores a
//! failure, catches a refusal or calls for nothing that counts is red.
//!
//! The program reaches only the functions in [`FUNCTIONS`], and their calls only reach mek through a channel: the
//! work, with GitHub's token, is done by the worker that runs the program.

use crate::amounts;
use crate::api::{Error, File, InstallationApi, Sha, TreeEntry};
use crate::archive;
use crate::commands;
use crate::lock::{Conclusion, JUDGE, Judge, LockOptions, Verdict, findings};
use crate::machines::Machines;
use crate::rerun::{Again, KEPT, with_round, without_round};
use crate::scrub::{UNJUDGED, Unjudged, scrub, scrub_tail_and_errors};
use crate::shown;
use crate::summary;
use crate::time;
use crate::together;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use mek_core::clock::{Clock, lock};
use mek_core::packages::Package;
use mek_core::shell_inputs;
use mek_core::span;
use mek_machines::Size;
use mek_machines::dispatch::{self, Done, TakenOver};
use mek_machines::fetch;
use mek_machines::job::{self as machine, Handoff, Spec, Splitting};
use mek_machines::provider::{Pool, Wait};
use mek_runs::{Answer, Call, Ending, File as InputFile, Held, Inputs, Job, JobId, Kind, Log, Outcome, Run, Source, Store, Timing};
use psychoscript::{Data, DurableFunction, HostError, HostValue, Limits, ProgramOptions, Runtime};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};

pub mod local;

/// Where the answer to a wait goes.
type Reply = oneshot::Sender<Result<Value, String>>;

/// A wait on a machine job: its id, when the wait began, where its answer goes, and what the machine did.
type Waiting = std::pin::Pin<Box<dyn Future<Output = (JobId, Instant, Reply, Result<Done, String>)> + Send>>;

/// A wait on a job of a [`SLOW`] function: its id, when the wait began, and its answer. It borrows the run's context, so it
/// lives in the run's loop.
type Polling<'a> = std::pin::Pin<Box<dyn Future<Output = (JobId, Instant, Result<Answer, Error>)> + Send + 'a>>;

/// The functions without a machine that wait for something else: a GitHub run, or their turn to parse.
const SLOW: &[&str] = &["a11yLint", "actions", "nagz"];

/// mek's version, one of a job's inputs: its tools, and the words of its answers, are fixed by it.
const MEK_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The repo-rules that `repoRules()` links, one of its inputs: another one may judge the same files differently, and
/// mek's own version is the same across deploys.
pub(crate) const REPO_RULES: &str = "0.5.3";

/// The one-unit that `plan({ reach: true })` answers with, one of that job's inputs: the version the workspace pins
/// (`Cargo.lock` has it; a test compares them).
const ONE_UNIT: &str = "one-unit 0.3.7";

/// Where a repository has its pipeline.
pub(crate) const FILE: &str = "mek/pull-request.js";

/// The name of mek's verdict: the check a ruleset requires.
pub const VERDICT: &str = "mek";

/// The longest pipeline, as psychoscript's own limit on a program's source.
pub(crate) const MAX_SOURCE: usize = 64 << 10;

/// What a pipeline may call, and the options each takes. Only the functions that need no machine are here.
/// Every function but `plan` takes `advisory`, `report` and `when`; `plan`'s one object is its config, whose keys are
/// listed here.
const FUNCTIONS: &[(&str, &[&str])] = &[
    ("a11yLint", &["advisory", "report", "root", "when"]),
    ("actions", &["advisory", "inputs", "report", "when", "workflow"]),
    ("lockRules", &["advisory", "allowDuplicate", "report", "second", "stale", "warn", "when"]),
    ("nagz", &["advisory", "allowWarnings", "report", "when"]),
    ("plan", &["check", "full", "nothing", "reach", "strict"]),
    ("provenance", &["advisory", "report", "when"]),
    ("release", &["advisory", "changelog", "report", "when"]),
    ("repoRules", &["advisory", "report", "when"]),
];

/// The most files a `bazel()` fetch phase's key reads: `MODULE.bazel` and what it includes.
const MAX_BAZEL_FILES: usize = 32;

/// The options every machine function ([`commands::MACHINE`]) takes besides its own.
const MACHINE_OPTIONS: &[&str] = &["advisory", "on", "report", "when"];

/// The options `function` takes: a function that needs no machine's, or a machine function's with
/// [`MACHINE_OPTIONS`]. A function mek doesn't have takes none.
fn options_for(function: &str) -> Vec<&'static str> {
    if let Some((_, options)) = FUNCTIONS.iter().find(|(name, _)| *name == function) {
        return options.to_vec();
    }
    match commands::MACHINE.iter().find(|(name, _)| *name == function) {
        Some((_, options)) => options.iter().chain(MACHINE_OPTIONS).copied().collect(),
        None => Vec::new(),
    }
}

/// The most of a machine's log an answer keeps: its end, where the failure is.
const LOG_TAIL: usize = 48 << 10;

/// The most an answer keeps of the first errors in the part of a log that it leaves out: with [`LOG_TAIL`] it leaves
/// some 4,700 characters of what `mek-runs` stores of a summary to the report's own words, usually one line.
const LOG_ERRORS: usize = 6 << 10;

/// In a machine job's value: its summary was masked before it was stored ([`scrub`]). An answer without it is from a
/// mek before #550, or has no log.
const MASKED: &str = "masked";

/// What a summary whose log was cut said before #550. The cut could go through a secret.
const CUT_UNMASKED: &str = "Only the log's end is here.\n\n";

/// What a job's check says in place of a log older than [`mek_runs::LOG_LIFE`].
const LOG_GONE: &str = "The job's log is gone: mek keeps logs for 7 days.";

/// The most `Cargo.toml` files `plan({ reach: true })` reads: past them it answers every crate.
const MAX_MANIFESTS: usize = 300;

/// The longest file `repoRules()` reads, and the most it reads in one call. A generated source file can be
/// several MiB (simee's method table is 680 KiB), and a large workspace's Rust is tens of MiB: read from the
/// mirror, that is well under a second (#217, #218).
pub(crate) const MAX_TEXT: usize = 8 << 20;
const MAX_REPO_TEXT: usize = 128 << 20;
/// The most files `repoRules()` looks at in one call when it reads them from GitHub's API, one call each.
const MAX_REPO_FILES: usize = 5_000;
/// The most it looks at when it reads from mek's mirror: one `git cat-file --batch` for every read, so only
/// the names grow with this (simee's whole tree is 15,234 entries; its rules scope about 10,000 paths).
const MAX_MIRROR_FILES: usize = 50_000;
/// The most files one call reads from GitHub's API when the mirror can't answer: past it the call fails
/// instead of making thousands of calls (#217).
const MAX_API_READS: usize = 300;

/// docs/design.md, "Limits". A pipeline that needs no machine has seconds of work; one that waits on a
/// machine waits up to its limit and grace. The program's own compute stays bounded by its steps and slices.
fn limits() -> Limits {
    Limits {
        timeout_ms: Some(2 * 60 * 60 * 1000),
        slice_ms: Some(1000),
        max_steps: Some(1_000_000),
        max_heap_bytes: Some(16 << 20),
        max_source_bytes: Some(MAX_SOURCE),
        max_output_bytes: Some(64 << 10),
        ..Limits::default()
    }
}

/// The pipeline as it is in the files tested, or why it can't run.
pub(crate) fn source(file: File) -> Option<Result<String, Verdict>> {
    let unreadable = |why: &str| Verdict::new(Conclusion::Failure, "Pipeline not read", why);
    match file {
        File::Missing => None,
        File::TooLarge => Some(Err(unreadable(&format!("`{FILE}` is over {} KiB, the most mek runs.", MAX_SOURCE >> 10)))),
        File::Bytes(bytes) => Some(String::from_utf8(bytes.into()).map_err(|_| unreadable(&format!("`{FILE}` isn't UTF-8 text.")))),
    }
}

/// What mek posts as its verdict when GitHub didn't let it find an answer.
pub(crate) fn gave_up() -> Verdict {
    let summary = "mek couldn't read what it needs from GitHub, so it didn't run the pipeline. Push again, or close and reopen the \
                   pull request, and mek tries again.";
    Verdict::new(Conclusion::Failure, "Not judged", summary)
}

/// The verdict on a pull request that can't be merged: there are no files to test, and nothing runs.
pub(crate) fn conflict() -> Verdict {
    let summary = "This pull request can't be merged into its target, so there are no files to test and nothing ran. The push that \
                   solves the conflict starts a run.";
    Verdict::new(Conclusion::Failure, "Conflict", summary)
}

/// The name of a job's check: the function, and its arguments if it has any. A `plan` config can be
/// long enough that spelling it out makes a name nobody can read (and GitHub may refuse); then the
/// arguments stand for a short digest, so two different calls still get different names.
pub fn check_name(job: &Job) -> String {
    match &job.arguments {
        Value::Array(arguments) if arguments.is_empty() => format!("{VERDICT} / {}", job.function),
        arguments => {
            let name = format!("{VERDICT} / {} {arguments}", job.function);
            if name.chars().count() <= 255 {
                name
            } else {
                let digest = ring::digest::digest(&ring::digest::SHA256, arguments.to_string().as_bytes());
                let short: String = digest.as_ref()[..8].iter().map(|byte| format!("{byte:02x}")).collect();
                format!("{VERDICT} / {} {short}", job.function)
            }
        }
    }
}

/// What a job's check concludes, and its title. Unlike [`job_verdict`] it reads no summary, so it masks none.
pub fn job_title(job: &Job) -> (Conclusion, String) {
    let Some(answer) = &job.answer else {
        // An advisory job nobody waited for has no answer when its `report` check is posted: neutral, as with its failure.
        return if job.advisory() {
            (Conclusion::Neutral, "Advisory: No answer".to_owned())
        } else {
            (Conclusion::Failure, "No answer".to_owned())
        };
    };
    let conclusion = match answer.outcome {
        _ if job.taken_back => {
            if job.advisory() {
                Conclusion::Neutral
            } else {
                Conclusion::Failure
            }
        }
        Outcome::Passed if answer.value["conclusion"] == "neutral" => Conclusion::Neutral,
        Outcome::Passed => Conclusion::Success,
        Outcome::Skipped => Conclusion::Neutral,
        // An advisory job's failure is shown, never red: the verdict doesn't count it, and neither does a ruleset that
        // requires the job's own `report` check.
        Outcome::Failed | Outcome::NoAnswer | Outcome::Cancelled if job.advisory() => Conclusion::Neutral,
        Outcome::Failed | Outcome::NoAnswer | Outcome::Cancelled => Conclusion::Failure,
    };
    let own = if job.taken_back { Some("Taken back") } else { answer.value["title"].as_str() };
    let mut title = own.map_or_else(|| answer.outcome.as_str().replace('_', " "), str::to_owned);
    if job.advisory() {
        title = format!("Advisory: {title}");
    }
    (conclusion, title)
}

/// What a job's check says.
pub fn job_verdict(job: &Job) -> Verdict {
    let (conclusion, title) = job_title(job);
    let Some(answer) = &job.answer else {
        return Verdict::new(conclusion, title, "The run ended without an answer for this job.");
    };
    let masked = !commands::is_machine(&job.function) || answer.value[MASKED] == true;
    let summary = if masked { Cow::Borrowed(answer.summary.as_str()) } else { Cow::Owned(mask_stored(&answer.summary)) };
    let summary = if commands::is_machine(&job.function) { amounts::stored(&summary) } else { Cow::Borrowed(&*summary) };
    let log = match &answer.log {
        None => "",
        Some(Log::Text(log)) => log,
        Some(Log::Key(_)) => "The job's log is not in this list.",
        Some(Log::Expired) => LOG_GONE,
        Some(Log::Unread) => "The job's log can't be read now.",
    };
    let summary = if log.is_empty() { summary } else { Cow::Owned(format!("{summary}\n\n{log}")) };
    Verdict::new(conclusion, title, with_source(&summary, answer.outcome, job.source()))
}

/// A machine job's summary as a mek before #550 stored it, masked now: it is shown again when its answer is reused or
/// kept, and by mek's API. The log in it was cut first, so its first line, which can be the end of a secret, goes too,
/// and so does the end of a private key whose start was cut off.
fn mask_stored(summary: &str) -> String {
    let cut = summary.split_once(CUT_UNMASKED).and_then(|(head, block)| Some((head, block.split_once('\n')?)));
    let text = match cut {
        Some((head, (fence, log))) => {
            let log = match log.split_once("PRIVATE KEY-----") {
                Some((body, rest)) if !body.contains("-----BEGIN") => rest,
                _ => log,
            };
            let log = log.split_once('\n').map_or("", |(_, rest)| rest);
            format!("{head}{CUT_UNMASKED}{fence}\n{log}")
        }
        None => summary.to_owned(),
    };
    let mut masked = match scrub(&text) {
        Ok(masked) => masked,
        Err(error) => {
            tracing::warn!(%error, "a stored answer isn't shown");
            return UNJUDGED.to_owned();
        }
    };
    // A private key without its end is masked to the text's end, the fence that closes the log included.
    if let Some(fence) = summary::open_fence(&masked) {
        masked.push_str(&format!("\n{fence}\n"));
    }
    masked
}

/// Whether `job` is advisory and didn't pass: its answer failed, has none, or it never got one.
fn advisory_failed(job: &Job) -> bool {
    job.advisory() && !job.answer.as_ref().is_some_and(|answer| answer.outcome.is_fine())
}

/// The summary, then where the answer came from. A skipped job was not run, so it has no source to show.
fn with_source(summary: &str, outcome: Outcome, source: Source) -> String {
    let line = match (outcome, source) {
        (Outcome::Skipped, _) => return summary.to_owned(),
        (_, Source::Mek) => "Result: run by mek.",
        (_, Source::Reused) => "Result: reused from an earlier run with the same inputs.",
        (_, Source::Local) => "Result: reported from a local run on the owner's machine.",
    };
    if summary.is_empty() { line.to_owned() } else { format!("{summary}\n\n{line}") }
}

/// The `external_id` of every check mek posts for a pipeline run on these merged files: the files,
/// with mek's version, which fixes the judge's.
pub fn external_id(merge: &str) -> String {
    format!("{} pipeline {merge}", crate::lock::JUDGE)
}

/// What the summary says of a run that was to check local answers and compared nothing.
pub(crate) const NOT_CHECKED: &str = "Not checked:";

/// What the run's outcome says, as [`VERDICT`].
pub fn run_verdict(run: &Run) -> Verdict {
    let unchecked = || {
        let said = run.summary.as_deref().is_some_and(|said| said.contains(NOT_CHECKED));
        run.about.checks().is_some() && (said || matches!(run.outcome, Some(Outcome::NoAnswer | Outcome::Cancelled)))
    };
    let (conclusion, title) = match run.outcome {
        _ if unchecked() => (Conclusion::Neutral, "Not checked"),
        Some(Outcome::Passed) => (Conclusion::Success, "Passed"),
        Some(Outcome::NoAnswer) => (Conclusion::Failure, "No answer"),
        Some(Outcome::Cancelled) => (Conclusion::Failure, "Cancelled"),
        _ => (Conclusion::Failure, "Failed"),
    };
    Verdict::new(conclusion, title, run.summary.clone().unwrap_or_default())
}

/// The longest a job's name or title is in the verdict: a longer one is cut, so that every failed job fits.
const NAME_MAX: usize = 200;

/// The one check mek posts on a commit for a pipeline run (owner, 2026-12-19): the run's verdict, every job in a
/// table, then what each job said, open when it failed and folded when it didn't. One check instead of one per job
/// spends one GitHub write per commit; each job's own check stays in mek's API and app.
///
/// `note` is a line for the top of the summary (whose pull requests a merge group holds). It goes into the text that is
/// shared out under [`summary::MAX`], so that whatever the jobs said, the check fits.
pub(crate) fn run_verdict_with_jobs(run: &Run, jobs: &[Job], note: Option<&str>) -> Verdict {
    let mut verdict = run_verdict(run);
    if jobs.is_empty() {
        if let Some(note) = note {
            let said = std::mem::take(&mut verdict.summary);
            verdict.summary = if said.is_empty() { note.to_owned() } else { format!("{note}\n\n{said}") };
        }
        return verdict;
    }
    // A job that passed with a warning, such as `nagz()` over its size cap, says so on this check itself: its title and
    // its summary's first line, as GitHub shows them (the owner, 2026-12-20). The check stays green.
    let warnings: Vec<String> = jobs
        .iter()
        .filter_map(|job| job.answer.as_ref())
        .filter(|answer| answer.outcome == Outcome::Passed)
        .filter_map(|answer| answer.value["warning"].as_str().map(|w| summary::small(w, NAME_MAX)))
        .collect();
    let warned = (verdict.conclusion == Conclusion::Success && !warnings.is_empty()).then(|| warnings.join("; "));
    if let Some(warning) = &warned {
        verdict.title = format!("Passed with warnings: {warning}");
    }
    // Which jobs failed is in the title: GitHub shows it in the pull request's list of checks, without a click.
    if matches!(run.outcome, Some(Outcome::Failed | Outcome::NoAnswer))
        && let Some(title) = shown::failed_title(jobs)
    {
        verdict.title = title;
    }
    // An advisory job's failure doesn't turn the check red, so its title says there was one.
    match jobs.iter().filter(|job| advisory_failed(job)).count() {
        0 => {}
        1 => verdict.title.push_str(", 1 advisory job failed"),
        n => verdict.title.push_str(&format!(", {n} advisory jobs failed")),
    }
    let (mut rows, mut failed, mut passed) = (Vec::new(), Vec::new(), Vec::new());
    for (job, name) in jobs.iter().zip(shown::job_names(jobs)) {
        let shown = job_verdict(job);
        let title = summary::small(&shown.title, NAME_MAX);
        let time = job_time(job).unwrap_or_default();
        let is_failed = shown.conclusion == Conclusion::Failure;
        let line = format!("| `{}` | {} | {} | {time} |\n", cell(&name), job_mark(job, shown.conclusion), cell(&title));
        rows.push(summary::Row { failed: is_failed, name, line });
        if shown.summary.is_empty() {
            continue;
        }
        let name = rows.last().map_or_else(String::new, |r| r.name.clone());
        let part = summary::Section {
            start: section_start(&name, &title, is_failed),
            body: shown.summary.trim_end().to_owned(),
            end: section_end(is_failed).to_owned(),
        };
        if is_failed { failed.push(part) } else { passed.push(part) }
    }
    // What failed comes first, as it does below the table.
    rows.sort_by_key(|row| !row.failed);
    // The table says more than the run's short list of jobs, so it takes its place.
    let short = job_list(jobs.iter());
    let said = verdict.summary.strip_suffix(short.as_str()).unwrap_or(&verdict.summary).trim_end();
    let mut prefix = match note {
        Some(note) if said.is_empty() => note.to_owned(),
        Some(note) => format!("{note}\n\n{said}"),
        None => said.to_owned(),
    };
    if let Some(warning) = &warned {
        prefix = if prefix.is_empty() {
            format!("**Passed with warnings:** {warning}")
        } else {
            format!("**Passed with warnings:** {warning}\n\n{prefix}")
        };
    }
    if !prefix.is_empty() {
        prefix.push_str("\n\n");
    }
    prefix.push_str(summary::JOBS);
    failed.extend(passed);
    let summary = summary::assemble(&prefix, &rows, failed);
    verdict.summary = summary;
    verdict
}

/// A time as the checks show it.
fn secs(ms: u64) -> String {
    format!("{}.{:02} s", ms / 1000, ms % 1000 / 10)
}

/// The whole time of a machine job, start to settle: `at least` what is known of it, for one that was taken over from an
/// earlier start of mek with nothing to say when it began.
fn whole(timing: &dispatch::Timing) -> String {
    let ms = timing.start_ms.saturating_add(timing.report_ms).saturating_add(timing.settle_ms);
    let least = if timing.taken_over == Some(TakenOver::Unknown) { "at least " } else { "" };
    format!("{least}{}", secs(ms))
}

/// The time of a machine job this run, read back from its answer, without the provider's calls by kind. `None` for a job
/// with no machine timing or an answer from elsewhere.
///
/// A mek before 2027-01-02 stored the time of a job it took over as if the job began then. The machine's phases show it
/// where they are longer than that: such an answer reads as [`TakenOver::Unknown`].
fn kept_time(job: &Job) -> Option<(dispatch::Timing, Option<machine::Phases>)> {
    if job.source() != Source::Mek {
        return None;
    }
    let value = &job.answer.as_ref()?.value;
    let number = |from: &Value, key: &str| from.get(key)?.as_u64();
    let timing = value.get("timing")?;
    let mut timing = dispatch::Timing {
        start_ms: number(timing, "start_ms")?,
        start_steps: String::new(),
        report_ms: number(timing, "report_ms")?,
        settle_ms: number(timing, "settle_ms")?,
        taken_over: timing.get("taken_over").and_then(|t| serde_json::from_value(t.clone()).ok()),
    };
    let phases = value.get("phases").filter(|p| p.is_object()).map(|p| {
        let ms = |key| number(p, key).unwrap_or(0);
        machine::Phases {
            spec_ms: ms("spec_ms"),
            fetch_ms: ms("fetch_ms"),
            source_ms: ms("source_ms"),
            ready_ms: ms("ready_ms"),
            run_ms: ms("run_ms"),
            publish_ms: ms("publish_ms"),
            slot: p.get("slot").and_then(|s| serde_json::from_value(s.clone()).ok()),
            ..machine::Phases::default()
        }
    });
    let on_machine = phases.as_ref().map_or(0, machine::Phases::on_machine_ms);
    if timing.taken_over.is_none() && on_machine > timing.start_ms.saturating_add(timing.report_ms) {
        (timing.start_ms, timing.report_ms, timing.taken_over) = (0, on_machine, Some(TakenOver::Unknown));
    }
    Some((timing, phases))
}

/// How long a machine job took this run, start to settle, for the verdict's table: the job's own section can be cut
/// past GitHub's limit, the table never is. `None` as for `kept_time`.
fn job_time(job: &Job) -> Option<String> {
    kept_time(job).map(|(timing, _)| whole(&timing))
}

/// Where a machine job's time went this run, as its check's `Time:` line says, read back from its answer: for
/// the runs page, which shows it for a job that passed as for one that failed. `None` as for the table, and for an
/// answer kept from an earlier round (its time isn't this round's).
pub fn job_time_line(job: &Job) -> Option<String> {
    if job.answer.as_ref()?.summary.starts_with(KEPT) {
        return None;
    }
    let (timing, phases) = kept_time(job)?;
    Some(time_line(&timing, phases.as_ref()))
}

/// A table cell: one line, with no `|` that would end it.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

/// A job's result in the verdict's table.
pub(crate) fn mark(conclusion: Conclusion) -> &'static str {
    match conclusion {
        Conclusion::Success => "passed",
        Conclusion::Neutral => "skipped",
        Conclusion::Failure => "failed",
    }
}

/// A job's result in the verdict's table, an advisory job's as such: `advisory: failed` is no failure of the verdict.
fn job_mark(job: &Job, conclusion: Conclusion) -> String {
    match (job.advisory(), advisory_failed(job)) {
        (false, _) => mark(conclusion).to_owned(),
        (true, true) => "advisory: failed".to_owned(),
        (true, false) => format!("advisory: {}", mark(conclusion)),
    }
}

/// Where a job's part of the verdict's summary starts: a heading when it failed, a fold when it didn't.
pub(crate) fn section_start(name: &str, title: &str, failed: bool) -> String {
    if failed {
        format!("\n### `{}`: {}\n\n", cell(name), cell(title))
    } else {
        let html = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        format!("\n<details><summary><code>{}</code>: {}</summary>\n\n", html(name), html(&cell(title)))
    }
}

/// Where a job's part of the verdict's summary ends.
pub(crate) fn section_end(failed: bool) -> &'static str {
    if failed { "\n" } else { "\n\n</details>\n" }
}

/// A call of the program, for the worker.
enum Request {
    Start {
        function: &'static str,
        arguments: Option<Value>,
        reply: oneshot::Sender<Result<JobId, String>>,
    },
    Wait {
        job: Option<JobId>,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// `together()`'s checks: a job for each.
    Together {
        arguments: Option<Value>,
        reply: oneshot::Sender<Result<Vec<JobId>, String>>,
    },
}

fn refuse(message: String) -> HostValue {
    HostError::located("TypeError", message)
}

/// Why a machine function has no answer for a fork's pull request, or for a merge group, which can hold one.
const NOT_FOR_A_FORK: &str =
    "no machine for this change: it is a fork's pull request, or a merge group not known to hold only the repository's own";

/// What the program gets when mek, not the program, failed: the run isn't judged, and is run again.
const MEK_FAILED: &str = "mek failed to do this, and will run the pipeline again";

fn function(name: &'static str, requests: &mpsc::UnboundedSender<Request>) -> DurableFunction {
    let (start, wait) = (requests.clone(), requests.clone());
    DurableFunction::new(
        move |args, _| {
            let arguments = HostValue::array(args).to_json();
            let (reply, answer) = oneshot::channel();
            let sent = start.send(Request::Start { function: name, arguments, reply });
            async move {
                sent.map_err(|_| refuse(MEK_FAILED.to_owned()))?;
                let job = answer.await.map_err(|_| refuse(MEK_FAILED.to_owned()))?.map_err(refuse)?;
                Ok(Data::from(json!(job)))
            }
        },
        move |data, _| {
            let (reply, answer) = oneshot::channel();
            let sent = wait.send(Request::Wait { job: data.to_json().as_i64(), reply });
            async move {
                sent.map_err(|_| refuse(MEK_FAILED.to_owned()))?;
                let value = answer.await.map_err(|_| refuse(MEK_FAILED.to_owned()))?.map_err(refuse)?;
                Ok(HostValue::from_json(&value))
            }
        },
        // A job that the program doesn't wait for has no answer when the run ends, so the run is red.
        |_, _| async {},
    )
}

/// `together()`: starts a job for each check, and waits for them all. Its value is the list of theirs, in order.
fn together_function(requests: &mpsc::UnboundedSender<Request>) -> DurableFunction {
    let (start, wait) = (requests.clone(), requests.clone());
    DurableFunction::new(
        move |args, _| {
            let arguments = HostValue::array(args).to_json();
            let (reply, answer) = oneshot::channel();
            let sent = start.send(Request::Together { arguments, reply });
            async move {
                sent.map_err(|_| refuse(MEK_FAILED.to_owned()))?;
                let jobs = answer.await.map_err(|_| refuse(MEK_FAILED.to_owned()))?.map_err(refuse)?;
                Ok(Data::from(json!(jobs)))
            }
        },
        move |data, _| {
            // Every wait is asked for at once, so each check is posted as its job ends; a check named twice is one job,
            // waited for once.
            let jobs = data.to_json().as_array().cloned().unwrap_or_default();
            let mut answers: Vec<(Option<JobId>, _)> = Vec::new();
            for job in jobs.iter().map(Value::as_i64) {
                if answers.iter().all(|(asked, _)| *asked != job) {
                    let (reply, answer) = oneshot::channel();
                    answers.push((job, wait.send(Request::Wait { job, reply }).map(|()| answer)));
                }
            }
            async move {
                let mut values = BTreeMap::new();
                for (job, answer) in answers {
                    let answer = answer.map_err(|_| refuse(MEK_FAILED.to_owned()))?;
                    values.insert(job, answer.await.map_err(|_| refuse(MEK_FAILED.to_owned()))?.map_err(refuse)?);
                }
                let list = jobs.iter().map(|job| values.get(&job.as_i64()).cloned().unwrap_or_default()).collect();
                Ok(HostValue::from_json(&Value::Array(list)))
            }
        },
        |_, _| async {},
    )
}

/// Checks a call: one object of options at most, and only those the function has.
fn arguments(name: &str, options: &[&str], arguments: Option<Value>) -> Result<Value, String> {
    let arguments = arguments.ok_or_else(|| format!("{name}: takes only data"))?;
    match arguments.as_array().map(Vec::as_slice) {
        Some([]) => {}
        Some([Value::Object(fields)]) => {
            if let Some(key) = fields.keys().find(|key| !options.contains(&key.as_str())) {
                return Err(format!("{name}: there is no option `{key:.100}`"));
            }
            for flag in ["advisory", "when"] {
                if fields.get(flag).is_some_and(|value| !value.is_boolean()) {
                    return Err(format!("{name}: `{flag}` must be true or false"));
                }
            }
            if let Some(report) = fields.get("report") {
                report.as_str().and_then(report_name).ok_or_else(|| {
                    format!("{name}: `report` must be a name of 1 to {MAX_REPORT} letters, digits, `.`, `_` or `-`, not `{VERDICT}`")
                })?;
            }
        }
        _ => return Err(format!("{name}: takes one object of options")),
    }
    Ok(arguments)
}

/// The longest name a call's `report` may have.
const MAX_REPORT: usize = 64;

/// `name` if a call's `report` may be it: it becomes the check `mek / <name>`, so it is short, plain and never the
/// verdict's own name.
pub(crate) fn report_name(name: &str) -> Option<&str> {
    let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    (plain && !name.is_empty() && name.len() <= MAX_REPORT && name != VERDICT).then_some(name)
}

/// A call's arguments without its `report`, and the name it gave. The name isn't part of what the job is: adding
/// one to a call keeps the job's name, its inputs and every answer reused for it.
pub(crate) fn take_report(arguments: Value) -> (Value, Option<String>) {
    let Value::Array(mut list) = arguments else { return (arguments, None) };
    let Some(Value::Object(fields)) = list.first_mut() else { return (Value::Array(list), None) };
    let report = fields.remove("report").and_then(|name| name.as_str().map(str::to_owned));
    if fields.is_empty() {
        list.clear();
    }
    (Value::Array(list), report)
}

/// A call's arguments without `advisory`, as [`take_report`] leaves them without `report`.
fn without_advisory(arguments: &Value) -> Value {
    let mut arguments = arguments.clone();
    if let Some(Value::Object(fields)) = arguments.as_array_mut().and_then(|list| list.first_mut()) {
        fields.remove("advisory");
        if fields.is_empty()
            && let Some(list) = arguments.as_array_mut()
        {
            list.clear();
        }
    }
    arguments
}

/// The one object of options a call took, or none when it took none.
pub(crate) fn options_of(arguments: &Value) -> Option<&Map<String, Value>> {
    match arguments.as_array().map(Vec::as_slice) {
        Some([Value::Object(fields)]) => Some(fields),
        _ => None,
    }
}

/// A list of strings from JSON, refusing anything else: a pipeline's options are data a stranger wrote.
fn strings(function: &str, fields: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    match fields.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            for item in items {
                match item.as_str() {
                    Some(text) if !text.is_empty() && text.len() <= 200 && !text.contains(char::is_control) => out.push(text.to_owned()),
                    _ => return Err(format!("{function}: `{key}` must be a list of short strings")),
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("{function}: `{key}` must be a list of strings")),
    }
}

/// What a `second` lockfile path must be: a lockfile in the repository, relative, that mek can ask for.
fn second_path(function: &str, path: &str) -> Result<String, String> {
    let refuse = |why: &str| format!("{function}: `second` {why}: `{path:.100}`");
    if path == "Cargo.lock" {
        return Err(refuse("is the root `Cargo.lock`, which is always judged"));
    }
    let parts: Vec<&str> = path.split('/').collect();
    let ok = !path.is_empty()
        && path.len() <= 200
        && parts.len() >= 2
        && parts.last() == Some(&"Cargo.lock")
        && parts.iter().all(|part| !part.is_empty() && !matches!(*part, "." | ".."))
        && path.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'));
    if ok { Ok(path.to_owned()) } else { Err(refuse("must be the path of a `Cargo.lock` in the repository")) }
}

/// The most lockfiles `second` may name: simee has three beside its root one.
const MAX_SECOND: usize = 8;

/// A `lockRules` call's options and the other lockfiles it judges beside the root one, refusing what it
/// doesn't understand: a kind that doesn't exist is refused, not ignored, and so is a non-string anywhere.
/// `second` is one path or a list of them, each named once; so is `stale`, the lockfiles that must stay in step
/// with the root one (lock-rules' `stale --with Cargo.lock`).
fn lock_options(function: &str, arguments: &Value) -> Result<(LockOptions, Vec<String>, Vec<String>), String> {
    let empty = Map::new();
    let fields = options_of(arguments).unwrap_or(&empty);
    let mut options = LockOptions::default();
    if fields.contains_key("warn") {
        options.warn = Vec::new();
        for kind in strings(function, fields, "warn")? {
            let parsed = match kind.as_str() {
                "duplicate" | "Duplicate" => Some(lock_rules::Kind::Duplicate),
                "source" | "Source" => Some(lock_rules::Kind::Source),
                _ => None,
            };
            match parsed {
                Some(kind) => options.warn.push(kind),
                None => return Err(format!("{function}: there is no lock-rules kind `{kind:.100}` to warn about")),
            }
        }
    }
    options.allow_duplicate = strings(function, fields, "allowDuplicate")?;
    let second = lock_paths(function, fields, "second")?;
    let stale = lock_paths(function, fields, "stale")?;
    Ok((options, second, stale))
}

/// The lockfiles an option names: one path or a list of 1 to [`MAX_SECOND`], each once, none the root one.
fn lock_paths(function: &str, fields: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    let named = |path: &str| second_path(function, path).map_err(|e| e.replacen("`second`", &format!("`{key}`"), 1));
    match fields.get(key) {
        None => Ok(Vec::new()),
        Some(Value::String(path)) => Ok(vec![named(path)?]),
        Some(Value::Array(paths)) => {
            if paths.is_empty() || paths.len() > MAX_SECOND {
                return Err(format!("{function}: `{key}` names 1 to {MAX_SECOND} lockfiles"));
            }
            let mut out: Vec<String> = Vec::new();
            for path in paths {
                let Some(path) = path.as_str() else {
                    return Err(format!("{function}: `{key}` must be a string or a list of strings"));
                };
                let path = named(path)?;
                if out.contains(&path) {
                    return Err(format!("{function}: `{key}` names `{path}` twice"));
                }
                out.push(path);
            }
            Ok(out)
        }
        Some(_) => Err(format!("{function}: `{key}` must be a string or a list of strings")),
    }
}

/// A `plan` call's config, as ci-verdict reads it, refused whole when it doesn't parse: unknown keys at
/// every level, wrong types, and a check that names crates, whose folders only a checkout knows.
fn plan_config(arguments: &Value) -> Result<ci_verdict::Config, String> {
    let only = |function: &str, fields: &Map<String, Value>, allowed: &[&str]| -> Result<(), String> {
        match fields.keys().find(|key| !allowed.contains(&key.as_str())) {
            Some(key) => Err(format!("{function}: there is no option `{key:.100}`")),
            None => Ok(()),
        }
    };
    let Some(fields) = options_of(arguments) else {
        return Err("plan: takes one object, the config".to_owned());
    };
    only("plan", fields, &["check", "full", "nothing", "reach", "strict"])?;
    for key in ["full", "nothing"] {
        strings("plan", fields, key)?;
    }
    for key in ["reach", "strict"] {
        if let Some(flag) = fields.get(key)
            && !flag.is_boolean()
        {
            return Err(format!("plan: `{key}` must be true or false"));
        }
    }
    let reach = fields.get("reach") == Some(&Value::Bool(true));
    let Some(checks) = fields.get("check").and_then(Value::as_object) else {
        return Err("plan: `check` must name the checks".to_owned());
    };
    if checks.is_empty() {
        return Err("plan: `check` names no checks".to_owned());
    }
    for (name, check) in checks {
        if name == "why" {
            return Err("plan: a check can't be called `why`: it holds each check's reason".to_owned());
        }
        if reach && name == "reach" {
            return Err("plan: a check can't be called `reach` beside `reach: true`: it holds the crates".to_owned());
        }
        let Some(check) = check.as_object() else {
            return Err(format!("plan: check `{name:.100}` must be an object"));
        };
        only("plan", check, &["always", "crates", "paths"])?;
        if let Some(always) = check.get("always")
            && !always.is_boolean()
        {
            return Err(format!("plan: check `{name:.100}`: `always` must be true or false"));
        }
        for key in ["crates", "paths"] {
            strings("plan", check, key)?;
        }
        if check.get("crates").and_then(Value::as_array).is_some_and(|crates| !crates.is_empty()) {
            return Err(format!(
                "plan: check `{name:.100}`: `crates` needs a checkout to find their folders in, and mek's server has none"
            ));
        }
    }
    let mut fields = fields.clone();
    fields.remove("reach");
    let settings: ci_verdict::Settings = serde_json::from_value(Value::Object(fields)).map_err(|e| format!("plan: {e:.200}"))?;
    ci_verdict::Config::new(settings).map_err(|e| format!("plan: {e:.200}"))
}

/// Whether a `plan` call asked for the crates the change reaches (`reach: true`).
fn plan_reach(arguments: &Value) -> bool {
    options_of(arguments).and_then(|fields| fields.get("reach")) == Some(&Value::Bool(true))
}

/// The most uncovered files a strict `plan` names, as ci-verdict's command does.
const UNCOVERED_SHOWN: usize = 100;

/// GitHub's compare lists at most this many files, so a list this long may not be all of them.
const COMPARE_FILES: usize = 300;

/// Whether a change to `path` changes the pipeline file, `plan`'s "own config": the file, or a folder of it
/// (a link or a submodule changes under its own name).
fn is_own_config(path: &str) -> bool {
    FILE.strip_prefix(path).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether a strict config would refuse `path`: no pattern covers it, and it isn't the pipeline file.
fn uncovered(config: &ci_verdict::Config, path: &str) -> bool {
    !config.covers(path) && !is_own_config(path)
}

/// What `strict: true` finds, as ci-verdict's command finds it.
enum Strict {
    /// The files without a rule, sorted: none, and the plan passes.
    Uncovered(Vec<String>),
    /// The merge's files couldn't all be listed, so nothing says which are still there.
    Unlisted,
}

/// The changed paths that can reach a crate: those `plan`'s `nothing` doesn't cover, matched as ci-verdict
/// matches them. A config with no `nothing` keeps every path.
fn reaching_paths(arguments: &Value, changed: &[String]) -> Result<Vec<String>, String> {
    let nothing = options_of(arguments).map(|fields| strings("plan", fields, "nothing")).transpose()?.unwrap_or_default();
    if nothing.is_empty() {
        return Ok(changed.to_vec());
    }
    // `nothing` gives way to a check that names a path, so the one check here names a path no repository
    // has: a path that `nothing` covers leaves it off, and any other path is one that nothing covers, which
    // runs everything. Were that path there after all, it would be kept, which is the safe side.
    let settings = json!({"nothing": nothing, "check": {"reach": {"paths": [".mek/reach/none"]}}});
    let settings: ci_verdict::Settings = serde_json::from_value(settings).map_err(|e| format!("plan: {e:.200}"))?;
    let config = ci_verdict::Config::new(settings).map_err(|e| format!("plan: {e:.200}"))?;
    Ok(changed
        .iter()
        .filter(|path| config.plan(std::slice::from_ref(*path)).checks.get("reach").is_none_or(|check| check.run))
        .cloned()
        .collect())
}

/// The workspace manifests to read for `reach`: every `Cargo.toml` that isn't in a directory with a
/// `Cargo.lock` of its own (another workspace), by path and blob id, sorted by path.
fn workspace_manifests(entries: &[TreeEntry]) -> Vec<&TreeEntry> {
    let others: BTreeSet<&str> = entries.iter().filter_map(|entry| entry.path.strip_suffix("/Cargo.lock")).collect();
    let mut manifests: Vec<&TreeEntry> = entries
        .iter()
        .filter(|entry| entry.kind != Kind::Submodule && entry.kind != Kind::Link)
        .filter(|entry| entry.path == "Cargo.toml" || entry.path.ends_with("/Cargo.toml"))
        .filter(|entry| {
            let dir = entry.path.strip_suffix("Cargo.toml").unwrap_or_default().trim_end_matches('/');
            // The directory and each ancestor, by lookup: the entries can be many, and so can the lockfiles.
            !dir.match_indices('/').map(|(at, _)| at).chain([dir.len()]).any(|end| dir.get(..end).is_some_and(|d| others.contains(d)))
        })
        .collect();
    manifests.sort_by(|a, b| a.path.cmp(&b.path));
    manifests
}

/// The packages by path of the workspace whose `Cargo.lock` is `lock`: a manifest of any other name belongs to no
/// member, such as a standalone crate with no lockfile. `None` when the lockfile can't be read.
fn locked_by_path(lock: &str) -> Option<BTreeSet<String>> {
    let graph = one_unit::deps::graph(lock)?;
    Some(graph.into_iter().filter(|uses| uses.package.source.is_none()).map(|uses| uses.package.name).collect())
}

/// Whether `reach.platforms` can depend on the file at `path`: a source one-unit's `platforms` reads or names, or a
/// manifest, which says where a package's files end.
fn platform_input(path: &str) -> bool {
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    name == "Cargo.toml"
        || name.rsplit_once('.').is_some_and(|(_, ext)| matches!(ext, "rs" | "c" | "h" | "cc" | "cpp" | "hpp" | "m" | "mm" | "swift"))
}

/// The paths a root manifest's `[workspace]` excludes and lists as members, read once and kept as sets of normalized
/// paths: a fork's manifest can be megabytes, and there is a package for each of up to [`MAX_MANIFESTS`] directories
/// to ask about. Asking costs the depth of the directory, whatever the lists hold.
///
/// **cargo's rule for an entry** (`Workspace::is_excluded`, each form checked against `cargo metadata` by the e2e test
/// `cargo_metadata_agrees_with_reach_on_which_packages_a_workspace_excludes`): a package is excluded when its directory
/// is at or below `root.join(entry)` of an `exclude`, and not at or below one of `members`, compared by path
/// components. So `x`, `./x`, `x/`, `x//y` and `x/./y` are one path each; `""` and `.` are the root, and everything is
/// below it; an entry with `..`, or a glob (`*`, a literal there), is compared as written and is no directory's
/// ancestor, so it matches nothing; and an absolute entry replaces the root in `join`, so it matches nothing in the
/// repository either, though cargo on another machine could name a path that is. Where the tool can't be sure, the
/// crate stays in: an absolute or drive-lettered `exclude` is ignored, and one in `members`, which might protect any
/// package, ends all exclusion.
#[derive(Default)]
struct Excluded {
    exclude: BTreeSet<String>,
    members: BTreeSet<String>,
    /// A `members` entry that could name any path: nothing is excluded.
    unsure: bool,
}

/// `path` as cargo compares it, by components: no `./`, empty component or trailing slash.
fn normalized(path: &str) -> String {
    path.split('/').filter(|c| !c.is_empty() && *c != ".").collect::<Vec<_>>().join("/")
}

/// Whether `path` is rooted somewhere else than the workspace: absolute, or with a drive or a backslash, which
/// are the other systems' ways.
fn elsewhere(path: &str) -> bool {
    path.starts_with('/') || path.contains('\\') || path.as_bytes().get(1) == Some(&b':')
}

impl Excluded {
    /// From the text of the root manifest; one that isn't TOML excludes nothing.
    fn of(root: &str) -> Excluded {
        let Ok(table) = root.parse::<toml::Table>() else { return Excluded::default() };
        let paths = |key: &str| -> Vec<&str> {
            let list = table.get("workspace").and_then(|w| w.get(key)).and_then(toml::Value::as_array);
            list.into_iter().flatten().filter_map(toml::Value::as_str).collect()
        };
        let (exclude, members) = (paths("exclude"), paths("members"));
        Excluded {
            exclude: exclude.iter().filter(|e| !elsewhere(e)).map(|e| normalized(e)).collect(),
            members: members.iter().filter(|m| !elsewhere(m)).map(|m| normalized(m)).collect(),
            unsure: members.iter().any(|m| elsewhere(m)),
        }
    }

    /// Whether cargo leaves the package in `dir` out of the workspace, as cargo's own `is_excluded` does: `dir` is at
    /// or below a path of `[workspace] exclude`, and not at or below one that `members` names itself (a glob in
    /// `members` names nothing). Such a package can be in `Cargo.lock`, as a path dependency of a member, and no
    /// `-p` can select it.
    fn contains(&self, dir: &str) -> bool {
        self.contains_counting(dir, &mut 0)
    }

    /// [`Excluded::contains`], adding to `steps` each lookup it makes: two for each ancestor of `dir` and `dir`.
    fn contains_counting(&self, dir: &str, steps: &mut usize) -> bool {
        if self.unsure {
            return false;
        }
        let dir = normalized(dir);
        let (mut excluded, mut member) = (false, false);
        let ends = dir.match_indices('/').map(|(at, _)| at).chain([dir.len()]);
        for end in ends {
            let prefix = dir.get(..end).unwrap_or_default();
            *steps = steps.saturating_add(2);
            excluded |= self.exclude.contains(prefix);
            member |= self.members.contains(prefix);
        }
        // The workspace's own directory is the empty path.
        *steps = steps.saturating_add(2);
        excluded |= self.exclude.contains("");
        member |= self.members.contains("");
        excluded && !member
    }
}

/// Whether cargo leaves the package in `dir` out of the workspace whose root manifest is `root`
/// ([`Excluded::contains`]), for a test that asks cargo.
#[doc(hidden)]
pub fn excluded_from_workspace(root: &str, dir: &str) -> bool {
    Excluded::of(root).contains(dir)
}

/// A manifest's `[package] name`, or `None` for a virtual manifest or one that isn't TOML.
fn package_name(text: &str) -> Option<String> {
    let table: toml::Table = text.parse().ok()?;
    table.get("package")?.get("name")?.as_str().map(str::to_owned)
}

/// What `plan({ reach: true })` answers, as data for the program: `crates` is always the list to act on —
/// the changed crates and their dependents, or every crate when it can't tell (`everything`, with `why`).
fn reach_value(reach: &one_unit::reach::Reach, all: &[String]) -> (Value, Vec<String>) {
    match reach {
        one_unit::reach::Reach::Crates { changed, dependents } => {
            // Only what `-p` can select: the lockfile also lists a path dependency the workspace excludes.
            let (changed, dependents): (Vec<&String>, Vec<&String>) = (
                changed.iter().filter(|c| all.binary_search(c).is_ok()).collect(),
                dependents.iter().filter(|c| all.binary_search(c).is_ok()).collect(),
            );
            let mut crates: Vec<String> = changed.iter().chain(&dependents).map(|c| (*c).clone()).collect();
            crates.sort();
            let line = if crates.is_empty() {
                "reach: no crate".to_owned()
            } else {
                format!("reach: {} crates ({} changed, {} using them)", crates.len(), changed.len(), dependents.len())
            };
            (json!({"everything": false, "crates": crates, "changed": changed, "dependents": dependents}), vec![line])
        }
        one_unit::reach::Reach::Everything(why) => (
            json!({"everything": true, "why": why, "crates": all, "changed": all, "dependents": []}),
            vec![format!("reach: every crate ({why})")],
        ),
    }
}

/// `reach.platforms` of `plan({ reach: true })`, as data for the program: `macos.crates` is every crate of the workspace
/// that can behave differently on macOS (Apple silicon) than on Linux (x86-64), with its first reason in
/// `macos.why`, or every crate when it can't tell (`macos.everything`, with `macos.reason`). A crate the change
/// reaches whose tests need a Mac is in both `reach.crates` and `reach.platforms.macos.crates`. `macos.tests` names,
/// for each of those crates, the tests that can differ as a nextest filterset term (one-unit's `platforms::tests`), to
/// give `test({ filter })`; a crate missing from it is every test of the crate (`package(=name)`).
fn platforms_value(platforms: &one_unit::platforms::Platforms, tests: &BTreeMap<String, String>, all: &[String]) -> (Value, String) {
    let against = one_unit::cfg::X86_64_LINUX.triple;
    let target = one_unit::cfg::AARCH64_MACOS.triple;
    match platforms {
        one_unit::platforms::Platforms::Crates(found) => {
            let crates: Vec<&String> = found.keys().filter(|name| all.binary_search(name).is_ok()).collect();
            // The same crates `-p` can select: a test filter of a crate the workspace excludes names nothing to run.
            let tests: BTreeMap<&String, &String> = tests.iter().filter(|(name, _)| all.binary_search(name).is_ok()).collect();
            let why: Map<String, Value> = found
                .iter()
                .filter(|(name, _)| crates.contains(name))
                .map(|(name, reasons)| (name.clone(), json!(reasons.first())))
                .collect();
            let line = format!("platforms: {} of {} crates can behave differently on macOS than on Linux", crates.len(), all.len());
            (
                json!({"macos": {"target": target, "against": against, "everything": false, "crates": crates, "why": why, "tests": tests}}),
                line,
            )
        }
        one_unit::platforms::Platforms::Everything(reason) => (
            json!({"macos": {"target": target, "against": against, "everything": true, "reason": reason, "crates": all, "why": {}, "tests": {}}}),
            format!("platforms: every crate ({reason})"),
        ),
    }
}

/// The worse of two conclusions: a failure over a neutral answer over a success.
fn worse(a: Conclusion, b: Conclusion) -> Conclusion {
    match (a, b) {
        (Conclusion::Failure, _) | (_, Conclusion::Failure) => Conclusion::Failure,
        (Conclusion::Neutral, _) | (_, Conclusion::Neutral) => Conclusion::Neutral,
        _ => Conclusion::Success,
    }
}

/// Checks one call's own arguments beyond the options it may take: `plan`'s config and `lockRules`' kinds
/// are refused at the call, before any job is made of them.
fn validate_call(function: &str, arguments: &Value) -> Result<(), String> {
    match function {
        "a11yLint" => crate::rune_lint::root_option(options_of(arguments)).map(|_| ()),
        "plan" => plan_config(arguments).map(|_| ()),
        "lockRules" => lock_options(function, arguments).map(|_| ()),
        "actions" => crate::actions::options(options_of(arguments)).map(|_| ()),
        "release" => crate::release::changelog_option(options_of(arguments)).map(|_| ()),
        f if commands::is_machine(f) => {
            workspace(arguments)
                .and_then(|_| place(arguments))
                .and_then(|_| commands::command(f, options_of(arguments)))
                // `archive: "yes"` is refused here, not read as no `archive` at the job's dispatch.
                .and_then(|_| commands::archived(f, options_of(arguments)))
                .map(|_| ())
        }
        _ => Ok(()),
    }
}

/// Where a machine function runs, its `on`: [`PLACES`]' names; `None` for Fly, mek's own machines.
pub(crate) fn place(arguments: &Value) -> Result<Option<&'static str>, String> {
    let Some(given) = options_of(arguments).and_then(|fields| fields.get("on")) else { return Ok(None) };
    let Some(on) = given.as_str() else { return Err("`on` is where the job runs, as a string".to_owned()) };
    match PLACES.iter().find(|p| **p == on) {
        Some(&"fly") => Ok(None),
        Some(p) => Ok(Some(*p)),
        None => Err(format!("`on` is one of {}, not {on:?}", PLACES.join(", "))),
    }
}

/// Where a machine function may run: `fly`, mek's machines (the default), or `mac`, the tenant's own Mac
/// through a runner (docs/runners.md).
pub const PLACES: &[&str] = &["fly", "mac"];

/// A machine function's `workspace`: a directory below the repository's root, or the root.
pub(crate) fn workspace(arguments: &Value) -> Result<String, String> {
    let Some(given) = options_of(arguments).and_then(|fields| fields.get("workspace")) else { return Ok(String::new()) };
    let Some(dir) = given.as_str() else { return Err("`workspace` is a directory's path, as a string".to_owned()) };
    let below = !dir.starts_with('/') && dir.split('/').all(|part| !part.is_empty() && part != "." && part != "..");
    if dir.is_empty() || below {
        Ok(dir.to_owned())
    } else {
        Err(format!("`workspace` must be a directory below the repository's root, not {dir:?}"))
    }
}

/// What a machine wrote, masked: its report's summary, and its log's end as a block of the check.
struct Masked {
    said: String,
    log: String,
}

/// Masks what `done`'s machine wrote (#550).
fn mask_done(done: &Done) -> Result<Masked, Unjudged> {
    // Past its cap a log's last line ends anywhere, in the middle of a token too: it isn't shown.
    let whole =
        if done.dropped > 0 { done.log.iter().rposition(|b| *b == b'\n').map_or(0, |at| at.saturating_add(1)) } else { done.log.len() };
    let (tail, cut, errors) = scrub_tail_and_errors(done.log.get(..whole).unwrap_or_default(), LOG_TAIL, LOG_ERRORS)?;
    let cut = match (done.dropped > 0, cut) {
        (true, _) => "The job wrote more than mek keeps, so the log's last lines aren't here.\n\n",
        (false, true) => "Only the end of the log is here.\n\n",
        (false, false) => "",
    };
    let said = scrub(done.report.as_ref().map_or("", |r| &r.summary))?;
    let errors = if errors.is_empty() {
        String::new()
    } else {
        format!("The first errors from before the part below:\n\n{}\n", summary::fenced(&errors))
    };
    Ok(Masked { said, log: format!("{cut}{errors}{}", summary::fenced(&tail)) })
}

/// [`machine_answer`] with what the machine wrote masked off the async threads: a log is up to 8 MiB
/// ([`machine::MAX_LOG`]). If masking fails, nothing the machine wrote is shown.
async fn masked_answer(function: &str, done: Result<Done, String>) -> Result<Answer, mek_runs::Error> {
    let done = match done {
        Ok(done) => Arc::new(done),
        Err(why) => return no_machine(function, &why),
    };
    let task = tokio::task::spawn_blocking({
        let done = done.clone();
        move || mask_done(&done)
    });
    let wrote = match task.await {
        Ok(wrote) => wrote.map_err(|error| error.to_string()),
        Err(_) => Err("masking panicked".to_owned()),
    };
    let wrote = wrote.inspect_err(|error| tracing::warn!(function, error, "a machine job's log isn't shown"));
    machine_answer(&done, wrote.ok())
}

fn no_machine(function: &str, why: &str) -> Result<Answer, mek_runs::Error> {
    let value = json!({"conclusion": "neutral", "title": "No machine"});
    let why = scrub(why).unwrap_or_else(|error| {
        tracing::warn!(function, %error, "why a job got no machine isn't shown");
        UNJUDGED.to_owned()
    });
    Answer::new(Outcome::NoAnswer, value, &format!("mek couldn't run `{function}()` on a machine: {why}"))
}

/// The title of a machine job that was killed at its limit.
const TIMED_OUT: &str = "Timed out";

/// Whether `answer`, of a machine of mek's, is the command's own "no": it ended by itself, with a code that is its own. Not
/// a command that was killed (128 and above, or at its limit) or wasn't found (126, 127): that can be the machine's fault.
fn says_no(answer: &Answer) -> bool {
    let own = answer.value["exit"].as_i64().is_some_and(|exit| (1..=125).contains(&exit));
    answer.outcome == Outcome::Failed && own && answer.value["title"] != TIMED_OUT
}

/// What a machine's end means for its job. `None`: what it wrote couldn't be masked.
fn machine_answer(done: &Done, wrote: Option<Masked>) -> Result<Answer, mek_runs::Error> {
    let (outcome, conclusion, title) = match done.report.as_ref().map(|r| r.ending) {
        Some(machine::Ending::Passed) => (Outcome::Passed, "success", "Passed".to_owned()),
        Some(machine::Ending::Failed) => {
            (Outcome::Failed, "failure", format!("Failed with exit code {}", done.report.as_ref().and_then(|r| r.exit).unwrap_or(-1)))
        }
        Some(machine::Ending::TimedOut) => (Outcome::Failed, "failure", TIMED_OUT.to_owned()),
        Some(machine::Ending::Broken) => (Outcome::NoAnswer, "neutral", "The machine couldn't run it".to_owned()),
        None => (Outcome::NoAnswer, "neutral", "The machine never reported".to_owned()),
    };
    let phases = done.report.as_ref().map_or_else(machine::Phases::default, |r| r.phases);
    let value = json!({
        "ok": outcome == Outcome::Passed,
        "conclusion": conclusion,
        "title": title,
        "exit": done.report.as_ref().and_then(|r| r.exit),
        "phases": {
            "spec_ms": phases.spec_ms, "fetch_ms": phases.fetch_ms, "source_ms": phases.source_ms, "ready_ms": phases.ready_ms,
            "run_ms": phases.run_ms, "publish_ms": phases.publish_ms, "slot": phases.slot,
        },
        "timing": {"start_ms": done.timing.start_ms, "report_ms": done.timing.report_ms, "settle_ms": done.timing.settle_ms, "taken_over": done.timing.taken_over},
        "cents": done.cost.0,
        "machine": done.machine.0,
        MASKED: true,
    });
    let Masked { said, log } = wrote.unwrap_or_else(|| Masked { said: String::new(), log: format!("{UNJUDGED}\n") });
    let time = time_line(&done.timing, done.report.as_ref().map(|r| &r.phases));
    let over = done.over.map_or_else(String::new, |_| format!("{}\n\n", amounts::PAST_LIMIT));
    Ok(Answer::new(outcome, value, &format!("{said}\n\n{over}{time}"))?.with_log(&log))
}

/// Where a machine job's time went, from its dispatch to its answer, as one line of its check: mek's calls,
/// then the machine's phases. What the machine reports leaves its boot and the report's way back, which is
/// the rest of `report_ms`. The start of a job that was taken over from an earlier start of mek is in that rest too, or
/// isn't known.
pub(crate) fn time_line(timing: &dispatch::Timing, phases: Option<&machine::Phases>) -> String {
    let steps = if timing.start_steps.is_empty() { String::new() } else { format!(" ({})", timing.start_steps) };
    let rest = timing.report_ms.saturating_sub(phases.map_or(0, machine::Phases::on_machine_ms));
    let after = if phases.is_some() { "boot and report" } else { "waiting" };
    let mut parts = match timing.taken_over {
        None => vec![format!("start {}{steps}", secs(timing.start_ms)), format!("{after} {}", secs(rest))],
        Some(TakenOver::Booked) => vec![format!("start, {after} {} (an earlier attempt began it)", secs(rest))],
        Some(TakenOver::Unknown) => vec![format!("start, {after} at least {} (an earlier attempt began it)", secs(rest))],
    };
    if let Some(p) = phases {
        parts.push(format!("spec {}", secs(p.spec_ms)));
        parts.push(format!("source {}", secs(p.source_ms)));
        parts.push(format!("ready {}", secs(p.ready_ms)));
        let rest = p.fetch_ms.saturating_sub(p.source_ms).saturating_sub(p.ready_ms);
        parts.push(format!("fetch phase {}", secs(rest)));
        parts.push(format!("command {}", secs(p.run_ms)));
        if p.publish_ms > 0 {
            parts.push(format!("publish {}", secs(p.publish_ms)));
        }
    }
    // An answer that didn't wait for it has none (#408).
    if timing.settle_ms > 0 {
        parts.push(format!("settle {}", secs(timing.settle_ms)));
    }
    let slot = phases.and_then(|p| p.slot).map_or_default(|s| format!(" {}", on_slot(&s)));
    format!("Time: {} in all: {}.{slot}", whole(timing), parts.join(", "))
}

/// What a job found on its warm slot, which explains its command's time: after the `Time:` line, on the same one.
fn on_slot(s: &machine::OnSlot) -> String {
    let gib = |bytes: u64| {
        let tenths = bytes.saturating_mul(10) >> 30;
        format!("{}.{} GiB", tenths / 10, tenths % 10)
    };
    let free = |bytes: Option<u64>| bytes.map_or_else(|| "unknown".to_owned(), gib);
    let mut parts = vec![s.rewritten.map_or_else(|| "its checkout failed".to_owned(), |n| format!("files rewritten {n}"))];
    if s.rewritten.is_some() {
        parts.push(match (s.differ, s.known) {
            (Some(n), _) => format!("changed since this command {n}"),
            (None, true) => "couldn't compare with this command's last build".to_owned(),
            (None, false) => "no build of this command known".to_owned(),
        });
    }
    if s.dropped > 0 {
        parts.push(format!("dropped for room {}", gib(s.dropped)));
    }
    parts.push(format!("free {} before, {} after", free(s.free_before), free(s.free_after)));
    format!("Slot{}: {}.", s.n.map_or_default(|n| format!(" {n}")), parts.join(", "))
}

/// Whether a call asked not to run: `when: false`, already refused when it wasn't a boolean.
fn when_false(job: &Job) -> bool {
    options_of(&job.arguments).and_then(|fields| fields.get("when")) == Some(&Value::Bool(false))
}

fn when_false_args(arguments: &Value) -> bool {
    options_of(arguments).and_then(|fields| fields.get("when")) == Some(&Value::Bool(false))
}

/// Whether a call writes something a pull request reads, which is all that main's own run does: the fetch cache of
/// `bazel()`, and of a function whose command keeps files in it (`commands::kept`), and the answer of `shellLint()`, which
/// every pull request with the same inputs then takes. No other answer so far: `shellLint`'s inputs are few enough
/// ([`Context::shell_inputs`]) that most changes leave them as main has them, it runs none of the repository's code, and it
/// takes no warm slot, so what it runs on never held a pull request's files. What is still to come goes here: the action
/// results `bazel()` uploads to grotz (#269) and a copy of main's target directory for a slot (#405). The shares of an
/// archive's tests record how long each takes ([`timed`]), which a pull request's are split by. `releaseCheck()`'s answer has
/// the sizes that a pull request's are compared with ([`crate::release_check`]).
/// A call with an `on` other than `fly` is none: what main's run writes comes from mek's own machines only.
fn writes_for_pulls(function: &str, arguments: &Value) -> bool {
    let keeps = || commands::command(function, options_of(arguments)).is_ok_and(|command| commands::kept(&command.prepare).is_some());
    matches!(place(arguments), Ok(None))
        && (matches!(function, "bazel" | "releaseCheck" | "shellLint") || keeps() || timed(function, arguments).is_some())
}

/// The options that recorded test times belong to, as a name: another profile's tests take another time, and another
/// `packages` list has other tests, which would take the place of these. A warm slot's kind has no `packages`.
fn times_kind(arguments: &Value) -> String {
    let options = options_of(arguments);
    let packages = options.and_then(|o| o.get("packages")).map_or_default(Value::to_string);
    archive::key(&commands::kind("test", options), &packages, "", 0)
}

/// A call whose tests can be split by the times main's own run records (#407): a share of an archive that runs all tests.
pub(crate) fn timed(function: &str, arguments: &Value) -> Option<commands::Archived> {
    let archived = commands::archived(function, options_of(arguments)).ok().flatten();
    archived.filter(|archived| archived.whole && archived.share.1 > 1)
}

/// `repo-rules.toml` as fetched once for a run: naming a job's inputs takes the same read its check does.
#[derive(Clone)]
pub(crate) enum RulesFile {
    Missing,
    TooLarge,
    NotText,
    Text(String),
}

/// The files an `agree` rule reads, named in the rules text. `Rules::scope` does not select them (they are
/// read by name, whenever the check runs), so a job's inputs must name them another way: they are what the
/// answer depends on besides the scoped files. A text this cannot read gives no inputs, and nothing is reused.
fn agree_files(text: &str) -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct At {
        file: String,
    }
    #[derive(Deserialize)]
    struct Agree {
        #[serde(default)]
        at: Vec<At>,
    }
    #[derive(Deserialize)]
    struct Rules {
        #[serde(default)]
        agree: Vec<Agree>,
    }
    let rules: Rules = toml::from_str(text).ok()?;
    Some(rules.agree.iter().flat_map(|agree| agree.at.iter().map(|at| at.file.clone())).collect())
}

/// SHA-256 of what a machine's tools come from, as this mek was built: `ci/tools.txt` and `ci/tools.sha256` (the
/// pinned tools), the machine image's Dockerfile, packages and default toolchains, and `mek tool`'s code. mek's
/// version stays 0.1.0 across deploys, so it can't stand for these. Read through the links in `machine/`.
pub(crate) fn machine_tools() -> String {
    static TOOLS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let parts: &[&[u8]] = &[
            include_bytes!("../machine/tools.txt"),
            include_bytes!("../machine/tools.sha256"),
            include_bytes!("../machine/Dockerfile"),
            include_bytes!("../machine/go.rs"),
            include_bytes!("../machine/listed-packages.txt"),
            include_bytes!("../machine/packages.txt"),
            include_bytes!("../machine/shell_inputs.rs"),
            include_bytes!("../machine/shell_lint.rs"),
            include_bytes!("../machine/toolchains.txt"),
            include_bytes!("../machine/tool.rs"),
            include_bytes!("../machine/unnamed-package.sh"),
        ];
        let mut context = ring::digest::Context::new(&ring::digest::SHA256);
        for part in parts {
            context.update(&(part.len() as u64).to_be_bytes());
            context.update(part);
        }
        context.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect()
    });
    TOOLS.clone()
}

/// What a [neutral](commands::is_neutral) function's answer depends on beside the files, where jobs see `packages`.
fn neutral_facts(packages: Option<&[&'static Package]>) -> Vec<(String, String)> {
    let mut facts = vec![("mek".to_owned(), MEK_VERSION.to_owned()), ("tools".to_owned(), machine_tools())];
    // What the job sees, not how the setting says it: never set and all of them named are the same programs.
    let seen = mek_core::packages::seen(packages);
    facts.extend(seen.iter().map(|p| ("package".to_owned(), format!("{} {}", p.name, p.version))));
    facts
}

/// `entries` without the files that `shellLint` doesn't read.
fn shell_kept(entries: Vec<TreeEntry>) -> Vec<TreeEntry> {
    let input = |entry: &TreeEntry| !matches!(entry.kind, Kind::File | Kind::Executable) || !shell_inputs::is_left_out(&entry.path);
    entries.into_iter().filter(input).collect()
}

/// [`Inputs::new`] over owned facts and files, as naming a job's inputs gathers them.
pub(crate) fn digest(function: &str, arguments: &Value, facts: &[(String, String)], files: &[(String, Kind, String)]) -> Inputs {
    Inputs::new(
        function,
        arguments,
        facts.iter().map(|(name, value)| (name.as_str(), value.as_str())),
        files.iter().map(|(path, kind, id)| InputFile { path: path.as_str(), kind: *kind, id: id.as_str() }),
    )
}

/// The inputs of a `nagz()` call: every file nagz may read, symbolic link and submodule, by path, kind and blob id, and
/// `nagz`, the one mek links, with the rules of mek's `nagz.rs`.
fn nagz_digest(arguments: &Value, nagz: &str, entries: &[TreeEntry]) -> Inputs {
    let facts = [
        ("mek".to_owned(), MEK_VERSION.to_owned()),
        ("nagz".to_owned(), nagz.to_owned()),
        ("rules".to_owned(), crate::nagz::RULES.to_owned()),
    ];
    let read = |entry: &&TreeEntry| crate::nagz::is_input(&entry.path, entry.kind);
    let slots: Vec<(String, Kind, String)> =
        entries.iter().filter(read).map(|entry| (entry.path.clone(), entry.kind, entry.sha.clone())).collect();
    digest("nagz", arguments, &facts, &slots)
}

/// What a run needs from the worker.
pub(crate) struct Context<'a> {
    pub(crate) github: &'a InstallationApi<'a>,
    /// What `actions()` starts a repository's workflow with; `None` answers it "no answer".
    pub(crate) workflows: Option<&'a crate::actions::Workflows<'a>>,
    pub(crate) judge: &'a Judge,
    pub(crate) store: &'a dyn Store,
    pub(crate) held: Held,
    /// Which run of these files this is, from 1: more when someone asked for it again, or the judge is new.
    pub(crate) round: i32,
    /// What was asked to run again, and the answers of the round before that others keep.
    pub(crate) again: Option<Again>,
    /// The target's commit that the merge was made on.
    pub(crate) base: &'a Sha,
    /// GitHub's merge: the files tested.
    pub(crate) merge: &'a Sha,
    /// The commit the checks are on: the branch's, or the merge group's.
    pub(crate) head: &'a Sha,
    /// What the program gets as `change`.
    pub(crate) change: Value,
    /// Whether a job of this change may take an answer from the owner's machine (the `trust` setting, mek#46): only
    /// for a pull request from the repository itself, and only a [neutral](commands::is_neutral) function's.
    pub(crate) trust_local: bool,
    /// The packages of mek's list the repository names (the `packages` setting, #164); `None`: never set, so its jobs see
    /// them all. What they see is one of a machine job's inputs.
    pub(crate) packages: Option<Vec<&'static Package>>,
    /// Whether the change comes from the repository itself, not a fork: only then does a job get a machine.
    pub(crate) own: bool,
    /// Whether this is main's own run, started by a push to the default branch (a merge group's run has `Scope::Group`
    /// and is never main's). It runs only what writes something a pull request reads ([`writes_for_pulls`]), may
    /// write main's level of the fetch cache, and posts no check (docs/design.md, "Who may write the cache").
    pub(crate) push: bool,
    /// Whether the files aren't pushed (#45): only the functions whose answer the push can take run
    /// ([`crate::unpushed::waits_for_push`]), and no check is posted.
    pub(crate) unpushed: bool,
    /// Whether no job's own check is posted: the files aren't pushed, or are a part of a merge group that is split
    /// ([`crate::split`]).
    pub(crate) silent: bool,
    /// Whether every job does its work again, whatever earlier answers there are.
    pub(crate) fresh: bool,
    /// The layer below in a stack: a machine's answer from a run of its newest commit counts too (docs/stacks.md).
    pub(crate) below: Option<mek_runs::Below>,
    /// A merge group's proof: the passed run of its pull request, with the group's tree, whose machine answers it takes
    /// ([`crate::group`]).
    pub(crate) proof: Option<mek_runs::RunId>,
    /// Trees already listed in this run, by commit: naming inputs and doing the job list the same tree once.
    pub(crate) trees: Mutex<BTreeMap<String, Vec<TreeEntry>>>,
    /// `repo-rules.toml` as first read in this run, so naming `repoRules` inputs and checking them read it once.
    pub(crate) rules_file: Mutex<Option<RulesFile>>,
    /// What `release()` read, so naming its inputs and deciding read it once.
    pub(crate) released: crate::release::Gathered,
    /// The changed files, as first listed in this run: `plan` is named by them, and then answered from them.
    pub(crate) changed: Mutex<Option<Vec<String>>>,
    /// `pull_request.updated_at`, as milliseconds since the Unix epoch, when the event had one.
    pub(crate) push_time: Option<i64>,
    /// When mek accepted the delivery, milliseconds since the Unix epoch.
    pub(crate) receipt: i64,
    /// The process clock, for measuring the run and its jobs.
    pub(crate) clock: &'a dyn Clock,
    /// `owner/name`, as the delivery named it and the settings allowed.
    pub(crate) repository: String,
    /// The provenance log `provenance()` reads; `None` when mek keeps none.
    pub(crate) provenance: Option<&'a dyn crate::provenance::ProvenanceLog>,
    /// mek's git mirror of the repository, with `base` and `merge` in it: files are read there, and from
    /// GitHub's API only when it can't answer (#217). `None`: every read goes to the API.
    pub(crate) mirror: Option<crate::mirrored::Mirror>,
    /// Where machine functions run; `None` answers them "no machine".
    pub(crate) machines: Option<Arc<dyn Machines>>,
    /// Where a machine function with an `on` other than `fly` runs, by that name.
    pub(crate) places: BTreeMap<&'static str, Arc<dyn Machines>>,
    /// The bucket a fetch phase's cache is kept in; `None`: jobs fetch everything every time.
    pub(crate) fetch_cache: Option<Arc<mek_machines::store::Bucket>>,
    /// What cargo downloads is kept in `fetch_cache` for this repository (`MEK_CRATE_CACHE`); `None`: every job fetches it.
    pub(crate) crates: Option<crate::crate_cache::Crates>,
    /// grotz, `bazel()`'s remote cache (#59); `None`: Bazel jobs build without one.
    pub(crate) grotz: Option<Arc<mek_machines::grotz::Grotz>>,
    /// What nagz found before in this repository's files.
    pub(crate) nagz: Arc<crate::nagz_cache::NagzCache>,
    /// Asks the store whether a partitioned `test()`'s archive is there already (#478).
    pub(crate) presence: Arc<dyn archive::Presence>,
    /// Makes the installation token a partitioned `test()`'s share fetches its source with, as the share starts (#477).
    pub(crate) mint: archive::Mint,
    /// What is decided once for a commit: how a partitioned `test()`'s tests are split (#407).
    pub(crate) firsts: Arc<dyn mek_runs::Firsts>,
    /// GitHub's number for the repository.
    pub(crate) repository_id: u64,
    pub(crate) local: AgainstLocal,
}

/// What a run has to do with local answers that other runs took (#431).
#[derive(Default)]
pub(crate) struct AgainstLocal {
    /// The inputs its jobs may have, in a run that checks local answers: a job with others would compare nothing. Empty: any.
    pub(crate) only: Vec<Inputs>,
    /// The runs whose local answers this one's failures contradicted ([`Context::contradicting`]).
    contradicted: Mutex<Vec<mek_runs::RunId>>,
}

impl AgainstLocal {
    pub(crate) fn only(only: Vec<Inputs>) -> AgainstLocal {
        AgainstLocal { only, ..AgainstLocal::default() }
    }
}

/// How long the signed `HEAD` that asks for a partitioned `test()`'s archive is good: it is used at once.
pub(crate) const HEAD_LIFE: std::time::Duration = std::time::Duration::from_mins(5);

/// `path` below the workspace `dir`, or at the root when `dir` is empty.
pub(crate) fn join(dir: &str, path: &str) -> String {
    if dir.is_empty() { path.to_owned() } else { format!("{dir}/{path}") }
}

/// What the worker learned while the program ran.
#[derive(Default)]
struct Ran {
    jobs: BTreeMap<JobId, Job>,
    refused: Vec<String>,
    /// mek's own failure, or GitHub's: the run isn't ended, and is tried again.
    failure: Option<Error>,
    /// Machine jobs on their way, by job: started when the call is made, so a program's calls run at once.
    machines: BTreeMap<JobId, tokio::task::JoinHandle<Result<Done, String>>>,
    /// Who waits for each job of a `SLOW` function that is being done.
    replies: BTreeMap<JobId, Vec<Reply>>,
    /// The machines `together()`'s checks share.
    groups: Vec<together::Group>,
    /// The builds a partitioned `test()`'s shares wait for, by [`archive::key`] (#407).
    builds: archive::Builds,
    /// The specs computed at the call (`bazel()`'s, with its fetch phase), by job: a second attempt runs the same.
    prepared: BTreeMap<JobId, Spec>,
    /// Jobs answered from an earlier result.
    reused: i64,
    /// Jobs computed in this run.
    computed: i64,
    /// The time spent computing jobs, in milliseconds.
    computed_ms: i64,
    /// The jobs whose call named a `report`, by that name: each gets its own check, `mek / <name>`, as it ends.
    reports: BTreeMap<String, JobId>,
    /// The names in `reports` whose check is on GitHub, by this run.
    reported: BTreeSet<String>,
    /// The jobs that had their answer at the call.
    answered: BTreeSet<JobId>,
    /// The jobs that were asked to run again, by one of their `report` names.
    named: BTreeSet<JobId>,
    /// The jobs of main's own run whose fetch cache main's level holds already: no machine starts for them.
    kept: BTreeSet<JobId>,
}

impl Context<'_> {
    /// Runs the program, does what it calls for, and ends the run. An error leaves the run open, for the next try.
    pub(crate) async fn run(&self, source: &str) -> Result<(Run, Timing), Error> {
        let (requests, mut calls) = mpsc::unbounded_channel();
        let runtime = Runtime::make().limits(limits()).globals(move |_| {
            let names = FUNCTIONS.iter().chain(commands::MACHINE).map(|(name, _)| *name);
            let own = [(together::NAME, HostValue::from(together_function(&requests)))];
            names.map(|name| (name, HostValue::from(function(name, &requests)))).chain(own).collect::<Vec<_>>()
        });
        let options = ProgramOptions::new().run_id(self.held.run().to_string()).bindings([("change", self.change.clone())]);
        let program = runtime.program(source, &options);
        let mut ran = Ran::default();
        let mut running = std::pin::pin!(program.run_async());
        // Machine jobs being waited on: their waits answer as each machine reports, while the loop goes on
        // with other calls, so a quick job's answer (and its check) never queues behind a machine.
        let mut waiting: FuturesUnordered<Waiting> = FuturesUnordered::new();
        // The jobs of `SLOW` functions being waited on, the same way.
        let mut polling: FuturesUnordered<Polling<'_>> = FuturesUnordered::new();
        // One call at a time otherwise: none of the others needs a machine.
        let outcome = loop {
            tokio::select! {
                biased;
                Some(call) = calls.recv() => self.answer(call, &mut ran, &mut waiting, &mut polling).await,
                Some((id, started, reply, done)) = waiting.next(), if !waiting.is_empty() => {
                    let _ = reply.send(self.machine_done(id, started, done, &mut ran).await);
                }
                Some((id, started, answer)) = polling.next(), if !polling.is_empty() => {
                    let Some(job) = ran.jobs.get(&id).cloned() else { continue };
                    self.count(started, &mut ran);
                    match self.conclude(&job, answer, &mut ran).await {
                        Some(value) => {
                            for reply in ran.replies.remove(&id).unwrap_or_default() {
                                let _ = reply.send(value.clone());
                            }
                        }
                        None => self.poll(id, &ran, &mut polling),
                    }
                }
                outcome = &mut running => break outcome,
            }
        };
        if let Some(failure) = ran.failure {
            return Err(failure);
        }
        // A job the program never waited on, or whose check GitHub refused above: its check goes up before the run
        // ends, and a failure now leaves the run open to be tried again, as any other failure of GitHub's.
        self.report_rest(&mut ran).await?;
        let error = match &outcome {
            Ok(outcome) => outcome.result.as_ref().err().map(|e| format!("{}: {}", e.kind.name(), e.message_lossy())),
            Err(interrupted) => Some(format!("interrupted: {interrupted:?}")),
        };
        let ending = if error.is_none() && ran.refused.is_empty() { Ending::Done } else { Ending::Broken };
        let summary = summary(error.as_deref(), &ran.refused, &ran.jobs);
        let open_jobs = i64::try_from(ran.jobs.values().filter(|job| job.answer.is_none()).count()).unwrap_or(i64::MAX);
        let end_at = time::unix_ms(self.clock);
        let run = self.store.end(self.held, ending, &summary).await.map_err(Error::Runs)?;
        let timing = Timing {
            push_to_verdict_ms: None,
            webhook_ms: self.push_time.map(|push| self.receipt.saturating_sub(push).max(0)),
            run_ms: end_at.saturating_sub(self.receipt),
            reused_jobs: ran.reused,
            computed_jobs: ran.computed,
            open_jobs,
            computed_ms: ran.computed_ms,
            api_calls: None,
        };
        Ok((run, timing))
    }

    /// The check `mek / <name>` of a call that named a `report`.
    fn report_check(name: &str) -> String {
        format!("{VERDICT} / {name}")
    }

    /// What identifies a job's checks of this run, the answer apart: the same files give the same id.
    fn report_id(&self, name: &str) -> String {
        format!("{} {name}", external_id(&self.merge.to_string()))
    }

    /// A job that reports and has no answer yet: if the newest `mek / <name>` on the commit is another run's (the
    /// target moved, and the same commit is judged again on new files), it is covered by one saying "running", so a
    /// reader never takes the old answer for this one. One write, and only then: no check is posted for a job that
    /// has nothing earlier on the commit.
    async fn supersede(&self, name: &str, ran: &mut Ran) {
        if self.silent {
            return;
        }
        let (check, id) = (Self::report_check(name), self.report_id(name));
        let done = async {
            match self.github.newest_check(self.head, &check).await? {
                Some(newest) if !newest.starts_with(&format!("{id} ")) || newest != with_round(without_round(&newest), self.round) => {
                    let running = Verdict::new(Conclusion::Neutral, "Running", "mek is running this job for the commit's newest files.");
                    let id = with_round(&format!("{id} running"), self.round);
                    self.github.post_running(self.head, &check, &id, &running, Some(self.receipt)).await
                }
                _ => Ok(()),
            }
        };
        if let Err(error) = done.await {
            tracing::warn!(%error, check, "could not mark a reported job as running");
            ran.reported.remove(name);
        }
    }

    /// Posts the check of each name that `job` reports, the moment it ends. A failure is logged and tried again
    /// when the run ends ([`Self::report_rest`]).
    async fn report_ended(&self, job: &Job, ran: &mut Ran) {
        let names: Vec<String> = ran.reports.iter().filter(|(_, id)| **id == job.id).map(|(name, _)| name.clone()).collect();
        for name in names {
            if let Err(error) = self.report(&name, job, ran).await {
                tracing::warn!(%error, check = Self::report_check(&name), "could not post a job's own check");
            }
        }
    }

    /// Posts what is left of the reported jobs' checks when the program has ended.
    async fn report_rest(&self, ran: &mut Ran) -> Result<(), Error> {
        let rest: Vec<(String, JobId)> = ran.reports.iter().map(|(name, id)| (name.clone(), *id)).collect();
        for (name, id) in rest {
            if let Some(job) = ran.jobs.get(&id).cloned() {
                self.report(&name, &job, ran).await?;
            }
        }
        Ok(())
    }

    /// One reported job's check, unless the newest of its name on the commit is this run's answer already: after a
    /// restart the program asks again, and nothing is written twice. Its id says the answer, so a later answer of
    /// the same job (another run of the same files) replaces it.
    async fn report(&self, name: &str, job: &Job, ran: &mut Ran) -> Result<(), Error> {
        // Main's run posts no check, a job's own included.
        if ran.reported.contains(name) || self.push || self.silent {
            return Ok(());
        }
        let check = Self::report_check(name);
        let outcome = job.answer.as_ref().map_or("none", |answer| answer.outcome.as_str());
        let answer = format!("{} {outcome}", self.report_id(name));
        let id = with_round(&answer, self.round);
        let newest = self.github.newest_check(self.head, &check).await?;
        // In a later round, a job that wasn't asked for and didn't run has its check already.
        let stands = ran.answered.contains(&job.id)
            && self.again.as_ref().is_some_and(|again| !again.names(Some(name)))
            && newest.as_deref().map(without_round) == Some(&answer);
        if newest.as_deref() != Some(&id) && !stands {
            let shown = job_verdict(&mek_runs::with_log(self.store, job.clone()).await);
            self.github.post_check(self.head, &check, &id, &shown, Some(self.receipt)).await?;
        }
        ran.reported.insert(name.to_owned());
        Ok(())
    }

    /// Whether main's own run leaves this call out: it writes nothing a pull request reads. `plan` runs, with every
    /// file as changed, so that what it gates (a `when` on a job that writes) opens.
    fn left_out(&self, function: &str, arguments: &Value) -> bool {
        (self.push && function != "plan" && !writes_for_pulls(function, arguments) && !self.writes_crates(function, arguments))
            || (self.unpushed && crate::unpushed::waits_for_push(function))
    }

    /// Whether main's own run has nothing to do for `job`: all it would write is a fetch cache that main's level holds
    /// already, so its machine would restore it, build and save nothing (#493). `spec` is the job's when it was made at
    /// the call. A store that can't say is no answer: the job runs. When #269 or #405 has main's run write more than
    /// the fetch cache, a job that does so isn't skipped here.
    async fn already_kept(&self, job: &Job, spec: Option<&Spec>) -> bool {
        // Its answer is what it writes, and is of this commit.
        if job.function == crate::release_check::NAME {
            return false;
        }
        if self.push
            && let Some(archived) = timed(&job.function, &job.arguments)
        {
            return !self.records(job, &archived).await;
        }
        let Some(bucket) = self.fetch_cache.as_deref().filter(|_| self.push) else { return false };
        let made = || {
            let command = commands::command(&job.function, options_of(&job.arguments)).ok()?;
            Some(self.spec(&job.function, &job.arguments, command))
        };
        let Some(cache) = spec.cloned().or_else(made).and_then(|spec| spec.fetch.cache) else { return false };
        if cache.crates {
            return self.crates_kept(bucket, &cache.key, &job.arguments).await.unwrap_or_else(|why| {
                tracing::warn!(why, function = job.function, "asking whether main's crates are kept");
                true
            });
        }
        let (manifest, parts) = fetch::cache_looks(bucket, &self.repository, fetch::Level::Main, &cache.key, self.clock.unix(), HEAD_LIFE);
        let whole = async {
            let Some(manifest) = self.presence.text(manifest).await? else { return Ok(false) };
            // One that doesn't read, or a part that is gone, is a cache no job can restore: the job writes it again.
            let Ok(lengths) = fetch::parse_manifest(&manifest, cache.part_bytes) else { return Ok(false) };
            for part in parts.into_iter().take(lengths.len()) {
                if !self.presence.present(part).await? {
                    return Ok(false);
                }
            }
            Ok::<_, String>(true)
        };
        whole.await.unwrap_or_else(|why| {
            tracing::warn!(why, function = job.function, "asking whether main's level has the fetch cache");
            false
        })
    }

    /// Whether main's run is to record the times of this share's tests: once a week, by the first push that asks, whether
    /// its machine then does or not. A store that can't say who was first means no: the times of the week before stand.
    async fn records(&self, job: &Job, archived: &commands::Archived) -> bool {
        if self.fetch_cache.is_none() {
            return false;
        }
        let kind = times_kind(&job.arguments);
        let name = self.recording(&kind, archived.share.1, 0).object(archived.share.0);
        let Some(files) = self.merge.commit() else { return false };
        match self.firsts.settle(self.repository_id, &files, &name, self.merge.as_str()).await {
            Ok(first) => first == self.merge.as_str(),
            Err(error) => {
                tracing::warn!(%error, "asking whether this week's test times are recorded");
                false
            }
        }
    }

    /// What main's run recorded `ago` weeks ago.
    fn recording<'k>(&'k self, kind: &'k str, shares: u8, ago: u64) -> fetch::Recording<'k> {
        let week = fetch::Recording::week_of(self.clock.unix()).saturating_sub(ago);
        fetch::Recording { repository: &self.repository, kind, shares, week }
    }

    /// Whether `job` does no work in this run: its `when` is false, or main's run leaves it out.
    fn idle(&self, job: &Job) -> bool {
        when_false(job) || self.left_out(&job.function, &job.arguments)
    }

    /// Starts `job` on a machine, unless this mek has none or the change isn't the repository's own: then waiting on it
    /// answers so. `prepared` is its spec when the call already made it (`bazel()`'s, which reads files). A partitioned
    /// `test()`'s build and shares start below this check, so a fork gets neither.
    fn dispatch(&self, job: &Job, prepared: Option<Spec>, builds: &mut archive::Builds) -> tokio::task::JoinHandle<Result<Done, String>> {
        // Before anything else: a machine would run the fork's code, whosever machine it is.
        if !self.own {
            return tokio::spawn(async { Err(NOT_FOR_A_FORK.to_owned()) });
        }
        let place = place(&job.arguments).unwrap_or_default();
        let machines = match place {
            None => self.machines.clone(),
            Some(p) => self.places.get(p).cloned(),
        };
        // Refused at the call already when it doesn't build.
        let command = match commands::command(&job.function, options_of(&job.arguments)) {
            Ok(command) => command,
            Err(why) => return tokio::spawn(async move { Err(why) }),
        };
        let Some(machines) = machines else {
            let why = match place {
                None => "this mek has no machines".to_owned(),
                Some(p) => format!("this mek has no `{p}` machines"),
            };
            return tokio::spawn(async move { Err(why) });
        };
        // A runner is the tenant's own: it costs mek nothing.
        let size = if place.is_some() { Size::OWN } else { Size::PERFORMANCE_8X };
        let tenant = self.repository.split('/').next().unwrap_or_default().to_ascii_lowercase();
        // A partitioned `test()` builds once for its shares, where mek has a store to hand the archive through (#407).
        if place.is_none()
            && let Some(plan) = self.archive_plan(job)
        {
            return archive::dispatch(builds, &machines, &self.presence, tenant, job.id.to_string(), size, plan);
        }
        let spec = prepared.unwrap_or_else(|| self.spec(&job.function, &job.arguments, command));
        // Only a build gains from a warm slot: anything else, a job that reads git too (its machine fetches the
        // commit with a `.git`, `Spec::git`), takes a spare or a clean machine and leaves the slots free.
        // Main's job that keeps the crates uses nothing of a slot, so it leaves them free too.
        let pool = pool_for(&self.repository, &job.function, &job.arguments)
            .filter(|_| !spec.fetch.cache.as_ref().is_some_and(|cache| cache.crates && cache.clean));
        let (mint, id) = (self.mint.clone(), job.id.to_string());
        // A token made now: the run's own may be near its end, and a second attempt's spec is the first's.
        tokio::spawn(async move { crate::machines::answer(&*machines, tenant, pool, id, size, archive::minted(spec, &mint).await?).await })
    }

    /// A partitioned `test()` call as a build its shares take between them and its own run from the archive; `None`
    /// for any other call, and for one on a mek without a bucket, which builds on every share's machine as before.
    fn archive_plan(&self, job: &Job) -> Option<archive::Plan> {
        let bucket = self.fetch_cache.as_deref()?;
        let archived = commands::archived(&job.function, options_of(&job.arguments)).ok().flatten()?;
        let workspace = workspace(&job.arguments).unwrap_or_default();
        // An archive built with other packages isn't this one, nor is one whose paths lead elsewhere, as an earlier mek's did.
        let packages = mek_core::packages::text(&mek_core::packages::seen(self.packages.as_deref()));
        // Nor is a merge group's main's own, though both can be about one commit: main's run takes nothing of another's.
        let whose = if self.push { " main" } else { "" };
        let group = format!("{} packages:{packages} root:{}{whose}", archived.group, mek_machines::slots::MOUNT);
        let key = archive::key(&group, self.merge.as_str(), &workspace, self.round);
        // Lives from the build's start to the last share's, wherever it waits for a machine: both limits and the boot.
        let life = fetch::url_life(std::time::Duration::from_secs(archived.build.limit_secs.saturating_add(archived.run.limit_secs)));
        let (put, get) = fetch::handoff(bucket, &self.repository, self.merge.as_str(), &key, commands::ARCHIVE, self.clock.unix(), life);
        let head = fetch::handoff_head(bucket, &self.repository, self.merge.as_str(), &key, self.clock.unix(), HEAD_LIFE);
        let now = self.clock.unix();
        let (kind, (m, n)) = (times_kind(&job.arguments), archived.share);
        let (made_put, made) = fetch::split_urls(bucket, &self.repository, self.merge.as_str(), &key, now, life);
        let times = |ago| (1..=n).map(|m| self.recording(&kind, n, ago).url(bucket, "GET", m, now, life)).collect();
        // Asked of every build, also when the call that starts it has a `filter`: another may share it.
        let splitting = Splitting { list: archived.list, shares: n, times: vec![times(0), times(1)], put: made_put };
        let record = (self.push && archived.whole).then(|| self.recording(&kind, n, 0).url(bucket, "PUT", m, now, life));
        // By the call alone, not the round or a setting: a later round may keep a share's answer of this one.
        let name = format!("split/{}", archive::key(&format!("{}{whose}", archived.group), self.merge.as_str(), &workspace, 0));
        let (firsts, id, files) = (self.firsts.clone(), self.repository_id, self.merge.commit()?);
        let settle: archive::Settle = Arc::new(move |split| {
            let (firsts, files, name) = (firsts.clone(), files.clone(), name.clone());
            Box::pin(
                async move { firsts.settle(id, &files, &name, &split).await.map_err(|e| format!("keeping how the tests are split: {e}")) },
            )
        });
        let split = (archived.whole && n > 1).then_some(archive::Split { share: (m, n), made, settle });
        let put = Handoff { split: (n > 1).then_some(splitting), ..put };
        let get = Handoff { record, ..get };
        let build = Spec { handoff: Some(put), ..self.spec(&job.function, &job.arguments, archived.build) };
        let run = Spec { handoff: Some(get), ..self.spec(&job.function, &job.arguments, archived.run) };
        let fallback = self.spec(&job.function, &job.arguments, commands::command(&job.function, options_of(&job.arguments)).ok()?);
        // What a pull request's job left on a slot could be in the tests that main's run times for everyone.
        let pool = pool_for(&self.repository, &job.function, &job.arguments).filter(|_| !self.push);
        Some(archive::Plan { key, build, run, fallback, pool, head, mint: self.mint.clone(), split })
    }

    /// The fetch phase's cache under `key` holding `paths` (relative to the job's home), when mek has a bucket: a pull
    /// request's job reads its own level, then main's, and writes its own. Main's own run writes main's, from a job made
    /// `clean`. A merge group's (no `number`: it is not a pull request, though it can have a machine, for one of the
    /// repository's own pull requests alone) reads main's and writes nothing. Every function that keeps files in the
    /// fetch cache goes through here: `bazel()`, and a function whose command keeps files (`commands::kept`).
    fn fetch_cache_for(&self, key: &str, paths: &[&str], limit_secs: u64) -> Option<fetch::Cache> {
        let life = fetch::url_life(std::time::Duration::from_secs(limit_secs));
        self.fetch_cache.as_deref().map(|bucket| match self.change.get("number").and_then(Value::as_u64) {
            Some(number) => fetch::cache(bucket, &self.repository, fetch::Level::Pull(number), key, paths, self.clock.unix(), life),
            // Only main's own run writes main's level: a merge group's reads it and writes nothing.
            None if self.push => fetch::Cache {
                // A warm slot is shared with pull requests' jobs: nothing it kept goes into main's level, so the job
                // starts with none of it (`Cache::clean`).
                clean: true,
                ..fetch::cache(bucket, &self.repository, fetch::Level::Main, key, paths, self.clock.unix(), life)
            },
            None => fetch::Cache {
                put: None,
                ..fetch::cache(bucket, &self.repository, fetch::Level::Main, key, paths, self.clock.unix(), life)
            },
        })
    }

    /// A machine function's spec, from its command: the merge's tarball, in the call's workspace. A command whose
    /// `prepare` downloads what the crates don't name (`commands::kept`: cargo-xwin's SDK) keeps it in the fetch cache.
    fn spec(&self, function: &str, arguments: &Value, command: commands::Command) -> Spec {
        // What mek's own tools download is kept like any other fetch cache, never at a level that every run reads and any
        // run writes: a pull request's job reads main's and writes its own, and only main's run, made clean, writes
        // main's (docs/design.md, "Who may write the cache").
        let cache = commands::kept(&command.prepare).and_then(|(paths, fills)| {
            let key = fetch::key(&BTreeMap::new(), &[], &fills);
            self.fetch_cache_for(&key, &paths, command.limit_secs)
        });
        let cache = cache.or_else(|| self.crates_for(function, arguments, &command));
        Spec {
            id: String::new(),
            function: function.to_owned(),
            source: machine::Source::Tarball {
                url: format!("https://api.github.com/repos/{}/tarball/{}", self.repository, self.merge.as_str()),
                token: self.github.token(),
                commit: self.merge.as_str().to_owned(),
            },
            workspace: workspace(arguments).unwrap_or_default(),
            // The network phase (the toolchain `rust-toolchain.toml` pins, the crates `Cargo.lock` names), then
            // the command with none: `commands` builds both from the call's options.
            prepare: command.prepare,
            fetch: mek_machines::fetch::Fetch { cache, ..mek_machines::fetch::Fetch::default() },
            argv: command.argv,
            env: command.env,
            time_limit_secs: command.limit_secs,
            overlay: Vec::new(),
            git: commands::needs_git(function),
            packages: self.packages.as_ref().map(|named| named.iter().map(|p| p.name.to_owned()).collect()),
            network: mek_machines::job::Network::None,
            handoff: None,
            round: self.round,
            parts: Vec::new(),
        }
    }

    /// `bazel()`'s spec: its command with a fetch phase. It reads `.bazelversion`, `MODULE.bazel` and the module
    /// files it includes at the merge, for Bazel's pin and the cache's key, so a call mek can't run (no pin for
    /// its Bazel or SDK packages, no `MODULE.bazel`) is refused before any job is made of it.
    async fn bazel_spec(&self, arguments: &Value) -> Result<Spec, String> {
        if place(arguments)?.is_some() {
            return Err("bazel: runs on mek's own machines only, as mek pins Bazel and the SDK for Linux".to_owned());
        }
        let command = commands::command("bazel", options_of(arguments))?;
        let workspace = workspace(arguments)?;
        let mut ask = commands::bazel_ask(options_of(arguments))?;
        let files = self.bazel_files(&workspace).await?;
        ask.version = files.get(&join(&workspace, ".bazelversion")).map_or_default(|v| String::from_utf8_lossy(v).trim().to_owned());
        let planned = fetch::bazel(&ask).map_err(|refused| format!("bazel: {refused}"))?;
        let key = fetch::key(&files, &planned.downloads, &planned.prepare);
        let cache = self.fetch_cache_for(&key, &planned.paths, command.limit_secs);
        // No pipeline writes action results yet: a pull request's job reads what main's builds left. Main's
        // run is where they will be written, with `self.push` (#269).
        let remote_cache = match self.grotz.as_deref() {
            Some(grotz) => grotz.remote_cache(&self.repository, false).await,
            None => None,
        };
        let mut spec = self.spec("bazel", arguments, command);
        if let Some(remote) = &remote_cache {
            let at = spec.argv.iter().position(|a| a == "--").unwrap_or(spec.argv.len());
            spec.argv.splice(at..at, mek_machines::grotz::bazel_flags(remote));
        }
        spec.fetch = fetch::Fetch { downloads: planned.downloads, cache, remote_cache };
        Ok(spec)
    }

    /// The files at the merge that declare a Bazel fetch phase's downloads, by path from the repository's
    /// root: `.bazelversion` and `MODULE.bazel` (both needed), `MODULE.bazel.lock`, and every file a module
    /// file `include()`s or names as a `lock_file`, at most [`MAX_BAZEL_FILES`].
    async fn bazel_files(&self, workspace: &str) -> Result<BTreeMap<String, Vec<u8>>, String> {
        let mut files = BTreeMap::new();
        let mut queue: Vec<(String, bool)> =
            fetch::BAZEL_ROOT_FILES.iter().map(|f| (join(workspace, f), *f != "MODULE.bazel.lock")).collect();
        while let Some((path, needed)) = queue.pop() {
            if files.contains_key(&path) {
                continue;
            }
            if files.len() >= MAX_BAZEL_FILES {
                return Err(format!("bazel: more than {MAX_BAZEL_FILES} module files"));
            }
            let read = self
                .file("reading a Bazel module file", self.merge, &path, MAX_TEXT)
                .await
                .map_err(|e| format!("bazel: reading {path}: {e}"))?;
            let bytes = match read {
                File::Bytes(bytes) => bytes.to_vec(),
                File::Missing if !needed => continue,
                File::Missing => return Err(format!("bazel: the repository has no {path}")),
                File::TooLarge => return Err(format!("bazel: {path} is over {} MiB", MAX_TEXT >> 20)),
            };
            if path.ends_with("MODULE.bazel") {
                for referenced in fetch::bazel_references(&String::from_utf8_lossy(&bytes)) {
                    queue.push((join(workspace, &referenced), true));
                }
            }
            files.insert(path, bytes);
        }
        Ok(files)
    }

    async fn answer<'s>(
        &'s self,
        call: Request,
        ran: &mut Ran,
        waiting: &mut FuturesUnordered<Waiting>,
        polling: &mut FuturesUnordered<Polling<'s>>,
    ) {
        match call {
            Request::Start { function, arguments, reply } => {
                let _ = reply.send(self.start(function, arguments, None, ran).await);
            }
            Request::Together { arguments, reply } => {
                let _ = reply.send(self.together(arguments.as_ref(), ran).await);
            }
            Request::Wait { job: Some(id), reply }
                if ran
                    .jobs
                    .get(&id)
                    .is_some_and(|job| SLOW.contains(&job.function.as_str()) && job.answer.is_none() && !self.idle(job)) =>
            {
                // The program may wait for the same job twice: one answer does for both.
                let replies = ran.replies.entry(id).or_default();
                replies.push(reply);
                if replies.len() == 1 {
                    self.poll(id, ran, polling);
                }
            }
            Request::Wait { job: Some(id), reply }
                if ran.jobs.get(&id).is_some_and(|job| job.answer.is_none() && !self.idle(job)) && ran.machines.contains_key(&id) =>
            {
                let Some(running) = ran.machines.remove(&id) else { return };
                let started = self.clock.now();
                waiting.push(Box::pin(async move {
                    let done = running.await.unwrap_or_else(|e| Err(format!("the machine's task ended: {e}")));
                    (id, started, reply, done)
                }));
            }
            Request::Wait { job, reply } => {
                let _ = reply.send(self.wait(job, ran).await);
            }
        }
    }

    /// The answer to a wait on a machine job whose machine has reported (or failed), as [`Self::wait`] gives it.
    async fn machine_done(&self, id: JobId, started: Instant, done: Result<Done, String>, ran: &mut Ran) -> Result<Value, String> {
        let Some(job) = ran.jobs.get(&id).cloned() else { return Err(MEK_FAILED.to_owned()) };
        // What a job that was taken over took before this start of mek waited for it.
        let taken = done.as_ref().ok().filter(|done| done.timing.taken_over.is_some()).map(|done| done.timing.report_ms);
        let waited = self.clock.now().saturating_duration_since(started).as_millis();
        let unseen = taken.map_or(0, |ms| i64::try_from(u128::from(ms).saturating_sub(waited)).unwrap_or(i64::MAX));
        let answer = self.machine_answered(&job, done).await;
        self.count(started, ran);
        ran.computed_ms = ran.computed_ms.saturating_add(unseen);
        match self.conclude(&job, answer, ran).await {
            Some(value) => value,
            None => self.wait(Some(id), ran).await,
        }
    }

    /// What a machine's end means for `job`.
    async fn machine_answered(&self, job: &Job, done: Result<Done, String>) -> Result<Answer, Error> {
        let said = (job.function == crate::release_check::NAME).then(|| crate::release_check::said(&done));
        let answer = masked_answer(&job.function, done).await.map_err(Error::Runs)?;
        match said {
            Some(said) => self.release_checked(job, answer, said).await.map_err(Error::Runs),
            None => Ok(answer),
        }
    }

    /// Does the job of a [`SLOW`] function beside the run's loop.
    fn poll<'s>(&'s self, id: JobId, ran: &Ran, polling: &mut FuturesUnordered<Polling<'s>>) {
        let Some(job) = ran.jobs.get(&id).cloned() else { return };
        let started = self.clock.now();
        polling.push(Box::pin(async move { (id, started, self.slow(&job).await) }));
    }

    /// The answer of a job of a [`SLOW`] function.
    async fn slow(&self, job: &Job) -> Result<Answer, Error> {
        match job.function.as_str() {
            "a11yLint" => self.a11y_lint(job).await,
            "actions" => self.actions(job).await,
            _ => self.nagz(job).await,
        }
    }

    /// Whether the run's files go before the repository's other ones: a change of its own, or its merge queue's.
    pub(crate) fn goes_first(&self) -> bool {
        self.own || self.change["mergeGroup"] == true
    }

    /// Counts one computed job that took from `started` until now.
    fn count(&self, started: Instant, ran: &mut Ran) {
        let elapsed = self.clock.now().saturating_duration_since(started);
        ran.computed = ran.computed.saturating_add(1);
        ran.computed_ms = ran.computed_ms.saturating_add(i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX));
    }

    /// `together()`'s call: a job for each check, as if the program had called it, and one machine for those with no
    /// answer yet. Every check is looked at before a job is made of any.
    async fn together(&self, given: Option<&Value>, ran: &mut Ran) -> Result<Vec<JobId>, String> {
        let checked = together::checks(given).and_then(|checks| {
            let mut named = BTreeMap::new();
            for (function, args) in &checks {
                let args = arguments(function, &options_for(function), Some(args.clone()))?;
                validate_call(function, &args)?;
                let (args, report) = take_report(args);
                if let Some(name) = report
                    && named.insert(name.clone(), (*function, args.clone())).is_some_and(|other| other != (*function, args))
                {
                    return Err(format!("{}: `report: \"{name}\"` names two different checks", together::NAME));
                }
            }
            Ok(checks)
        });
        let checks = checked.inspect_err(|refused| ran.refused.push(refused.clone()))?;
        let (mut ids, mut asked) = (Vec::new(), Vec::new());
        for (function, args) in checks {
            ids.push(self.start(function, Some(args), Some(&mut asked), ran).await?);
        }
        if !asked.is_empty() {
            let (machine, waits) = self.dispatch_together(&asked);
            let jobs = asked.iter().map(|job| job.id).collect();
            ran.machines.extend(waits);
            ran.groups.push(together::Group { jobs, machine, again: None });
        }
        Ok(ids)
    }

    /// One machine for `jobs`' checks, and what each job waits on.
    fn dispatch_together(&self, jobs: &[Job]) -> (together::Machine, BTreeMap<JobId, tokio::task::JoinHandle<Result<Done, String>>>) {
        let running = match (self.own, self.machines.clone()) {
            // Before anything else, as in [`Self::dispatch`].
            (false, _) => tokio::spawn(async { Err(NOT_FOR_A_FORK.to_owned()) }),
            (true, None) => tokio::spawn(async { Err("this mek has no machines".to_owned()) }),
            (true, Some(machines)) => match self.parts(jobs) {
                Ok(spec) => {
                    let tenant = self.repository.split('/').next().unwrap_or_default().to_ascii_lowercase();
                    let (mint, id) = (self.mint.clone(), jobs.first().map_or_default(|job| job.id.to_string()));
                    tokio::spawn(async move {
                        let spec = archive::minted(spec, &mint).await?;
                        crate::machines::answer(&*machines, tenant, None, id, Size::PERFORMANCE_8X, spec).await
                    })
                }
                Err(why) => tokio::spawn(async move { Err(why) }),
            },
        };
        let machine = together::shared(running);
        let waits = jobs.iter().enumerate().map(|(at, job)| (job.id, together::wait_for(machine.clone(), at, jobs.len()))).collect();
        (machine, waits)
    }

    /// The spec of one machine that runs `jobs`' checks.
    fn parts(&self, jobs: &[Job]) -> Result<Spec, String> {
        let mut parts = Vec::new();
        let mut limit_secs = 0;
        for job in jobs {
            let command = commands::command(&job.function, options_of(&job.arguments))?;
            limit_secs = command.limit_secs.max(limit_secs);
            parts.push(machine::Part {
                function: job.function.clone(),
                workspace: workspace(&job.arguments)?,
                prepare: command.prepare,
                argv: command.argv,
                env: command.env,
                stage: commands::stage(&job.function),
            });
        }
        commands::clone_shallow(parts.iter_mut().map(|part| &mut part.prepare));
        // What a `mek job` that knows no parts would run: it answers for none of them.
        let none = commands::Command { prepare: Vec::new(), argv: vec!["false".to_owned()], env: BTreeMap::new(), limit_secs };
        Ok(Spec { parts, ..self.spec(together::NAME, &json!([]), none) })
    }

    /// The second attempt at a machine job. The checks of a `together()` that got no answer go to one machine again.
    fn dispatch_again(&self, job: &Job, ran: &mut Ran) -> tokio::task::JoinHandle<Result<Done, String>> {
        if let Some(at) = ran.groups.iter().position(|group| group.jobs.contains(&job.id)) {
            let jobs: Vec<Job> = ran.groups[at].unanswered().iter().filter_map(|id| ran.jobs.get(id).cloned()).collect();
            if jobs.iter().any(|other| other.id == job.id) {
                let waits = ran.groups[at].again.get_or_insert_with(|| self.dispatch_together(&jobs).1);
                if let Some(running) = waits.remove(&job.id) {
                    return running;
                }
            }
        }
        // The same spec as the first: `bazel()`'s fetch phase isn't rebuilt from the command alone.
        let prepared = ran.prepared.get(&job.id).cloned();
        self.dispatch(job, prepared, &mut ran.builds)
    }

    /// Makes the job of a call and starts its machine, unless `gather` takes the job to start with others.
    async fn start(&self, function: &str, given: Option<Value>, gather: Option<&mut Vec<Job>>, ran: &mut Ran) -> Result<JobId, String> {
        let options = options_for(function);
        let checked = arguments(function, &options, given).and_then(|a| validate_call(function, &a).map(|()| a));
        let (checked, report) = match checked {
            Ok(args) => {
                let (args, report) = take_report(args);
                (Ok(args), report)
            }
            Err(refused) => (Err(refused), None),
        };
        // `bazel()`'s spec reads the repository's module files: a call mek can't run is refused here, where the
        // verdict says why.
        let mut prepared = None;
        let checked = match checked {
            Ok(args) if function == "bazel" && !when_false_args(&args) => self.bazel_spec(&args).await.map(|spec| {
                prepared = Some(spec);
                args
            }),
            other => other,
        };
        let call = match checked {
            Ok(args) => match self.inputs_of(function, &args).await {
                Ok(inputs) if !self.local.only.is_empty() && !inputs.is_some_and(|inputs| self.local.only.contains(&inputs)) => {
                    Err(format!("{NOT_CHECKED} mek's tools or the repository's `packages` changed since the local answer was taken."))
                }
                Ok(inputs) => Call::new(function, args, commands::is_machine(function), inputs)
                    .map(|call| if self.trust_local && commands::is_neutral(function) { call.trusting_local() } else { call })
                    .map(|call| match &self.below {
                        Some(below) if commands::is_machine(function) => call.sharing_below(below.clone()),
                        _ => call,
                    })
                    // A job that reads git sees the commit id and its history, which are not the pull request's.
                    .map(|call| match self.proof {
                        Some(proof) if !commands::needs_git(function) => call.proved_by(proof),
                        _ => call,
                    })
                    .map_err(|e| e.to_string()),
                Err(error) => {
                    // Naming the inputs failed on GitHub's side: mek's failure, so the run stays open to be retried.
                    ran.failure.get_or_insert(error);
                    return Err(MEK_FAILED.to_owned());
                }
            },
            Err(refused) => Err(refused),
        };
        let job = match call {
            Ok(call) => match self.store.call(self.held, &call).await {
                Ok(job) => self.keep(job, report.as_deref(), ran).await,
                Err(error) => Err(error),
            },
            Err(refused) => Err(mek_runs::Error::Refused(refused)),
        };
        match job {
            Ok(job) => {
                let id = job.id;
                if !ran.jobs.contains_key(&id) && job.answer_from.is_some() {
                    ran.reused = ran.reused.saturating_add(1);
                }
                if job.answer.is_some() {
                    ran.answered.insert(id);
                }
                if job.answer.is_none() && job.machine && !self.idle(&job) && !ran.machines.contains_key(&id) {
                    if self.already_kept(&job, prepared.as_ref()).await {
                        ran.kept.insert(id);
                    } else if let Some(gather) = gather.filter(|_| !self.writes_crates(function, &job.arguments)) {
                        if gather.iter().all(|other| other.id != id) {
                            gather.push(job.clone());
                        }
                    } else {
                        if let Some(spec) = &prepared {
                            ran.prepared.insert(id, spec.clone());
                        }
                        let running = self.dispatch(&job, prepared, &mut ran.builds);
                        ran.machines.insert(id, running);
                    }
                }
                if let Some(name) = report {
                    if ran.reports.get(&name).is_some_and(|other| *other != id) {
                        let refused = format!("`report: \"{name}\"` names two different jobs");
                        ran.refused.push(refused.clone());
                        return Err(refused);
                    }
                    ran.reports.insert(name.clone(), id);
                    if job.answer.is_none() {
                        self.supersede(&name, ran).await;
                    }
                }
                ran.jobs.insert(id, job);
                Ok(id)
            }
            Err(refused @ (mek_runs::Error::Refused(_) | mek_runs::Error::TooManyJobs)) => {
                ran.refused.push(refused.to_string());
                Err(refused.to_string())
            }
            Err(error) => {
                ran.failure.get_or_insert(Error::Runs(error));
                Err(MEK_FAILED.to_owned())
            }
        }
    }

    /// Gives `job` the answer it keeps of the round before, if it has none and wasn't asked to run again.
    async fn keep(&self, mut job: Job, report: Option<&str>, ran: &mut Ran) -> Result<Job, mek_runs::Error> {
        let Some(again) = &self.again else { return Ok(job) };
        if again.names(report) {
            ran.named.insert(job.id);
        }
        // Another call of the same job may have been the one that was asked for.
        if job.answer.is_some() || ran.named.contains(&job.id) {
            return Ok(job);
        }
        let Some(answer) = again.kept(&job, report, self.own) else { return Ok(job) };
        // "No answer" on a first attempt only counts it.
        for _ in 0..mek_runs::MAX_ATTEMPTS {
            if job.answer.is_none() {
                job = self.store.finish(self.held, job.id, job.attempt, &answer).await?;
            }
        }
        Ok(job)
    }

    async fn wait(&self, id: Option<JobId>, ran: &mut Ran) -> Result<Value, String> {
        let Some(job) = id.and_then(|id| ran.jobs.get(&id)).cloned() else { return Err(MEK_FAILED.to_owned()) };
        if let Some(answer) = &job.answer {
            // Answered at its call (an earlier run's answer, reused).
            let value = amounts::for_program(&answer.value);
            self.report_ended(&job, ran).await;
            return Ok(value);
        }
        let kept = ran.kept.contains(&job.id);
        let answer = if kept || self.idle(&job) {
            // Generically, for every function but `plan` (which takes no `when`): no work, and no reads. The value is
            // the same when main's run leaves a call out, so a pipeline written for pull requests goes on.
            let value = json!({"skipped": true, "conclusion": "neutral", "title": "Skipped"});
            let why = if when_false(&job) {
                "`when` is false, so mek did no work for this call."
            } else if kept {
                "Main's cache already holds what this call would write for pull requests, or mek tried to write it, so mek did no work for it."
            } else if self.unpushed {
                "These files aren't pushed, and this call's work starts at the push."
            } else {
                "Main's run only does what writes something a pull request reads, so mek did no work for this call."
            };
            Answer::new(Outcome::Skipped, value, why).map_err(Error::Runs)
        } else {
            let started = self.clock.now();
            let answer = match job.function.as_str() {
                f if SLOW.contains(&f) => self.slow(&job).await,
                "lockRules" => self.lock_rules(&job).await,
                "plan" => self.plan(&job).await,
                "repoRules" => self.repo_rules().await,
                "provenance" => self.provenance().await,
                "release" => self.release(&job).await,
                f if commands::is_machine(f) => match ran.machines.remove(&job.id) {
                    Some(running) => {
                        let done = running.await.unwrap_or_else(|e| Err(format!("the machine's task ended: {e}")));
                        self.machine_answered(&job, done).await
                    }
                    None => no_machine(&job.function, "this mek has no machines").map_err(Error::Runs),
                },
                _ => Err(Error::Runs(mek_runs::Error::Refused(format!("mek has no function {}", job.function)))),
            };
            self.count(started, ran);
            answer
        };
        match self.conclude(&job, answer, ran).await {
            Some(value) => value,
            None => Box::pin(self.wait(id, ran)).await,
        }
    }

    /// Takes back the local answers that passed with `job`'s inputs, if `answer` says they fail (#431), and says in it whose
    /// they were. No answer, or a store that fails here, takes nothing back.
    async fn contradicting(&self, job: &Job, answer: Answer) -> Answer {
        if !commands::is_neutral(&job.function) || job.inputs.is_none() || !says_no(&answer) {
            return answer;
        }
        let found = match self.store.contradict(job.id).await {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(job = job.id, %error, "couldn't take back the local answers that a job contradicts");
                return answer;
            }
        };
        lock(&self.local.contradicted).extend(found.runs);
        if found.signers.is_empty() {
            return answer;
        }
        let signers: Vec<String> = found.signers.iter().map(|name| format!("`{}`", name.replace('`', "'"))).collect();
        let summary = format!(
            "**mek took back a local answer:** {} signed that this passes on the same files, and it fails on mek's own machine. That \
             signer's answers for these files don't count until it passes here.\n\n{}",
            signers.join(", "),
            answer.summary
        );
        match Answer::new(answer.outcome, answer.value.clone(), &summary) {
            Ok(noted) => match &answer.log {
                Some(Log::Text(log)) => noted.with_log(log),
                _ => Answer { log: answer.log, ..noted },
            },
            Err(_) => answer,
        }
    }

    /// The runs that [`Self::contradicting`] found, once.
    pub(crate) fn contradicted_runs(&self) -> Vec<mek_runs::RunId> {
        let mut runs = std::mem::take(&mut *lock(&self.local.contradicted));
        runs.sort_unstable();
        runs.dedup();
        runs
    }

    /// Stores `job`'s answer and gives the program its value; "no answer" on a first attempt starts a second, which is to be
    /// waited for: `None`.
    async fn conclude(&self, job: &Job, answer: Result<Answer, Error>, ran: &mut Ran) -> Option<Result<Value, String>> {
        let done = match answer {
            Ok(answer) => {
                let answer = self.contradicting(job, answer).await;
                self.store.finish(self.held, job.id, job.attempt, &answer).await.map_err(Error::Runs)
            }
            Err(error) => Err(error),
        };
        match done {
            // "No answer" on a first attempt gives the job a second one, in this run: without it the run ends
            // with the job open, and the why of the first is lost. The store keeps the second's answer, whatever it is.
            Ok(again) if again.answer.is_none() && again.attempt > job.attempt => {
                if again.machine {
                    let running = self.dispatch_again(&again, ran);
                    ran.machines.insert(again.id, running);
                }
                ran.jobs.insert(again.id, again);
                None
            }
            Ok(job) => {
                let value = job.answer.as_ref().map_or(Value::Null, |answer| amounts::for_program(&answer.value));
                self.report_ended(&job, ran).await;
                ran.jobs.insert(job.id, job);
                Some(Ok(value))
            }
            Err(error) => {
                ran.failure.get_or_insert(error);
                Some(Err(MEK_FAILED.to_owned()))
            }
        }
    }

    /// [`Self::inputs`], but none for a job that a later round began without a machine before this look: with them the
    /// store could answer it from another run, and it does its work in this one. A machine's job keeps its own: the
    /// store looks for an earlier answer only at its first call.
    async fn inputs_of(&self, function: &str, arguments: &Value) -> Result<Option<Inputs>, Error> {
        if self.fresh || (!commands::is_machine(function) && self.again.as_ref().is_some_and(|again| again.has_begun(function, arguments)))
        {
            return Ok(None);
        }
        self.inputs(function, arguments).await
    }

    /// The inputs a call's answer depends on, named before the job is made so the store can reuse an
    /// earlier passed answer with the same ones. `None` is honest when they cannot be named (a skipped
    /// call, or rules that cannot be read as rules): then nothing is reused. Naming them reads trees and,
    /// for `repoRules`, the rules file — never the contents a reused answer would have made work.
    async fn inputs(&self, function: &str, arguments: &Value) -> Result<Option<Inputs>, Error> {
        if when_false_args(arguments) || self.left_out(function, arguments) {
            return Ok(None);
        }
        // `advisory` changes what the verdict counts, not what the job does: an advisory call and the same call
        // without it have the same inputs, so either reuses the other's pass.
        let arguments = &without_advisory(arguments);
        match function {
            "lockRules" => self.lock_inputs(arguments).await,
            "repoRules" => self.repo_inputs(arguments).await,
            "a11yLint" => self.a11y_inputs(arguments).await,
            "nagz" => self.nagz_inputs(arguments).await,
            "release" => self.release_inputs(arguments).await,
            // `plan`'s answer is ci-verdict on its config (already in the arguments) and the pull request's
            // changed files, which are names only. They are facts here: `changed_files` bounds them (100
            // pages of 100, each page within the largest answer mek reads), and the digest streams them.
            "plan" => {
                let mut facts: Vec<(String, String)> = vec![("mek".to_owned(), MEK_VERSION.to_owned())];
                let changed = self.changed_files().await?;
                if let Ok(config) = plan_config(arguments) {
                    // Which changed files are still there isn't in their names: a strict answer also has these.
                    match self.strict_plan(&config, &changed).await? {
                        Strict::Uncovered(paths) => facts.extend(paths.into_iter().map(|path| ("uncovered".to_owned(), path))),
                        Strict::Unlisted => return Ok(None),
                    }
                }
                for name in changed {
                    facts.push(("changed".to_owned(), name));
                }
                // With `reach`, the answer also reads the workspace's manifests and `Cargo.lock` at the merge,
                // and `Cargo.lock` at the base: their blob ids fix it, and one-unit's version fixes the rest.
                let mut slots: Vec<(String, Kind, String)> = Vec::new();
                if plan_reach(arguments) {
                    facts.push(("one-unit".to_owned(), ONE_UNIT.to_owned()));
                    let entries = self.tree_entries(self.merge).await?;
                    for manifest in workspace_manifests(&entries) {
                        slots.push((format!("merge:{}", manifest.path), manifest.kind, manifest.sha.clone()));
                    }
                    // `reach.platforms` reads the crates' sources, and which directory is a package's: every
                    // source and manifest of the tree, a superset of what it reads.
                    for entry in entries.iter().filter(|entry| platform_input(&entry.path)) {
                        slots.push((format!("platforms:{}", entry.path), entry.kind, entry.sha.clone()));
                    }
                    for (slot, at) in [("base", self.base), ("merge", self.merge)] {
                        let entries = self.tree_entries(at).await?;
                        match entries.iter().find(|entry| entry.path == "Cargo.lock") {
                            Some(entry) => slots.push((format!("{slot}:Cargo.lock"), entry.kind, entry.sha.clone())),
                            None => facts.push((format!("{slot}:Cargo.lock"), "missing".to_owned())),
                        }
                    }
                }
                Ok(Some(digest(function, arguments, &facts, &slots)))
            }
            // A workflow's run checks out the merge, and its copy of the workflow is the default branch's: the same
            // merge, workflow and inputs answer the same, so a run started again (mek restarted) reuses a pass.
            "actions" => Ok(Some(digest(function, arguments, &[("merge".to_owned(), self.merge.as_str().to_owned())], &[]))),
            // A neutral function reads at most the merge's files, with the machine's tools ([`machine_tools`]) and
            // Rust's through `rust-toolchain.toml` (a channel such as `stable` moves by itself: pin a version to be
            // reused). Every file of the tree is a superset of what it reads, and `shellLint`'s are fewer
            // ([`Self::shell_inputs`]); the machine is no fact, since the answer is the same on every one. A tree too large to list has no inputs: the job runs, as before.
            function if commands::is_neutral(function) => {
                let entries = match self.tree_entries(self.merge).await {
                    Ok(entries) => entries,
                    Err(Error::Answer { .. }) => return Ok(None),
                    Err(error) => return Err(error),
                };
                // A runner's `mek job` can be older than this mek, and lint the whole tree.
                let entries = if function == "shellLint" && matches!(place(arguments), Ok(None)) {
                    self.shell_inputs(entries).await?
                } else {
                    entries
                };
                let files: Vec<(String, Kind, String)> = entries.iter().map(|e| (e.path.clone(), e.kind, e.sha.clone())).collect();
                Ok(Some(digest(function, arguments, &neutral_facts(self.packages.as_deref()), &files)))
            }
            _ => Ok(None),
        }
    }

    /// `shellLint`'s inputs of the merge's tree: all but the files `mek_core::shell_inputs` leaves out, which `mek tool
    /// shell-lint` keeps from its tools. All of them where a link or yamllint's configuration may send a tool to one:
    /// there the tools have the whole tree.
    async fn shell_inputs(&self, entries: Vec<TreeEntry>) -> Result<Vec<TreeEntry>, Error> {
        if entries.iter().any(|entry| entry.kind == Kind::Link && shell_inputs::link_widens(&entry.path)) {
            return Ok(entries);
        }
        for config in shell_inputs::YAMLLINT_CONFIGS {
            if entries.iter().any(|entry| entry.path == *config) {
                match self.file("reading yamllint's configuration", self.merge, config, shell_inputs::MAX_CONFIG).await? {
                    File::Bytes(text) if !shell_inputs::config_widens(&text) => {}
                    File::Bytes(_) | File::Missing | File::TooLarge => return Ok(entries),
                }
            }
        }
        Ok(shell_kept(entries))
    }

    /// `lockRules` inputs: each judged lockfile at the target's commit and at the merge, by slot, path,
    /// kind and blob id — slots, because the judge compares old with new, so the same two blobs swapped
    /// are other inputs. A lockfile that is not there is a fact of its slot: the judge answers for missing
    /// files, so a reused passed answer must be the same situation. Plus who judges: [`JUDGE`], which already
    /// pins lock-rules and git, so mek's own version adds nothing there.
    async fn lock_inputs(&self, arguments: &Value) -> Result<Option<Inputs>, Error> {
        let checked = lock_options("lockRules", arguments).ok();
        let Some((_, second, stale)) = checked else { return Ok(None) };
        let mut paths = vec!["Cargo.lock"];
        for path in second.iter().chain(&stale) {
            if !paths.contains(&path.as_str()) {
                paths.push(path);
            }
        }
        let mut slots: Vec<(String, Kind, String)> = Vec::new();
        let mut facts: Vec<(String, String)> = vec![("judge".to_owned(), JUDGE.to_owned())];
        for (slot, at) in [("base", self.base), ("merge", self.merge)] {
            let entries = self.tree_entries(at).await?;
            for path in &paths {
                let named = format!("{slot}:{path}");
                match entries.iter().find(|entry| entry.path == *path) {
                    Some(entry) => slots.push((named, entry.kind, entry.sha.clone())),
                    None => facts.push((named, "missing".to_owned())),
                }
            }
        }
        Ok(Some(digest("lockRules", arguments, &facts, &slots)))
    }

    /// `repoRules` inputs: `repo-rules.toml`'s blob at the merge, every file in the rules' scope at the
    /// merge by path, kind and blob id, and the files an `agree` rule reads by name (its scope does not
    /// select them, but the check reads them). Where a symbolic link is among them, or an `agree` file is at no
    /// path of the tree (it may be below a linked folder), every entry is an input: the check follows links, to
    /// files outside the scope too. Plus who judges, [`REPO_RULES`]. The base commit is a fact, because a ratchet
    /// compares with it: its id fixes everything read there. No rules file: its absence is the fact, and the job is
    /// skipped — a skipped answer is not passed, so the store reuses nothing from it.
    async fn repo_inputs(&self, arguments: &Value) -> Result<Option<Inputs>, Error> {
        let entries = self.tree_entries(self.merge).await?;
        let mut facts: Vec<(String, String)> = vec![
            ("mek".to_owned(), MEK_VERSION.to_owned()),
            ("repo-rules".to_owned(), REPO_RULES.to_owned()),
            ("base".to_owned(), self.base.as_str().to_owned()),
        ];
        let text = match self.rules_file().await? {
            RulesFile::Text(text) => text,
            RulesFile::Missing => {
                facts.push(("repo-rules.toml".to_owned(), "missing".to_owned()));
                return Ok(Some(digest("repoRules", arguments, &facts, &[])));
            }
            RulesFile::TooLarge | RulesFile::NotText => return Ok(None),
        };
        let Ok(rules) = repo_rules::Rules::parse(&text) else { return Ok(None) };
        let Ok(scope) = rules.scope(&[]) else { return Ok(None) };
        let Some(agree) = agree_files(&text) else { return Ok(None) };
        let read = |entry: &TreeEntry| entry.path == "repo-rules.toml" || scope.has(&entry.path) || agree.contains(&entry.path);
        let listed: std::collections::HashSet<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
        let follows =
            entries.iter().any(|entry| entry.kind == Kind::Link && read(entry)) || agree.iter().any(|path| !listed.contains(path.as_str()));
        let slots: Vec<(String, Kind, String)> = entries
            .iter()
            .filter(|entry| follows || read(entry))
            .map(|entry| (entry.path.clone(), entry.kind, entry.sha.clone()))
            .collect();
        Ok(Some(digest("repoRules", arguments, &facts, &slots)))
    }

    /// `nagz` inputs: [`nagz_digest`] of the merge's tree. Without a mirror there is no answer to reuse: the job is skipped.
    async fn nagz_inputs(&self, arguments: &Value) -> Result<Option<Inputs>, Error> {
        if self.mirror.is_none() {
            return Ok(None);
        }
        let entries = self.tree_entries(self.merge).await?;
        Ok(Some(nagz_digest(arguments, crate::nagz::NAGZ, &entries)))
    }

    /// The tree of `at`, listed once in this run.
    pub(crate) async fn tree_entries(&self, at: &Sha) -> Result<Vec<TreeEntry>, Error> {
        if let Some(entries) = lock(&self.trees).get(at.as_str()).cloned() {
            return Ok(entries);
        }
        let entries = match &self.mirror {
            Some(mirror) => match mirror.tree(at).await {
                Ok(entries) => entries,
                Err(error) => {
                    tracing::warn!(%error, "the mirror couldn't list the tree; asking GitHub");
                    self.github.tree_entries(at).await?
                }
            },
            None => self.github.tree_entries(at).await?,
        };
        lock(&self.trees).insert(at.as_str().to_owned(), entries.clone());
        Ok(entries)
    }

    /// The changed files, listed once in this run.
    async fn changed_files(&self) -> Result<Vec<String>, Error> {
        if let Some(changed) = lock(&self.changed).clone() {
            return Ok(changed);
        }
        let changed = if self.push {
            // Main's run has no change to look at: every file is one, so every check that writes is needed.
            self.tree_entries(self.merge).await?.into_iter().map(|entry| entry.path).collect()
        } else {
            self.compared().await?
        };
        *lock(&self.changed) = Some(changed.clone());
        Ok(changed)
    }

    /// The files that differ between the target's newest commit and the merge.
    async fn compared(&self) -> Result<Vec<String>, Error> {
        let changed = match &self.mirror {
            Some(mirror) => match mirror.changed(self.base, self.merge).await {
                Ok(changed) => changed,
                Err(error) => {
                    tracing::warn!(%error, "the mirror couldn't list the changed files; asking GitHub");
                    self.github.changed_files(self.base, self.merge).await?
                }
            },
            None => self.github.changed_files(self.base, self.merge).await?,
        };
        Ok(changed)
    }

    /// The file at `path` in `at`, if it has at most `max` bytes: from the mirror, or from GitHub's API when
    /// there is none or it failed.
    pub(crate) async fn file(&self, what: &'static str, at: &Sha, path: &str, max: usize) -> Result<File, Error> {
        if let Some(mirror) = &self.mirror {
            match mirror.file(at, path, max).await {
                Ok(file) => return Ok(file),
                Err(error) => tracing::warn!(%error, what, "the mirror couldn't read a file; asking GitHub"),
            }
        }
        self.github.file(what, at, path, max).await
    }

    /// `repo-rules.toml` at the merge, read once in this run.
    async fn rules_file(&self) -> Result<RulesFile, Error> {
        if let Some(file) = lock(&self.rules_file).clone() {
            return Ok(file);
        }
        let file = match self.file("reading repo-rules.toml", self.merge, "repo-rules.toml", MAX_TEXT).await? {
            File::Missing => RulesFile::Missing,
            File::TooLarge => RulesFile::TooLarge,
            File::Bytes(bytes) => match String::from_utf8(bytes.into()) {
                Ok(text) => RulesFile::Text(text),
                Err(_) => RulesFile::NotText,
            },
        };
        *lock(&self.rules_file) = Some(file.clone());
        Ok(file)
    }

    /// The root `Cargo.lock` of the target, and of the merge, and each `second` one when asked: each
    /// judged the same way, in its own section. With no options this is exactly the verdict as before, and
    /// with one `second` the answer is as before too: `second` holds that lockfile's conclusion and title.
    /// `judge` says who judged, so that a later mek with another [`JUDGE`] judges again.
    async fn lock_rules(&self, job: &Job) -> Result<Answer, Error> {
        let refused = |e: String| Error::Runs(mek_runs::Error::Refused(e));
        let (options, second, stale) = lock_options("lockRules", &job.arguments).map_err(refused)?;
        let verdict = self
            .judge
            .judge_with(
                self.file("reading Cargo.lock", self.base, "Cargo.lock", crate::lock::MAX_LOCK).await?,
                self.file("reading Cargo.lock", self.merge, "Cargo.lock", crate::lock::MAX_LOCK).await?,
                &options,
                "Cargo.lock",
            )
            .await?;
        if second.is_empty() && stale.is_empty() {
            let outcome = if verdict.conclusion == Conclusion::Failure { Outcome::Failed } else { Outcome::Passed };
            let value = json!({
                "ok": outcome == Outcome::Passed,
                "conclusion": verdict.conclusion.as_str(),
                "title": verdict.title,
                "judge": JUDGE,
            });
            return Answer::new(outcome, value, &verdict.summary).map_err(Error::Runs);
        }
        let mut conclusion = verdict.conclusion;
        let mut titles = vec![verdict.title.clone()];
        let mut sections = vec![format!("**`Cargo.lock`**\n\n{}", verdict.summary)];
        let mut others = Vec::new();
        for path in &second {
            let other = self
                .judge
                .judge_with(
                    self.file("reading Cargo.lock", self.base, path, crate::lock::MAX_LOCK).await?,
                    self.file("reading Cargo.lock", self.merge, path, crate::lock::MAX_LOCK).await?,
                    &options,
                    path,
                )
                .await?;
            conclusion = worse(conclusion, other.conclusion);
            titles.push(other.title.clone());
            sections.push(format!("**`{path}`**\n\n{}", other.summary));
            others.push(json!({"path": path, "conclusion": other.conclusion.as_str(), "title": other.title}));
        }
        let mut stale_answers = Vec::new();
        if !stale.is_empty() && self.locks_changed(&second, &stale).await? {
            for path in &stale {
                let found = self.stale(path).await?;
                conclusion = worse(conclusion, found.conclusion);
                titles.push(found.title.clone());
                sections.push(format!("**`{path}` in step with `Cargo.lock`**\n\n{}", found.summary));
                stale_answers.push(json!({"path": path, "conclusion": found.conclusion.as_str(), "title": found.title}));
            }
        }
        let outcome = if conclusion == Conclusion::Failure { Outcome::Failed } else { Outcome::Passed };
        let mut value = json!({
            "ok": outcome == Outcome::Passed,
            "conclusion": conclusion.as_str(),
            "title": titles.join("; "),
            "judge": JUDGE,
        });
        // One `second` answers as it always did, with an object; a list answers with a list, in its order.
        value["second"] = match (options_of(&job.arguments).and_then(|fields| fields.get("second")), others.as_slice()) {
            (Some(Value::String(_)), [one]) => json!({"conclusion": one["conclusion"], "title": one["title"]}),
            _ => Value::Array(others),
        };
        if !stale.is_empty() {
            value["stale"] = Value::Array(stale_answers);
        }
        Answer::new(outcome, value, &sections.join("\n\n")).map_err(Error::Runs)
    }

    /// Whether the change touches any lockfile `lockRules` looks at: `stale` runs only then, as lock-rules does in
    /// a `ci.yml` that runs it only when a lockfile changed. One tree listing of each commit, already made.
    async fn locks_changed(&self, second: &[String], stale: &[String]) -> Result<bool, Error> {
        let (base, merge) = (self.tree_entries(self.base).await?, self.tree_entries(self.merge).await?);
        let id = |entries: &[TreeEntry], path: &str| entries.iter().find(|e| e.path == path).map(|e| e.sha.clone());
        Ok(std::iter::once("Cargo.lock")
            .chain(second.iter().map(String::as_str))
            .chain(stale.iter().map(String::as_str))
            .any(|path| id(&base, path) != id(&merge, path)))
    }

    /// lock-rules' `stale`: where `path`, a second workspace's lockfile, is out of step with the root `Cargo.lock`,
    /// both at the merge.
    async fn stale(&self, path: &str) -> Result<Verdict, Error> {
        let read = |file: File| match file {
            File::Bytes(bytes) => String::from_utf8(bytes.into()).ok(),
            File::Missing | File::TooLarge => None,
        };
        let lock = read(self.file("reading Cargo.lock", self.merge, path, crate::lock::MAX_LOCK).await?);
        let root = read(self.file("reading Cargo.lock", self.merge, "Cargo.lock", crate::lock::MAX_LOCK).await?);
        let (Some(lock), Some(root)) = (lock, root) else {
            return Ok(Verdict::new(Conclusion::Failure, "Can't be compared", format!("`{path}` or `Cargo.lock` can't be read as text.")));
        };
        let parsed = lock_rules::Lock::parse(&lock).and_then(|lock| Ok((lock, lock_rules::Lock::parse(&root)?)));
        let found = parsed.and_then(|(lock, root)| lock_rules::stale(&lock, &root, "Cargo.lock"));
        Ok(match found {
            Err(error) => Verdict::new(Conclusion::Failure, "Can't be compared", format!("lock-rules: {error}")),
            Ok(found) if found.problems.is_empty() => Verdict::new(
                Conclusion::Success,
                format!("`{path}` in step"),
                format!("The {} crates of ours that both lockfiles have are in step.", found.shared),
            ),
            Ok(found) => Verdict::new(
                Conclusion::Failure,
                format!("`{path}` out of step"),
                findings(&[("Out of step with `Cargo.lock`", &found.problems)]),
            ),
        })
    }

    /// The crates the change of `reaching` reaches, from one-unit's `reach_reading`, with no checkout: the workspace's
    /// manifests and `Cargo.lock` at the merge, and `Cargo.lock` at the base when the change edits it. A changed file
    /// that a package's `reads` names reaches that package. Whatever can't be read answers every crate, never none. Beside them, `platforms`: the workspace's crates that can
    /// behave differently on macOS than on Linux ([`platforms_value`]).
    async fn reach(&self, reaching: &[String]) -> Result<(Value, Vec<String>), Error> {
        let entries = self.tree_entries(self.merge).await?;
        let manifests = workspace_manifests(&entries);
        // Each package by path: its name, its directory and its manifest.
        let mut packages: Vec<(String, String, String)> = Vec::new();
        let mut unread = None;
        let mut root_manifest = None;
        if manifests.len() > MAX_MANIFESTS {
            unread = Some(format!("the workspace has over {MAX_MANIFESTS} Cargo.toml files"));
        }
        for manifest in manifests.iter().take(MAX_MANIFESTS) {
            match self.text_at(self.merge, &manifest.path).await? {
                Text::Read(text) => {
                    if manifest.path == "Cargo.toml" {
                        root_manifest = Some(text.clone());
                    }
                    if let Some(name) = package_name(&text) {
                        let dir = manifest.path.strip_suffix("Cargo.toml").unwrap_or_default().trim_end_matches('/');
                        packages.push((name, dir.to_owned(), text));
                    }
                }
                Text::Missing | Text::Unreadable(_) => {
                    unread.get_or_insert_with(|| format!("{} can't be read", manifest.path));
                }
            }
        }
        let lock = match self.text_at(self.merge, "Cargo.lock").await? {
            Text::Read(text) => Some(text),
            Text::Missing | Text::Unreadable(_) => None,
        };
        // A lockfile that names none of the manifests' packages (cut down to `version = 4`) says nothing about which
        // are ours: all of them stay, and one-unit says it can't tell.
        if let Some(members) = lock.as_deref().and_then(locked_by_path)
            && packages.iter().any(|(name, _, _)| members.contains(name))
        {
            packages.retain(|(name, _, _)| members.contains(name));
        }
        let excluded = root_manifest.as_deref().map_or_else(Excluded::default, Excluded::of);
        let mut all: Vec<String> = packages.iter().filter(|(_, dir, _)| !excluded.contains(dir)).map(|(name, _, _)| name.clone()).collect();
        all.sort();
        all.dedup();
        let everything = |why: String| {
            let (mut value, mut lines) = reach_value(&one_unit::reach::Reach::Everything(why.clone()), &all);
            let (platforms, line) = platforms_value(&one_unit::platforms::Platforms::Everything(why), &BTreeMap::new(), &all);
            value["platforms"] = platforms;
            lines.push(line);
            (value, lines)
        };
        if let Some(why) = unread {
            return Ok(everything(why));
        }
        let Some(lock) = lock else { return Ok(everything("Cargo.lock can't be read".to_owned())) };
        let old_lock = if reaching.iter().any(|path| path == "Cargo.lock") {
            match self.text_at(self.base, "Cargo.lock").await? {
                Text::Read(text) => Some(text),
                Text::Missing | Text::Unreadable(_) => None,
            }
        } else {
            None
        };
        let placed: Vec<one_unit::reach::Package<'_>> =
            packages.iter().map(|(name, dir, _)| one_unit::reach::Package { name, dir }).collect();
        // Each manifest, for the files its package's tests and build read (`reads` in `[package.metadata.one-unit]`).
        let manifests: Vec<one_unit::reach::Manifest<'_>> =
            packages.iter().map(|(name, _, text)| one_unit::reach::Manifest { name, text }).collect();
        let paths: Vec<&str> = reaching.iter().map(String::as_str).collect();
        let reach = one_unit::reach::reach_reading(&lock, old_lock.as_deref(), &placed, &manifests, &paths);
        let (mut value, mut lines) = reach_value(&reach, &all);
        let (platforms, tests) = self.platforms(&entries, lock, packages).await;
        let (platforms, line) = platforms_value(&platforms, &tests, &all);
        value["platforms"] = platforms;
        lines.push(line);
        Ok((value, lines))
    }

    /// one-unit's `platforms` for macOS on Apple silicon against Linux on x86-64, on the merge: every Rust, C and C++
    /// file of the workspace's crates, read from mek's mirror, never one by one through GitHub's API. Without a
    /// mirror, past [`MAX_REPO_FILES`] files or [`MAX_REPO_TEXT`], or when the mirror fails, every crate. On a
    /// workspace of 1,550 sources (32 MB, simee) that is 0.17 s of pipelined reading and 0.05 s of scanning on 4 cores,
    /// once: a scan is kept by blob id ([`crate::sources`]), so a later plan reads only the files that changed (#232).
    async fn platforms(
        &self,
        entries: &[TreeEntry],
        lock: String,
        packages: Vec<(String, String, String)>,
    ) -> (one_unit::platforms::Platforms, BTreeMap<String, String>) {
        use one_unit::platforms::{Platforms, Source};
        let Some(mirror) = self.mirror.clone() else {
            return (
                Platforms::Everything("mek has no mirror of the repository, and doesn't read it file by file".to_owned()),
                BTreeMap::new(),
            );
        };
        let listed: Vec<(String, String)> = entries
            .iter()
            .filter(|entry| entry.kind != Kind::Submodule && entry.kind != Kind::Link)
            .map(|entry| (entry.path.clone(), entry.sha.clone()))
            .collect();
        let work = tokio::task::spawn_blocking(move || {
            let crates: Vec<one_unit::platforms::Crate<'_>> =
                packages.iter().map(|(name, dir, manifest)| one_unit::platforms::Crate { name, dir, manifest }).collect();
            let pairs: Vec<(&str, &str)> = listed.iter().map(|(path, id)| (path.as_str(), id.as_str())).collect();
            let dirs: Vec<&str> = packages.iter().map(|(_, dir, _)| dir.as_str()).collect();
            let wanted = crate::sources::wanted(&pairs, &dirs);
            if wanted.len() > MAX_REPO_FILES {
                let why = format!("the workspace has over {MAX_REPO_FILES} source files, more than mek reads");
                return (Platforms::Everything(why), BTreeMap::new());
            }
            let read = |ids: &[&str]| -> Result<Vec<crate::sources::Read>, String> {
                let blobs = mirror.blobs(ids, MAX_TEXT).map_err(|error| format!("the mirror couldn't read the sources: {error}"))?;
                Ok(blobs
                    .into_iter()
                    .map(|blob| match blob {
                        mek_git::Blob::Bytes(bytes) => crate::sources::Read::Bytes(bytes),
                        mek_git::Blob::Missing | mek_git::Blob::TooLarge(_) => crate::sources::Read::Unread,
                    })
                    .collect())
            };
            let scans = match crate::sources::scan(&wanted, read, MAX_REPO_TEXT) {
                Ok(scans) => scans,
                Err(why) => return (Platforms::Everything(why), BTreeMap::new()),
            };
            tracing::debug!(files = wanted.len(), scanned = scans.scanned, "platforms read the sources");
            let paths: Vec<&str> = pairs.iter().map(|(path, _)| *path).collect();
            // A file it can't read puts its crate in: every file it asks for was read above.
            let mut source = |path: &str| -> Option<Source> { scans.get(path) };
            let (on, against) = (&one_unit::cfg::AARCH64_MACOS, &one_unit::cfg::X86_64_LINUX);
            let platforms = one_unit::platforms::platforms(&lock, &crates, &paths, &mut source, on, against);
            // The same scans again, kept by blob id: only the walk over them is repeated.
            let tests = one_unit::platforms::tests(&lock, &crates, &paths, &mut source, on, against).unwrap_or_default();
            (platforms, tests)
        });
        work.await.unwrap_or_else(|_| (Platforms::Everything("mek's scan of the sources stopped".to_owned()), BTreeMap::new()))
    }

    /// The files `config`'s `strict` refuses, as ci-verdict's command finds them: the `changed` files the merge
    /// still has that no pattern covers, or every file of the merge when the pipeline file changed (which can
    /// take the rule of a file that didn't), or when the changed files may not all be listed. The tree is listed
    /// only when a changed file has no rule or every file is checked. Main's own run has no change, so nothing
    /// is refused there.
    async fn strict_plan(&self, config: &ci_verdict::Config, changed: &[String]) -> Result<Strict, Error> {
        if !config.strict() || self.push {
            return Ok(Strict::Uncovered(Vec::new()));
        }
        let every_file = changed.len() >= COMPARE_FILES || changed.iter().any(|path| is_own_config(path));
        if !every_file && !changed.iter().any(|path| uncovered(config, path)) {
            return Ok(Strict::Uncovered(Vec::new()));
        }
        let entries = match self.tree_entries(self.merge).await {
            Ok(entries) => entries,
            Err(Error::Answer { .. } | Error::Transport { source: mek_client::Error::TooLarge(_), .. }) => return Ok(Strict::Unlisted),
            Err(error) => return Err(error),
        };
        let there: BTreeSet<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
        let checked: BTreeSet<&str> =
            if every_file { there } else { changed.iter().map(String::as_str).filter(|path| there.contains(path)).collect() };
        Ok(Strict::Uncovered(checked.into_iter().filter(|path| uncovered(config, path)).map(str::to_owned).collect()))
    }

    /// Which named checks the change needs, and why: the changed files are what a compare of the
    /// target's newest commit with GitHub's merge lists (see [`InstallationApi::changed_files`]).
    async fn plan(&self, job: &Job) -> Result<Answer, Error> {
        let refused = |e: String| Error::Runs(mek_runs::Error::Refused(e));
        let config = plan_config(&job.arguments).map_err(refused)?;
        let changed = self.changed_files().await?;
        let plan = config.plan(&changed);
        let mut value = Map::new();
        let mut why = Map::new();
        let mut lines = Vec::new();
        for (name, check) in &plan.checks {
            value.insert(name.clone(), json!(check.run));
            why.insert(name.clone(), json!(check.why));
            lines.push(format!("{name}: {} ({})", if check.run { "runs" } else { "doesn't run" }, check.why));
        }
        value.insert("why".to_owned(), Value::Object(why));
        if plan_reach(&job.arguments) {
            let reaching = reaching_paths(&job.arguments, &changed).map_err(refused)?;
            let (reach, line) = self.reach(&reaching).await?;
            value.insert("reach".to_owned(), reach);
            lines.extend(line);
        }
        // A refused plan still says which checks the change needs: a file without a rule runs them all, so the
        // jobs that wait on them run, and only `plan` and the verdict are red.
        let (mut outcome, mut refusal) = (Outcome::Passed, String::new());
        let strict = self.strict_plan(&config, &changed).await?;
        let listed = !matches!(strict, Strict::Unlisted);
        let (title, why) = match strict {
            Strict::Uncovered(paths) if paths.is_empty() => (None, Vec::new()),
            Strict::Uncovered(paths) => {
                let count = if paths.len() == 1 { "1 file has no rule".to_owned() } else { format!("{} files have no rule", paths.len()) };
                let mut named: Vec<String> = paths.iter().take(UNCOVERED_SHOWN).cloned().collect();
                if paths.len() > UNCOVERED_SHOWN {
                    named.push(format!("and {} more", paths.len().saturating_sub(UNCOVERED_SHOWN)));
                }
                (Some(count), named)
            }
            Strict::Unlisted => (
                Some("The files can't be listed".to_owned()),
                vec!["mek couldn't list every file of the merge, so it can't check the files without a rule.".to_owned()],
            ),
        };
        if let Some(title) = title {
            outcome = if listed { Outcome::Failed } else { Outcome::NoAnswer };
            let heading = format!("The config is strict: {title}. Add a pattern to a check's `paths`, `full` or `nothing`");
            refusal = findings(&[(&heading, &why)]);
            // A check of that name keeps its value.
            value.entry("title").or_insert_with(|| json!(title));
        }
        let summary = refusal + &findings(&[("Plan", &lines)]);
        Answer::new(outcome, Value::Object(value), &summary).map_err(Error::Runs)
    }

    /// `repo-rules.toml` at the merge, checked by repo-rules on the merge's files; the base a ratchet
    /// compares with is the target's newest commit. No such file: nothing to check, so the job is
    /// skipped (neutral) and the run can still be green.
    /// `actions()`: the repository's workflow, started at the merge and waited for (`crate::actions`).
    async fn actions(&self, job: &Job) -> Result<Answer, Error> {
        if let Some(workflows) = self.workflows {
            let kept = crate::actions::Kept { store: self.store, held: self.held, job: job.id, attempt: job.attempt };
            return crate::actions::run(workflows, options_of(&job.arguments), self.merge, &kept).await;
        }
        let value = json!({"conclusion": "neutral", "title": "No GitHub Actions"});
        Answer::new(Outcome::NoAnswer, value, "this mek can't start the repository's workflows").map_err(Error::Runs)
    }

    /// `nagz()`: nagz on the merge's Rust files and manifests, read from the mirror in one pipelined pass and
    /// linted in memory on every core. Without a mirror it is skipped: it never reads a tree file by file.
    async fn nagz(&self, job: &Job) -> Result<Answer, Error> {
        let refused = |e: String| Error::Runs(mek_runs::Error::Refused(e));
        let allow = crate::nagz::allow_warnings(options_of(&job.arguments)).map_err(refused)?;
        let Some(mirror) = self.mirror.clone() else {
            let value = json!({"skipped": true, "conclusion": "neutral", "title": "No mirror"});
            return Answer::new(
                Outcome::Skipped,
                value,
                "mek keeps no mirror of this repository, and nagz doesn't read a tree file by file.",
            )
            .map_err(Error::Runs);
        };
        let (entries, kept) = tokio::join!(self.tree_entries(self.merge), self.nagz.get(&self.repository));
        let entries = entries?;
        let (mut first, mut held, mut links, mut submodules) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for entry in entries {
            match entry.kind {
                Kind::Link => links.push((entry.path, entry.sha)),
                Kind::Submodule => submodules.push(entry.path),
                kind if crate::nagz::wanted(&entry.path, kind) && crate::nagz::read_first(&entry.path) => {
                    first.push((entry.path, entry.sha));
                }
                kind if crate::nagz::wanted(&entry.path, kind) => held.push((entry.path, entry.sha)),
                _ => {}
            }
        }
        let failed = |why: String| {
            let value = json!({"ok": false, "conclusion": "failure", "title": "Not linted"});
            Answer::new(Outcome::Failed, value, &findings(&[("Why", &[why])])).map_err(Error::Runs)
        };
        if first.len().saturating_add(held.len()) > MAX_MIRROR_FILES {
            return failed(format!("The merge has over {MAX_MIRROR_FILES} Rust files and manifests, more than mek reads."));
        }
        if links.len() > crate::nagz::MAX_LINKS {
            return failed(format!("The merge has over {} symbolic links, more than mek follows.", crate::nagz::MAX_LINKS));
        }
        // Whether the mirror failed, which says nothing of the code.
        let unread = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let broke = Arc::clone(&unread);
        let (again, own) = (Arc::new(Mutex::new(kept.to_vec())), self.own);
        let cache = Arc::clone(&again);
        let lint = move |running: &crate::parser::Running| -> Result<Answer, crate::parser::Unjudged> {
            let mut reading = mirror.reading().map_err(|error| {
                broke.store(true, std::sync::atomic::Ordering::Relaxed);
                format!("the mirror couldn't read the files: {error}")
            })?;
            // Every byte read for this call, held files read later too, counts towards one limit.
            let mut total = 0usize;
            let mut read = |wanted: &[(String, String)]| -> Result<Vec<Vec<u8>>, String> {
                let ids: Vec<&str> = wanted.iter().map(|(_, id)| id.as_str()).collect();
                let blobs = reading.blobs(&ids, MAX_TEXT).map_err(|error| {
                    broke.store(true, std::sync::atomic::Ordering::Relaxed);
                    format!("the mirror couldn't read the files: {error}")
                })?;
                let mut out = Vec::with_capacity(blobs.len());
                for ((path, _), blob) in wanted.iter().zip(blobs) {
                    match blob {
                        mek_git::Blob::Bytes(bytes) => {
                            total = total.saturating_add(bytes.len());
                            if total > MAX_REPO_TEXT {
                                return Err(format!("the files are over {} MiB, the most mek reads for one call", MAX_REPO_TEXT >> 20));
                            }
                            out.push(bytes);
                        }
                        mek_git::Blob::TooLarge(_) => {
                            return Err(format!("`{path}` is over {} KiB, the most mek reads of it", MAX_TEXT >> 10));
                        }
                        mek_git::Blob::Missing => {
                            broke.store(true, std::sync::atomic::Ordering::Relaxed);
                            return Err(format!("the mirror has no `{path}` at the merge"));
                        }
                    }
                }
                Ok(out)
            };
            let files = first.iter().map(|(path, _)| path.clone()).zip(read(&first)?).collect();
            // A link's blob is the path that it holds.
            let targets = read(&links)?.into_iter().map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
            let links = links.iter().map(|(path, _)| path.clone()).zip(targets).collect();
            let ids: std::collections::HashMap<String, String> = held.iter().cloned().collect();
            let merge = crate::nagz::Merge { files, held: held.into_iter().map(|(path, _)| path).collect(), links, submodules };
            let mut load = |paths: &[String]| {
                let wanted: Vec<(String, String)> =
                    paths.iter().filter_map(|path| ids.get(path).map(|id| (path.clone(), id.clone()))).collect();
                read(&wanted)
            };
            crate::parser::nagz(running, merge, &mut load, allow, (&mut lock(&cache), own))
        };
        let lint = crate::parser::in_turn(self.github.repository_name(), self.goes_first(), lint);
        let done = span::traced("nagz.parse", lint).await;
        let unread = unread.load(std::sync::atomic::Ordering::Relaxed);
        // A fork's pull request reads the cache and never writes it: what it holds then answers for the repository.
        if self.own && !unread && done.is_ok() {
            self.nagz.keep(&self.repository, &kept, std::mem::take(&mut *lock(&again)));
        }
        match done {
            Err(crate::parser::Unjudged::Files(why)) if !unread => failed(why),
            Ok(answer) if !unread => Ok(answer),
            Err(crate::parser::Unjudged::Files(why) | crate::parser::Unjudged::Stopped(why)) => unanswered("Not linted", &why),
            Ok(_) => unanswered("Not linted", "the mirror couldn't read every file"),
        }
    }

    async fn repo_rules(&self) -> Result<Answer, Error> {
        let failed = |title: &str, lines: &[String]| {
            let summary = findings(&[("Why", lines)]);
            let value = json!({"ok": false, "conclusion": "failure", "title": title});
            Answer::new(Outcome::Failed, value, &summary).map_err(Error::Runs)
        };
        let text = match self.rules_file().await? {
            RulesFile::Missing => {
                let value = json!({"skipped": true, "conclusion": "neutral", "title": "No repo-rules.toml"});
                return Answer::new(Outcome::Skipped, value, "There is no `repo-rules.toml`, so there are no rules to check.")
                    .map_err(Error::Runs);
            }
            RulesFile::TooLarge => {
                return failed(
                    "Too large to check",
                    &[format!("`repo-rules.toml` is over {} KiB, the most mek reads of it.", MAX_TEXT >> 10)],
                );
            }
            RulesFile::Text(text) => text,
            RulesFile::NotText => return failed("Not text", &["`repo-rules.toml` isn't UTF-8 text.".to_owned()]),
        };
        let rules = match repo_rules::Rules::parse(&text) {
            Ok(rules) => rules,
            Err(error) => return failed("Rules can't be parsed", &[format!("{error:#}")]),
        };
        let scope = match rules.scope(&[]) {
            Ok(scope) => scope,
            Err(error) => return failed("Rules can't be checked", &[format!("{error:#}")]),
        };
        let listed = self.tree_entries(self.merge).await?;
        let paths: Vec<String> =
            listed.iter().filter(|entry| entry.kind != Kind::Submodule && scope.has(&entry.path)).map(|entry| entry.path.clone()).collect();
        let most = if self.mirror.is_some() { MAX_MIRROR_FILES } else { MAX_REPO_FILES };
        if paths.len() > most {
            if paths.len() <= MAX_MIRROR_FILES {
                return unanswered(
                    "Rules not checked",
                    &format!("mek has no mirror now, and the rules look at over {most} files, more than it reads from GitHub."),
                );
            }
            return failed("Too many files to check", &[format!("The rules look at over {most} files, more than mek checks.")]);
        }
        let checked = repo_check(self.github, self.mirror.clone(), self.base, self.merge, rules, paths, listed).await;
        let checked = match checked {
            Ok(checked) => checked,
            Err(Unchecked::Unread(error)) => return unanswered("Rules not checked", &error),
            Err(Unchecked::Refused(error)) => return failed("Rules can't be checked", &[error]),
        };
        let problems: Vec<String> = checked.problems.iter().map(ToString::to_string).collect();
        let notes: Vec<String> = checked.notes.clone();
        if problems.is_empty() {
            // The line count of rules, for the title: `list` is every rule's id and reason.
            let value = json!({"ok": true, "conclusion": "success", "title": "Rules hold", "notes": notes});
            let summary = if checked.notes.is_empty() {
                "Every rule in `repo-rules.toml` holds.".to_owned()
            } else {
                findings(&[("Notes", &checked.notes)])
            };
            Answer::new(Outcome::Passed, value, &summary).map_err(Error::Runs)
        } else {
            let title = format!("{} problem{}", problems.len(), if problems.len() == 1 { "" } else { "s" });
            let mut sections: Vec<(&str, &[String])> = vec![("Problems", &problems)];
            if !notes.is_empty() {
                sections.push(("Notes", &notes));
            }
            let value = json!({"ok": false, "conclusion": "failure", "title": title, "notes": notes});
            Answer::new(Outcome::Failed, value, &findings(&sections)).map_err(Error::Runs)
        }
    }
}

impl Context<'_> {
    /// Which changed lines of the merge a proven tool call wrote: for each changed file, the proven edits
    /// in mek's log are replayed on the target's file (`mek_provenance::label`); their lines are an
    /// agent's, and every other changed line is unaccounted, never assumed a person's. Neutral always:
    /// whether it should gate a merge is the owner's open question. Never reused: the log grows.
    async fn provenance(&self) -> Result<Answer, Error> {
        let Some(log) = self.provenance else {
            let value = json!({"skipped": true, "conclusion": "neutral", "title": "No provenance log"});
            return Answer::new(Outcome::Skipped, value, "This mek keeps no provenance log, so no line can be accounted for.")
                .map_err(Error::Runs);
        };
        let changed = self.changed_files().await?;
        let mut lines = Vec::new();
        let mut notes = Vec::new();
        let (mut agent, mut unaccounted, mut records, mut proven) = (0usize, 0usize, 0usize, 0usize);
        for path in changed.iter().take(MAX_PROVENANCE_FILES) {
            let base = self.text_at(self.base, path).await?;
            let merged = match self.text_at(self.merge, path).await? {
                Text::Missing => continue,
                Text::Unreadable(why) => {
                    notes.push(format!("`{path}`: {why}, so it isn't labeled"));
                    continue;
                }
                Text::Read(text) => text,
            };
            let base = match base {
                Text::Read(text) => Some(text),
                Text::Missing => None,
                Text::Unreadable(why) => {
                    notes.push(format!("`{path}`: {why} at the target, so it isn't labeled"));
                    continue;
                }
            };
            let logged = log.records(&self.repository, path).await.map_err(|e| Error::Runs(mek_runs::Error::Store(e)))?;
            records = records.saturating_add(logged.len());
            proven = proven.saturating_add(logged.iter().filter(|(_, call)| call.is_some()).count());
            let steps: Vec<mek_provenance::label::Step<'_>> =
                logged.iter().map(|(edit, call)| mek_provenance::label::Step { edit, proven: call.as_ref() }).collect();
            let counts = mek_provenance::label::count(&mek_provenance::label::label(base.as_deref(), &steps, Some(&merged)));
            agent = agent.saturating_add(counts.agent);
            unaccounted = unaccounted.saturating_add(counts.unaccounted);
            if counts.agent > 0 || counts.unaccounted > 0 {
                lines.push(format!("`{path}`: {} an agent's, {} unaccounted", counts.agent, counts.unaccounted));
            }
        }
        if changed.len() > MAX_PROVENANCE_FILES {
            notes.push(format!("Only the first {MAX_PROVENANCE_FILES} of {} changed files are labeled.", changed.len()));
        }
        notes.push(format!("{records} edit records are logged for these files; {proven} carry a proof of their tool call."));
        let title = format!("{agent} lines an agent's, {unaccounted} unaccounted");
        let value = json!({
            "ok": true,
            "conclusion": "neutral",
            "title": title,
            "agent": agent,
            "unaccounted": unaccounted,
            "records": records,
            "proven": proven,
        });
        let summary = findings(&[("Changed lines", &lines), ("Notes", &notes)]);
        Answer::new(Outcome::Passed, value, &summary).map_err(Error::Runs)
    }

    /// A file's text at `at`, within [`MAX_TEXT`].
    async fn text_at(&self, at: &Sha, path: &str) -> Result<Text, Error> {
        Ok(match self.file("reading a changed file", at, path, MAX_TEXT).await? {
            File::Missing => Text::Missing,
            File::TooLarge => Text::Unreadable(format!("it is over {} KiB", MAX_TEXT >> 10)),
            File::Bytes(bytes) => match String::from_utf8(bytes.into()) {
                Ok(text) => Text::Read(text),
                Err(_) => Text::Unreadable("it isn't UTF-8 text".to_owned()),
            },
        })
    }
}

/// The most changed files `provenance()` labels in one call.
const MAX_PROVENANCE_FILES: usize = 300;

/// A changed file as `provenance()` reads it.
enum Text {
    Missing,
    Unreadable(String),
    Read(String),
}

/// Where a file that `repoRules()` asks for is.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ReadFrom {
    Merge,
    /// The base a ratchet compares with.
    Base,
    /// The blob with this id: a symbolic link's target. Asked for by its path, GitHub answers with the file it leads to.
    Blob,
}

/// One file `repoRules()` asked for, from the blocking checker to the async worker that fetches it.
struct Fetch {
    from: ReadFrom,
    /// The file's path, or a blob's id.
    path: String,
    reply: std::sync::mpsc::SyncSender<Result<Option<String>, String>>,
}

/// Fetches one file for the blocking checker, once per path and commit.
fn fetch_cached(
    sender: &mpsc::UnboundedSender<Fetch>,
    cache: &mut BTreeMap<(ReadFrom, String), Result<Option<String>, String>>,
    from: ReadFrom,
    path: &str,
) -> Result<Option<String>, String> {
    let key = (from, path.to_owned());
    if !cache.contains_key(&key) {
        let (reply, answered) = std::sync::mpsc::sync_channel(1);
        sender.send(Fetch { from, path: path.to_owned(), reply }).map_err(|_| "mek stopped reading files".to_owned())?;
        let fetched = answered.recv().map_err(|_| "mek stopped reading files".to_owned())?;
        cache.insert(key.clone(), fetched);
    }
    cache.get(&key).cloned().unwrap_or(Ok(None))
}

/// Why repo-rules came to no answer on the rules.
enum Unchecked {
    /// mek couldn't read a file, or stopped: nothing is known of the code.
    Unread(String),
    /// The files themselves can't be checked.
    Refused(String),
}

/// No answer: what went wrong is mek's or GitHub's, not the code's. The job gets its second attempt.
fn unanswered(title: &str, why: &str) -> Result<Answer, Error> {
    let value = json!({"ok": false, "conclusion": "failure", "title": title});
    Answer::new(Outcome::NoAnswer, value, &findings(&[("Why", &[why.to_owned()])])).map_err(Error::Runs)
}

/// A tree as repo-rules takes it, and its symbolic links apart, by path with the id of the blob that holds the target.
fn entries_and_links(listed: Vec<TreeEntry>) -> (Vec<(String, repo_rules::Entry)>, BTreeMap<String, String>) {
    let (mut entries, mut links) = (Vec::with_capacity(listed.len()), BTreeMap::new());
    for entry in listed {
        match entry.kind {
            Kind::File | Kind::Executable => entries.push((entry.path, repo_rules::Entry::File)),
            Kind::Submodule => entries.push((entry.path, repo_rules::Entry::Submodule)),
            Kind::Link => {
                links.insert(entry.path, entry.sha);
            }
        }
    }
    (entries, links)
}

/// The longest target of a symbolic link that mek follows, in bytes: the longest path Linux takes.
const MAX_TARGET: usize = 4096;
/// The most names in one target.
const MAX_TARGET_NAMES: usize = 64;
/// The most symbolic links that the rules of one call may come to.
const MAX_RULE_LINKS: usize = 10_000;
/// Stands for a target over [`MAX_TARGET`] or [`MAX_TARGET_NAMES`]. No file has this name, so the link leads nowhere, and
/// repo-rules shows it as the target.
const TARGET_TOO_LONG: &str = "(a target too long to follow)";

/// The tree that repo-rules follows links by. `read` gives a target by its blob's id, and is asked for each link once,
/// when a rule comes to it.
fn links_followed<'a>(
    entries: Vec<(String, repo_rules::Entry)>,
    links: &'a BTreeMap<String, String>,
    mut read: impl FnMut(&str) -> Result<Option<String>, String> + 'a,
) -> repo_rules::Tree<'a> {
    let mut followed = 0usize;
    repo_rules::Tree::new(entries).asking(move |path| {
        // The link there, or one below: a folder that holds only links is a folder too.
        let below = format!("{path}/");
        let first_below = || links.range(below.clone()..).next().filter(|(link, _)| link.starts_with(&below));
        let Some((link, id)) = links.get_key_value(path).or_else(first_below) else { return Ok(Vec::new()) };
        followed = followed.saturating_add(1);
        anyhow::ensure!(followed <= MAX_RULE_LINKS, "the rules come to over {MAX_RULE_LINKS} symbolic links, more than mek follows");
        let target = read(id).map_err(anyhow::Error::msg)?.ok_or_else(|| anyhow::anyhow!("no target of the symbolic link {link}"))?;
        let long = target.len() > MAX_TARGET || target.split('/').count() > MAX_TARGET_NAMES;
        let target = if long { TARGET_TOO_LONG.to_owned() } else { target };
        Ok(vec![(link.clone(), repo_rules::Entry::Symlink(target))])
    })
}

/// Runs repo-rules' check on a blocking thread, whose synchronous reads this worker — async, holding
/// GitHub's token — answers one by one over a channel, with the sizes bounded. The thread is one
/// `spawn_blocking`, so the check itself needs no thread of its own per file and no runtime is nested
/// inside another; pre-reading was the other way, but the crate's `agree` rules name their files in
/// fields it doesn't expose, so only the channel learns every path it asks for.
/// It follows symbolic links as the command line does, by `listed`, the merge's tree; a link's target is read only when
/// a rule comes to the link.
async fn repo_check(
    github: &InstallationApi<'_>,
    mirror: Option<crate::mirrored::Mirror>,
    base: &Sha,
    merge: &Sha,
    rules: repo_rules::Rules,
    paths: Vec<String>,
    listed: Vec<TreeEntry>,
) -> Result<repo_rules::Checked, Unchecked> {
    let (sender, mut asked) = mpsc::unbounded_channel();
    let base_rev = base.as_str().to_owned();
    let merge_rev = merge.as_str().to_owned();
    let handle = tokio::task::spawn_blocking(move || -> anyhow::Result<repo_rules::Checked> {
        let read_sender = sender.clone();
        let mut read_cache = BTreeMap::new();
        let mirrored = Mirrored { mirror, total: std::cell::Cell::new(0) };
        let mut read = |path: &str| -> anyhow::Result<String> {
            let found = match mirrored.read(&merge_rev, path) {
                Some(found) => found,
                None => fetch_cached(&read_sender, &mut read_cache, ReadFrom::Merge, path),
            };
            match found {
                Ok(Some(text)) => Ok(text),
                Ok(None) => Err(anyhow::anyhow!("no {path}")),
                Err(error) => Err(anyhow::anyhow!(error)),
            }
        };
        let mut base_cache = BTreeMap::new();
        let mut at_base = |path: &str| -> anyhow::Result<Option<String>> {
            match mirrored.read(&base_rev, path) {
                Some(found) => found,
                None => fetch_cached(&sender, &mut base_cache, ReadFrom::Base, path),
            }
            .map_err(anyhow::Error::msg)
        };
        let base = repo_rules::Base { rev: &base_rev, read: &mut at_base };
        let (entries, links) = entries_and_links(listed);
        let mut link_cache = BTreeMap::new();
        let tree = links_followed(entries, &links, |id| match mirrored.target(id) {
            Some(found) => found,
            None => fetch_cached(&sender, &mut link_cache, ReadFrom::Blob, id),
        });
        // As the command line: a link to a folder is no file, and no `files` pattern reads it.
        let (mut files, mut notes) = (Vec::with_capacity(paths.len()), Vec::new());
        for path in paths {
            if links.contains_key(&path) && matches!(tree.resolve(&path)?, repo_rules::Found::Dir(_)) {
                notes.push(format!("{path} is a symlink to a folder, so no `files` pattern reads it"));
            } else {
                files.push(path);
            }
        }
        let mut checked = rules.check(&[], &files, &tree, &mut read, Some(base))?;
        checked.notes.splice(0..0, notes);
        Ok(checked)
    });
    let mut total = 0usize;
    let mut calls = 0usize;
    let mut unread = None;
    while let Some(fetch) = asked.recv().await {
        calls = calls.saturating_add(1);
        if calls > MAX_API_READS {
            let why = format!(
                "mek's mirror couldn't answer, and reading over {MAX_API_READS} files from GitHub's API one call each is more than mek does for one check"
            );
            unread.get_or_insert_with(|| why.clone());
            let _ = fetch.reply.send(Err(why));
            continue;
        }
        let what = "reading a file for repo-rules";
        let file = match fetch.from {
            ReadFrom::Merge => github.file(what, merge, &fetch.path, MAX_TEXT).await,
            ReadFrom::Base => github.file(what, base, &fetch.path, MAX_TEXT).await,
            ReadFrom::Blob => github.blob(what, &fetch.path, MAX_TARGET).await,
        };
        let result = match file {
            Ok(File::Bytes(bytes)) => {
                total = total.saturating_add(bytes.len());
                if total > MAX_REPO_TEXT {
                    Err(format!("mek read over {} MiB of files for this call, the most it checks", MAX_REPO_TEXT >> 20))
                } else {
                    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
                }
            }
            Ok(File::Missing) => Ok(None),
            Ok(File::TooLarge) if fetch.from == ReadFrom::Blob => Ok(Some(TARGET_TOO_LONG.to_owned())),
            Ok(File::TooLarge) => Err(format!("`{}` is over {} KiB, the most mek reads of it.", fetch.path, MAX_TEXT >> 10)),
            Err(error) => Err(unread.get_or_insert_with(|| error.to_string()).clone()),
        };
        let _ = fetch.reply.send(result);
    }
    // First: the checker takes a file it couldn't get for a rule that is broken.
    if let Some(why) = unread {
        return Err(Unchecked::Unread(why));
    }
    match handle.await {
        Ok(Ok(checked)) => Ok(checked),
        Ok(Err(error)) => Err(Unchecked::Refused(format!("{error:#}"))),
        Err(_) => Err(Unchecked::Unread("mek's checker stopped".to_owned())),
    }
}

/// `repoRules()`' reads from the mirror, on the checker's own thread, within the same limits as the API's.
struct Mirrored {
    mirror: Option<crate::mirrored::Mirror>,
    total: std::cell::Cell<usize>,
}

impl Mirrored {
    /// The file at `path` in `rev`; `None` when there is no mirror or it failed, for the caller to ask GitHub.
    fn read(&self, rev: &str, path: &str) -> Option<Result<Option<String>, String>> {
        self.text(path, self.mirror.as_ref()?.read(rev, path, MAX_TEXT))
    }

    /// The target of the symbolic link whose blob has this id, as [`Mirrored::read`].
    fn target(&self, id: &str) -> Option<Result<Option<String>, String>> {
        match self.mirror.as_ref()?.blobs(&[id], MAX_TARGET).map(|blobs| blobs.into_iter().next()) {
            Ok(Some(mek_git::Blob::TooLarge(_))) => Some(Ok(Some(TARGET_TOO_LONG.to_owned()))),
            blob => self.text(id, blob.map(|blob| blob.unwrap_or(mek_git::Blob::Missing))),
        }
    }

    fn text(&self, path: &str, read: Result<mek_git::Blob, mek_git::Error>) -> Option<Result<Option<String>, String>> {
        match read {
            Ok(mek_git::Blob::Missing) => Some(Ok(None)),
            Ok(mek_git::Blob::TooLarge(_)) => Some(Err(format!("`{path}` is over {} KiB, the most mek reads of it.", MAX_TEXT >> 10))),
            Ok(mek_git::Blob::Bytes(bytes)) => {
                let total = self.total.get().saturating_add(bytes.len());
                self.total.set(total);
                if total > MAX_REPO_TEXT {
                    return Some(Err(format!("mek read over {} MiB of files for this call, the most it checks", MAX_REPO_TEXT >> 20)));
                }
                Some(Ok(Some(String::from_utf8_lossy(&bytes).into_owned())))
            }
            Err(error) => {
                tracing::warn!(%error, "the mirror couldn't read a file for repo-rules; asking GitHub");
                None
            }
        }
    }
}

/// What [`VERDICT`] says: why the run isn't green, then each job. The program's error and the refusals quote the
/// pipeline, so they are only text.
fn summary(error: Option<&str>, refused: &[String], jobs: &BTreeMap<JobId, Job>) -> String {
    let mut out = String::new();
    if let Some(error) = error {
        out.push_str("The pipeline didn't end well.\n\n");
        out.push_str(&findings(&[("Error", &[error.to_owned()])]));
    }
    if !refused.is_empty() {
        out.push_str("mek refused a call. That is red, also when the program goes on.\n\n");
        out.push_str(&findings(&[("Refused", refused)]));
    }
    if jobs.is_empty() {
        out.push_str("The pipeline called for nothing, so it checked nothing.\n");
    } else if jobs.values().all(Job::advisory) {
        out.push_str("Every job the pipeline called for is advisory, so it checked nothing that counts.\n");
    }
    out.push_str(&job_list(jobs.values()));
    out
}

/// The run summary's last part: each job's function and outcome.
fn job_list<'a>(jobs: impl Iterator<Item = &'a Job>) -> String {
    let lines: Vec<String> = jobs
        .map(|job| {
            let outcome = job.answer.as_ref().map_or("no answer", |a| a.outcome.as_str());
            if job.advisory() { format!("{} (advisory): {outcome}", job.function) } else { format!("{}: {outcome}", job.function) }
        })
        .collect();
    findings(&[("Jobs", &lines)])
}

/// Where a machine function's job may run: a slot of `repository`'s for a build, none for the rest. A build waits a
/// while for a busy slot ([`commands::WARM_PATIENCE`]), one that outgrows a clean machine's disk
/// ([`commands::needs_room`]) as long as it takes.
fn pool_for(repository: &str, function: &str, arguments: &Value) -> Option<Pool> {
    commands::warms(function).then(|| Pool {
        repo: repository.to_owned(),
        kind: commands::kind(function, options_of(arguments)),
        wait: if commands::needs_room(function) { Wait::Always } else { Wait::For(commands::WARM_PATIENCE) },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every link leads to `loops`, whose target is `target`: what each of `links` links says, how many targets were
    /// read, and the most names that the tree got in one.
    fn many_to_one(links: usize, target: &str) -> (Vec<Result<repo_rules::Found, String>>, usize, usize) {
        let mut listed: BTreeMap<String, String> = (0..links).map(|n| (format!("l{n}"), "to".to_owned())).collect();
        listed.insert("loops".to_owned(), "long".to_owned());
        let (reads, names) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let tree = links_followed(Vec::new(), &listed, |id| {
            reads.update(|n: usize| n.saturating_add(1));
            Ok(Some(if id == "to" { "loops".to_owned() } else { target.to_owned() }))
        });
        let found = (0..links).map(|n| tree.resolve(&format!("l{n}")).map_err(|e| e.to_string())).collect();
        if let Ok(repo_rules::Found::Loop(shown)) = tree.resolve("loops") {
            names.set(shown.split('/').count());
        }
        (found, reads.get(), names.get())
    }

    #[test]
    fn a_links_target_has_a_longest_length_and_a_most_names() {
        let loops = |names: usize| format!("loops{}", "/x".repeat(names - 1));
        let (found, _, names) = many_to_one(1, &loops(MAX_TARGET_NAMES));
        assert!(matches!(&found[0], Ok(repo_rules::Found::Loop(_))), "{found:?}");
        assert_eq!(names, MAX_TARGET_NAMES);
        for long in [loops(MAX_TARGET_NAMES + 1), loops(1 << 20), "y".repeat(MAX_TARGET + 1)] {
            let (found, _, names) = many_to_one(1, &long);
            let says = format!("loops -> {TARGET_TOO_LONG}");
            assert_eq!((&found[0], names), (&Ok(repo_rules::Found::Missing(Some(says))), 0));
        }
    }

    /// From the mirror, a target over the limit isn't read whole. A target is a blob like a file's, so files stand for links.
    #[test]
    fn a_target_from_the_mirror_has_the_same_longest_length() {
        let scratch = mek_testkit::Scratch::new("link-target");
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let git = |args: &[&str]| {
            #[expect(clippy::disallowed_methods, reason = "a real repository for the mirror to fetch")]
            let mut command = std::process::Command::new("git");
            command.arg("-C").arg(&source).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args);
            let output = command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().expect("git");
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        let (most, over) = ("y".repeat(MAX_TARGET), "y".repeat(MAX_TARGET + 1));
        std::fs::write(source.join("most"), &most).expect("write");
        std::fs::write(source.join("over"), over).expect("write");
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "two targets"]);
        let store = mek_git::Store::new(scratch.join("mirror"));
        let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
        store.fetch(&mek_core::clock::System, &name, source.to_str().expect("UTF-8"), None).expect("mirror");
        let mirror = Some(crate::mirrored::Mirror::new(Arc::new(store), name));
        let mirrored = Mirrored { mirror, total: std::cell::Cell::new(0) };
        assert_eq!(mirrored.target(&git(&["rev-parse", "HEAD:most"])), Some(Ok(Some(most))));
        assert_eq!(mirrored.target(&git(&["rev-parse", "HEAD:over"])), Some(Ok(Some(TARGET_TOO_LONG.to_owned()))));
    }

    /// Each link is read once, and no more links than the limit.
    #[test]
    fn a_link_is_read_once_and_no_more_links_than_the_limit() {
        let target = format!("loops{}", "/x".repeat(MAX_TARGET_NAMES - 1));
        let (found, reads, names) = many_to_one(200, &target);
        assert!(found.iter().all(|found| matches!(found, Ok(repo_rules::Found::Loop(_)))), "{found:?}");
        assert_eq!((reads, names), (201, MAX_TARGET_NAMES));

        let (found, reads, _) = many_to_one(MAX_RULE_LINKS + 50, "gone");
        assert_eq!(reads, MAX_RULE_LINKS);
        assert!(found.last().is_some_and(|found| found.as_ref().is_err_and(|why| why.contains("symbolic links"))), "{:?}", found.last());
    }

    /// An earlier `nagz()` answer is reused only for the same nagz, options, files, links and submodules, files in
    /// `target/` among them; a file it never reads isn't.
    #[test]
    fn nagz_inputs_change_with_nagz_its_files_links_and_submodules() {
        let entry = |path: &str, kind: Kind, sha: &str| TreeEntry { path: path.to_owned(), kind, sha: sha.to_owned() };
        let tree = |lib: &str, link: &str, module: &str, readme: &str| {
            [
                entry("src/lib.rs", Kind::File, lib),
                entry("tests", Kind::Link, link),
                entry("third-party", Kind::Submodule, module),
                entry("README.md", Kind::File, readme),
            ]
        };
        let of = |arguments: &Value, nagz: &str, entries: &[TreeEntry]| nagz_digest(arguments, nagz, entries);
        let first = of(&json!([]), crate::nagz::NAGZ, &tree("1", "1", "1", "1"));
        assert_eq!(of(&json!([]), crate::nagz::NAGZ, &tree("1", "1", "1", "2")), first, "nagz never reads the README");
        assert_ne!(of(&json!([]), "nagz 0.1.0", &tree("1", "1", "1", "1")), first, "another nagz");
        assert_ne!(of(&json!([{"allowWarnings": true}]), crate::nagz::NAGZ, &tree("1", "1", "1", "1")), first, "other options");
        assert_ne!(of(&json!([]), crate::nagz::NAGZ, &tree("2", "1", "1", "1")), first, "a Rust file");
        assert_ne!(of(&json!([]), crate::nagz::NAGZ, &tree("1", "2", "1", "1")), first, "a link");
        assert_ne!(of(&json!([]), crate::nagz::NAGZ, &tree("1", "1", "2", "1")), first, "a submodule");
        // A file that nagz reads only when a crate needs it, such as for a `mod target;`.
        let held = |sha: &str| [tree("1", "1", "1", "1").as_slice(), &[entry("src/target/mod.rs", Kind::File, sha)]].concat();
        assert_ne!(of(&json!([]), crate::nagz::NAGZ, &held("1")), of(&json!([]), crate::nagz::NAGZ, &held("2")), "a held file");
    }

    #[test]
    fn plans_reuse_key_names_the_one_unit_the_workspace_locks() {
        let lock = include_str!("../workspace-Cargo.lock");
        let locked = lock
            .split("[[package]]")
            .find(|package| package.lines().any(|line| line == "name = \"one-unit\""))
            .and_then(|package| package.lines().find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"')))
            .expect("Cargo.lock locks one-unit");
        assert_eq!(ONE_UNIT, format!("one-unit {locked}"));
    }

    #[test]
    fn a_package_is_excluded_as_cargo_has_it() {
        let root = |exclude: &str, members: &str| format!("[workspace]\nmembers = [{members}]\nexclude = [{exclude}]\n");
        let excluded = |text: &str, dir: &str| Excluded::of(text).contains(dir);
        let one = root("\"crates/x\"", "\"crates/*\"");
        assert!(excluded(&one, "crates/x") && excluded(&one, "crates/x/inner"), "at or below");
        assert!(!excluded(&one, "crates/xy") && !excluded(&one, "crates") && !excluded(&one, "crates/y"), "by components, not text");
        assert!(excluded(&root("\"./crates/x/\"", ""), "crates/x"), "as written with a `./` and a slash");
        assert!(!excluded(&root("\"crates/x\"", "\"crates/x\""), "crates/x"), "a member named itself stays");
        assert!(!excluded("[workspace]\nmembers = [\"a\"]\n", "a"));
        assert!(!excluded("[package]\nname = \"a\"\n", "a"));
        assert!(!excluded("not toml [", "a"), "an unreadable manifest excludes nothing");
        // Every form of an entry, as cargo reads it (the e2e test asks `cargo metadata` for each).
        let on = |exclude: &str, members: &str| excluded(&root(exclude, members), "crates/a");
        for same in ["crates/a", "./crates/a", "crates/a/", "crates//a", "crates/./a", "\"\"", "."] {
            let entry = if same.starts_with('"') { same.to_owned() } else { format!("\"{same}\"") };
            assert!(on(&entry, "\"m\""), "{entry} excludes it");
        }
        for other in
            ["/crates/a", "crates/../crates/a", "crates/*", "crates/a*", "C:/crates/a", "crates\\\\a", "crates/a/src", "../x", "crates/ab"]
        {
            assert!(!on(&format!("\"{other}\""), "\"m\""), "{other} excludes nothing");
        }
        for names in ["crates/a", "./crates/a", "crates/a/", "crates//a", "", "."] {
            assert!(!on("\"crates\"", &format!("\"m\", \"{names}\"")), "member {names:?} stays");
        }
        for names in ["crates/*", "crates/../crates/a"] {
            assert!(on("\"crates\"", &format!("\"m\", \"{names}\"")), "member {names:?} names nothing");
        }
        for names in ["/crates/a", "C:/crates/a", "crates\\\\a"] {
            assert!(!on("\"crates\"", &format!("\"m\", \"{names}\"")), "member {names:?} might name any path: nothing is excluded");
        }
    }

    #[test]
    fn asking_whether_a_package_is_excluded_costs_its_depth_whatever_the_lists_hold() {
        let list = |n: usize| (0..n).map(|i| format!("\"crates/c{i}\"")).collect::<Vec<_>>().join(", ");
        let steps = |n: usize| {
            let text = format!("[workspace]\nmembers = [\"a\"]\nexclude = [{}]\n", list(n));
            let excluded = Excluded::of(&text);
            let mut steps = 0;
            // Every package of the workspace, as `reach` asks.
            for package in 0..300 {
                assert_eq!(excluded.contains_counting(&format!("crates/c{package}/inner"), &mut steps), package < n);
            }
            steps
        };
        // Three components, one lookup each of two kinds, and the workspace's own directory: 8 a package.
        assert_eq!(steps(10), 300 * 8);
        assert_eq!(steps(100_000), 300 * 8, "a longer list costs nothing more");
    }

    #[test]
    fn a_job_that_reads_git_takes_no_slot_and_asks_for_a_git_source() {
        let none = json!([]);
        assert_eq!(pool_for("o/r", "shellTest", &none), None, "a spare or a clean machine, at once, never waiting for a slot");
        assert_eq!(pool_for("o/r", "format", &none), None);
        let build = pool_for("o/r", "test", &none).expect("a build takes a slot");
        assert_eq!((build.repo.as_str(), build.wait), ("o/r", Wait::For(commands::WARM_PATIENCE)));
        assert_eq!(pool_for("o/r", "bazel", &none).map(|p| p.wait), Some(Wait::Always));
        assert!(commands::needs_git("shellTest") && !commands::needs_git("test"));
    }

    /// A job's arguments are a list of one object, which the kind once didn't look into (#451's review).
    #[test]
    fn a_jobs_kind_reads_its_options() {
        let kind = |options: Value| {
            let given = arguments("lint", &["incremental", "target"], Some(json!([options]))).expect("options");
            commands::kind("lint", options_of(&given))
        };
        assert_eq!(kind(json!({})), "lint");
        assert_eq!(kind(json!({"incremental": true})), "lint");
        assert_eq!(kind(json!({"incremental": false})), r#"lint {"incremental":false}"#);
        assert_ne!(kind(json!({"target": "wasm32-unknown-unknown"})), "lint");
    }

    #[test]
    fn a_machine_jobs_time_line_attributes_every_millisecond() {
        let timing = dispatch::Timing {
            start_ms: 1_234,
            start_steps: "get 0.12 s, update 0.40 s, start 0.70 s".to_owned(),
            report_ms: 6_000,
            settle_ms: 310,
            taken_over: None,
        };
        let phases =
            machine::Phases { spec_ms: 120, fetch_ms: 3_000, source_ms: 2_100, ready_ms: 400, run_ms: 610, ..machine::Phases::default() };
        assert_eq!(
            time_line(&timing, Some(&phases)),
            "Time: 7.54 s in all: start 1.23 s (get 0.12 s, update 0.40 s, start 0.70 s), boot and report 2.27 s, spec 0.12 s, source 2.10 s, ready 0.40 s, \
             fetch phase 0.50 s, command 0.61 s, settle 0.31 s."
        );
        let bare = dispatch::Timing { start_steps: String::new(), ..timing };
        assert_eq!(time_line(&bare, None), "Time: 7.54 s in all: start 1.23 s, waiting 6.00 s, settle 0.31 s.");
    }

    /// tinkworks/erk#227, 2027-01-02 00:54 UTC: a deploy in the middle of a job of 33.6 s, and its check said 1.91 s.
    #[test]
    fn a_job_taken_over_from_an_earlier_mek_says_what_is_known_of_its_time() {
        use TakenOver::{Booked, Unknown};
        let phases = json!({"spec_ms": 100, "fetch_ms": 4_000, "source_ms": 500, "ready_ms": 100, "run_ms": 22_900});
        let job = |timing: Value| {
            let value = json!({"timing": timing, "phases": phases});
            Job {
                id: 1,
                function: "lint".to_owned(),
                arguments: json!([]),
                machine: true,
                inputs: None,
                attempt: 1,
                answer: Some(Answer::new(Outcome::Passed, value, "Fine.").expect("an answer")),
                answer_from: None,
                local_from: None,
                taken_back: false,
            }
        };
        let phase = "spec 0.10 s, source 0.50 s, ready 0.10 s, fetch phase 3.40 s, command 22.90 s.";
        let known = job(json!({"start_ms": 0, "report_ms": 33_600, "settle_ms": 0, "taken_over": Booked}));
        assert_eq!(job_time(&known).as_deref(), Some("33.60 s"));
        let line = format!("Time: 33.60 s in all: start, boot and report 6.60 s (an earlier attempt began it), {phase}");
        assert_eq!(job_time_line(&known), Some(line));

        let least = format!("Time: at least 27.00 s in all: start, boot and report at least 0.00 s (an earlier attempt began it), {phase}");
        for unknown in [
            json!({"start_ms": 0, "report_ms": 27_000, "settle_ms": 0, "taken_over": Unknown}),
            // As the mek before stored it.
            json!({"start_ms": 0, "report_ms": 1_910, "settle_ms": 0}),
        ] {
            let unknown = job(unknown);
            assert_eq!(job_time(&unknown).as_deref(), Some("at least 27.00 s"));
            assert_eq!(job_time_line(&unknown).as_ref(), Some(&least));
        }
        let whole = job(json!({"start_ms": 1_000, "report_ms": 30_000, "settle_ms": 0, "taken_over": null}));
        assert!(job_time_line(&whole).is_some_and(|line| line.starts_with("Time: 31.00 s in all: start 1.00 s, boot and report 3.00 s, ")));
    }

    #[test]
    fn a_job_on_a_slot_says_how_warm_it_was() {
        let timing = dispatch::Timing { start_ms: 1_000, start_steps: String::new(), report_ms: 2_000, ..Default::default() };
        let of = |slot| time_line(&timing, Some(&machine::Phases { slot, ..machine::Phases::default() }));
        let slot = machine::OnSlot {
            n: Some(3),
            rewritten: Some(12),
            known: true,
            differ: Some(310),
            dropped: 3 << 30,
            free_before: Some(5 << 30),
            free_after: Some((4 << 30) - 1),
        };
        assert!(
            of(Some(slot)).ends_with(
                "command 0.00 s. Slot 3: files rewritten 12, changed since this command 310, dropped for room 3.0 GiB, \
                 free 5.0 GiB before, 3.9 GiB after."
            ),
            "{}",
            of(Some(slot))
        );
        let unsure = |known| of(Some(machine::OnSlot { known, differ: None, ..slot }));
        assert!(unsure(true).contains("couldn't compare") && unsure(false).contains("no build of this command known"));
        assert!(of(Some(machine::OnSlot::default())).ends_with(" Slot: its checkout failed, free unknown before, unknown after."));
        assert!(of(None).ends_with("command 0.00 s."));
    }

    /// A build that puts its archive (#407) says how long that took, and the time line still adds up.
    #[test]
    fn a_build_that_puts_a_file_says_how_long_it_took() {
        let timing = dispatch::Timing { start_ms: 1_000, start_steps: String::new(), report_ms: 10_000, settle_ms: 500, taken_over: None };
        let phases = machine::Phases { fetch_ms: 2_000, run_ms: 6_000, publish_ms: 1_500, ..machine::Phases::default() };
        let line = time_line(&timing, Some(&phases));
        assert!(line.contains("command 6.00 s, publish 1.50 s, settle 0.50 s"), "{line}");
        assert!(line.contains("boot and report 0.50 s"), "10 s less 2 + 6 + 1.5 on the machine: {line}");
        assert!(!time_line(&timing, Some(&machine::Phases { run_ms: 1, ..machine::Phases::default() })).contains("publish"));
    }

    #[test]
    fn a_job_booked_past_a_budget_that_warns_says_so_on_its_check() {
        let done = |over| Done {
            id: "job00001".to_owned(),
            machine: mek_machines::MachineId("m1".to_owned()),
            report: None,
            log: Vec::new(),
            dropped: 0,
            cost: mek_machines::Cents(3),
            over,
            timing: dispatch::Timing::default(),
        };
        let over = mek_machines::Over {
            month: mek_machines::Month { year: 2026, month: 12 },
            committed: mek_machines::Cents(21_020),
            limit: mek_machines::Cents(20_000),
        };
        let said = answered(&done(Some(over))).expect("an answer");
        assert!(said.summary.contains(amounts::PAST_LIMIT) && !said.summary.contains('$'), "{}", said.summary);
        assert!(!answered(&done(None)).expect("an answer").summary.contains("limit"));
    }

    /// A log with a fence in it can't end its block and write the rest of the check (#418).
    #[test]
    fn a_log_cannot_leave_its_fence() {
        let log = "ok\n```\n## Injected\n````\n";
        let done = Done {
            id: "job00001".to_owned(),
            machine: mek_machines::MachineId("m1".to_owned()),
            report: None,
            log: log.as_bytes().to_vec(),
            dropped: 0,
            cost: mek_machines::Cents(3),
            over: None,
            timing: dispatch::Timing::default(),
        };
        let summary = answered(&done).expect("an answer").summary;
        let from = summary.find("`````\n").expect("a fence longer than the log's longest run");
        assert!(summary[from..].contains("## Injected\n````\n\n`````\n"), "{summary}");
        assert!(summary::open_fence(&summary).is_none());
    }

    /// `answer` with its log in its summary, as its check has them.
    fn whole(mut answer: Answer) -> Answer {
        if let Some(Log::Text(log)) = answer.log.take() {
            answer.summary = format!("{}\n\n{log}", answer.summary);
        }
        answer
    }

    fn answered(done: &Done) -> Result<Answer, mek_runs::Error> {
        machine_answer(done, mask_done(done).ok()).map(whole)
    }

    #[test]
    fn what_cannot_be_masked_is_not_shown() {
        let answer = machine_answer(&printed(b"a line\n".to_vec(), 0), None).map(whole).expect("an answer");
        assert!(!answer.summary.contains("a line") && answer.summary.contains("the log isn't shown"), "{}", answer.summary);
    }

    #[test]
    fn a_log_that_erk_cannot_scan_is_not_shown() {
        let log = "password: a\n".repeat(100_001);
        let answer = answered(&printed(log.clone().into_bytes(), 0)).expect("an answer");
        assert!(!answer.summary.contains("password") && answer.summary.contains(UNJUDGED), "{:.300}", answer.summary);
        let why = no_machine("test", &log).expect("an answer").summary;
        assert!(!why.contains("password") && why.ends_with(UNJUDGED), "{why:.300}");
    }

    fn printed(log: Vec<u8>, dropped: usize) -> Done {
        Done {
            id: "job00001".to_owned(),
            machine: mek_machines::MachineId("m1".to_owned()),
            report: None,
            log,
            dropped,
            cost: mek_machines::Cents(3),
            over: None,
            timing: dispatch::Timing::default(),
        }
    }

    /// simee's `bazel()` of 2026-12-28 19:26 UTC: one tool's notes filled the log's end, and the error was before them.
    #[test]
    fn the_first_errors_are_shown_when_the_logs_end_has_none_of_them() {
        let notes = "Info in a.jar: defined twice\n".repeat(LOG_TAIL / 10);
        let log = format!("ERROR: BUILD:3:1: Shrinking failed: (Exit 1)\n{notes}ERROR: Build did NOT complete successfully\n");
        let summary = answered(&printed(log.into_bytes(), 0)).expect("an answer").summary;
        let shown = summary.find("ERROR: BUILD:3:1: Shrinking failed: (Exit 1)\n").expect("the first error");
        assert!(shown < summary.find("Info in a.jar").expect("the log's end"), "{summary:.300}");
        assert!(summary.trim_end().trim_end_matches('`').trim_end().ends_with("ERROR: Build did NOT complete successfully"));
        let many = "error: no\n".repeat(LOG_TAIL);
        let summary = answered(&printed(many.into_bytes(), 0)).expect("an answer").summary;
        assert!(summary.chars().count() < 60_000 && summary.trim_end().ends_with("```"), "all of it is stored");
        let short = answered(&printed(b"error: no\n".to_vec(), 0)).expect("an answer").summary;
        assert!(!short.contains("The first errors from"), "{short}");
    }

    /// Wherever the cut to the log's end goes through a token, no part of the token is shown (#550).
    #[test]
    fn a_token_at_the_logs_cut_is_masked_whole() {
        let token = format!("ghs_{}", "a1B2c3D4e5F6g7H8i9J0".repeat(2));
        for shown in 0..=token.len() + 1 {
            for (before, after) in [("\n", "\n"), (" ", " ")] {
                let rest = "x ".repeat(LOG_TAIL / 2);
                let end = &rest[..LOG_TAIL - shown];
                let log = format!("{}{before}{token}{after}{end}", "y ".repeat(1_000));
                let summary = answered(&printed(log.into_bytes(), 0)).expect("an answer").summary;
                assert!(summary.contains("Only the end of the log is here."), "{summary:.300}");
                assert!(token.as_bytes().windows(4).all(|part| !summary.contains(&String::from_utf8_lossy(part)[..])), "{summary:.300}");
            }
        }
    }

    /// A log that reached its limit in the middle of a line goes on over a deploy (`mek_machines::handover`): what the machine
    /// sends the next mek begins in the middle of one too. Of neither half anything is shown.
    #[tokio::test]
    async fn a_full_log_handed_over_shows_no_half_line() {
        use mek_machines::board::Board;
        use mek_machines::handover::{MemJobLogs, hand_over, take_over};
        let token = format!("ghs_{}", "a1B2c3D4e5F6g7H8i9J0".repeat(2));
        let spec = || Spec {
            id: "job00001".to_owned(),
            function: "test".to_owned(),
            source: machine::Source::Tarball { url: "u".to_owned(), token: "t".to_owned(), commit: "c".to_owned() },
            workspace: String::new(),
            prepare: vec![],
            fetch: fetch::Fetch::default(),
            argv: vec!["true".to_owned()],
            env: BTreeMap::new(),
            time_limit_secs: 60,
            overlay: Vec::new(),
            git: false,
            packages: None,
            network: machine::Network::None,
            handoff: None,
            round: 0,
            parts: Vec::new(),
        };
        let board = || Board::new(b"a secret of thirty-two characters".to_vec());
        // Also when the machine has nothing more to send: the log's own end is the half line then.
        for (shown, more) in [(20, true), (20, false)] {
            let (old, new, logs) = (board(), board(), MemJobLogs::default());
            let _posted = old.post(spec());
            let line = "a line\n";
            let end = format!("the last whole line\nvalue {}", &token[..shown]);
            let mut log = line.repeat((machine::MAX_LOG - end.len()) / line.len());
            log.insert_str(0, &"x".repeat(machine::MAX_LOG - end.len() - log.len()));
            log.push_str(&end);
            let (next, rest) = token[shown..].split_at(2);
            assert!(old.append("job00001", log.as_bytes()) && old.append("job00001", next.as_bytes()));
            old.close();
            hand_over(&old, &logs).await.expect("handed over");
            take_over(&new, &logs).await.expect("taken over");
            let _posted = new.post(spec());
            assert!(!more || new.append("job00001", format!("{rest}\nafter\n").as_bytes()));
            let (log, dropped) = new.log("job00001").expect("the log");
            let shown = mask_done(&printed(log, dropped)).unwrap_or_else(|_| panic!("masked")).log;
            assert!(shown.contains("the last whole line"), "{shown:.300}");
            assert!(shown.contains("wrote more than mek keeps"), "{shown:.300}");
            assert!(!shown.contains("value") && !shown.contains(rest) && !shown.contains("after"), "no half line");
        }
    }

    /// The first errors are a second way from the log into the check: masked too, also where their line is cut (#550).
    #[test]
    fn a_token_in_the_first_errors_is_masked_also_at_their_cut() {
        let token = format!("ghs_{}", "a1B2c3D4e5F6g7H8i9J0".repeat(2));
        let start = "error: refused ";
        // Where the token starts before the 1,000th byte of its line, which is where an error's line is cut.
        for shown in 0..=token.len() + 1 {
            let words = "x ".repeat(500);
            let line = format!("{start}{} {token}", &words[..1_000 - shown - start.len() - 1]);
            let log = format!("{line}\n{}", "a note\n".repeat(LOG_TAIL / 4));
            let summary = answered(&printed(log.into_bytes(), 0)).expect("an answer").summary;
            assert!(summary.contains("The first errors from") && summary.contains(start), "{summary:.300}");
            assert!(token.as_bytes().windows(4).all(|part| !summary.contains(&String::from_utf8_lossy(part)[..])), "{shown}");
        }
    }

    /// A test that prints a key's first line hides its own result, and the check says so (#556).
    #[test]
    fn a_check_says_that_an_unfinished_key_hides_the_rest() {
        let log = b"left: \"-----BEGIN PRIVATE KEY-----\"\ntest result: FAILED\n".to_vec();
        let summary = answered(&printed(log, 0)).expect("an answer").summary;
        assert!(
            !summary.contains("test result") && summary.contains("[masked] The rest is hidden: a private key begins above"),
            "{summary}"
        );
        assert!(summary::open_fence(&summary).is_none(), "{summary}");
    }

    /// mek keeps a log's first bytes up to a cap, which can go through a token too: that line isn't shown.
    #[test]
    fn a_log_past_its_cap_shows_only_whole_lines() {
        let summary = |log: &str| answered(&printed(log.as_bytes().to_vec(), 7)).expect("an answer").summary;
        let said = summary("error: refused\npushing with ghs_a1B2c3");
        assert!(said.contains("error: refused") && said.contains("the log's last lines aren't here"), "{said}");
        assert!(!said.contains("ghs_"), "{said}");
        assert!(!summary("ghs_a1B2c3").contains("ghs_"));
    }

    /// An answer stored before #550 has its log as the job wrote it, cut anywhere. It is masked when it is shown.
    #[test]
    fn an_answer_stored_unmasked_is_masked_when_it_is_shown() {
        let token = format!("ghs_{}", "a1B2c3D4e5F6g7H8i9J0".repeat(2));
        let job = |value: Value, summary: &str| Job {
            id: 1,
            function: "test".to_owned(),
            arguments: json!([]),
            machine: true,
            inputs: None,
            attempt: 1,
            answer: Some(Answer::new(Outcome::Passed, value, summary).expect("an answer")),
            answer_from: Some(7),
            local_from: None,
            taken_back: false,
        };
        let shown = |log: &str| {
            let stored = format!("it ran\n\nTime: 1.00 s in all.\n\n{CUT_UNMASKED}{}", summary::fenced(log));
            let shown = job_verdict(&job(json!({"title": "Passed"}), &stored)).summary;
            assert!(shown.starts_with("it ran\n\nTime: 1.00 s in all.\n\n"), "{shown}");
            assert!(shown.ends_with("Result: reused from an earlier run with the same inputs."), "{shown}");
            assert!(summary::open_fence(&shown).is_none(), "{shown}");
            shown
        };
        let log = shown(&format!("F6g7H8i9J0 pushed\nwith {token}\nok\n"));
        assert!(!log.contains("F6g7") && log.contains("with [masked]\nok\n"), "{log}");
        assert!(!shown("F6g7H8i9J0").contains("F6g7"));
        let key = shown("abc\nQUJD\n-----END PRIVATE KEY-----\nok\n");
        assert!(!key.contains("QUJD") && key.contains("ok\n"), "{key}");
        let open = shown("a\nb\n-----BEGIN PRIVATE KEY-----\nQUJD\n");
        assert!(!open.contains("QUJD") && open.contains("b\n[masked]\n[masked] The rest is hidden:"), "{open}");
        // One stored since then is shown as it is.
        let masked = answered(&printed(b"ok\n".to_vec(), 0)).expect("an answer");
        assert_eq!(job_verdict(&job(masked.value.clone(), "id [masked]")).summary.lines().next(), Some("id [masked]"));
        assert_eq!(masked.value[MASKED], true);
    }

    #[test]
    fn the_verdict_lists_every_job_and_stays_under_githubs_limit() {
        let run = Run {
            id: 1,
            about: mek_runs::NewRun {
                repository: mek_runs::Repository { id: 1, name: "o/r".to_owned() },
                scope: mek_runs::Scope::Pull(5),
                files: mek_runs::Commit::new(&"9".repeat(40)).expect("a commit"),
                head: None,
                round: 1,
            },
            outcome: Some(Outcome::Failed),
            summary: Some("Why.\n\n".to_owned() + &job_list(std::iter::empty())),
            timing: None,
        };
        let job = |id, outcome, summary: &str| Job {
            id,
            function: "lockRules".to_owned(),
            arguments: json!([{ "second": format!("{id}|x") }]),
            machine: false,
            inputs: None,
            attempt: 1,
            answer: Some(Answer::new(outcome, json!(null), summary).expect("an answer")),
            answer_from: None,
            local_from: None,
            taken_back: false,
        };
        // Characters of 3 and 4 bytes, as cargo's and lychee's logs have: the cap is GitHub's, in bytes.
        let long = "✅ a line of the log 🔍\n".repeat(2_000);
        let mut timed = job(1, Outcome::Passed, "Fine.");
        let timing = json!({ "timing": { "start_ms": 1_000, "report_ms": 10_000, "settle_ms": 1_340 } });
        timed.answer = Some(Answer::new(Outcome::Passed, timing, "Fine.").expect("an answer"));
        let jobs = [timed, job(2, Outcome::Failed, &long), job(3, Outcome::Failed, &long)];
        let verdict = run_verdict_with_jobs(&run, &jobs, None);
        assert_eq!(verdict.conclusion, Conclusion::Failure);
        let summary = &verdict.summary;
        assert!(summary.len() <= summary::MAX, "{} bytes", summary.len());
        assert!(summary.starts_with("Why.\n\n## Jobs\n\n| Job | Result | | Time |\n"), "{summary:.200}");
        assert!(
            summary.contains("| passed | passed | 12.34 s |"),
            "a machine job's time is in the table, which is never cut: {summary:.400}"
        );
        let rows = summary.lines().filter(|line| line.starts_with("| `")).count();
        assert_eq!(rows, 3, "a row for each job");
        assert!(summary.contains("\\|x"), "a `|` in a name doesn't end its cell");
        assert!(summary.find("### `").expect("a failed job's part") < summary.find("<details>").unwrap_or(usize::MAX));
        assert!(summary.ends_with("Every job's answer is in mek's app."), "cut with a note");
        assert_eq!(verdict.title, "2 jobs failed: lockRules");
    }

    /// An advisory job's failure is shown as such, never as red: its own check is neutral, `mek`'s table marks it
    /// `advisory: failed`, the title counts it. `advisory` changes neither the command a machine runs nor the inputs.
    #[test]
    fn an_advisory_job_is_shown_and_never_red() {
        let job = |id, outcome, advisory: bool| Job {
            id,
            function: "test".to_owned(),
            arguments: if advisory { json!([{ "advisory": true }]) } else { json!([]) },
            machine: true,
            inputs: None,
            attempt: 1,
            answer: Some(Answer::new(outcome, json!(null), "").expect("an answer")),
            answer_from: None,
            local_from: None,
            taken_back: false,
        };
        let failed = job_verdict(&job(1, Outcome::Failed, true));
        assert_eq!((failed.conclusion, failed.title.as_str()), (Conclusion::Neutral, "Advisory: failed"));
        let passed = job_verdict(&job(2, Outcome::Passed, true));
        assert_eq!((passed.conclusion, passed.title.as_str()), (Conclusion::Success, "Advisory: passed"));
        assert_eq!(job_verdict(&job(3, Outcome::Failed, false)).conclusion, Conclusion::Failure, "a required one is red");
        let unanswered = |advisory| Job { answer: None, ..job(4, Outcome::Failed, advisory) };
        assert_eq!(job_title(&unanswered(true)), (Conclusion::Neutral, "Advisory: No answer".to_owned()));
        assert_eq!(job_title(&unanswered(false)), (Conclusion::Failure, "No answer".to_owned()));

        let run = |outcome| Run {
            id: 1,
            about: mek_runs::NewRun {
                repository: mek_runs::Repository { id: 1, name: "o/r".to_owned() },
                scope: mek_runs::Scope::Pull(5),
                files: mek_runs::Commit::new(&"9".repeat(40)).expect("a commit"),
                head: None,
                round: 1,
            },
            outcome: Some(outcome),
            summary: Some(job_list(std::iter::empty())),
            timing: None,
        };
        let jobs = [job(1, Outcome::Failed, true), job(2, Outcome::Passed, false)];
        let verdict = run_verdict_with_jobs(&run(Outcome::Passed), &jobs, None);
        assert_eq!(verdict.conclusion, Conclusion::Success);
        assert_eq!(verdict.title, "Passed, 1 advisory job failed");
        assert!(verdict.summary.contains("| advisory: failed | Advisory: failed |"), "{}", verdict.summary);
        assert!(!verdict.summary.contains("### `"), "an advisory failure is folded, not opened as the reason: {}", verdict.summary);
        let both = [job(1, Outcome::Passed, true), job(2, Outcome::Failed, false)];
        assert_eq!(run_verdict_with_jobs(&run(Outcome::Failed), &both, None).title, "Failed: test");
        assert!(job_list(jobs.iter()).contains("test (advisory): failed"));
        let only = BTreeMap::from([(1, job(1, Outcome::Passed, true))]);
        assert!(summary(None, &[], &only).starts_with("Every job the pipeline called for is advisory"), "red, and says why");

        let options = |given: Value| given.as_object().cloned();
        let with = options(json!({ "advisory": true, "partition": "1/2" }));
        let without = options(json!({ "partition": "1/2" }));
        assert_eq!(commands::command("test", with.as_ref()), commands::command("test", without.as_ref()), "the same command");
        assert_eq!(commands::kind("test", with.as_ref()), commands::kind("test", without.as_ref()), "the same slot");
        assert_eq!(without_advisory(&json!([{ "advisory": true, "partition": "1/2" }])), json!([{ "partition": "1/2" }]));
        assert_eq!(without_advisory(&json!([{ "advisory": false }])), json!([]), "the same inputs as no options");
        assert!(validate_call("check", &json!([{ "advisory": true, "locked": true }])).is_ok(), "`locked` takes it");
        let ok = |given: Value| arguments("f", &["advisory"], Some(given));
        assert!(ok(json!([{ "advisory": false }])).is_ok());
        assert_eq!(ok(json!([{ "advisory": 1 }])), Err("f: `advisory` must be true or false".to_owned()));
    }

    /// The owner's rule (2026-12-20): a job that passed with a warning, such as `nagz()` over its size cap, says so on the
    /// `mek` check itself, in its title and its summary's first line, and the check stays green.
    #[test]
    fn a_job_that_passed_with_a_warning_says_so_on_the_mek_check() {
        let run = |outcome| Run {
            id: 1,
            about: mek_runs::NewRun {
                repository: mek_runs::Repository { id: 1, name: "o/r".to_owned() },
                scope: mek_runs::Scope::Pull(5),
                files: mek_runs::Commit::new(&"9".repeat(40)).expect("a commit"),
                head: None,
                round: 1,
            },
            outcome: Some(outcome),
            summary: Some(job_list(std::iter::empty())),
            timing: None,
        };
        let job = |id, value: Value| Job {
            id,
            function: "nagz".to_owned(),
            arguments: json!([{ "n": id }]),
            machine: false,
            inputs: None,
            attempt: 1,
            answer: Some(Answer::new(Outcome::Passed, value, "Fine.").expect("an answer")),
            answer_from: None,
            local_from: None,
            taken_back: false,
        };
        let warning = "nagz didn't check 9.0 MiB of Rust in 1 file (over the size cap)";
        let warned = job(1, json!({"conclusion": "success", "title": format!("Passed with warnings: {warning}"), "warning": warning}));
        let jobs = [warned, job(2, json!({"conclusion": "success", "title": "No findings"}))];
        let passed = run_verdict_with_jobs(&run(Outcome::Passed), &jobs, None);
        assert_eq!(passed.conclusion, Conclusion::Success, "still green");
        assert_eq!(passed.title, format!("Passed with warnings: {warning}"));
        assert!(passed.summary.starts_with(&format!("**Passed with warnings:** {warning}\n\n")), "{}", passed.summary);
        let failed = run_verdict_with_jobs(&run(Outcome::Failed), &jobs, None);
        assert_eq!(failed.title, "Failed", "a failed run says that first");
        let clean = run_verdict_with_jobs(&run(Outcome::Passed), &jobs[1..], None);
        assert_eq!(clean.title, "Passed");
    }

    #[test]
    fn a_jobs_check_says_where_its_result_came_from() {
        let at = |outcome, source| with_source("Fine.", outcome, source);
        assert_eq!(at(Outcome::Passed, Source::Mek), "Fine.\n\nResult: run by mek.");
        assert!(at(Outcome::Passed, Source::Reused).ends_with("Result: reused from an earlier run with the same inputs."));
        assert!(at(Outcome::Failed, Source::Local).ends_with("Result: reported from a local run on the owner's machine."));
        assert_eq!(with_source("", Outcome::Passed, Source::Mek), "Result: run by mek.");
        assert_eq!(at(Outcome::Skipped, Source::Mek), "Fine.", "a skipped job was not run");
    }

    #[test]
    fn a_call_takes_only_its_options() {
        let ok = |given: Value| arguments("f", &["when"], Some(given));
        assert!(ok(json!([])).is_ok() && ok(json!([{ "when": true }])).is_ok());
        assert_eq!(ok(json!([{ "version": "1" }])), Err("f: there is no option `version`".to_owned()));
        assert_eq!(ok(json!([{ "when": "yes" }])), Err("f: `when` must be true or false".to_owned()));
        assert!(ok(json!([1])).is_err() && ok(json!([{}, {}])).is_err() && arguments("f", &[], None).is_err());
    }

    #[test]
    fn a_long_arguments_name_is_a_digest_not_the_whole_config() {
        let job = |arguments: Value| Job {
            id: 1,
            function: "plan".to_owned(),
            arguments,
            machine: false,
            inputs: None,
            attempt: 1,
            answer: None,
            answer_from: None,
            local_from: None,
            taken_back: false,
        };
        let small = job(json!([{"check": {"rust": {"paths": ["crates/**"]}}}]));
        assert_eq!(check_name(&small), "mek / plan [{\"check\":{\"rust\":{\"paths\":[\"crates/**\"]}}}]");
        let config = |paths: &[&str]| json!([{"check": {"rust": {"paths": paths}}, "nothing": ["docs/**"], "full": ["ci/**"]}]);
        let long = job(config(&["x".repeat(300).as_str()]));
        let other = job(config(&["y".repeat(300).as_str()]));
        assert!(check_name(&long).chars().count() <= 255, "{}", check_name(&long));
        assert!(check_name(&long).starts_with("mek / plan "), "{}", check_name(&long));
        assert_ne!(check_name(&long), check_name(&other));
    }

    #[test]
    fn a_call_with_an_archive_that_isnt_true_or_false_is_refused() {
        let call = |archive: Value| validate_call("test", &json!([{"partition": "1/2", "archive": archive}]));
        assert!(call(json!(true)).is_ok() && call(json!(false)).is_ok());
        let refused = call(json!("yes")).expect_err("a string");
        assert!(refused.contains("archive"), "{refused}");
    }

    #[test]
    fn lockrules_options_are_refused_when_they_arent_understood() {
        let no_options = lock_options("lockRules", &json!([])).expect("no options");
        assert_eq!(no_options.0.warn.len(), 2, "today's warnings by default");
        assert_eq!(no_options.1, [] as [String; 0]);
        let (options, second, _) =
            lock_options("lockRules", &json!([{"warn": [], "allowDuplicate": ["a"], "second": "desktop/Cargo.lock"}])).expect("understood");
        assert!(options.warn.is_empty() && options.allow_duplicate == ["a"] && second == ["desktop/Cargo.lock"]);
        let (_, several, _) =
            lock_options("lockRules", &json!([{"second": ["desktop/Cargo.lock", "tear/Cargo.lock", "website/Cargo.lock"]}]))
                .expect("a list");
        assert_eq!(several, ["desktop/Cargo.lock", "tear/Cargo.lock", "website/Cargo.lock"], "in the order given");
        let (_, _, stale) = lock_options("lockRules", &json!([{"stale": "desktop/Cargo.lock"}])).expect("stale");
        assert_eq!(stale, ["desktop/Cargo.lock"]);
        let refused = lock_options("lockRules", &json!([{"stale": "Cargo.lock"}])).expect_err("the root");
        assert!(refused.contains("`stale`"), "{refused}");
        for bad in [
            json!([{"warn": ["bogus"]}]),
            json!([{"warn": [1]}]),
            json!([{"allowDuplicate": "a"}]),
            json!([{"second": 1}]),
            json!([{"second": "Cargo.lock"}]),
            json!([{"second": "../Cargo.lock"}]),
            json!([{"second": "desktop/other.lock"}]),
            json!([{"second": []}]),
            json!([{"second": ["a/Cargo.lock", "a/Cargo.lock"]}]),
            json!([{"second": ["a/Cargo.lock", 1]}]),
            json!([{"second": ["Cargo.lock"]}]),
            json!([{"second": (0..=MAX_SECOND).map(|n| format!("c{n}/Cargo.lock")).collect::<Vec<_>>()}]),
        ] {
            assert!(lock_options("lockRules", &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reach_keeps_the_paths_nothing_doesnt_cover() {
        let changed = ["docs/a.md".to_owned(), "crates/x/src/lib.rs".to_owned(), "README.md".to_owned()];
        let kept = reaching_paths(&json!([{"nothing": ["docs/**", "*.md"], "check": {"r": {"always": true}}}]), &changed).expect("kept");
        assert_eq!(kept, ["crates/x/src/lib.rs"]);
        let all = reaching_paths(&json!([{"check": {"r": {"always": true}}}]), &changed).expect("all");
        assert_eq!(all, changed, "no `nothing`: every path can reach a crate");
    }

    #[test]
    fn platforms_depend_on_every_source_and_manifest() {
        for path in ["Cargo.toml", "crates/a/Cargo.toml", "src/lib.rs", "native/a.c", "a/b.h", "x.mm", "y.swift"] {
            assert!(platform_input(path), "{path}");
        }
        for path in ["README.md", "Cargo.lock", "rs", "src/rs.txt", "Cargo.toml.bak"] {
            assert!(!platform_input(path), "{path}");
        }
    }

    #[test]
    fn platforms_that_cant_tell_are_every_crate() {
        let all = ["a".to_owned(), "b".to_owned()];
        let (value, line) = platforms_value(&one_unit::platforms::Platforms::Everything("why".to_owned()), &BTreeMap::new(), &all);
        assert_eq!(value["macos"]["everything"], json!(true));
        assert_eq!(value["macos"]["crates"], json!(["a", "b"]));
        assert_eq!(value["macos"]["tests"], json!({}), "no narrower tests: each crate whole");
        assert_eq!(line, "platforms: every crate (why)");
    }

    #[test]
    fn platforms_name_the_tests_of_the_workspaces_crates_only() {
        let all = ["a".to_owned(), "b".to_owned()];
        let found = ["a", "b", "out"].iter().map(|n| ((*n).to_owned(), vec!["why".to_owned()])).collect();
        let tests: BTreeMap<String, String> = ["a", "out"].iter().map(|n| ((*n).to_owned(), format!("package(={n})"))).collect();
        let (value, _) = platforms_value(&one_unit::platforms::Platforms::Crates(found), &tests, &all);
        assert_eq!(value["macos"]["crates"], json!(["a", "b"]));
        assert_eq!(value["macos"]["why"], json!({"a": "why", "b": "why"}));
        assert_eq!(value["macos"]["tests"], json!({"a": "package(=a)"}), "a crate the workspace excludes has no filter");
    }

    #[test]
    fn reach_reads_the_manifests_of_this_workspace_only() {
        let entry = |path: &str| TreeEntry { path: path.to_owned(), kind: Kind::File, sha: "s".to_owned() };
        let entries = [
            entry("Cargo.toml"),
            entry("crates/a/Cargo.toml"),
            entry("desktop/Cargo.lock"),
            entry("desktop/Cargo.toml"),
            entry("desktop/sub/Cargo.toml"),
            entry("desktopx/Cargo.toml"),
            entry("crates/a/Cargo.toml.orig"),
        ];
        let paths: Vec<&str> = workspace_manifests(&entries).iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["Cargo.toml", "crates/a/Cargo.toml", "desktopx/Cargo.toml"]);
        assert_eq!(package_name("[package]\nname = \"a\"\n").as_deref(), Some("a"));
        assert_eq!(package_name("[workspace]\nmembers = []\n"), None, "a virtual manifest names no package");
        assert_eq!(package_name("not toml ["), None);
    }

    #[test]
    fn a_plan_with_reach_takes_a_boolean_and_no_check_called_reach() {
        assert!(plan_config(&json!([{"check": {"r": {"always": true}}, "reach": true}])).is_ok());
        assert!(plan_config(&json!([{"check": {"r": {"always": true}}, "reach": "yes"}])).is_err());
        assert!(plan_config(&json!([{"check": {"reach": {"always": true}}, "reach": true}])).is_err());
        assert!(plan_config(&json!([{"check": {"reach": {"always": true}}}])).is_ok(), "without `reach` the name is free");
    }

    #[test]
    fn a_plan_config_is_refused_when_it_doesnt_parse() {
        let config = |given: Value| plan_config(&given);
        assert!(config(json!([{"check": {"rust": {"paths": ["crates/**"]}}}])).is_ok());
        for (bad, why) in [
            (json!([{"bogus": 1, "check": {"rust": {"always": true}}}]), "no option"),
            (json!([{"check": {"rust": {"path": ["x"]}}}]), "no option"),
            (json!([{"check": {"rust": {"crates": ["mek-core"]}}}]), "needs a checkout"),
            (json!([{"check": {"rust": {"paths": "crates/**"}}}]), "must be a list of strings"),
            (json!([{"strict": "yes", "check": {"rust": {"always": true}}}]), "`strict` must be true or false"),
            (json!([{"check": {}}]), "names no checks"),
            (json!([{"check": {"why": {"always": true}}}]), "can't be called `why`"),
        ] {
            let error = config(bad.clone()).expect_err("refused");
            assert!(error.contains(why), "{error} ({bad})");
        }
    }
}
