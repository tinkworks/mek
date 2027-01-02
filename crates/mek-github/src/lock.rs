//! What mek says about a change to the `Cargo.lock` at a repository's root.
//!
//! Both versions can be written by anyone who can open a pull request. So there are limits on their
//! size and on the time to judge them, only what Cargo could have written is read at all, what the judge says is shown as plain text, and whatever can't
//! be judged is red.

use crate::api::{Error, File};
use lock_rules::{Kind, Lock};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, oneshot};

/// The longest `Cargo.lock` mek judges. lock-rules' work can grow with the square of the number of
/// packages (tinkworks/lock-rules#32): the worst of this size took 1.7 s on an Apple M3 Max, and one of 1.2 MB
/// 5 s. rust-build's two have 76 and 145 KB (2026-12-13).
pub(crate) const MAX_LOCK: usize = 512 << 10;

/// The longest line. rust-build's longest has 134 bytes.
const MAX_LINE: usize = 1_000;

/// How long judging may take. A real `Cargo.lock` takes milliseconds.
const TIME_LIMIT: Duration = Duration::from_secs(10);

/// GitHub takes 65,535 characters in a summary. These leave room for the fixed text.
const MAX_FINDINGS: usize = 50_000;
const MAX_FINDING: usize = 1_000;

/// How GitHub shows a check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conclusion {
    Success,
    /// Grey: mek has no opinion.
    Neutral,
    Failure,
}

impl Conclusion {
    pub fn as_str(self) -> &'static str {
        match self {
            Conclusion::Success => "success",
            Conclusion::Neutral => "neutral",
            Conclusion::Failure => "failure",
        }
    }
}

/// What the check says. The title never has a word from the pull request in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub conclusion: Conclusion,
    pub title: String,
    pub summary: String,
    /// The page that GitHub's link "Details" opens. Without one it opens the App's homepage.
    pub(crate) details: Option<String>,
}

impl Verdict {
    pub(crate) fn new(conclusion: Conclusion, title: impl Into<String>, summary: impl Into<String>) -> Verdict {
        Verdict { conclusion, title: title.into(), summary: summary.into(), details: None }
    }

    /// What mek posts when GitHub didn't let it find an answer.
    pub(crate) fn gave_up() -> Verdict {
        let summary = "mek couldn't read what it needs from GitHub, so it didn't judge the root `Cargo.lock`. Push again, or close and \
                       reopen the pull request, and mek tries again.";
        Verdict::new(Conclusion::Failure, "Not judged", summary)
    }
}

/// Names what [`compare_with`] knows: change it with lock-rules' version, or with what mek adds. It is part of each
/// check's identity and in each answer of `lockRules()`: when it changes, an open pull request's lockfile is judged
/// again at its next event, also when its pipeline's run has ended (`rerun::judged_by_another`).
pub(crate) const JUDGE: &str = "lock-rules-0.5.5 and git 4";

/// What [`compare_with`] found, as lines for people. Each can start with a package's name, which the pull
/// request's author chose.
#[derive(Debug, Default)]
pub(crate) struct Report {
    pub(crate) changes: Vec<String>,
    pub(crate) warnings: Vec<String>,
    pub(crate) problems: Vec<String>,
    /// What [`moved`] found. lock-rules doesn't compare commits: it lists such a package as
    /// `~ b 1.0.0 from git+...#<commit> -> 1.0.0 from git+...#<commit>` at most.
    pub(crate) commits: Vec<String>,
    /// Whether any package comes from git.
    pub(crate) git: bool,
}

/// A package of a lockfile.
struct Package<'a> {
    name: &'a str,
    version: &'a str,
    /// Empty for the repository's own crates.
    source: &'a str,
    /// `source` as version 4 writes it, to compare with a lockfile of the other version.
    same: Cow<'a, str>,
    /// `name`, `name version` or `name version (source)`, the source without its commit.
    needs: Vec<&'a str>,
}

/// The text has the lines Cargo writes ([`not_cargos`]), so a value is all there is after the `=`.
fn packages(text: &str) -> Vec<Package<'_>> {
    // lock-rules refuses every version but 3 and 4.
    let escaped = text.lines().take_while(|line| !line.starts_with("[[")).any(|line| line == "version = 4");
    let read = |block| {
        let mut package = Package { name: "", version: "", source: "", same: Cow::Borrowed(""), needs: Vec::new() };
        // `lines` leaves the `\r` of a block's last line, whose `\n` went with the split.
        for line in str::lines(block).map(|line| line.trim_end_matches('\r')) {
            match line.split_once(" = \"").and_then(|(key, value)| Some((key, value.strip_suffix('"')?))) {
                Some(("name", value)) => package.name = value,
                Some(("version", value)) => package.version = value,
                Some(("source", value)) => package.source = value,
                _ => package.needs.extend(line.strip_prefix(" \"").and_then(|l| l.strip_suffix("\","))),
            }
        }
        package.same = if escaped { Cow::Borrowed(package.source) } else { as_version_4(package.source) };
        package
    };
    text.split("\n[[").filter(|block| block.trim_start_matches('[').starts_with("package]]")).map(read).collect()
}

/// Who needs which package: for each package that needs one, by name and with each version of its own, the name of
/// what it needs and the sources that comes from, as version 4 writes them.
type Needs<'a> = HashMap<(&'a str, Option<&'a str>, &'a str), BTreeSet<&'a str>>;

fn needs<'a>(packages: &'a [Package<'a>]) -> Needs<'a> {
    let mut named: HashMap<&str, Vec<&Package<'a>>> = HashMap::new();
    for package in packages {
        named.entry(package.name).or_default().push(package);
    }
    let mut needs = Needs::new();
    for package in packages {
        for need in &package.needs {
            let mut parts = need.splitn(3, ' ');
            let (name, version, source) = (parts.next().unwrap_or_default(), parts.next(), parts.next());
            // One parenthesis at each end: in version 3 a branch can end in one of its own.
            let source = source.map(|s| s.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(s));
            let mut found: Vec<&Package<'a>> = named.get(name).cloned().unwrap_or_default();
            found.retain(|p| version.is_none_or(|v| v == p.version) && source.is_none_or(|s| s == no_commit(p.source)));
            // Cargo leaves the repository's own crate without a source.
            if source.is_none() && found.iter().any(|p| p.source.is_empty()) {
                found.retain(|p| p.source.is_empty());
            }
            for found in found {
                for version in [None, Some(package.version)] {
                    needs.entry((package.name, version, found.name)).or_default().insert(&found.same);
                }
            }
        }
    }
    needs
}

/// A source without its commit, cut as lock-rules cuts it. The commit is after the last `#`: a branch, tag or `rev`
/// can hold a `#` too, and version 3 writes it as it is.
fn no_commit(source: &str) -> &str {
    source.rsplit_once('#').map_or(source, |(source, _)| source)
}

/// The repository of a git source: without its commit, and without the branch, tag or `rev` asked for. Those come
/// after the first `?`, whatever they hold.
fn repository(source: &str) -> &str {
    source.split(['?', '#']).next().unwrap_or(source)
}

/// A source of a version 3 lockfile as Cargo writes it in version 4, which escapes the branch, tag or `rev` and
/// nothing else: `?branch=we#ird` becomes `?branch=we%23ird`.
fn as_version_4(source: &str) -> Cow<'_, str> {
    let asked = no_commit(source);
    let commit = source.strip_prefix(asked).unwrap_or_default();
    let Some((repository, query)) = asked.rsplit_once('?') else { return Cow::Borrowed(source) };
    let Some((kind @ ("branch" | "tag" | "rev"), value)) = query.split_once('=') else { return Cow::Borrowed(source) };
    let mut out = format!("{repository}?{kind}=");
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out.push_str(commit);
    Cow::Owned(out)
}

