//! An issue for a red main (#41), with the evidence, for an outside agent to fix forward.
//!
//! When the bisect (`bisect.rs`) names the merge that broke main, or a red run has no green run before
//! it to bisect from, mek opens one issue: the red run and its failed job with links, the merge named and its
//! pull request, the bisect's steps and results, whether the answer rests on flaky results or on the red run
//! alone, and an excerpt of the failed job's log. Where several failed jobs have that name, as the halves of a
//! job split in two do, each is linked and quoted, [`MAX_JOBS`] at most, in equal shares of the log's room;
//! jobs with the same failing lines are quoted once. **One issue while main stays red:** each later red run after
//! the same green one is a comment there, also when another merge broke another job, and the same run reported
//! twice adds nothing. That holds when the issue was closed meanwhile: the merge of a fix closes it while runs of
//! earlier merges still end red. Once main passed after a red run, nothing is reported for it.
//!
//! **mek reads only its own issues, never a stranger's text.** It labels each issue it opens [`LABEL`] and
//! asks GitHub for the newest issues with that label that its bot opened: setting a label takes triage, and
//! GitHub names who opened an issue, so nothing a stranger wrote is downloaded, however large or many.
//! Each issue listed is checked again: opened by the App's bot, and by no other App. The issue is found by a
//! marker, never by its title: the body's first line names the green run's commit and the cause in an HTML
//! comment, which GitHub doesn't show, and its second line the runs reported, newest last. mek writes that
//! line anew before each comment, so it never reads the comments, where anyone may write.
//!
//! **What strangers wrote stays text.** A job's name and its log are chosen by whoever opened a pull
//! request: each line is written with its control characters and those that hide or reorder text as
//! escapes (`lock::plain`), `@` as the fullwidth `＠`, so no name in it pings anyone, and `#` before a
//! digit as `＃` and `GH-` as `GH‐`, so it links to no issue. The log is masked first (`scrub.rs`), then
//! put in a code block no line can end, the name in a code span. A body stays within GitHub's 65,536
//! characters.
//!
//! The report asks for a token of its own ([`PERMISSIONS`]), so the App's other tokens don't change: where an
//! installation hasn't accepted Issues write, GitHub refuses it, mek's log says so and everything else goes on.

use crate::api::{Error, FailedJob, Github, Sha};
use crate::bisect::AGGREGATE_JOB;
use crate::job_log;
use crate::lock::{longest_run, plain};
use crate::scrub::{UNJUDGED, scrub};
use crate::settings::Repository;
use mek_runs::bisect::Tested;
use mek_runs::{Commit, MainRuns};
use std::sync::atomic::{AtomicBool, Ordering};

/// How a line starts where GitHub says a step failed.
const STEP_FAILED: &str = "##[error]";

/// What the report's token may do: read the run and its jobs, find the merge's pull request, and open
/// and comment on issues.
pub(crate) const PERMISSIONS: &[(&str, &str)] = &[("actions", "read"), ("issues", "write"), ("pull_requests", "read")];

/// The longest body of an issue or a comment GitHub takes, in characters; mek counts bytes, never fewer.
pub(crate) const MAX_BODY: usize = 65_536;

/// The most of the log an issue or a comment quotes, in bytes.
const MAX_LOG: usize = 16 * 1024;

/// The most failed jobs of one name linked and quoted.
const MAX_JOBS: usize = 4;

/// The most results of the bisect listed.
const MAX_ROWS: usize = 50;

/// The longest job's name shown, in characters.
const MAX_NAME: usize = 100;

/// The label on every issue mek opens for a red main: GitHub lists mek's issues by it.
pub(crate) const LABEL: &str = "mek: red main";

/// The runs the body's second line keeps, the newest.
const MAX_RUNS: usize = 100;

/// The room an issue's body keeps for that line: its 27 bytes of marker and [`MAX_RUNS`] runs of at most 20
/// digits and a comma.
const RUNS_ROOM: usize = 2_200;

/// How the body's second line starts.
const RUNS: &str = "<!-- mek red-main runs=";

/// A run's number no run of GitHub's has reached: every recorded run is before it.
const NEWEST: u64 = i64::MAX as u64;

/// What made main red, as the bisect answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    /// The merge that broke the job: `Step::Found` of `mek_runs::bisect`.
    Merge { merge: Commit, flaky: bool, red_run_only: bool },
    /// No run before the red one passed: no merge is known to be good, so none is named.
    NoGreenBefore,
    /// The bisect of an earlier red run is about the same job: this run has none of its own.
    Earlier,
}

/// A merge the bisect tested, and the run that tested it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub(crate) at: Commit,
    pub(crate) result: Tested,
    pub(crate) run: u64,
    pub(crate) page: Option<String>,
}

/// A red run of main to report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RedMain {
    pub(crate) run: u64,
    /// The newest commit before the run that passed, and so which issue the run belongs to.
    pub(crate) base: Option<Commit>,
    /// The job the bisect is about; `None` for the first one that failed.
    pub(crate) job: Option<String>,
    pub(crate) cause: Cause,
    /// How the job went at each merge the bisect tested, in the order it tested them.
    pub(crate) tested: Vec<Step>,
}

/// What the report did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reported {
    /// It opened this issue.
    Opened(u64),
    /// Main was red already and has an issue: it commented there.
    Commented(u64),
    /// This run is in that issue already.
    Already(u64),
    /// The job didn't fail in the run's latest attempt, or none did but `ci`: there is nothing to report.
    NoFailedJob,
    /// A later run of main passed.
    GreenAgain,
    /// The bisect of an earlier red run has no answer yet, or none: it opens the issue if it names a merge.
    NoIssueYet,
}

