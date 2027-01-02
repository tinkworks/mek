//! `mek tool pgmig-lint`, what `pgmigLint()` runs (#570): `pgmig migrate lint` over a directory of migrations, which runs
//! them in the Postgres model in pgmig's binary.
//!
//! The SQL is a stranger's, and that model reads and writes the files that the process can (`COPY`) and runs a loop for as
//! long as it lasts. `mek job` runs this command as its own user, with no network and no secret in its environment; here
//! pgmig gets limits of its own, an empty environment and a directory of its own, and what it says counts only if it is one
//! whole report that agrees with its exit code.
//!
//! pgmig tells new migrations from merged ones with git, and a machine has no base. So the directory it gets is a repository
//! made here, whose one commit has the base's names, as mek sent them ([`Base`]): of a base pgmig reads which names it has
//! and which files differ, never their text. Nothing else of the change is in there, such as its `pgmig.toml`.
#![deny(clippy::arithmetic_side_effects)]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use mek_github::pgmig_lint::{Base, CONFIG, Said, git_id, is_migration, plain};
use serde_json::Value;

use super::{process, scratch_path};

/// The most memory that pgmig may map, and the largest file that the SQL may write, in bytes.
const MAX_MEMORY: u64 = 4 << 30;
const MAX_FILE: u64 = 64 << 20;

/// The most that the migrations may hold together, in bytes.
const MAX_SQL: u64 = 64 << 20;

/// The most of pgmig's answer that is read, in bytes. The SQL can write there too.
const MAX_ANSWER: u64 = 16 << 20;

/// The most findings, and bytes of pgmig's other words, in the log.
const MAX_SHOWN: usize = 200;
const MAX_WORDS: usize = 4 << 10;

/// The base's commit, by a name that no directory has.
const BASE: &str = "refs/heads/base";

/// The repository pgmig runs in, removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Scratch {
    fn new() -> anyhow::Result<Scratch> {
        let scratch = Scratch(scratch_path("mek-pgmig-lint")?);
        std::fs::create_dir(&scratch.0).with_context(|| format!("making {}", scratch.0.display()))?;
        Ok(scratch)
    }

    /// `program` here, with nothing of this process's environment but where programs are.
    fn run(&self, program: &str) -> std::process::Command {
        let mut command = process(program);
        command.current_dir(&self.0).env_clear().envs(std::env::var_os("PATH").map(|path| ("PATH", path)));
        command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").stdin(Stdio::null());
        command
    }

    fn git(&self, args: &[&str]) -> anyhow::Result<()> {
        let out = self.run("git").args(args).output().context("running git")?;
        if !out.status.success() {
            bail!("git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        }
        Ok(())
    }
}

/// The migrations directly in `dir`, by name and in order. A name that isn't UTF-8 is none that mek sends ([`differs`]).
fn migrations(dir: &Path) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
    let mut found = Vec::new();
    let mut left = MAX_SQL;
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_migration(&name) {
            continue;
        }
        let kind = entry.metadata()?;
        if !kind.is_file() {
            bail!("{} is no regular file", plain(&name));
        }
        left = left.checked_sub(kind.len()).with_context(|| format!("the migrations are over {} MiB together", MAX_SQL >> 20))?;
        found.push((name, std::fs::read(entry.path())?));
    }
    found.sort();
    Ok(found)
}

/// The first file that isn't the merge's as mek sent them: one of another name or other bytes, or one that is missing here.
fn differs<'a>(files: &'a [(String, Vec<u8>)], base: &'a Base) -> Option<&'a str> {
    let here = |name: &String| files.iter().any(|(other, _)| other == name);
    let other = files.iter().find(|(name, text)| base.files.get(name) != Some(&git_id(text))).map(|(name, _)| name);
    other.or_else(|| base.files.keys().chain(&base.new).chain(&base.edited).find(|name| !here(name))).map(String::as_str)
}