/// What comes from git and wasn't there before: a package from a commit that the old file doesn't have, or one
/// that the old file has, but not for the package that needs it now. A package that needs a crate by a name it
/// didn't need before, as when the crate was renamed between the two commits, is compared with what it needed from the
/// same repository by any name. Sources are compared as version 4 writes them, so a lockfile that only went from one
/// version to the other has moved nothing, and shown as the new file has them.
fn moved(old: &[Package], new: &[Package]) -> Vec<String> {
    let from_git = |source: &str| source.starts_with("git+");
    let locked: HashSet<(&str, &str)> = old.iter().map(|p| (p.name, &*p.same)).collect();
    let written: HashMap<&str, &str> = new.iter().map(|p| (&*p.same, p.source)).collect();
    let is_new = |name: &str, source: &str| from_git(source) && !locked.contains(&(name, source));
    let mut out: BTreeSet<String> = new.iter().filter(|p| is_new(p.name, &p.same)).map(|p| format!("{} {}", p.name, p.source)).collect();
    let (before, now) = (needs(old), needs(new));
    let mut repositories: HashMap<(&str, Option<&str>, &str), BTreeSet<&str>> = HashMap::new();
    for ((package, version, _), sources) in &before {
        for source in sources.iter().filter(|s| from_git(s)) {
            repositories.entry((*package, *version, repository(source))).or_default().insert(*source);
        }
    }
    for ((package, version, name), sources) in now.iter().filter(|((_, version, _), _)| version.is_some()) {
        // What the same version needed, else what any did. A package that didn't need it at all has moved nothing.
        let had = before.get(&(*package, *version, *name)).or_else(|| before.get(&(*package, None, *name)));
        for source in sources.iter().filter(|s| from_git(s) && !is_new(name, s)) {
            // Needed by a name it didn't need before: what it needed from the same repository by any name.
            let had = had.or_else(|| {
                let repository = repository(source);
                repositories.get(&(*package, *version, repository)).or_else(|| repositories.get(&(*package, None, repository)))
            });
            if had.is_some_and(|had| !had.contains(source)) {
                let source = written.get(source).unwrap_or(source);
                out.insert(format!("{name} {source}, now for {package}"));
            }
        }
    }
    out.into_iter().collect()
}

/// What a pipeline asks lock-rules for: which duplicates to let through, and which kinds of finding
/// are warnings rather than problems. The defaults are what mek did before a pipeline could ask:
/// a new duplicate or a new source is a warning, as in rust-build, where cargo-deny judges those by
/// each repository's own rules.
#[derive(Clone, Debug)]
pub(crate) struct LockOptions {
    pub(crate) allow_duplicate: Vec<String>,
    pub(crate) warn: Vec<Kind>,
}

impl Default for LockOptions {
    fn default() -> LockOptions {
        LockOptions { allow_duplicate: Vec::new(), warn: vec![Kind::Duplicate, Kind::Source] }
    }
}

/// Judges the change between two texts. An error says why they can't be judged, and can quote them.
fn compare_with(old: &str, new: &str, allow_duplicate: &[String], warn: &[Kind]) -> Result<Report, String> {
    let why = |e: lock_rules::Error| e.to_string();
    let (old_packages, new_packages) = (packages(old), packages(new));
    let (old, new) = (Lock::parse(old).map_err(why)?, Lock::parse(new).map_err(why)?);
    let report = lock_rules::compare(&old, &new, allow_duplicate, warn).map_err(why)?;
    Ok(Report {
        changes: report.changes,
        warnings: report.warnings,
        problems: report.problems,
        commits: moved(&old_packages, &new_packages),
        git: new_packages.iter().any(|p| p.source.starts_with("git+")),
    })
}

/// [`compare_with`] with mek's defaults, for [`Judge::with`].
#[cfg(test)]
fn compare(old: &str, new: &str) -> Result<Report, String> {
    let options = LockOptions::default();
    compare_with(old, new, &options.allow_duplicate, &options.warn)
}

/// The first line that Cargo wouldn't write, if there is one. Every line of a lockfile of version 3 or 4 has
/// one of nine simple shapes, and nothing else gets to the TOML parser, for two reasons:
///
/// - **Nesting.** The parser works through nested values with recursion, and 6.5 KB of them used up its
///   thread's stack. That ends the process, and can't be caught. In these lines nothing is inside anything but
///   a text inside one list. The other way was a child process for each lockfile, with limits and a protocol
///   of its own, to survive a crash instead of ruling it out.
///   lock-rules refuses an inline table itself since 0.5.1, but hands the parser any other text.
/// - **Long sources.** [`moved`] repeats a git dependency's source for each package that needs it, so a long one
///   costs far more than the file's size: with two of 100 KB in 507 KB, it made 400 MB of text. With two of
///   900 bytes it made 4 MB (2026-12-13). lock-rules itself refuses a name or version over 128 bytes and an
///   answer over 4 MB, but not a long source.
///
/// What the lines mean together is for lock-rules to say. The lockfiles of 17 projects pass, among them
/// rust-lang/rust, servo, deno, zed, uv and solana (2026-12-13).
fn not_cargos(text: &str) -> Option<usize> {
    let quoted = |s: &str| {
        let inside = s.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
        inside.is_some_and(|s| !s.contains(|c: char| c.is_control() || c == '"' || c == '\\'))
    };
    let mut in_list = false;
    let is_cargos = |line: &str| {
        if line.len() > MAX_LINE {
            return false;
        }
        if in_list {
            in_list = line != "]";
            return !in_list || line.strip_prefix(' ').and_then(|l| l.strip_suffix(',')).is_some_and(quoted);
        }
        in_list = line == "dependencies = [";
        in_list
            || line.is_empty()
            || line == "[[package]]"
            || line == "[[patch.unused]]"
            || (line.starts_with('#') && !line.contains(char::is_control))
            || line.split_once(" = ").is_some_and(|(key, value)| match key {
                "version" => quoted(value) || (value.len() <= 3 && !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())),
                "name" | "source" | "checksum" | "replace" => quoted(value),
                _ => false,
            })
    };
    let bad = text.lines().map(is_cargos).position(|good| !good);
    // A list that never ends is the last line's fault.
    bad.map(|n| n.saturating_add(1)).or_else(|| in_list.then(|| text.lines().count()))
}

type Compare = dyn Fn(&str, &str, &[String], &[Kind]) -> Result<Report, String> + Send + Sync;

/// Runs [`compare_with`] within its limits.
#[derive(Clone)]
pub(crate) struct Judge {
    compare: Arc<Compare>,
    limit: Duration,
    /// Held while a comparison runs, also after mek gave up on it: one at a time may use the CPU.
    running: Arc<Semaphore>,
}

impl Judge {
    pub(crate) fn new() -> Judge {
        Judge { compare: Arc::new(compare_with), limit: TIME_LIMIT, running: Arc::new(Semaphore::new(1)) }
    }