/// Opens the issue for `red`, or comments on the one main has since it was last green. Two at once could both open
/// one: the caller lets one in at a time.
///
/// `unsaid` starts false and is the same for each try of one report. The run is written into the issue's body before
/// the comment, so a try after a failed edit has no comment to repeat; while `unsaid`, a run the body has already
/// still gets its comment, as the answer to the edit may have been lost. A comment that failed isn't sent again unless
/// GitHub refused it for its rate limit: it may be there.
pub(crate) async fn report(
    github: &Github,
    main_runs: &dyn MainRuns,
    installation: u64,
    repository: &Repository,
    red: &RedMain,
    unsaid: &AtomicBool,
) -> Result<Reported, Error> {
    let api = github.installation_with(installation, repository, PERMISSIONS).await?;
    let id = api.repository().await?.id;
    let green = async |before| main_runs.last_green(id, before).await.map_err(Error::Runs);
    if green(red.run).await? != green(NEWEST).await? {
        return Ok(Reported::GreenAgain);
    }
    let jobs = api.failed_job_list(red.run).await?;
    let first = || jobs.iter().find(|job| job.name != AGGREGATE_JOB).map(|job| job.name.clone());
    let Some(bisected) = red.job.clone().or_else(first) else { return Ok(Reported::NoFailedJob) };
    let jobs: Vec<FailedJob> = jobs.into_iter().filter(|job| job.name == bisected).take(MAX_JOBS).collect();
    if jobs.is_empty() {
        return Ok(Reported::NoFailedJob);
    }
    let login = github.bot_login().await?;
    let issues = api.own_issues(LABEL, &login).await?;
    let since = since(red.base.as_ref());
    let issue = issues.iter().find(|issue| issue.body.starts_with(&since));
    let mut runs = match issue {
        Some(issue) => runs_in(&issue.body),
        None if red.cause == Cause::Earlier => return Ok(Reported::NoIssueYet),
        None => Vec::new(),
    };
    if let Some(issue) = issue.filter(|_| runs.contains(&red.run) && !unsaid.load(Ordering::Relaxed)) {
        return Ok(Reported::Already(issue.number));
    }
    let marker = format!("{since}{} -->", cause_marker(&red.cause));
    let same = issue.is_some_and(|issue| issue.body.lines().next() == Some(marker.as_str()));
    let run_url = api.run_url(red.run).await?;
    let pull = match &red.cause {
        Cause::Merge { merge, .. } if !same => api.merged_pulls(&Sha::of(merge)).await?.into_iter().next(),
        _ => None,
    };
    let mut logs = Vec::with_capacity(jobs.len());
    for job in &jobs {
        logs.push(job_log::read(github, &api, job.id).await.unwrap_or_default());
    }
    let failed = failed(red.run, &bisected, &jobs, run_url.as_deref());
    if let Some(issue) = issue {
        let why = match &red.cause {
            Cause::Earlier => "Main is red again, in a job that mek bisects or bisected for an earlier run.",
            _ if same => "Main is red again with the same cause.",
            _ => "Main is still red, and the bisect of this run has another answer.",
        };
        let found = if same { String::new() } else { found(red, pull) };
        if !runs.contains(&red.run) {
            runs.push(red.run);
            if let Some(body) = with_runs(&issue.body, &runs) {
                unsaid.store(true, Ordering::Relaxed);
                api.edit_issue_body(issue.number, &body).await?;
            }
        }
        let said = api.comment(issue.number, &with_log(&format!("{why} {failed}\n{found}"), &logs, "", MAX_BODY)).await;
        unsaid.store(matches!(said, Err(Error::RateLimited { .. })), Ordering::Relaxed);
        said?;
        return Ok(Reported::Commented(issue.number));
    }
    api.ensure_label(LABEL, "b60205", "mek opened this issue: main is red").await?;
    let head = format!("{marker}\n{}\n## Main is red\n\n{failed}\n{}", runs_line(&[red.run]), found(red, pull));
    let tail = "\nmek opened this issue. Each later red run is added here as a comment until main passes.\n";
    // Room for the runs a later comment adds to the second line.
    let body = with_log(&head, &logs, tail, MAX_BODY.saturating_sub(RUNS_ROOM));
    let number = api.open_issue(&title(&red.cause, &bisected), &body, &[LABEL]).await?;
    Ok(Reported::Opened(number))
}

/// How the body's first line starts: the commit at which main was last green.
fn since(base: Option<&Commit>) -> String {
    format!("<!-- mek red-main since={} ", base.map_or("none", Commit::as_str))
}

/// The rest of that line: the cause.
fn cause_marker(cause: &Cause) -> String {
    match cause {
        Cause::Merge { merge, .. } => format!("cause=merge:{}", merge.as_str()),
        Cause::NoGreenBefore | Cause::Earlier => "cause=unknown".to_owned(),
    }
}

/// The body's second line: the runs reported, the newest [`MAX_RUNS`], oldest first.
fn runs_line(runs: &[u64]) -> String {
    let newest = runs.get(runs.len().saturating_sub(MAX_RUNS)..).unwrap_or_default();
    let listed: Vec<String> = newest.iter().map(u64::to_string).collect();
    format!("{RUNS}{} -->", listed.join(","))
}

/// The runs the body's second line names.
fn runs_in(body: &str) -> Vec<u64> {
    let line = body.lines().nth(1).and_then(|line| line.strip_prefix(RUNS)).and_then(|line| line.strip_suffix(" -->"));
    line.map_or_else(Vec::new, |runs| runs.split(',').filter_map(|run| run.parse().ok()).collect())
}

/// `body` with `runs` as its second line, within [`MAX_BODY`], dropping the oldest runs if it must; `None`
/// if even the newest alone doesn't fit, or `body` has no line after its first.
fn with_runs(body: &str, runs: &[u64]) -> Option<String> {
    let (first, rest) = body.split_once('\n')?;
    let rest = match rest.split_once('\n') {
        Some((second, after)) if second.starts_with(RUNS) => after,
        None if rest.starts_with(RUNS) => "",
        _ => rest,
    };
    (0..runs.len()).find_map(|drop| {
        let out = format!("{first}\n{}\n{rest}", runs_line(runs.get(drop..)?));
        (out.len() <= MAX_BODY).then_some(out)
    })
}

fn title(cause: &Cause, job: &str) -> String {
    let job = name(job);
    match cause {
        Cause::Merge { merge, .. } => format!("Main is red: {job} broke at {}", short(merge)),
        Cause::NoGreenBefore => format!("Main is red: {job}, with no green run before"),
        // It opens no issue.
        Cause::Earlier => format!("Main is red: {job}"),
    }
}