/// Makes the repository: the base's names in its commit, and the change's migrations in its files.
fn prepare(scratch: &Scratch, dir: &str, files: &[(String, Vec<u8>)], base: &Base) -> anyhow::Result<()> {
    let at = scratch.0.join(dir);
    std::fs::create_dir_all(&at).with_context(|| format!("making {}", at.display()))?;
    // A name of the base's comes from git's tree, which has no `/` in one; it is checked all the same.
    if let Some(odd) = base.gone.iter().find(|name| name.contains('/') || !is_migration(name)) {
        bail!("{} is no migration's name", plain(odd));
    }
    for (name, text) in files.iter().filter(|(name, _)| !base.new.contains(name)) {
        // The base's text isn't here. Any other than the change's own says what pgmig asks: that the file differs.
        let more: &[u8] = if base.edited.contains(name) { b"\n-- edited" } else { b"" };
        std::fs::write(at.join(name), [text.as_slice(), more].concat())?;
    }
    for name in &base.gone {
        std::fs::write(at.join(name), b"")?;
    }
    scratch.git(&["init", "--quiet", "--template=", "--initial-branch=base"])?;
    scratch.git(&["add", "--all", "--force"])?;
    scratch.git(&["-c", "user.name=mek", "-c", "user.email=mek", "commit", "--quiet", "--allow-empty", "--message=base"])?;
    for (name, text) in files.iter().filter(|(name, _)| base.new.contains(name) || base.edited.contains(name)) {
        std::fs::write(at.join(name), text)?;
    }
    for name in &base.gone {
        std::fs::remove_file(at.join(name))?;
    }
    // Outside the migrations, and no file of the change's.
    std::fs::write(scratch.0.join(CONFIG), base.config.as_deref().unwrap_or_default())?;
    Ok(())
}

/// How pgmig ended.
enum End {
    /// Its exit code (none: a signal), stdout and stderr.
    Exited(Option<i32>, Vec<u8>, Vec<u8>),
    TimedOut,
    TooMuch,
}

/// Reads at most `max` bytes of `pipe` on a thread of its own, and then closes it.
fn read(pipe: impl Read + Send + 'static, max: u64) -> mpsc::Receiver<Vec<u8>> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.take(max).read_to_end(&mut bytes);
        let _ = send.send(bytes);
    });
    receive
}

/// Runs pgmig over `dir`, for at most `limit`. `mek job` stops its own child at its time limit, which would leave a pgmig
/// that never ends: so it is stopped here, and holds none of this process's pipes.
fn pgmig(scratch: &Scratch, dir: &str, limit: Duration) -> anyhow::Result<End> {
    let mut command = if cfg!(target_os = "linux") {
        let mut limited = scratch.run("prlimit");
        limited.args([&format!("--as={MAX_MEMORY}"), &format!("--fsize={MAX_FILE}"), "--core=0", "--", "pgmig"]);
        limited
    } else {
        // No machine of mek's, but a test's.
        scratch.run("pgmig")
    };
    command.args(["--config", CONFIG, "migrate", "lint", "--dir", dir, "--shadow", "pgmem", "--git-base", BASE, "--format", "json"]);
    let started = Instant::now();
    let mut child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("running pgmig")?;
    let out = read(child.stdout.take().context("pgmig's stdout")?, MAX_ANSWER);
    let words = read(child.stderr.take().context("pgmig's stderr")?, MAX_ANSWER);
    let left = || limit.saturating_sub(started.elapsed());
    // Both close when it ends, as it starts nothing that outlives it.
    let (Ok(out), Ok(words)) = (out.recv_timeout(left()), words.recv_timeout(left())) else {
        child.kill().context("stopping pgmig")?;
        child.wait().context("waiting for pgmig")?;
        return Ok(End::TimedOut);
    };
    if [&out, &words].iter().any(|bytes| bytes.len() as u64 >= MAX_ANSWER) {
        child.kill().context("stopping pgmig")?;
        child.wait().context("waiting for pgmig")?;
        return Ok(End::TooMuch);
    }
    Ok(End::Exited(child.wait().context("waiting for pgmig")?.code(), out, words))
}