    #[cfg(test)]
    pub(crate) fn with(compare: impl Fn(&str, &str) -> Result<Report, String> + Send + Sync + 'static, limit: Duration) -> Judge {
        Judge { compare: Arc::new(move |old, new, _, _| compare(old, new)), limit, running: Arc::new(Semaphore::new(1)) }
    }

    /// Judges the root `Cargo.lock`, as mek always has.
    pub(crate) async fn judge(&self, old: File, new: File) -> Result<Verdict, Error> {
        self.judge_with(old, new, &LockOptions::default(), "Cargo.lock").await
    }

    /// Judges the lockfile at `path` with `options`. `path` is `Cargo.lock` for the root one, whose
    /// verdict keeps its old words exactly; another path is named as it is.
    pub(crate) async fn judge_with(&self, old: File, new: File, options: &LockOptions, path: &str) -> Result<Verdict, Error> {
        let root = path == "Cargo.lock";
        let what = if root { "root `Cargo.lock`".to_owned() } else { format!("`{path}`") };
        let cannot = |title: &str, why: &str| Ok(Verdict::new(Conclusion::Failure, title, why));
        let (old, new) = match (old, new) {
            (File::TooLarge, _) | (_, File::TooLarge) => {
                let why = format!("The {what} is over {} KiB before or after this change, the most mek judges.", MAX_LOCK >> 10);
                return cannot("Too large to judge", &why);
            }
            (File::Missing, File::Missing) => {
                let (title, why) = if root {
                    ("No root Cargo.lock".to_owned(), "There is no `Cargo.lock` at the root.".to_owned())
                } else {
                    (format!("No `{path}`"), format!("There is no `{path}`."))
                };
                return Ok(Verdict::new(Conclusion::Neutral, title, why));
            }
            (File::Missing, _) => {
                let why = format!("There was no {what} to compare this one with.");
                return cannot("Added, so not judged", &why);
            }
            (_, File::Missing) => {
                let why = format!("This pull request removes the {what}.");
                return cannot("Removed", &why);
            }
            (File::Bytes(old), File::Bytes(new)) => (old, new),
        };
        if old == new {
            let (title, why) = if root {
                (
                    "Root Cargo.lock unchanged".to_owned(),
                    "This pull request doesn't change the root `Cargo.lock`. mek looks at no other one.".to_owned(),
                )
            } else {
                (format!("`{path}` unchanged"), format!("This pull request doesn't change `{path}`."))
            };
            return Ok(Verdict::new(Conclusion::Success, title, why));
        }
        let (Ok(old), Ok(new)) = (String::from_utf8(old.into()), String::from_utf8(new.into())) else {
            let why = format!("The {what} isn't UTF-8 text.");
            return cannot("Not a lockfile", &why);
        };
        for (text, when) in [(&old, "before"), (&new, "after")] {
            if let Some(line) = not_cargos(text) {
                let why = format!(
                    "Line {line} of the {what} {when} this change isn't one that Cargo writes in version 3 or 4, so mek \
                     doesn't read the file."
                );
                return cannot("Not a lockfile", &why);
            }
        }

        let compare = self.compare.clone();
        let (allow_duplicate, warn) = (options.allow_duplicate.clone(), options.warn.clone());
        match alone(&self.running, self.limit, move || compare(&old, &new, &allow_duplicate, &warn)).await {
            Ok(report) => Ok(verdict(report)),
            Err(Halted::Busy) => Err(Error::Busy),
            Err(Halted::Crashed) => cannot("Could not be judged", &format!("mek's judge crashed on the {what}.")),
            Err(Halted::Slow) => cannot("Too slow to judge", &format!("Judging the {what} took over {} s.", self.limit.as_secs())),
        }
    }

    /// lock-rules' `stale`: where `lock`, the lockfile at `path`, is out of step with `root`, the root `Cargo.lock`. Within
    /// the limits of a comparison, and in its turn.
    pub(crate) async fn stale(&self, path: &str, lock: String, root: String) -> Result<Verdict, Error> {
        let cannot = |title: &str, why: String| Ok(Verdict::new(Conclusion::Failure, title, why));
        for (text, name) in [(&lock, path), (&root, "Cargo.lock")] {
            if let Some(line) = not_cargos(text) {
                let why = format!("Line {line} of `{name}` isn't one that Cargo writes in version 3 or 4, so mek doesn't read the file.");
                return cannot("Can't be compared", why);
            }
        }
        let compared = move || {
            let (lock, root) = (Lock::parse(&lock)?, Lock::parse(&root)?);
            lock_rules::stale(&lock, &root, "Cargo.lock")
        };
        match alone(&self.running, self.limit, compared).await {
            Ok(Ok(found)) if found.problems.is_empty() => Ok(Verdict::new(
                Conclusion::Success,
                format!("`{path}` in step"),
                format!("The {} crates of ours that both lockfiles have are in step.", found.shared),
            )),
            Ok(Ok(found)) => cannot(&format!("`{path}` out of step"), findings(&[("Out of step with `Cargo.lock`", &found.problems)])),
            Ok(Err(error)) => cannot("Can't be compared", format!("lock-rules: {error}")),
            Err(Halted::Busy) => Err(Error::Busy),
            Err(Halted::Crashed) => cannot("Can't be compared", format!("mek's judge crashed on `{path}`.")),
            Err(Halted::Slow) => cannot("Too slow to compare", format!("Comparing `{path}` took over {} s.", self.limit.as_secs())),
        }
    }
}

/// Why [`alone`] has no answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Halted {
    /// Its turn didn't come within the limit.
    Busy,
    Crashed,
    /// It took longer than the limit, and may go on.
    Slow,
}

/// Does `work` on a thread of its own, in the turn that `running` gives, and waits for it no longer than `limit`. The turn
/// is held until the work ends, also after nobody waits for it: one at a time may use the CPU.
pub(crate) async fn alone<T: Send + 'static>(
    running: &Arc<Semaphore>,
    limit: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Halted> {
    let Ok(Ok(turn)) = tokio::time::timeout(limit, running.clone().acquire_owned()).await else { return Err(Halted::Busy) };
    let (answer, answered) = oneshot::channel();
    // Not tokio's blocking threads: at shutdown it waits for those, and this one may have long to go.
    let started = std::thread::Builder::new().name("judge".to_owned()).spawn(move || {
        let _turn = turn;
        let _ = answer.send(work());
    });
    if started.is_err() {
        return Err(Halted::Busy);
    }
    match tokio::time::timeout(limit, answered).await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(_)) => Err(Halted::Crashed),
        Err(_) => Err(Halted::Slow),
    }
}

fn verdict(report: Result<Report, String>) -> Verdict {
    let report = match report {
        Ok(report) => report,
        Err(why) => return Verdict::new(Conclusion::Failure, "Could not be judged", findings(&[("Why", &[why])])),
    };
    let count = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    let warnings = match report.warnings.len() {
        0 => String::new(),
        n => format!(", {}", count(n, "warning")),
    };
    let (conclusion, problems) = match report.problems.len() {
        0 if !report.commits.is_empty() => (Conclusion::Neutral, "A git dependency changed, not judged".to_owned()),
        0 => (Conclusion::Success, "No problems".to_owned()),
        n => (Conclusion::Failure, count(n, "problem")),
    };
    let sections: [(&str, &[String]); 4] = [
        ("Problems", &report.problems),
        ("Warnings", &report.warnings),
        ("Git dependencies at another commit or new", &report.commits),
        ("Changes", &report.changes),
    ];
    let found = findings(&sections);
    let mut summary = if found.is_empty() { "The root `Cargo.lock` changed, but no package in it did.\n\n".to_owned() } else { found };
    if report.git {
        summary
            .push_str("This `Cargo.lock` has git dependencies. mek doesn't judge what changed between two commits of one: look there.\n");
    }
    Verdict::new(conclusion, format!("{problems}{warnings}"), summary)
}