/// What the bisect found: the cause, and each merge it tested.
fn found(red: &RedMain, pull: Option<(u64, Option<String>)>) -> String {
    let mut text = match &red.cause {
        Cause::Earlier => return String::new(),
        Cause::Merge { merge, flaky, red_run_only } => {
            let pull = match pull {
                Some((number, url)) => {
                    let checks = url
                        .as_deref()
                        .map_or_else(String::new, |url| format!(" ({})", linked("its own checks", Some(&format!("{url}/checks")))));
                    format!(", from {}{checks}", linked(&format!("#{number}"), url.as_deref()))
                }
                None => ", from no pull request GitHub lists".to_owned(),
            };
            let mut text = format!("\n### Cause\n\nThe bisect names the merge `{}`{pull}.\n", merge.as_str());
            if *flaky {
                text.push_str("\nEvery result that names it was flaky: the job failed, then passed on a retry. Doubt it.\n");
            }
            if *red_run_only {
                text.push_str("\nOnly the red run's own failure names it: it is the run's head, and no test ran there.\n");
            }
            text
        }
        Cause::NoGreenBefore => {
            "\n### Cause\n\nNo merge is named: no run of main before this one passed, so the bisect has no green run to start from.\n"
                .to_owned()
        }
    };
    if !red.tested.is_empty() {
        text.push_str("\n### Bisect\n\n| Merge | The job | Run |\n| --- | --- | --- |\n");
        for step in red.tested.iter().take(MAX_ROWS) {
            let run = linked(&step.run.to_string(), step.page.as_deref());
            text.push_str(&format!("| `{}` | {} | {run} |\n", step.at.as_str(), result_text(step.result)));
        }
        if let Some(more) = red.tested.len().checked_sub(MAX_ROWS).filter(|more| *more > 0) {
            text.push_str(&format!("\nAnd {more} more.\n"));
        }
    }
    text
}

/// "Run N on main failed in job X", with links: to each of `jobs`, all named `job`.
fn failed(run: u64, job: &str, jobs: &[FailedJob], run_url: Option<&str>) -> String {
    let run = linked(&run.to_string(), run_url);
    let job = code(&name(job));
    if let [only] = jobs {
        let page = only.url.as_deref().and_then(url).map_or_else(String::new, |url| format!(" ([its page]({url}))"));
        return format!("Run {run} on main failed in the job {job}{page}.");
    }
    let pages: Vec<String> = (1..).zip(jobs).map(|(n, one): (usize, _)| linked(&format!("job {n}"), one.url.as_deref())).collect();
    format!("Run {run} on main failed in {} jobs named {job}: {}.", jobs.len(), pages.join(", "))
}

/// What one or more jobs, numbered from 1, are quoted with.
struct Quote {
    jobs: Vec<usize>,
    /// The first one's log with its secrets masked; `Err` when it couldn't be judged.
    log: Result<String, ()>,
    failing: Option<Vec<String>>,
}

/// One quote for each log of `logs`, or for all of those with the same failing lines.
fn quotes(logs: &[String]) -> Vec<Quote> {
    let mut quotes: Vec<Quote> = Vec::new();
    for (n, log) in (1..).zip(logs) {
        let log = scrub(log).map_err(|error| tracing::warn!(%error, "the log of a red main isn't shown"));
        let failing = log.as_deref().ok().and_then(failing_lines);
        match quotes.iter_mut().find(|quote| failing.is_some() && quote.failing == failing) {
            Some(quote) => quote.jobs.push(n),
            None => quotes.push(Quote { jobs: vec![n], log, failing }),
        }
    }
    quotes
}

/// The lines of `log` that tell what failed, sorted, each once; `None` when none of them names an error in the
/// code or a test, as two jobs may then fail alike for different reasons.
fn failing_lines(log: &str) -> Option<Vec<String>> {
    let mut lines = Vec::new();
    let (mut named, mut after_error) = (false, false);
    for line in log.lines() {
        let line = uncolored(line);
        let line = line.trim();
        let points = after_error && line.starts_with("-->");
        let names = points || line.starts_with("error[") || line.starts_with("FAIL [") || line.contains("panicked at");
        // Which crate cargo gave up on first differs from one run to the next.
        if names || (line.starts_with("error:") && !line.starts_with("error: could not compile")) {
            named |= names;
            lines.push(line.to_owned());
        }
        after_error = line.starts_with("error");
    }
    lines.sort_unstable();
    lines.dedup();
    named.then_some(lines)
}

/// `line` without the terminal's colors.
fn uncolored(line: &str) -> String {
    let mut parts = line.split('\u{1b}');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        out.push_str(part.strip_prefix('[').and_then(|part| part.split_once('m')).map_or(part, |(_, rest)| rest));
    }
    out
}

/// The section quoting `quote`, its excerpt at most `room` bytes; `several` when the run has more than one job.
fn section(quote: &Quote, several: bool, room: usize) -> String {
    let numbers: Vec<String> = quote.jobs.iter().map(usize::to_string).collect();
    let (title, same) = match numbers.split_last() {
        _ if !several => ("Log".to_owned(), String::new()),
        Some((last, rest)) if !rest.is_empty() => (
            format!("Log of jobs {} and {last}", rest.join(", ")),
            format!("They have the same failing lines: this is job {}'s.\n\n", rest.first().unwrap_or(last)),
        ),
        _ => (format!("Log of job {}", numbers.concat()), String::new()),
    };
    let Ok(log) = &quote.log else { return format!("\n### {title}\n\n{UNJUDGED}\n") };
    let (text, cut) = excerpt(log, room);
    let fence = "`".repeat(longest_run(&text, '`').max(2).saturating_add(1));
    let how =
        if cut { "An excerpt of the failed job's log, around its first error, or its end without one" } else { "The failed job's log" };
    if !text.is_empty() {
        format!("\n### {title}\n\n{same}{how}:\n\n{fence}\n{text}{fence}\n")
    } else if several && log.is_empty() {
        format!("\n### {title}\n\nmek couldn't read it.\n")
    } else {
        String::new()
    }
}

/// `head`, the logs' excerpts, then `tail`: within `max` bytes. Each quote has an equal share of the room, and is
/// left out when it can't fit in it.
fn with_log(head: &str, logs: &[String], tail: &str, max: usize) -> String {
    let room = max.checked_sub(head.len()).and_then(|room| room.checked_sub(tail.len())).unwrap_or(0);
    let quotes = quotes(logs);
    let share = |of: usize| of.checked_div(quotes.len()).unwrap_or(0);
    let excerpt_room = share(room.saturating_sub(4096).min(MAX_LOG));
    let section: String =
        quotes.iter().map(|quote| section(quote, logs.len() > 1, excerpt_room)).filter(|section| section.len() <= share(room)).collect();
    let fits = |section: &str| head.len().checked_add(section.len()).and_then(|n| n.checked_add(tail.len())).is_some_and(|n| n <= max);
    if fits(&section) {
        format!("{head}{section}{tail}")
    } else if fits("") {
        format!("{head}{tail}")
    } else {
        // mek's own lines are far shorter than this: still never over.
        let mut out = head.to_owned();
        let mut to = max.saturating_sub(1);
        while !out.is_char_boundary(to) {
            to = to.saturating_sub(1);
        }
        out.truncate(to);
        out
    }
}