/// One finding, or where a migration can't be run.
struct Place {
    at: String,
    what: String,
    message: String,
    is_error: bool,
}

impl Place {
    fn of(value: &Value) -> Place {
        let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
        let number = |key: &str| value.get(key).and_then(Value::as_u64);
        let mut at = plain(text("file"));
        for number in [number("line"), number("col")].into_iter().map_while(|n| n) {
            at = format!("{at}:{number}");
        }
        Place { at, what: plain(text("rule")), message: one_line(text("message")), is_error: text("level") != "warn" }
    }

    fn named(&self) -> String {
        format!("{} at {}", self.what, self.at)
    }
}

/// What pgmig said, if it is one whole report that agrees with its `code`.
enum Report {
    Findings(Vec<Place>),
    /// It couldn't lint: its error's code and SQLSTATE, and where.
    Failure {
        code: String,
        sqlstate: Option<String>,
        place: Place,
    },
}

fn report(code: Option<i32>, out: &[u8]) -> Option<Report> {
    let said: Value = serde_json::from_slice(out).ok()?;
    if let Some(findings) = said.get("findings") {
        let findings: Vec<Place> = findings.as_array()?.iter().map(Place::of).collect();
        let errors = findings.iter().filter(|finding| finding.is_error).count();
        let agrees = said.get("errors")?.as_u64() == u64::try_from(errors).ok() && code == Some(i32::from(errors > 0));
        return agrees.then_some(Report::Findings(findings));
    }
    let failed = matches!(code, Some(1 | 2));
    let error = said.get("code")?.as_str()?.to_owned();
    let sqlstate = said.get("sqlstate").and_then(Value::as_str).map(plain);
    failed.then(|| Report::Failure { code: error, sqlstate, place: Place::of(&said) })
}

/// `text` of the SQL's or pgmig's on one line of the log, without control characters.
fn one_line(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(2_000).collect()
}

/// `n` of `what`.
fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// The first of `places` by name, and how many more there are.
fn first_of(places: &[&Place], what: &str) -> Option<String> {
    let first = places.first()?.named();
    Some(match places.len().saturating_sub(1) {
        0 => first,
        more => format!("{first} and {}", count(more, &format!("more {what}"))),
    })
}

/// Whether the base's `pgmig.toml` lets a migration silence a rule with `-- pgmig:nolint`: only `force = false`, said for
/// `"*"` in `[lint.rules]`, does. pgmig itself takes that as it takes no word at all, and a rule that the base forces stays
/// forced. No file, one that can't be read, or anything else there permits nothing.
fn permits_nolint(config: Option<&str>) -> bool {
    let config = config.and_then(|text| toml::from_str::<toml::Table>(text).ok());
    let force = config.as_ref().and_then(|table| table.get("lint")?.get("rules")?.get("*")?.get("force")?.as_bool());
    force == Some(false)
}