/// The findings as Markdown in which none of them can be anything but text: each is one line in a code
/// block, where GitHub makes no link, mention, image or HTML, and no finding can end the block.
pub(crate) fn findings(sections: &[(&str, &[String])]) -> String {
    let all: Vec<_> = sections.iter().map(|&(heading, lines)| (heading, lines, 0)).collect();
    findings_and_more(&all)
}

/// [`findings`], where each section may have more lines than it was given: the number is counted in its "And n more".
pub(crate) fn findings_and_more(sections: &[(&str, &[String], usize)]) -> String {
    let mut room = MAX_FINDINGS;
    let mut out = String::new();
    for (heading, lines, left_out) in sections.iter().filter(|(_, lines, _)| !lines.is_empty()) {
        let mut shown = Vec::new();
        for line in *lines {
            let line = plain(line);
            let Some(left) = room.checked_sub(line.chars().count()) else { break };
            room = left;
            shown.push(line);
        }
        let hidden = lines.len().saturating_sub(shown.len()).saturating_add(*left_out);
        let text = shown.join("\n");
        let fence = "`".repeat(longest_run(&text, '`').max(2).saturating_add(1));
        out.push_str(&format!("**{heading}**\n\n{fence}\n{text}\n{fence}\n\n"));
        if hidden > 0 {
            out.push_str(&format!("And {hidden} more.\n\n"));
        }
    }
    out
}

/// One line of visible characters: line breaks, control characters and the ones that reorder or hide text
/// are written as escapes, and a long line is cut.
pub(crate) fn plain(text: &str) -> String {
    let mut out = String::new();
    for (n, c) in text.chars().enumerate() {
        if n >= MAX_FINDING {
            out.push('…');
            break;
        }
        match c {
            '"' | '\'' | '\\' => out.push(c),
            _ => out.extend(c.escape_debug()),
        }
    }
    out
}