/// Lines of the log, whose secrets are masked already (`scrub.rs`), each made plain, at most `room` bytes; and whether
/// lines were left out. GitHub marks where a step failed with [`STEP_FAILED`]: what the step printed up to there, then
/// what follows. Without that mark, from the first line that tells of an error, or else the last lines.
fn excerpt(log: &str, room: usize) -> (String, bool) {
    let lines: Vec<&str> = log.lines().collect();
    let tells = |line: &&str| {
        let line = line.to_ascii_lowercase();
        line.contains("error") || line.contains("panicked") || line.contains("failed")
    };
    let marked = lines.iter().position(|line| line.starts_with(STEP_FAILED));
    let (from, before) = match marked.or_else(|| lines.iter().position(tells)) {
        // A quarter stays for the lines after it: a tool whose errors GitHub marks says more there.
        Some(at) if marked.is_some() => (at, room.saturating_sub(room / 4)),
        Some(at) => (at, 0),
        None => (lines.len(), room),
    };
    let (earlier, later) = lines.split_at_checked(from).unwrap_or((&lines, &[]));
    let mut taken = fitting(earlier.iter().rev(), before);
    taken.reverse();
    let used = taken.iter().fold(0usize, |used, line| used.saturating_add(line.len()).saturating_add(1));
    taken.extend(fitting(later.iter(), room.saturating_sub(used)));
    let cut = taken.len() < lines.len();
    (taken.iter().map(|line| format!("{line}\n")).collect(), cut)
}

/// The first of `lines` that fit in `room` bytes, each made plain and with its line's end.
fn fitting<'a>(lines: impl Iterator<Item = &'a &'a str>, room: usize) -> Vec<String> {
    let mut left = room;
    lines
        .map_while(|line| {
            let line = neutral(line);
            left = left.checked_sub(line.len())?.checked_sub(1)?;
            Some(line)
        })
        .collect()
}

/// A stranger's line, plain, and pinging no one.
fn neutral(line: &str) -> String {
    plain(line).replace('@', "＠")
}