/// What the check says of `findings`, and whether it passes. `silenced` are the new and edited migrations that have a
/// `-- pgmig:nolint`.
fn judged(findings: &[Place], base: &Base, silenced: &[&str]) -> (Said, bool) {
    let nolint = silenced.len();
    // Before what pgmig found: it left out what these silence.
    if let Some(first) = silenced.first().filter(|_| !permits_nolint(base.config.as_deref())) {
        let more = match nolint.saturating_sub(1) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        let what = count(nolint, "migration");
        let title = format!("{what} with pgmig:nolint, which the base's {CONFIG} doesn't allow: {}{more}", plain(first));
        return (Said { title, warning: None, nolint }, false);
    }
    let (errors, warnings): (Vec<&Place>, Vec<&Place>) = findings.iter().partition(|finding| finding.is_error);
    if let Some(title) = first_of(&errors, "error") {
        return (Said { title, ..Said::default() }, false);
    }
    // pgmig doesn't look at these: one that was renamed could be edited with it.
    if let Some(first) = base.gone.first() {
        let more = match base.gone.len().saturating_sub(1) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        return (Said { title: format!("A merged migration is gone: {}{more}", plain(first)), ..Said::default() }, false);
    }
    let mut title = match base.new.len() {
        0 => "Passed: no new migration".to_owned(),
        new => format!("Passed: {}", count(new, "new migration")),
    };
    if nolint > 0 {
        title.push_str(&format!(", {nolint} with pgmig:nolint"));
    }
    let ignored = base.ignored.first().map(|first| match base.ignored.len() {
        1 => format!("pgmig doesn't read {}", plain(first)),
        n => format!("pgmig doesn't read {n} files, {} first", plain(first)),
    });
    let warning: Vec<String> = first_of(&warnings, "warning").into_iter().chain(ignored).collect();
    (Said { title, warning: (!warning.is_empty()).then(|| warning.join("; ")), nolint }, true)
}

/// The title for a lint that couldn't be done.
fn failed(code: &str, sqlstate: Option<&str>, place: &Place, dir: &str) -> String {
    let state = sqlstate.map_or_default(|state| format!(" (SQLSTATE {state})"));
    if place.at.starts_with(&format!("{dir}/")) {
        format!("A migration can't be run: {}{state}", place.at)
    } else if matches!(code, "config" | "usage") {
        format!("The base branch's {CONFIG} isn't valid")
    } else {
        format!("pgmig couldn't lint: {}{state}", plain(code))
    }
}