pub(crate) fn longest_run(text: &str, of: char) -> usize {
    text.split(|c| c != of).map(str::len).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, mpsc};

    const LONG: Duration = Duration::from_secs(30);

    fn text(s: &str) -> File {
        File::Bytes(s.to_owned().into())
    }

    async fn judged(judge: &Judge, old: File, new: File) -> Verdict {
        judge.judge(old, new).await.expect("not busy")
    }

    /// A lockfile with our own `z`, which needs each of `packages`: name, version and checksum.
    fn lockfile(packages: &[(&str, &str, &str)]) -> String {
        let needs: Vec<String> = packages.iter().map(|(name, version, _)| format!(" \"{name} {version}\",\n")).collect();
        let mut out = format!("version = 4\n\n[[package]]\nname = \"z\"\nversion = \"0.1.0\"\ndependencies = [\n{}]\n", needs.concat());
        for (name, version, checksum) in packages {
            out.push_str(&format!("\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n"));
            out.push_str(&format!("source = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{checksum}\"\n"));
        }
        out
    }

    /// The real judge, on real text.
    #[tokio::test]
    async fn lock_rules_judges_the_change() {
        let judge = Judge::new();
        let old = || text(&lockfile(&[("a", "1.0.0", "aa")]));
        let spaced = format!("{}\n", lockfile(&[("a", "1.0.0", "aa")]));
        for (new, conclusion, title, has) in [
            (lockfile(&[("a", "1.0.0", "aa")]), Conclusion::Success, "Root Cargo.lock unchanged", "doesn't change"),
            (spaced, Conclusion::Success, "No problems", "no package in it did"),
            (lockfile(&[("a", "1.0.1", "bb")]), Conclusion::Success, "No problems", "~ a 1.0.0 -> 1.0.1"),
            (
                lockfile(&[("a", "1.0.0", "aa"), ("a", "2.0.0", "bb")]),
                Conclusion::Success,
                "No problems, 1 warning",
                "a: now locked in 2 versions",
            ),
            (lockfile(&[("a", "1.0.0", "bb")]), Conclusion::Failure, "1 problem", "the checksum changed but the version didn't"),
            ("version = 4\nversion = 4\n".to_owned(), Conclusion::Failure, "Could not be judged", "TOML parse error"),
            ("version = 4\n[[package]\n".to_owned(), Conclusion::Failure, "Not a lockfile", "Line 2 of the root `Cargo.lock` after"),
            ("version = 2\n".to_owned(), Conclusion::Failure, "Could not be judged", "version 2 isn't supported"),
        ] {
            let verdict = judged(&judge, old(), text(&new)).await;
            assert_eq!((verdict.conclusion, verdict.title.as_str()), (conclusion, title));
            assert!(verdict.summary.contains(has), "{}", verdict.summary);
        }
        assert_eq!(judged(&judge, File::Missing, File::Missing).await.conclusion, Conclusion::Neutral);
    }

    /// lock-rules says nothing of a git dependency that moved to another commit, so the check says that itself.
    #[tokio::test]
    async fn a_git_dependency_that_moved_is_not_called_no_problem() {
        let judge = Judge::new();
        let with = |name: &str, query: &str, commit: &str, extra: &[(&str, &str, &str)]| {
            let git =
                format!("\n[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\nsource = \"git+https://x.example/b{query}#{commit}\"\n");
            lockfile(extra).replace("dependencies = [\n", &format!("dependencies = [\n \"{name}\",\n")) + &git
        };
        let old = with("b", "", "aaa", &[]);
        let (neutral, moved) = (Conclusion::Neutral, "A git dependency changed, not judged");
        for (new, conclusion, title) in [
            (with("b", "", "bbb", &[]), neutral, moved),
            (with("b", "?rev=bbb", "bbb", &[]), neutral, moved),
            (with("c", "", "aaa", &[]), neutral, moved),
            (with("b", "", "bbb", &[]).replace('\n', "\r\n"), neutral, moved),
            (with("b", "", "aaa", &[("a", "1.0.0", "aa")]), Conclusion::Success, "No problems"),
        ] {
            let verdict = judged(&judge, text(&old), text(&new)).await;
            assert!(verdict.conclusion == conclusion && verdict.title.starts_with(title), "{verdict:?}");
            assert!(verdict.summary.contains("has git dependencies"), "{}", verdict.summary);
            assert_eq!(
                verdict.summary.contains("b git+https://x.example/b"),
                title == moved && !new.contains("\"c\""),
                "{}",
                verdict.summary
            );
        }
        let gone = judged(&judge, text(&old), text(&lockfile(&[("a", "1.0.0", "aa")]))).await;
        assert!(gone.title.starts_with("No problems") && !gone.summary.contains("git dependencies"), "{gone:?}");
        let worse = verdict(Ok(Report { problems: vec!["p".into()], commits: vec!["b".into()], ..Report::default() }));
        assert_eq!((worse.conclusion, worse.title.as_str()), (Conclusion::Failure, "1 problem"));
    }

    /// Both commits were locked before, each for another crate, so no package is new: only who needs which says it.
    #[tokio::test]
    async fn a_switch_between_two_locked_commits_is_not_called_no_problem() {
        let source = |commit: &str| format!("git+https://x.example/b?rev={commit}");
        let package = |name: &str, needs: &[&str]| {
            let needs: String = needs.iter().map(|n| format!(" \"{n}\",\n")).collect();
            format!("\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\ndependencies = [\n{needs}]\n")
        };
        let b = |commit: &str| format!("\n[[package]]\nname = \"b\"\nversion = \"1.0.0\"\nsource = \"{}#{commit}\"\n", source(commit));
        let exactly = |commit: &str| format!("b 1.0.0 ({})", source(commit));
        let (aaa, bbb) = (exactly("aaa"), exactly("bbb"));
        let file = |x: &[&str], y: &[&str], commits: &[&str]| {
            let commits: String = commits.iter().map(|c| b(c)).collect();
            format!("version = 4\n{}{}{commits}", package("x", x), package("y", y))
        };
        let both = ["aaa", "bbb"];
        let old = file(&[&aaa], &[&bbb], &both);
        let moved = "A git dependency changed, not judged";
        for (new, title, says) in [
            (file(&[&bbb], &[&bbb, &aaa], &both), moved, "b git+https://x.example/b?rev=bbb#bbb, now for x\n"),
            // The other commit is gone, so Cargo writes the short form.
            (file(&["b"], &["b"], &["bbb"]), moved, "b git+https://x.example/b?rev=bbb#bbb, now for x\n"),
            (file(&[&bbb], &[&aaa], &both).replace("0.1.0", "0.2.0"), moved, "#aaa, now for y\n"),
            // Nobody has another commit than before.
            (file(&[&aaa], &[&bbb], &both).replace("version = 4\n", "version = 4\n\n"), "No problems", "has git dependencies"),
            (file(&[&aaa, "y"], &[&bbb], &both), "No problems", "has git dependencies"),
            (file(&[&aaa], &[], &["aaa", "bbb"]) + &package("w", &[&bbb]), "No problems", "has git dependencies"),
        ] {
            let verdict = judged(&Judge::new(), text(&old), text(&new)).await;
            assert!(verdict.title.starts_with(title) && verdict.summary.contains(says), "{new}\n{verdict:?}");
        }
    }

    /// The crate was renamed between the two commits, so `x` needs it by another name than before: what `x` needed from
    /// the same repository says it moved (#19).
    #[tokio::test]
    async fn a_switch_to_a_locked_commit_under_another_name_is_not_called_no_problem() {
        let source = |commit: &str| format!("git+https://x.example/b?rev={commit}");
        let package = |name: &str, needs: &[&str]| {
            let needs: String = needs.iter().map(|n| format!(" \"{n}\",\n")).collect();
            format!("\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\ndependencies = [\n{needs}]\n")
        };
        let git = |name: &str, commit: &str| {
            format!("\n[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\nsource = \"{}#{commit}\"\n", source(commit))
        };
        let file = |x: &[&str], y: &[&str], locked: &[(&str, &str)]| {
            let locked: String = locked.iter().map(|(name, commit)| git(name, commit)).collect();
            format!("version = 4\n{}{}{locked}", package("x", x), package("y", y))
        };
        let old = file(&["b"], &["c"], &[("b", "aaa"), ("c", "bbb")]);
        let moved = "A git dependency changed, not judged";
        for (old, new, title, says) in [
            (&old, file(&["c"], &["c"], &[("c", "bbb")]), moved, "c git+https://x.example/b?rev=bbb#bbb, now for x\n"),
            (&old, file(&["b", "c"], &["c"], &[("b", "aaa"), ("c", "bbb")]), moved, "c git+https://x.example/b?rev=bbb#bbb, now for x\n"),
            // Another crate of the same commit is no other commit.
            (
                &file(&["b"], &["c"], &[("b", "aaa"), ("c", "aaa")]),
                file(&["c"], &["c"], &[("c", "aaa")]),
                "No problems",
                "has git dependencies",
            ),
        ] {
            let verdict = judged(&Judge::new(), text(old), text(&new)).await;
            assert!(verdict.title.starts_with(title) && verdict.summary.contains(says), "{new}\n{verdict:?}");
            assert!(!verdict.summary.contains(", now for y"), "{verdict:?}");
        }
        // An ordinary switch is still named as it was, and only once.
        let exactly = |commit: &str| format!("b 1.0.0 ({})", source(commit));
        let old = file(&[&exactly("aaa")], &[&exactly("bbb")], &[("b", "aaa"), ("b", "bbb")]);
        let switched = judged(&Judge::new(), text(&old), text(&file(&["b"], &["b"], &[("b", "bbb")]))).await;
        assert_eq!(switched.summary.matches("now for").count(), 1, "{switched:?}");
        assert!(switched.summary.contains("b git+https://x.example/b?rev=bbb#bbb, now for x\n"), "{switched:?}");
    }

    /// What was asked of git, as cargo 1.100.1 writes it in version 3 and in version 4 (2026-12-22).
    const ASKED: &[(&str, &str)] = &[
        ("", ""),
        ("?branch=main", "?branch=main"),
        ("?branch=we", "?branch=we"),
        ("?branch=we#ird", "?branch=we%23ird"),
        ("?branch=we#ird+(a)", "?branch=we%23ird%2B%28a%29"),
        ("?branch=we%23ird", "?branch=we%2523ird"),
        ("?branch=end", "?branch=end"),
        ("?branch=end)", "?branch=end%29"),
        ("?branch=feature/x", "?branch=feature%2Fx"),
        ("?branch=é&='!,;@$", "?branch=%C3%A9%26%3D%27%21%2C%3B%40%24"),
        ("?tag=t#1/a", "?tag=t%231%2Fa"),
        ("?tag=we#ird", "?tag=we%23ird"),
        ("?rev=refs/heads/feature/x", "?rev=refs%2Fheads%2Ffeature%2Fx"),
    ];

    /// A lockfile of this version in which `x` needs `g` from the first source and `y` from the second. Both are locked
    /// at one commit, as when two branches point to it.
    fn two_sources(version: u8, x: &str, y: &str) -> String {
        let source = |asked: &str| format!("git+https://x.example/g{asked}");
        let mut out = format!("version = {version}\n");
        for asked in BTreeSet::from([x, y]) {
            out += &format!("\n[[package]]\nname = \"g\"\nversion = \"1.0.0\"\nsource = \"{}#{}\"\n", source(asked), "a".repeat(40));
        }
        for (name, asked) in [("x", x), ("y", y)] {
            // With one `g` in the file, Cargo writes the short form.
            let need = if x == y { "g".to_owned() } else { format!("g 1.0.0 ({})", source(asked)) };
            out += &format!("\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\ndependencies = [\n \"{need}\",\n]\n");
        }
        out
    }

    /// Two sources change places, so both were locked before: each pair of [`ASKED`], from each version of the
    /// lockfile to each. Only a pair of the same source has moved nothing (#549).
    #[tokio::test]
    async fn a_switch_is_seen_whatever_the_branch_holds_and_whichever_version_wrote_it() {
        for (i, a) in ASKED.iter().enumerate() {
            assert_eq!(as_version_4(&format!("git+https://x.example/g{}#1", a.0)), format!("git+https://x.example/g{}#1", a.1));
            for b in &ASKED[i..] {
                for (old, new) in [(3, 3), (3, 4), (4, 3), (4, 4)] {
                    let as_in = |version, asked: &(&'static str, &'static str)| if version == 3 { asked.0 } else { asked.1 };
                    let before = two_sources(old, as_in(old, a), as_in(old, b));
                    let kept = two_sources(new, as_in(new, a), as_in(new, b));
                    let (na, nb) = (as_in(new, a), as_in(new, b));
                    let switched = two_sources(new, nb, na);
                    assert_eq!(moved(&packages(&before), &packages(&kept)), Vec::<String>::new(), "{before}\n{kept}");
                    if a == b {
                        continue;
                    }
                    let line = |asked, who| format!("g git+https://x.example/g{asked}#{}, now for {who}", "a".repeat(40));
                    let lines = BTreeSet::from([line(nb, "x"), line(na, "y")]);
                    assert_eq!(moved(&packages(&before), &packages(&switched)), Vec::from_iter(lines), "{before}\n{switched}");
                    // lock-rules finds each `g` by its source without the commit, so it cuts a source where mek does.
                    let verdict = judged(&Judge::new(), text(&before), text(&switched)).await;
                    assert_eq!(verdict.title, "A git dependency changed, not judged", "{before}\n{switched}\n{verdict:?}");
                }
            }
        }
    }

    /// Cargo never writes this: `x` needs `g` from the branch `we`, and the only such source goes on after another `#`. Cut at
    /// the first `#` it was found, and mek, which cuts at the last, saw no change in the switch (#549).
    #[tokio::test]
    async fn a_source_cut_at_another_hash_is_not_found() {
        let crafted = |x: &str, y: &str| {
            let locked = two_sources(3, x, y);
            locked.replacen("?branch=we#", "?branch=we#ird#", 1)
        };
        let old = crafted("?branch=we", "?branch=main");
        assert!(old.contains("?branch=we#ird#a") && old.contains("(git+https://x.example/g?branch=we)"), "{old}");
        let verdict = judged(&Judge::new(), text(&old), text(&crafted("?branch=main", "?branch=we"))).await;
        assert_eq!((verdict.conclusion, verdict.title.as_str()), (Conclusion::Failure, "Could not be judged"));
        assert!(verdict.summary.contains("matches 0 packages"), "{}", verdict.summary);
    }

    /// What cargo refuses, or reads as another file than it looks, isn't judged: not after the change, nor before it.
    #[tokio::test]
    async fn a_lockfile_that_cargo_refuses_is_not_judged() {
        let good = lockfile(&[("a", "1.0.0", "aa")]);
        let twice = good.clone() + good.rsplit_once("\n\n").map_or("", |(_, last)| last).replacen("[[", "\n[[", 1).as_str();
        for (bad, says) in [
            (good.replace("1.0.0", "1.0"), "isn't one"),
            (good.replace("name = \"a\"", "name = \"\""), "has no name"),
            (twice, "is listed twice"),
            (good.replace("version = 4\n", ""), "cargo's old format"),
        ] {
            for (old, new) in [(&good, &bad), (&bad, &good)] {
                let verdict = judged(&Judge::new(), text(old), text(new)).await;
                assert_eq!((verdict.conclusion, verdict.title.as_str()), (Conclusion::Failure, "Could not be judged"), "{new}");
                assert!(verdict.summary.contains(says), "{}", verdict.summary);
            }
        }
    }

    /// A new lock-rules is another judge, so [`JUDGE`] must change with it.
    #[test]
    fn the_judges_name_has_the_lock_rules_the_workspace_locks() {
        let locked = include_str!("../workspace-Cargo.lock");
        let version = packages(locked).iter().find(|p| p.name == "lock-rules").map(|p| p.version.to_owned()).expect("locked");
        assert!(JUDGE.starts_with(&format!("lock-rules-{version} ")), "{JUDGE}, {version}");
    }

    /// Cargo's step from version 3 to 4 escapes the branch and moves nothing. Another branch in that step is a change.
    #[tokio::test]
    async fn a_lockfile_that_only_changed_its_version_has_no_problem() {
        let old = two_sources(3, "?branch=feature/x", "?branch=feature/x");
        for (new, title) in [("?branch=feature%2Fx", "No problems"), ("?branch=feature%2Fy", "A git dependency changed, not judged")] {
            let verdict = judged(&Judge::new(), text(&old), text(&two_sources(4, new, new))).await;
            assert_eq!(verdict.title, title, "{verdict:?}");
        }
    }

    /// With `\r\n` and no empty line between packages, the source is the last line of its package.
    #[tokio::test]
    async fn a_source_on_the_last_line_of_its_package_is_read() {
        let file = |asked| two_sources(4, asked, asked).replace("\n\n", "\n").replace('\n', "\r\n");
        let verdict = judged(&Judge::new(), text(&file("?branch=main")), text(&file("?branch=we"))).await;
        assert_eq!(verdict.title, "A git dependency changed, not judged", "{verdict:?}");
    }

    /// What isn't a branch, tag or `rev` of git is the same in both versions.
    #[test]
    fn a_source_is_taken_apart_at_the_right_places() {
        for same in ["", "registry+https://x/a#b", "git+https://x/a", "git+https://x/a#1", "git+https://x/a?q=b/c#1", "git+https://x/a#f#1"]
        {
            assert_eq!(as_version_4(same), same);
        }
        assert_eq!(as_version_4("git+https://x/a?q=b/c?tag=d/e#1"), "git+https://x/a?q=b/c?tag=d%2Fe#1");
        assert_eq!(as_version_4("git+https://x/a?tag=d/e"), "git+https://x/a?tag=d%2Fe", "without a commit");
        for source in
            ["git+https://x/a", "git+https://x/a#1", "git+https://x/a?branch=b#c#1", "git+https://x/a?rev=b?c#1", "git+https://x/a#f#1"]
        {
            assert_eq!(repository(source), "git+https://x/a");
        }
        assert_eq!(no_commit("git+https://x/a?branch=b#c#1"), "git+https://x/a?branch=b#c");
    }

    /// A TOML parser works through nested values with recursion. In 6.5 KB, this used up the judge thread's
    /// stack, which ends the process: no panic, nothing to catch.
    fn nested(keys: usize, depth: usize) -> String {
        let open = format!("{{\n{}a = ", "a.".repeat(keys.saturating_sub(1)));
        format!("version = 4\nx = {}1{}\n", open.repeat(depth), "}".repeat(depth))
    }

    #[tokio::test]
    async fn deeply_nested_toml_doesnt_end_the_process() {
        for (keys, depth) in [(40, 78), (1, 10_000), (200, 79)] {
            let verdict = judged(&Judge::new(), text(&lockfile(&[])), text(&nested(keys, depth))).await;
            assert_eq!((verdict.conclusion, verdict.title.as_str()), (Conclusion::Failure, "Not a lockfile"));
        }
    }

    /// What lock-rules refuses is red and says why: a name or version over 128 bytes, and more than 4 MB of text,
    /// which a file that mek reads can lead to.
    #[tokio::test]
    async fn what_lock_rules_refuses_is_red() {
        let package = |name: &str, version: &str, needs: &[String]| {
            let source = if name == "app" { "" } else { "source = \"registry+x\"\n" };
            let needs: String = needs.iter().map(|n| format!(" \"{n}\",\n")).collect();
            format!("\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n{source}dependencies = [\n{needs}]\n")
        };
        // Three long names need each version of `x`, and three others need those.
        let name = |c: &str, i: usize| format!("{c}{i}").repeat(64);
        let versions: Vec<String> = (0..4_000).map(|v| format!("{v}.0.0")).collect();
        let x: Vec<String> = versions.iter().map(|v| format!("x {v}")).collect();
        let mut many = "version = 4\n".to_owned() + &package("app", "1.0.0", &[name("a", 0), name("a", 1), name("a", 2)]);
        for i in 0..3 {
            many += &package(&name("a", i), "1.0.0", &[name("b", i)]);
            many += &package(&name("b", i), "1.0.0", &x);
        }
        for v in &versions {
            many += &package("x", v, &[]);
        }
        assert!(many.len() < MAX_LOCK, "{}", many.len());

        let (longest, longer, long_version) = ("b".repeat(128), "b".repeat(129), "1".repeat(129));
        let (failure, cannot) = (Conclusion::Failure, "Could not be judged");
        for (new, conclusion, title, says) in [
            (lockfile(&[(&longest, "1.0.0", "aa")]), Conclusion::Success, "No problems", "+ bbb"),
            (lockfile(&[(&longer, "1.0.0", "aa")]), failure, cannot, "a package's name has 129 bytes, more than 128"),
            (lockfile(&[("b", &long_version, "aa")]), failure, cannot, "a package's version has 129 bytes, more than 128"),
            (many, failure, cannot, "the answer has more than 4000000 bytes of text"),
        ] {
            let verdict = judged(&Judge::with(compare, LONG), text(&lockfile(&[])), text(&new)).await;
            assert_eq!((verdict.conclusion, verdict.title.as_str()), (conclusion, title));
            assert!(verdict.summary.contains(says), "{}", verdict.summary);
        }
    }

    /// Strangers choose the sources. [`moved`] repeats a long one for each package that needs it, so the limit on
    /// the file doesn't limit what is made of it. Cargo's own lines are short.
    #[tokio::test]
    async fn a_long_line_is_refused_before_it_is_repeated() {
        let long = "b".repeat(100_000);
        let split = format!("\"\"\"{}\"\"\"", "b\\\n".repeat(10_000));
        let package = |name: &str, source: &str| format!("version = 4\n[[package]]\nname = {name}\nversion = \"1.0.0\"\n{source}");
        let source = format!("source = \"git+https://x.example/{long}#1\"\n");
        for new in [lockfile(&[(&long, "1.0.0", "aa")]), package(&split, ""), package("\"a\"", &source)] {
            let verdict = judged(&Judge::new(), text(&lockfile(&[])), text(&new)).await;
            assert_eq!((verdict.conclusion, verdict.title.as_str()), (Conclusion::Failure, "Not a lockfile"));
            assert!(!verdict.summary.contains("bbb"), "{}", verdict.summary);
        }
    }

    #[test]
    fn what_cargo_writes_passes_and_nothing_else() {
        let odd = "# By Cargo.\nversion = 3\n\n[[package]]\nname = \"a\"\nversion = \"1.0.0+x\"\nsource = \"git+https://x/a?rev=1#1\"\n\
                   replace = \"b 1.0.0\"\ndependencies = [\n \"b 1.0.0 (registry+x)\",\n]\n\n[[patch.unused]]\nname = \"c\"\nversion = \"1.0.0\"\n";
        for good in [include_str!("../workspace-Cargo.lock"), odd, &odd.replace('\n', "\r\n"), ""] {
            assert_eq!(not_cargos(good), None);
        }
        for bad in [
            "x = {}",
            "version = { a = 1 }",
            "version = [1]",
            "version = 99999",
            "version = ",
            "a.version = 4",
            "version = \"a\\u0062\"",
            "name = 'a'",
            "name = \"\"\"a\"\"\"",
            "name = \"a\" # b",
            "name = \"a\", b = \"c\"",
            "name=\"a\"",
            " name = \"a\"",
            "[package]",
            "[[a.b]]",
            "[[package]] ",
            "dependencies = [\"a\"]",
            "dependencies = [\n\"a\",\n]",
            "dependencies = [\n \"a\", \"b\",\n]",
            "dependencies = [\n\n]",
            "dependencies = [\ndependencies = [\n]\n]",
            "dependencies = [\n \"a\",",
            "]",
            "# \u{7f}",
            "\u{feff}version = 4",
            "<<<<<<< HEAD",
        ] {
            assert!(not_cargos(bad).is_some(), "{bad}");
        }
        assert_eq!(not_cargos("version = 4\n\nx = 1\n"), Some(3));
    }

    #[tokio::test]
    async fn what_cant_be_judged_is_red() {
        let judge = Judge::new();
        let binary = || File::Bytes(vec![0xff].into());
        for (old, new, title) in [
            (text("a"), File::TooLarge, "Too large to judge"),
            (File::TooLarge, File::TooLarge, "Too large to judge"),
            (text("a"), File::Missing, "Removed"),
            (File::Missing, text("a"), "Added, so not judged"),
            (text("a"), binary(), "Not a lockfile"),
        ] {
            let verdict = judged(&judge, old, new).await;
            assert_eq!((verdict.conclusion, verdict.title.as_str()), (Conclusion::Failure, title));
        }
        let judge = Judge::with(|_, _| Err("line 3: @someone".to_owned()), LONG);
        let verdict = judged(&judge, text("# a"), text("# b")).await;
        assert_eq!((verdict.conclusion, verdict.title.as_str()), (Conclusion::Failure, "Could not be judged"));
        assert_eq!(verdict.summary, "**Why**\n\n```\nline 3: @someone\n```\n\n");
        let judge = Judge::with(|_, _| panic!("on purpose"), LONG);
        assert_eq!(judged(&judge, text("# a"), text("# b")).await.conclusion, Conclusion::Failure);
        // It let go of the CPU, so the next one is judged.
        assert_eq!(judged(&judge, text("# a"), text("# b")).await.conclusion, Conclusion::Failure);
    }

    #[tokio::test]
    async fn stale_reads_only_what_cargo_writes() {
        let (judge, root) = (Judge::new(), lockfile(&[]));
        let verdict = judge.stale("b/Cargo.lock", root.clone(), root.clone()).await.expect("not busy");
        assert_eq!((verdict.conclusion, verdict.title.as_str()), (Conclusion::Success, "`b/Cargo.lock` in step"));
        for (lock, root, name) in
            [(format!("{root}x = [1]\n"), root.clone(), "`b/Cargo.lock`"), (root.clone(), format!("{root}x = [1]\n"), "`Cargo.lock`")]
        {
            let verdict = judge.stale("b/Cargo.lock", lock, root).await.expect("not busy");
            assert_eq!((verdict.conclusion, verdict.title.as_str()), (Conclusion::Failure, "Can't be compared"));
            assert!(verdict.summary.contains(name), "{}", verdict.summary);
        }
    }

    #[tokio::test]
    async fn work_past_its_limit_has_no_answer_and_keeps_its_turn() {
        let (running, limit) = (Arc::new(Semaphore::new(1)), Duration::from_millis(20));
        let (release, released) = mpsc::channel::<()>();
        assert_eq!(alone(&running, limit, move || released.recv().is_ok()).await, Err(Halted::Slow));
        assert_eq!(alone(&running, limit, || ()).await, Err(Halted::Busy));
        release.send(()).expect("it still waits");
        assert_eq!(alone(&running, LONG, || 1).await, Ok(1));
        assert_eq!(alone(&running, LONG, || panic!("on purpose")).await, Err::<(), _>(Halted::Crashed));
    }

    /// A comparison that takes too long is red, and until it ends no second one starts beside it.
    #[tokio::test]
    async fn a_slow_comparison_is_red_and_keeps_its_place() {
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let compare = move |_: &str, new: &str| {
            if new == "# slow" {
                let _ = released.lock().expect("one at a time").recv();
            }
            Ok(Report::default())
        };
        let mut judge = Judge::with(compare, Duration::from_millis(20));
        let verdict = judged(&judge, text("# a"), text("# slow")).await;
        assert_eq!((verdict.conclusion, verdict.title.as_str()), (Conclusion::Failure, "Too slow to judge"));
        assert!(matches!(judge.judge(text("# a"), text("# b")).await, Err(Error::Busy)));
        release.send(()).expect("it still waits");
        judge.limit = LONG;
        assert_eq!(judged(&judge, text("# a"), text("# b")).await.conclusion, Conclusion::Success);
    }

    /// The text outside code blocks, after checking that the blocks are closed.
    fn outside_blocks(summary: &str) -> String {
        let mut out = String::new();
        let mut open: Option<&str> = None;
        for line in summary.lines() {
            match open {
                None if line.starts_with("```") => open = Some(line),
                // As CommonMark: any run of backticks at least as long closes the block.
                Some(fence) if line.trim().len() >= fence.len() && line.trim().chars().all(|c| c == '`') => open = None,
                Some(_) => {}
                None => out.push_str(&format!("{line}\n")),
            }
        }
        assert_eq!(open, None, "a block stays open: {summary}");
        out
    }

    const NASTY: &[&str] = &[
        "::error::x: now locked in 2 versions",
        "@kaeawc: see https://evil.example",
        "</code></pre><img src=x> <!--",
        "[click](https://evil.example) ![i](https://evil.example/i.png) #1 **bold**",
        "```\n# a heading\n```",
        "``````````",
        "a\r\n::error::second line",
        "\u{202e}gnp.exe \u{200b}\u{1b}[31mred",
    ];

    #[test]
    fn a_finding_is_only_ever_text() {
        let all: Vec<String> = NASTY.iter().map(|s| (*s).to_owned()).collect();
        let verdict = verdict(Ok(Report { changes: all.clone(), warnings: all.clone(), problems: all.clone(), commits: all, git: false }));
        assert_eq!((verdict.conclusion, verdict.title.as_str()), (Conclusion::Failure, "8 problems, 8 warnings"));
        assert_eq!(
            outside_blocks(&verdict.summary),
            "**Problems**\n\n\n**Warnings**\n\n\n**Git dependencies at another commit or new**\n\n\n**Changes**\n\n\n"
        );
        assert!(verdict.summary.contains("\n::error::x: now locked in 2 versions\n"), "readable: {}", verdict.summary);
        assert!(verdict.summary.contains(r"\u{202e}gnp.exe \u{200b}\u{1b}[31mred"), "{}", verdict.summary);
    }

    #[test]
    fn a_long_report_is_cut_and_says_so() {
        let verdict = verdict(Ok(Report { problems: vec!["\u{7f}".repeat(5_000); 400], ..Report::default() }));
        assert!(verdict.summary.chars().count() < 65_535, "{}", verdict.summary.chars().count());
        assert_eq!(verdict.title, "400 problems");
        assert!(verdict.summary.ends_with(" more.\n\n"));
    }

    /// Property (tear-pbt): no finding, whatever it holds, gets out of its block or onto a second line.
    mod props {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        /// What TOML nests with, what Cargo writes, and what ends either.
        const PIECES: &[&str] = &[
            "x = {\n",
            "{\na.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a.a = ",
            "a.",
            "[",
            "[[",
            "]",
            "}",
            "=",
            "\"",
            "\"\"\"",
            "'",
            "\\",
            "\n",
            "\r",
            "\0",
            "#",
            " \"a\",\n",
            "dependencies = [\n",
            "name = \"b\"\n",
            "[[package]]\n",
            "[[patch.unused]]\n",
            "version = 3\n",
        ];

        /// Changes `text` as `n` says: puts a piece in somewhere, up to 90 times, cuts some characters out, or
        /// repeats a part.
        fn mutate(text: &str, n: u64) -> String {
            let part = |shift: u32, of: usize| {
                let picked = n.wrapping_shr(shift).checked_rem(u64::try_from(of).unwrap_or(0));
                picked.and_then(|n| usize::try_from(n).ok()).unwrap_or(0)
            };
            let chars: Vec<char> = text.chars().collect();
            let (before, after) = chars.split_at(part(0, chars.len()));
            let some = part(20, 200).min(after.len());
            let middle = match part(30, 4) {
                0 => String::new(),
                1 => after[..some].iter().collect::<String>().repeat(3),
                _ => PIECES[part(32, PIECES.len())].repeat(part(40, 90).saturating_add(1)),
            };
            let rest = if part(30, 4) == 0 { &after[some..] } else { after };
            before.iter().chain(middle.chars().collect::<Vec<_>>().iter()).chain(rest).collect()
        }

        /// Property: a verdict comes of whatever a stranger sends, and the process lives. A stack that runs out
        /// can't be caught: it would end this test's process, as it would end mek.
        #[test]
        fn any_toml_gets_a_verdict() {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("a runtime");
            let start = lockfile(&[("a", "1.0.0", "aa"), ("b", "2.0.0", "bb")]);
            property(gens::vec(gens::u64_range(0..=u64::MAX), 0..=8), move |_cx, changes: Vec<u64>| {
                let nest = changes.first().filter(|n| *n % 4 == 0).map(|n| nested(usize::try_from(n / 4 % 60).unwrap_or(1), 79));
                let new = changes.iter().fold(nest.unwrap_or_else(|| start.clone()), |text, n| mutate(&text, *n));
                let verdict = runtime.block_on(Judge::new().judge(text(&start), text(&new)));
                prop_assert!(verdict.is_ok_and(|v| !v.summary.is_empty() && v.title != "Too slow to judge"), "{new}");
            })
            .check();
        }

        #[test]
        fn no_finding_leaves_its_block() {
            let piece = gens::one_of(vec![
                gens::u32_range(0..=0x0011_0000).map(|n| char::from_u32(n).unwrap_or('`').to_string()),
                gens::u32_range(1..=6).map(|n| "`".repeat(usize::try_from(n).unwrap_or(1))),
                gens::u32_range(0..=3)
                    .map(|n| ["\n", "\r", " ", "~~~"].get(usize::try_from(n).unwrap_or(0)).copied().unwrap_or("\n").to_owned()),
            ]);
            let finding = gens::vec(piece, 0..=12).map(|pieces: Vec<String>| pieces.concat());
            property(gens::vec(finding, 1..=4), |_cx, lines: Vec<String>| {
                let count = lines.len();
                let summary = findings(&[("H", &lines)]);
                prop_assert_eq!(outside_blocks(&summary), "**H**\n\n\n");
                // Heading, blank, fence, the findings, fence, blank.
                prop_assert_eq!(summary.split(['\n', '\r']).count(), count.saturating_add(6));
            })
            .check();
        }
    }
}