/// A job's name as shown: plain, pinging no one, linking to no issue, at most [`MAX_NAME`] characters.
pub(crate) fn name(raw: &str) -> String {
    let plain = no_references(&neutral(raw));
    let mut chars = plain.chars();
    let mut out: String = chars.by_ref().take(MAX_NAME).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// `text` with no reference GitHub links to an issue or a pull request, here or in another repository, and
/// so cross-references from it: `#` before a digit (`#1`, `owner/repo#1`) becomes `＃`, and the `-` of
/// `GH-` before a digit `‐`.
fn no_references(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let at = |i: Option<usize>| i.and_then(|i| chars.get(i)).copied();
    let mut out = String::with_capacity(text.len());
    for (i, c) in chars.iter().enumerate() {
        let digit_next = at(i.checked_add(1)).is_some_and(|c| c.is_ascii_digit());
        let after_gh = at(i.checked_sub(2)).is_some_and(|c| c.eq_ignore_ascii_case(&'g'))
            && at(i.checked_sub(1)).is_some_and(|c| c.eq_ignore_ascii_case(&'h'));
        match c {
            '#' if digit_next => out.push('＃'),
            '-' if digit_next && after_gh => out.push('‐'),
            c => out.push(*c),
        }
    }
    out
}

/// `text` as a code span no backtick in it can end.
pub(crate) fn code(text: &str) -> String {
    let fence = "`".repeat(longest_run(text, '`').saturating_add(1));
    format!("{fence} {text} {fence}")
}

/// `text`, linked to `url` when GitHub gave one that can't break out of the link.
pub(crate) fn linked(text: &str, to: Option<&str>) -> String {
    match to.and_then(url) {
        Some(to) => format!("[{text}]({to})"),
        None => text.to_owned(),
    }
}

fn url(text: &str) -> Option<&str> {
    let safe = text.len() <= 2048 && text.bytes().all(|b| b.is_ascii_graphic() && !b"()<>[]\"'`\\".contains(&b));
    (safe && text.starts_with("https://")).then_some(text)
}

fn short(merge: &Commit) -> &str {
    merge.as_str().get(..12).unwrap_or(merge.as_str())
}

pub(crate) fn result_text(result: Tested) -> &'static str {
    match result {
        Tested::Passed => "passed",
        Tested::Failed => "failed",
        Tested::Flaky => "failed, then passed on a retry",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeGithub, INSTALLATION, REPOSITORY, repository, sha};
    use crate::{Worker, start};
    use mek_core::clock::{Fake, SharedClock};
    use mek_core::retry::Instant;
    use serde_json::{Value, json};
    use std::sync::Arc;

    fn commit(n: u8) -> Commit {
        Commit::new(&sha(n)).expect("a commit")
    }

    fn app() -> (Arc<FakeGithub>, Worker<Instant>) {
        let pem = mek_testkit::rsa_key();
        let clock: SharedClock = Arc::new(Fake::default());
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (_, worker) = start(settings, github.clone(), clock, Instant::default());
        (github, worker)
    }

    /// Run `run` failed in `rust`, after the aggregate `ci`.
    fn red_run(github: &FakeGithub, run: u64, job: &str) {
        github.jobs(run, &[("ci", "failure"), ("policy", "success"), (job, "failure")]);
    }

    fn found(merge: u8, flaky: bool, red_run_only: bool) -> Cause {
        Cause::Merge { merge: commit(merge), flaky, red_run_only }
    }

    fn tested(at: u8, result: Tested, run: u64) -> Step {
        Step { at: commit(at), result, run, page: Some(format!("https://github.com/{REPOSITORY}/actions/runs/{run}")) }
    }

    /// Run `run`, red since `sha(1)`, whose failed job has this log.
    fn red(run: u64, cause: Cause, log: &str) -> (RedMain, String) {
        let base = (cause != Cause::NoGreenBefore).then(|| commit(1));
        let tested = vec![tested(3, Tested::Failed, 61), tested(2, Tested::Passed, 62)];
        (RedMain { run, base, job: None, cause, tested }, log.to_owned())
    }

    async fn report(github: &FakeGithub, worker: &Worker<Instant>, (red, log): &(RedMain, String)) -> Reported {
        github.failed_logs(red.run, log);
        worker.report_red_main(INSTALLATION, &repository(), red, &AtomicBool::new(false)).await.expect("a report")
    }

    fn body_of(issue: &Value) -> &str {
        issue["body"].as_str().expect("a body")
    }

    const LOG: &str = "   Compiling mek v0.1.0\nerror[E0308]: mismatched types\n  --> src/lib.rs:1:1\ntest result: FAILED\n";

    #[tokio::test]
    async fn the_first_red_run_of_a_cause_opens_one_issue_with_the_evidence() {
        let (github, worker) = app();
        red_run(&github, 7, "rust");
        github.merged_as(&sha(3), 12);
        assert_eq!(report(&github, &worker, &red(7, found(3, false, false), LOG)).await, Reported::Opened(1000));
        let issues = github.issues();
        assert_eq!(issues.len(), 1);
        let body = body_of(&issues[0]);
        assert!(issues[0]["title"].as_str().is_some_and(|t| t.contains("rust") && t.contains(&sha(3)[..12])), "{issues:?}");
        for part in [
            format!("<!-- mek red-main since={} cause=merge:{} -->\n<!-- mek red-main runs=7 -->\n", sha(1), sha(3)),
            format!("Run [7](https://github.com/{REPOSITORY}/actions/runs/7) on main failed in the job ` rust `"),
            format!("([its page](https://github.com/{REPOSITORY}/actions/runs/7/job/2))"),
            format!(
                "The bisect names the merge `{}`, from [#12](https://github.com/{REPOSITORY}/pull/12) ([its own checks](https://github.com/{REPOSITORY}/pull/12/checks)).",
                sha(3)
            ),
            format!("| `{}` | failed | [61](https://github.com/{REPOSITORY}/actions/runs/61) |\n", sha(3)),
            format!("| `{}` | passed | [62](https://github.com/{REPOSITORY}/actions/runs/62) |\n", sha(2)),
            "```\nerror[E0308]: mismatched types\n  --> src/lib.rs:1:1\ntest result: FAILED\n```".to_owned(),
        ] {
            assert!(body.contains(&part), "{part}\nnot in\n{body}");
        }
        assert!(body.starts_with("<!-- mek red-main since="), "the marker is first");
        assert!(!body.contains("Compiling"), "the excerpt starts at the first error");
        assert!(!body.contains("flaky") && !body.contains("Only the red run"), "{body}");
        assert_eq!(issues[0]["labels"], json!([LABEL]), "labeled, the label made first");
        assert_eq!(github.labels(), vec![LABEL.to_owned()]);
    }

    #[tokio::test]
    async fn flaky_and_red_run_only_answers_say_so() {
        let (github, worker) = app();
        red_run(&github, 7, "rust");
        report(&github, &worker, &red(7, found(3, true, true), LOG)).await;
        let body = body_of(&github.issues()[0]).to_owned();
        assert!(body.contains("was flaky") && body.contains("Only the red run's own failure names it"), "{body}");
        assert!(body.contains("from no pull request GitHub lists"), "{body}");
    }

    #[tokio::test]
    async fn a_second_red_run_with_the_same_cause_comments_and_does_not_open() {
        let (github, worker) = app();
        red_run(&github, 7, "rust");
        red_run(&github, 8, "rust");
        assert_eq!(report(&github, &worker, &red(7, found(3, false, false), LOG)).await, Reported::Opened(1000));
        assert_eq!(report(&github, &worker, &red(8, found(3, false, false), LOG)).await, Reported::Commented(1000));
        let issues = github.issues();
        assert_eq!(issues.len(), 1);
        let comments = issues[0]["comments"].as_array().expect("comments");
        assert_eq!(comments.len(), 1);
        let comment = comments[0].as_str().expect("a comment");
        assert!(comment.starts_with("Main is red again"), "{comment}");
        assert!(comment.contains("error[E0308]"), "{comment}");
        assert!(body_of(&issues[0]).contains("\n<!-- mek red-main runs=7,8 -->\n## Main is red"), "the runs are recorded in the body");

        assert_eq!(report(&github, &worker, &red(8, found(3, false, false), LOG)).await, Reported::Already(1000), "a run reported twice");
        assert_eq!(report(&github, &worker, &red(7, found(3, false, false), LOG)).await, Reported::Already(1000));
        assert_eq!(github.issues()[0]["comments"].as_array().map(Vec::len), Some(1));
    }

    /// One issue while main stays red, whichever merge broke it, and another once it was green in between.
    #[tokio::test]
    async fn another_cause_while_main_stays_red_is_a_comment() {
        let (github, worker) = app();
        for run in [7, 8, 9, 10] {
            red_run(&github, run, "rust");
        }
        assert_eq!(report(&github, &worker, &red(7, found(3, false, false), LOG)).await, Reported::Opened(1000));
        github.merged_as(&sha(4), 13);
        assert_eq!(report(&github, &worker, &red(8, found(4, false, false), LOG)).await, Reported::Commented(1000));
        let issues = github.issues();
        let comment = issues[0]["comments"][0].as_str().expect("a comment");
        assert!(comment.starts_with("Main is still red, and the bisect of this run has another answer."), "{comment}");
        assert!(comment.contains(&format!("names the merge `{}`, from [#13]", sha(4))) && comment.contains("### Bisect"), "{comment}");
        let (mut later, log) = red(9, found(6, false, false), LOG);
        later.base = Some(commit(5));
        assert_eq!(report(&github, &worker, &(later, log)).await, Reported::Opened(1001));
    }

    #[tokio::test]
    async fn without_a_green_run_before_no_merge_is_named() {
        let (github, worker) = app();
        red_run(&github, 9, "rust");
        red_run(&github, 10, "policy-check");
        assert_eq!(report(&github, &worker, &red(9, Cause::NoGreenBefore, LOG)).await, Reported::Opened(1000));
        assert_eq!(report(&github, &worker, &red(10, Cause::NoGreenBefore, LOG)).await, Reported::Commented(1000));
        let body = body_of(&github.issues()[0]).to_owned();
        assert!(body.contains("No merge is named: no run of main before this one passed"), "{body}");
    }

    /// A fix's merge closes the issue while the runs of earlier merges still end red.
    #[tokio::test]
    async fn a_closed_issue_still_takes_the_later_red_runs() {
        let (github, worker) = app();
        red_run(&github, 7, "rust");
        red_run(&github, 8, "rust");
        report(&github, &worker, &red(7, found(3, false, false), LOG)).await;
        github.close_issue(1000);
        assert_eq!(report(&github, &worker, &red(8, found(3, false, false), LOG)).await, Reported::Commented(1000));
        assert_eq!(github.issues().len(), 1);
    }

    #[tokio::test]
    async fn the_job_reported_is_the_one_bisected() {
        let (github, worker) = app();
        github.jobs(7, &[("policy", "failure"), ("rust", "failure")]);
        let (mut about, log) = red(7, found(3, false, false), LOG);
        about.job = Some("gone".to_owned());
        assert_eq!(report(&github, &worker, &(about.clone(), log.clone())).await, Reported::NoFailedJob);
        about.job = Some("rust".to_owned());
        assert_eq!(report(&github, &worker, &(about, log)).await, Reported::Opened(1000));
        assert!(github.issues()[0]["title"].as_str().is_some_and(|title| title.contains("rust")));
    }

    /// Anyone may open an issue in a public repository, with mek's marker first: only the App's own count.
    #[tokio::test]
    async fn an_issue_or_a_comment_a_stranger_wrote_with_the_marker_is_not_mek_s() {
        let (github, worker) = app();
        red_run(&github, 7, "rust");
        red_run(&github, 8, "rust");
        let marker = format!("<!-- mek red-main since={} cause=merge:{} -->\n<!-- mek red-main runs=7 -->\n", sha(1), sha(3));
        let theirs = github.stranger_issue(&marker);
        assert_eq!(report(&github, &worker, &red(7, found(3, false, false), LOG)).await, Reported::Opened(1001));
        github.stranger_comment(1001, "<!-- mek red-main runs=8 -->\n");
        assert_eq!(report(&github, &worker, &red(8, found(3, false, false), LOG)).await, Reported::Commented(1001));
        assert_eq!(github.issues()[usize::try_from(theirs.saturating_sub(1000)).expect("small")]["comments"], json!([]));
    }

    /// Finding 1 of #41's review: a page of strangers' longest bodies was more than mek reads, so no red main
    /// was reported; and past 1,000 of them mek no longer saw its own issue and opened another.
    #[tokio::test]
    async fn strangers_huge_or_many_issues_and_comments_stop_no_report() {
        let (github, worker) = app();
        for run in [7, 8, 9] {
            red_run(&github, run, "rust");
        }
        assert_eq!(report(&github, &worker, &red(7, found(3, false, false), LOG)).await, Reported::Opened(1000));
        // 65,536 characters of four bytes each: eight of them are more than a whole answer.
        let huge = "😀".repeat(65_536);
        for _ in 0..8 {
            github.stranger_issue(&huge);
            github.stranger_comment(1000, &huge);
        }
        for _ in 0..1_001 {
            github.stranger_issue("<!-- mek red-main since=none cause=unknown -->");
            github.stranger_comment(1000, "a comment");
        }
        assert_eq!(report(&github, &worker, &red(8, found(3, false, false), LOG)).await, Reported::Commented(1000));
        assert_eq!(report(&github, &worker, &red(8, found(3, false, false), LOG)).await, Reported::Already(1000));
        assert_eq!(report(&github, &worker, &red(9, found(3, false, false), LOG)).await, Reported::Commented(1000));
        assert_eq!(report(&github, &worker, &red(7, found(3, false, false), LOG)).await, Reported::Already(1000));
        let mine = github.issues().iter().filter(|issue| issue["labels"] == json!([LABEL])).count();
        assert_eq!(mine, 1, "no second issue");
    }

    /// Finding 2 of #41's review: GitHub says the App performed what a person does through it with a token
    /// of their own. Only the App's bot opening it makes an issue mek's.
    #[tokio::test]
    async fn an_issue_a_person_opened_through_the_app_is_not_mek_s() {
        let (github, worker) = app();
        red_run(&github, 7, "rust");
        let marker = format!("<!-- mek red-main since={} cause=merge:{} -->\n<!-- mek red-main runs=7 -->\n", sha(1), sha(3));
        github.person_issue_through_app(&marker, LABEL);
        assert_eq!(report(&github, &worker, &red(7, found(3, false, false), LOG)).await, Reported::Opened(1001));
    }

    #[test]
    fn only_the_app_s_bot_counts_as_mek() {
        let listed = |login: &str, kind: &str, app: Value| {
            let listed = json!({"number": 1, "body": "b", "user": {"login": login, "type": kind}, "performed_via_github_app": app});
            serde_json::from_value::<crate::api::Listed>(listed).expect("an issue")
        };
        let own = |listed| crate::api::own(listed, 7, "mek[bot]").is_some();
        assert!(own(listed("mek[bot]", "Bot", json!({"id": 7}))));
        assert!(!own(listed("someone", "User", json!({"id": 7}))), "a person through the App");
        assert!(!own(listed("mek[bot]", "User", json!({"id": 7}))));
        assert!(!own(listed("other[bot]", "Bot", json!({"id": 7}))), "another App's bot");
        assert!(!own(listed("mek[bot]", "Bot", json!({"id": 8}))), "another App");
        assert!(own(listed("mek[bot]", "Bot", Value::Null)), "as GitHub answers for the installation token");
        assert!(!own(listed("someone", "User", Value::Null)));
    }

    /// Regression (re-review of #41): GitHub leaves `performed_via_github_app` null on an issue the App opens
    /// with its installation token. Requiring the App's id there, mek never found its issue and opened a new
    /// one for every red run.
    #[tokio::test]
    async fn mek_finds_its_issue_though_github_names_no_app_on_it() {
        let (github, worker) = app();
        red_run(&github, 7, "rust");
        red_run(&github, 8, "rust");
        assert_eq!(report(&github, &worker, &red(7, found(3, false, false), LOG)).await, Reported::Opened(1000));
        assert_eq!(report(&github, &worker, &red(8, found(3, false, false), LOG)).await, Reported::Commented(1000));
        assert_eq!(report(&github, &worker, &red(8, found(3, false, false), LOG)).await, Reported::Already(1000));
        assert_eq!(github.issues().len(), 1);
    }

    /// Finding 3 of #41's review: what a job prints that was made from a secret isn't masked by GitHub.
    #[tokio::test]
    async fn a_secret_in_the_log_is_masked_before_it_is_posted() {
        let (github, worker) = app();
        red_run(&github, 7, "rust");
        let token = format!("ghs_{}", "a1B2c3D4e5F6g7H8i9J0".repeat(2));
        let log = format!("error: push refused\nremote: https://x-access-token:{token}@github.com/o/r\nAPI_KEY=hunter2value\n");
        report(&github, &worker, &red(7, found(3, false, false), &log)).await;
        let body = body_of(&github.issues()[0]).to_owned();
        assert!(!body.contains(&token) && !body.contains("hunter2value"), "{body}");
        assert!(body.contains("error: push refused") && body.contains(crate::scrub::MASK), "{body}");
    }

    /// Finding 4 of #41's review: a job's name in the title must not cross-reference an issue anywhere.
    #[tokio::test]
    async fn references_in_a_job_s_name_link_to_no_issue() {
        let (github, worker) = app();
        red_run(&github, 7, "fix #12 octo/other#34 GH-56 gh-7 #x");
        report(&github, &worker, &red(7, found(3, false, false), LOG)).await;
        let issue = &github.issues()[0];
        for text in [issue["title"].as_str().expect("a title"), body_of(issue)] {
            let job = text.split("fix ").nth(1).expect("the name");
            assert!(!job.contains("#1") && !job.contains("#3") && !job.to_ascii_lowercase().contains("gh-"), "{text}");
        }
        let title = issue["title"].as_str().expect("a title");
        assert!(title.contains("fix ＃12 octo/other＃34 GH‐56 gh‐7 #x"), "{title}");
    }

    #[test]
    fn the_runs_line_keeps_the_newest_runs_within_the_limit() {
        let body = "<!-- cause -->\n<!-- mek red-main runs=7 -->\nrest\n";
        assert_eq!(runs_in(body), vec![7]);
        let with = with_runs(body, &[7, 8]).expect("a body");
        assert_eq!(with, "<!-- cause -->\n<!-- mek red-main runs=7,8 -->\nrest\n");
        assert_eq!(with_runs("<!-- cause -->\nedited\n", &[9]).as_deref(), Some("<!-- cause -->\n<!-- mek red-main runs=9 -->\nedited\n"));
        let many: Vec<u64> = (0..250).map(|n| u64::MAX - n).collect();
        let kept = runs_in(&with_runs(body, &many).expect("a body"));
        assert_eq!(kept.len(), MAX_RUNS);
        assert_eq!(kept.last(), many.last());
        let full = format!("<!-- cause -->\n{}\n{}", runs_line(&many), "x".repeat(MAX_BODY.saturating_sub(RUNS_ROOM)));
        assert!(with_runs(&full, &many).is_some_and(|body| body.len() <= MAX_BODY));
        assert!(runs_line(&many).len() <= RUNS_ROOM);
    }

    #[tokio::test]
    async fn no_failed_job_but_ci_reports_nothing() {
        let (github, worker) = app();
        github.jobs(7, &[("ci", "failure"), ("rust", "success")]);
        assert_eq!(report(&github, &worker, &red(7, found(3, false, false), LOG)).await, Reported::NoFailedJob);
        assert_eq!(github.issues(), Vec::<Value>::new());
    }

    #[tokio::test]
    async fn a_huge_log_and_many_results_stay_within_github_s_limit() {
        let (github, worker) = app();
        let job = "j`".repeat(5_000);
        red_run(&github, 7, &job);
        red_run(&github, 8, &job);
        let line = format!("error: {}\n", "x`é".repeat(3_000));
        let log = line.repeat(100);
        let mut many = red(7, found(3, false, false), &log);
        many.0.tested = (0..1_000).map(|run| tested(3, Tested::Flaky, run)).collect();
        report(&github, &worker, &many).await;
        many.0.run = 8;
        report(&github, &worker, &many).await;
        let issue = &github.issues()[0];
        let body = body_of(issue);
        assert!(body.len() <= MAX_BODY, "{}", body.len());
        assert!(body.contains("And 950 more."), "the results are cut");
        assert!(body.contains("An excerpt of the failed job's log"), "the log is cut and says so");
        let comment = issue["comments"][0].as_str().expect("a comment");
        assert!(comment.len() <= MAX_BODY, "{}", comment.len());
        assert!(issue["title"].as_str().is_some_and(|t| t.chars().count() <= 256));
    }

    #[test]
    fn a_body_never_passes_the_limit_whatever_its_parts() {
        for head in [0, 1_000, 60_000, 70_000] {
            let head = "h".repeat(head);
            let log = "error: ".repeat(20_000);
            assert!(with_log(&head, std::slice::from_ref(&log), "tail", MAX_BODY).len() <= MAX_BODY);
        }
    }

    #[tokio::test]
    async fn hostile_names_and_logs_are_cleaned_and_ping_no_one() {
        let (github, worker) = app();
        red_run(&github, 7, "rust @owner\x1b]0;title\x07 `x` \u{202e}");
        let log = "error: \x1b[31mred\x1b[0m cc @someone and @org/team\r\n```\n# a heading\n\u{200b}hidden\n";
        report(&github, &worker, &red(7, found(3, false, false), log)).await;
        let issue = &github.issues()[0];
        let (title, body) = (issue["title"].as_str().expect("a title"), body_of(issue));
        for text in [title, body] {
            assert!(!text.contains('@'), "a mention: {text}");
            assert!(!text.chars().any(|c| c.is_control() && c != '\n'), "a control character: {text:?}");
            assert!(!text.contains(['\u{202e}', '\u{200b}']), "hidden or reordering: {text:?}");
        }
        assert!(body.contains("＠someone") && body.contains("＠org/team"), "{body}");
        assert!(body.contains("`` rust ＠owner"), "the name is a code span its backticks can't end: {body}");
        assert!(body.contains("````\nerror:"), "a fence longer than the log's: {body}");
    }

    #[test]
    fn only_a_plain_https_url_is_linked() {
        assert_eq!(linked("7", Some("https://github.com/a/b/actions/runs/7")), "[7](https://github.com/a/b/actions/runs/7)");
        for bad in ["http://x", "https://x/a) [y](https://evil", "https://x y", "javascript:alert(1)"] {
            assert_eq!(linked("7", Some(bad)), "7", "{bad}");
        }
    }

    #[test]
    fn a_log_that_erk_cannot_scan_is_not_shown() {
        let said = with_log("head", &["error: password: a\n".repeat(100_001)], "tail", MAX_BODY);
        assert!(said.contains(UNJUDGED) && !said.contains("password") && said.ends_with("tail"), "{said:.300}");
    }

    #[test]
    fn a_log_without_an_error_shows_its_end() {
        let (text, cut) = excerpt("a\nb\nc\nd\n", 4);
        assert_eq!((text.as_str(), cut), ("c\nd\n", true));
        let (text, cut) = excerpt("a\nb\n", 100);
        assert_eq!((text.as_str(), cut), ("a\nb\n", false));
    }

    /// The first "error" of a Rust job's log is the crate `thiserror` being compiled, long before the step that failed.
    #[test]
    fn a_log_shows_what_came_before_github_s_mark_of_the_failed_step() {
        let noise = "Compiling thiserror v2.0.31\n".repeat(50);
        let log =
            format!("{noise}assertion failed: left == right\n##[error]Process completed with exit code 1.\nPost job cleanup.\n{noise}");
        let (text, cut) = excerpt(&log, 400);
        assert!(text.contains("assertion failed: left == right\n##[error]Process completed with exit code 1.\nPost job"), "{text}");
        assert!(cut && text.len() <= 400, "{text}");
    }

    /// Run `run`, whose two halves of `rust` failed after `ci`, each with its log; an empty one can't be had.
    fn halves(github: &FakeGithub, run: u64, logs: [&str; 2]) {
        let jobs = |one, two| github.jobs(run, &[("ci", "failure"), ("rust", one), ("rust", two)]);
        for (log, (one, two)) in logs.into_iter().zip([("failure", "success"), ("success", "failure")]) {
            jobs(one, two);
            if !log.is_empty() {
                // `ci` fails too, and gets the log: nothing reads it.
                github.failed_logs(run, log);
            }
        }
        jobs("failure", "failure");
    }

    async fn report_halves(github: &FakeGithub, worker: &Worker<Instant>, logs: [&str; 2]) -> String {
        halves(github, 7, logs);
        let (red, _) = red(7, found(3, false, false), "");
        let said = worker.report_red_main(INSTALLATION, &repository(), &red, &AtomicBool::new(false)).await;
        assert_eq!(said.expect("a report"), Reported::Opened(1000));
        body_of(&github.issues()[0]).to_owned()
    }

    fn job_page(run: u64, at: u64) -> String {
        format!("https://github.com/{REPOSITORY}/actions/runs/{run}/job/{at}")
    }

    #[tokio::test]
    async fn two_failed_halves_are_both_linked_and_quoted() {
        let (github, worker) = app();
        let (one, two) = (
            "thread 'a' panicked at src/a.rs:1:1\nerror: test run failed\n",
            "thread 'b' panicked at src/b.rs:1:1\nerror: test run failed\n",
        );
        let body = report_halves(&github, &worker, [one, two]).await;
        let linked = format!("failed in 2 jobs named ` rust `: [job 1]({}), [job 2]({}).", job_page(7, 1), job_page(7, 2));
        assert!(body.contains(&linked), "{body}");
        let first = body.find(&format!("### Log of job 1\n\nThe failed job's log:\n\n```\n{one}```")).expect("the first");
        let second = body.find(&format!("### Log of job 2\n\nThe failed job's log:\n\n```\n{two}```")).expect("the second");
        assert!(first < second, "{body}");
    }

    #[tokio::test]
    async fn halves_with_the_same_failing_lines_are_quoted_once() {
        let (github, worker) = app();
        let log = |noise: &str, gave_up: &str| {
            format!("Compiling {noise}\nerror[E0308]: mismatched types\n  --> src/lib.rs:1:1\nerror: could not compile `{gave_up}`\n")
        };
        let (one, two) = (log("a", "mek (lib)"), log("b", "mek (lib test)"));
        let body = report_halves(&github, &worker, [&one, &two]).await;
        assert!(body.contains(&job_page(7, 1)) && body.contains(&job_page(7, 2)), "{body}");
        assert!(body.contains("### Log of jobs 1 and 2\n\nThey have the same failing lines: this is job 1's."), "{body}");
        assert_eq!(body.matches("error[E0308]").count(), 1, "{body}");
    }

    #[test]
    fn logs_that_name_no_error_or_another_place_are_not_the_same() {
        let exit = "##[error]Process completed with exit code 1.\nerror: test run failed\n";
        assert_eq!(quotes(&[format!("a\n{exit}"), format!("b\n{exit}")]).len(), 2);
        let at = |line: u8| format!("\x1b[31merror\x1b[0m: unused variable\n  --> src/lib.rs:{line}:1\n");
        assert_eq!(quotes(&[at(1), at(2)]).len(), 2);
        assert_eq!(quotes(&[at(1), at(1)]).len(), 1);
    }

    #[tokio::test]
    async fn one_failed_half_reads_as_one_job_did() {
        let (github, worker) = app();
        red_run(&github, 7, "rust");
        report(&github, &worker, &red(7, found(3, false, false), LOG)).await;
        let body = body_of(&github.issues()[0]).to_owned();
        let said = format!(
            "## Main is red\n\nRun [7](https://github.com/{REPOSITORY}/actions/runs/7) on main failed in the job ` rust ` ([its page]({})).\n",
            job_page(7, 2)
        );
        assert!(body.contains(&said), "{body}");
        assert!(body.contains("\n### Log\n\nAn excerpt of the failed job's log, around its first error"), "{body}");
    }

    #[tokio::test]
    async fn two_long_logs_share_the_room() {
        let (github, worker) = app();
        let log = |test: &str| format!("thread '{test}' panicked at src/lib.rs:1:1\n{}", format!("error: {test}\n").repeat(20_000));
        let body = report_halves(&github, &worker, [&log("one"), &log("two")]).await;
        let (one, two) = (body.matches("error: one\n").count(), body.matches("error: two\n").count());
        assert!(one > 100 && one == two, "{one} {two}");
        assert!(body.len() <= MAX_BODY, "{}", body.len());
        // The room left after a long head is shared too.
        let head = "h".repeat(MAX_BODY - 10_000);
        let said = with_log(&head, &[log("one"), log("two")], "tail", MAX_BODY);
        assert!(said.len() <= MAX_BODY && said.contains("Log of job 1") && said.contains("Log of job 2"), "{}", said.len());
    }

    #[tokio::test]
    async fn a_half_whose_log_cannot_be_read_is_linked_and_says_so() {
        let (github, worker) = app();
        let body = report_halves(&github, &worker, ["", LOG]).await;
        assert!(body.contains(&job_page(7, 1)), "{body}");
        assert!(body.contains("### Log of job 1\n\nmek couldn't read it."), "{body}");
        assert!(body.contains("### Log of job 2") && body.contains("error[E0308]"), "{body}");
    }
}