pub(super) fn run(root: &Path, dir: &str, limit: Duration, base: &str) -> anyhow::Result<i32> {
    let base: Base = serde_json::from_str(base).context("--base is not what the base has")?;
    let files = migrations(&root.join(dir))?;
    if let Some(name) = differs(&files, &base) {
        let title = format!("The migrations here aren't the merge's: {}", plain(name));
        println!("{}", Said { title, ..Said::default() }.line());
        return Ok(1);
    }
    if files.is_empty() {
        bail!("{dir} has no migration");
    }
    let scratch = Scratch::new()?;
    prepare(&scratch, dir, &files, &base)?;
    let started = Instant::now();
    let end = pgmig(&scratch, dir, limit)?;
    println!("pgmig: {} in {dir}, {} s", count(files.len(), "migration"), started.elapsed().as_secs());
    let stopped = |title: String| (Said { title, ..Said::default() }, false);
    let (said, passed) = match end {
        End::TimedOut => stopped(format!("Stopped after {} s: the migrations didn't end", limit.as_secs())),
        End::TooMuch => stopped("Stopped: the migrations wrote too much".to_owned()),
        End::Exited(code, out, words) => match report(code, &out) {
            Some(Report::Findings(findings)) => {
                for finding in findings.iter().take(MAX_SHOWN) {
                    let level = if finding.is_error { "error" } else { "warning" };
                    println!("  {}: {level} [{}]: {}", finding.at, finding.what, finding.message);
                }
                // The title names the first, and may be cut before it.
                for ignored in base.ignored.iter().take(MAX_SHOWN) {
                    println!("  pgmig doesn't read {}", plain(ignored));
                }
                // pgmig takes a directive only from a comment that has these words, so none is without them.
                let silences = |(name, text): &&(String, Vec<u8>)| {
                    (base.new.contains(name) || base.edited.contains(name)) && String::from_utf8_lossy(text).contains("pgmig:nolint")
                };
                let silenced: Vec<&str> = files.iter().filter(silences).map(|(name, _)| name.as_str()).collect();
                if !silenced.is_empty() && !permits_nolint(base.config.as_deref()) {
                    println!("  To allow -- pgmig:nolint, the base's {CONFIG} needs, under [lint.rules]: \"*\" = {{ force = false }}");
                }
                judged(&findings, &base, &silenced)
            }
            Some(Report::Failure { code, sqlstate, place }) => {
                println!("  {}: {}", plain(&code), place.message);
                stopped(failed(&code, sqlstate.as_deref(), &place, dir))
            }
            None => {
                let words = String::from_utf8_lossy(words.get(..MAX_WORDS).unwrap_or(&words)).into_owned();
                for line in words.lines() {
                    println!("  {}", one_line(line));
                }
                stopped(match code {
                    None if words.contains("memory allocation of") => {
                        format!("Stopped: the migrations need more than {} GiB of memory", MAX_MEMORY >> 30)
                    }
                    None => "pgmig was stopped by a signal".to_owned(),
                    Some(code) => format!("pgmig gave no report that can be read, and exit code {code}"),
                })
            }
        },
    };
    println!("{}", said.line());
    Ok(i32::from(!passed))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAN: &str = r#"{"findings":[],"errors":0,"warnings":0}"#;

    fn finding(level: &str) -> String {
        format!(r#"{{"file":"m/2_b.sql","line":3,"col":1,"rule":"a/b","level":"{level}","message":"x\ny"}}"#)
    }

    /// The SQL can write to pgmig's stdout (`COPY … TO '/dev/stdout'`): only one report that the exit code agrees with counts.
    #[test]
    fn a_report_that_the_sql_wrote_to_is_none() {
        assert!(report(Some(0), CLEAN.as_bytes()).is_some());
        let errors = format!(r#"{{"findings":[{}],"errors":1,"warnings":0}}"#, finding("error"));
        assert!(report(Some(1), errors.as_bytes()).is_some());
        for (code, out) in [
            (Some(0), format!("{CLEAN}{CLEAN}")),
            (Some(0), format!("x{CLEAN}")),
            (Some(0), format!(r#"{{"findings":[],"errors":0,"warnings":0,"x":{CLEAN}"#)),
            (Some(0), errors),
            (Some(0), format!(r#"{{"findings":[{}],"errors":0,"warnings":0}}"#, finding("error"))),
            (Some(0), format!(r#"{{"findings":[{}],"errors":0,"warnings":0}}"#, finding("new level"))),
            (Some(0), r#"{"code":"load","message":"x"}"#.to_owned()),
            (Some(1), CLEAN.to_owned()),
            (None, CLEAN.to_owned()),
            (Some(0), String::new()),
        ] {
            assert!(report(code, out.as_bytes()).is_none(), "{code:?} {out}");
        }
    }

    #[test]
    fn only_the_merges_own_files_are_linted() {
        let files = |files: &[(&str, &str)]| -> Vec<(String, Vec<u8>)> {
            files.iter().map(|(name, text)| ((*name).to_owned(), text.as_bytes().to_vec())).collect()
        };
        let sent = files(&[("1_a.sql", "a"), ("2_b.sql", "b")]);
        let base = Base {
            files: sent.iter().map(|(name, text)| (name.clone(), git_id(text))).collect(),
            new: vec!["2_b.sql".to_owned()],
            ..Base::default()
        };
        assert_eq!(differs(&sent, &base), None);
        for (here, name) in [
            (files(&[("1_a.sql", "a")]), "2_b.sql"),
            (files(&[("1_a.sql", "a"), ("2_b.sql", "B")]), "2_b.sql"),
            (files(&[("1_a.sql", "a"), ("2_b.sql", "b"), ("3_\u{fffd}.sql", "c")]), "3_\u{fffd}.sql"),
            (Vec::new(), "1_a.sql"),
        ] {
            assert_eq!(differs(&here, &base), Some(name));
        }
        let unnamed = Base { new: vec!["9_z.sql".to_owned()], ..base };
        assert_eq!(differs(&sent, &unnamed), Some("9_z.sql"));
    }

    #[test]
    fn only_the_bases_own_word_allows_a_nolint() {
        for allows in [
            "[lint.rules]\n\"*\" = { force = false }",
            "[lint.rules.\"*\"]\nforce = false",
            "lint = { rules = { \"*\" = { level = \"error\", force = false } } }",
        ] {
            assert!(permits_nolint(Some(allows)), "{allows}");
        }
        assert!(!permits_nolint(None));
        for refuses in [
            "",
            "not toml [",
            "[lint.rules]\n\"*\" = \"warn\"",
            "[lint.rules]\n\"*\" = { level = \"warn\" }",
            "[lint.rules]\n\"*\" = { force = true }",
            "[lint.rules]\n\"*\" = { force = \"false\" }",
            "[lint.rules]\n\"destructive/drop-table\" = { force = false }",
            "[lint.rules]\n\"*/*\" = { force = false }",
            "[env.dev.lint.rules]\n\"*\" = { force = false }",
            "# \"*\" = { force = false }",
        ] {
            assert!(!permits_nolint(Some(refuses)), "{refuses}");
        }
    }

    #[test]
    fn a_title_says_what_and_where() {
        let places = |levels: &[&str]| -> Vec<Place> {
            levels.iter().map(|level| Place::of(&serde_json::from_str(&finding(level)).expect("JSON"))).collect()
        };
        let base = Base { new: vec!["2_b.sql".to_owned()], ..Base::default() };
        let said = |levels: &[&str], base: &Base, silenced: &[&str]| {
            let (said, passed) = judged(&places(levels), base, silenced);
            (said.title, said.warning, passed)
        };
        let passed = "Passed: 1 new migration".to_owned();
        assert_eq!(said(&["warn", "error", "error"], &base, &[]), ("a/b at m/2_b.sql:3:1 and 1 more error".to_owned(), None, false));
        assert_eq!(said(&["warn"], &base, &[]), (passed.clone(), Some("a/b at m/2_b.sql:3:1".to_owned()), true));
        let permits = Base { config: Some("[lint.rules]\n\"*\" = { force = false }\n".to_owned()), ..base.clone() };
        assert_eq!(said(&[], &permits, &["2_b.sql"]), (format!("{passed}, 1 with pgmig:nolint"), None, true));
        let gone = Base { gone: vec!["1_a.sql".to_owned()], ..Base::default() };
        assert_eq!(said(&["warn"], &gone, &[]), ("A merged migration is gone: 1_a.sql".to_owned(), None, false));
        let ignored = Base { ignored: vec![".1_a.sql".to_owned()], ..Base::default() };
        assert_eq!(said(&[], &ignored, &[]).1, Some("pgmig doesn't read .1_a.sql".to_owned()));
        // A file that pgmig passes over, which alone only warns, changes nothing for a nolint that the base doesn't allow.
        let refused = "2 migrations with pgmig:nolint, which the base's pgmig.toml doesn't allow: 2_b.sql and 1 more";
        assert_eq!(said(&["warn"], &ignored, &["2_b.sql", "3_c.sql"]), (refused.to_owned(), None, false));
        let (both, passes) = judged(&[], &Base { ignored: ignored.ignored.clone(), ..permits }, &["2_b.sql"]);
        assert_eq!((both.nolint, both.warning.is_some(), passes), (1, true, true), "told() has both to put in the title");
        assert_eq!(places(&["warn"])[0].message, "x y");
        let place = |file: &str| Place { at: file.to_owned(), what: String::new(), message: String::new(), is_error: true };
        assert_eq!(failed("load", Some("42P01"), &place("m/2_b.sql:1:1"), "m"), "A migration can't be run: m/2_b.sql:1:1 (SQLSTATE 42P01)");
        assert_eq!(failed("usage", None, &place(""), "m"), "The base branch's pgmig.toml isn't valid");
        assert_eq!(failed("io", None, &place(""), "m"), "pgmig couldn't lint: io");
    }
}
