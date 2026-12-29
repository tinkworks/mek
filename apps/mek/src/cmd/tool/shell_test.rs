//! `mek tool shell-test`: a repository's shell script tests, several at once, each with its time.
//!
//! Which scripts don't run here and which start first can be in files of the repository's, the ones its own runner
//! reads, so the two can't differ. An entry for a script that is gone fails the run, so a list can't rot.

use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context as _, bail};

use super::{Ran, glob, timed, walk};

/// Where the image keeps the scripts that stand in for the programs of packages a repository doesn't name
/// (ci/machine/unnamed-package.sh): `/usr/bin` links to them, so a link that ends here is no tool.
const UNNAMED: &str = "/opt/mek/unnamed";

/// The most bytes of a script's output the log keeps, its end: a passed one's, and a failed one's. mek keeps the first 8 MiB
/// of a job's log, and what failed is at its end.
const PASSED_OUTPUT: usize = 64 << 10;
const FAILED_OUTPUT: usize = 512 << 10;

/// What to run.
pub(super) struct Scripts<'a> {
    pub root: &'a Path,
    pub patterns: &'a [String],
    pub exclude: &'a [String],
    pub exclude_file: Option<&'a str>,
    pub first_file: Option<&'a str>,
}

/// Runs them and prints the log: 0 when each passed, 1 when one failed or lacked a tool, 2 when they couldn't be
/// checked (no script to run, a list that is missing or wrong).
#[expect(clippy::unnecessary_wraps, reason = "as every command of `mek tool`")]
pub(super) fn run(scripts: &Scripts<'_>) -> anyhow::Result<i32> {
    let mut log = Vec::new();
    let code = check(scripts, &mut log).unwrap_or_else(|e| {
        log.push(format!("mek tool shell-test: couldn't check: {e:#}"));
        2
    });
    println!("{}", log.join("\n"));
    Ok(code)
}

/// [`run`], its lines added to `log`.
fn check(scripts: &Scripts<'_>, log: &mut Vec<String>) -> anyhow::Result<i32> {
    let Chosen { files, left_out, not_first } = choose(scripts)?;
    if !left_out.is_empty() {
        log.push(format!("left out: {} ({})", left_out.len(), left_out.join(", ")));
    }
    if !not_first.is_empty() {
        let file = scripts.first_file.unwrap_or_default();
        log.push(format!("in {file} but not run (left out, or no glob matches): {}", not_first.join(", ")));
    }
    if files.is_empty() {
        log.push("mek tool shell-test: no script to run".to_owned());
        return Ok(2);
    }
    let total = files.len();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let (mut ready, mut failed) = (Vec::new(), Vec::new());
    for file in files {
        let text = std::fs::read(scripts.root.join(&file)).with_context(|| format!("reading {file}"))?;
        let mut missing = needs(&String::from_utf8_lossy(&text));
        missing.retain(|tool| !on(&path, tool, Path::new(UNNAMED)));
        if missing.is_empty() {
            ready.push(file);
        } else {
            failed.push(format!("{file} (not run: it needs {}, not on this machine)", missing.join(", ")));
        }
    }
    // Several at once, as a repository's own runner does: each test makes its own scratch.
    let ran = timed(scripts.root, ready.iter().map(|f| vec!["bash".to_owned(), f.clone()]).collect())?;
    let mut ran: Vec<(&String, &Ran)> = ready.iter().zip(&ran).collect();
    // The failed ones last: a check shows its log's end.
    ran.sort_by_key(|(_, ran)| !ran.status.success());
    let mut passed = 0_usize;
    for (file, Ran { status, said, took }) in &ran {
        let took = took.as_secs_f64();
        let most = if status.success() { PASSED_OUTPUT } else { FAILED_OUTPUT };
        if status.success() {
            passed = passed.saturating_add(1);
            log.push(format!("== {file} ({took:.1} s)"));
        } else {
            log.push(format!("== {file} ({took:.1} s, {status})"));
            failed.push(format!("{file} ({status})"));
        }
        if !said.is_empty() {
            log.push(end(said.strip_suffix('\n').unwrap_or(said), most));
        }
    }
    ran.sort_by_key(|(_, ran)| std::cmp::Reverse(ran.took));
    let slowest: Vec<String> = ran.iter().take(5).map(|(file, ran)| format!("{file} {:.1} s", ran.took.as_secs_f64())).collect();
    if !slowest.is_empty() {
        log.push(format!("slowest: {}", slowest.join(", ")));
    }
    // The count again: a check shows its log's end, without the names above.
    let out = if left_out.is_empty() { String::new() } else { format!(", {} left out", left_out.len()) };
    log.push(format!("{passed} of {total} passed{out}"));
    if failed.is_empty() {
        return Ok(0);
    }
    log.push(format!("failed: {}", failed.join(", ")));
    Ok(1)
}

/// The last `most` bytes of `said`, from the start of a line where there is one, and a line that says how much is gone.
fn end(said: &str, most: usize) -> String {
    let Some(from) = said.len().checked_sub(most).filter(|&from| from > 0) else { return said.to_owned() };
    let from = said.ceil_char_boundary(from);
    let from = said[from..].find('\n').map_or(from, |at| from.saturating_add(at).saturating_add(1));
    format!("[{from} bytes of its output left out]\n{}", &said[from..])
}

/// Which scripts run, and which don't though a glob or a list names them.
struct Chosen {
    /// In the order they start: the listed ones in their order, then the others by name.
    files: Vec<String>,
    /// What a glob matches and `exclude` or `exclude_file` drops.
    left_out: Vec<String>,
    /// The entries of `first_file` that aren't in `files`.
    not_first: Vec<String>,
}

fn choose(scripts: &Scripts<'_>) -> anyhow::Result<Chosen> {
    let default = ["scripts/*.test.sh".to_owned()];
    let patterns = if scripts.patterns.is_empty() { &default[..] } else { scripts.patterns };
    let excluded = listed(scripts.root, scripts.exclude_file)?;
    let mut first = listed(scripts.root, scripts.first_file)?;
    let (mut files, mut left_out) = (Vec::new(), Vec::new());
    walk(scripts.root, scripts.root, &mut |path| {
        if patterns.iter().any(|p| glob(p, path)) {
            let out = scripts.exclude.iter().any(|p| glob(p, path)) || excluded.iter().any(|p| p == path);
            if out { &mut left_out } else { &mut files }.push(path.to_owned());
        }
    })?;
    left_out.sort();
    files.sort_by_cached_key(|file| (first.iter().position(|f| f == file).unwrap_or(usize::MAX), file.clone()));
    first.retain(|entry| !files.contains(entry));
    Ok(Chosen { files, left_out, not_first: first })
}

/// The paths `file` lists, each a file of the repository's by its plain path from the root: another spelling of it
/// would match no script.
fn listed(root: &Path, file: Option<&str>) -> anyhow::Result<Vec<String>> {
    let Some(file) = file else { return Ok(Vec::new()) };
    let text = std::fs::read_to_string(root.join(file)).with_context(|| format!("reading {file}"))?;
    let entry = |line: &str| line.split(['#', '|']).next().unwrap_or_default().trim().to_owned();
    let paths: Vec<String> = text.lines().map(entry).filter(|path| !path.is_empty()).collect();
    for path in &paths {
        if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
            bail!("{file}: `{path}` isn't a plain path from the repository's root, as `scripts/test-x.sh` is");
        }
        if !root.join(path).is_file() {
            bail!("{file}: `{path}` doesn't exist: delete the entry");
        }
    }
    Ok(paths)
}

/// The tools a script says it needs: `# needs: TOOL...` in a comment above its first command, apart by spaces or
/// commas.
fn needs(script: &str) -> Vec<String> {
    let head = script.lines().map(str::trim).take_while(|line| line.is_empty() || line.starts_with('#'));
    let named = head.filter_map(|line| {
        let (word, tools) = line.trim_start_matches('#').split_once(':')?;
        word.trim().eq_ignore_ascii_case("needs").then_some(tools)
    });
    named.flat_map(|tools| tools.split([' ', ',', '\t'])).filter(|tool| !tool.is_empty()).map(str::to_owned).collect()
}

/// Whether the program the shell finds on `path` for `tool` is there, and isn't one of `unnamed`'s stand-ins.
fn on(path: &OsStr, tool: &str, unnamed: &Path) -> bool {
    let found = std::env::split_paths(path).map(|dir| dir.join(tool)).find(|file| runs(file));
    found.is_some_and(|file| !std::fs::canonicalize(file).is_ok_and(|at| at.starts_with(unnamed)))
}

#[cfg(unix)]
fn runs(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(file).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runs(file: &Path) -> bool {
    file.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The code and the log of `scripts/**/test-*.sh` of `root`, with the lists `exclude_file` and `first_file`.
    fn run_in(root: &Path, exclude: &[&str], exclude_file: Option<&str>, first_file: Option<&str>) -> (i32, Vec<String>) {
        let patterns = ["scripts/**/test-*.sh".to_owned()];
        let exclude: Vec<String> = exclude.iter().map(|&e| e.to_owned()).collect();
        let scripts = Scripts { root, patterns: &patterns, exclude: &exclude, exclude_file, first_file };
        let mut log = Vec::new();
        let code = check(&scripts, &mut log);
        assert_eq!(run(&scripts).expect("a code"), *code.as_ref().unwrap_or(&2), "an error is `couldn't check`");
        (
            code.unwrap_or_else(|e| {
                log.push(format!("{e:#}"));
                2
            }),
            log,
        )
    }

    fn write(root: &Path, name: &str, text: &str) {
        let file = root.join(name);
        std::fs::create_dir_all(file.parent().expect("a directory")).expect("dirs");
        std::fs::write(file, text).expect("write");
    }

    /// `log` without its times: `(1.2 s` becomes `(T`, and the `slowest:` line, whose order is the times', its names sorted.
    fn timeless(log: &[String]) -> Vec<String> {
        let time = |word: &str| word.trim_start_matches('(').parse::<f64>().is_ok() && word.contains('.');
        let line = |line: &String| {
            let words: Vec<&str> = line.split(' ').collect();
            let mut out: Vec<String> = Vec::new();
            for word in words {
                out.push(if time(word) { word.replace(|c: char| c.is_ascii_digit() || c == '.', "") + "T" } else { word.to_owned() });
            }
            let out = out.join(" ");
            let Some(names) = out.strip_prefix("slowest: ") else { return out };
            let mut names: Vec<&str> = names.split(", ").collect();
            names.sort_unstable();
            format!("slowest: {}", names.join(", "))
        };
        log.iter().map(line).collect()
    }

    #[test]
    fn long_output_keeps_its_end() {
        assert_eq!(end("one\ntwo", 7), "one\ntwo");
        assert_eq!(end("one\ntwo\nthree", 7), "[8 bytes of its output left out]\nthree", "from the start of a line");
        assert_eq!(end("aé", 1), "[3 bytes of its output left out]\n");
        assert_eq!(end("abcdef", 2), "[4 bytes of its output left out]\nef", "one long line");
        let scratch = mek_testkit::Scratch::new("tool-shell-test-long");
        write(scratch.path(), "scripts/test-long.sh", "head -c 200000 /dev/zero | tr '\\0' x\necho; echo last\n");
        let (code, log) = run_in(scratch.path(), &[], None, None);
        assert!(code == 0 && log[1].len() < PASSED_OUTPUT + 100 && log[1].ends_with("last"), "{}", log[1].len());
    }

    #[test]
    fn the_log_has_the_failures_last_the_times_and_a_total_that_counts_a_missing_tool() {
        let scratch = mek_testkit::Scratch::new("tool-shell-test");
        let root = scratch.path();
        write(root, "scripts/ci/test-ok.sh", "echo fine\n");
        write(root, "target/scripts/test-skipped.sh", "exit 1\n");
        let (code, log) = run_in(root, &[], None, None);
        assert_eq!(code, 0);
        assert_eq!(timeless(&log), ["== scripts/ci/test-ok.sh (T s)", "fine", "slowest: scripts/ci/test-ok.sh T s", "1 of 1 passed"]);
        write(root, "scripts/a/test-bad.sh", "printf broken\nexit 3\n");
        write(root, "scripts/a/test-needs.sh", "# needs: no-such-tool-here\n");
        let (code, log) = run_in(root, &[], None, None);
        assert_eq!(code, 1);
        assert_eq!(
            timeless(&log),
            [
                "== scripts/ci/test-ok.sh (T s)",
                "fine",
                "== scripts/a/test-bad.sh (T s, exit status: 3)",
                "broken",
                "slowest: scripts/a/test-bad.sh T s, scripts/ci/test-ok.sh T s",
                "1 of 3 passed",
                "failed: scripts/a/test-needs.sh (not run: it needs no-such-tool-here, not on this machine), scripts/a/test-bad.sh (exit status: 3)",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_script_a_signal_ended_fails_with_the_signal() {
        let scratch = mek_testkit::Scratch::new("tool-shell-test-signal");
        write(scratch.path(), "scripts/test-killed.sh", "kill -9 $$\n");
        let (code, log) = run_in(scratch.path(), &[], None, None);
        assert_eq!(code, 1);
        assert!(log.last().is_some_and(|l| l.starts_with("failed: scripts/test-killed.sh (signal: 9")), "{log:#?}");
    }

    #[test]
    fn what_is_left_out_is_in_the_log() {
        let scratch = mek_testkit::Scratch::new("tool-shell-test-exclude");
        let root = scratch.path();
        write(root, "scripts/test-ok.sh", "exit 0\n");
        write(root, "scripts/test-bad.sh", "exit 3\n");
        write(root, "scripts/test-worse.sh", "exit 4\n");
        write(root, "scripts/other.sh", "exit 5\n");
        write(root, "out.txt", "# path|where|why\r\n\r\nscripts/test-bad.sh|ci.yml|needs a build\r\n");
        write(root, "first.txt", "scripts/test-bad.sh\nscripts/test-ok.sh\nscripts/other.sh\n");
        let (code, log) = run_in(root, &["scripts/test-w*.sh"], Some("out.txt"), Some("first.txt"));
        assert_eq!(code, 0, "{log:#?}");
        assert_eq!(
            log[..2],
            [
                "left out: 2 (scripts/test-bad.sh, scripts/test-worse.sh)",
                "in first.txt but not run (left out, or no glob matches): scripts/test-bad.sh, scripts/other.sh"
            ]
        );
        let (code, log) = run_in(root, &["scripts/**"], None, None);
        assert_eq!(code, 2, "nothing left to run is no pass");
        assert!(log[0].starts_with("left out: 3 ("), "{log:#?}");
    }

    #[test]
    fn a_list_that_is_missing_or_wrong_is_no_answer() {
        let scratch = mek_testkit::Scratch::new("tool-shell-test-lists");
        let root = scratch.path();
        write(root, "scripts/test-ok.sh", "exit 0\n");
        for (empty, text) in [("nothing.txt", ""), ("comments.txt", "# none yet\r\n\r\n")] {
            write(root, empty, text);
            assert_eq!(run_in(root, &[], Some(empty), Some(empty)).0, 0, "{empty}");
        }
        let absolute = root.join("scripts/test-ok.sh");
        for entry in ["./scripts/test-ok.sh", "scripts/../scripts/test-ok.sh", "scripts//test-ok.sh", absolute.to_str().expect("a path")] {
            write(root, "list.txt", &format!("{entry}|a|b\r\n"));
            for (out, first) in [(Some("list.txt"), None), (None, Some("list.txt"))] {
                let (code, log) = run_in(root, &[], out, first);
                assert_eq!(code, 2, "{entry}");
                assert!(log[0].starts_with(&format!("list.txt: `{entry}` isn't a plain path")), "{log:#?}");
            }
        }
        write(root, "list.txt", "scripts/test-gone.sh\n");
        assert_eq!(
            run_in(root, &[], Some("list.txt"), None),
            (2, vec!["list.txt: `scripts/test-gone.sh` doesn't exist: delete the entry".to_owned()])
        );
        assert_eq!(run_in(root, &[], None, Some("none.txt")).0, 2, "no such list");
    }

    #[test]
    fn the_listed_scripts_start_first_in_their_order() {
        let scratch = mek_testkit::Scratch::new("tool-shell-test-first");
        let root = scratch.path();
        write(root, "first.txt", "# slow\nscripts/test-c.sh # 40 s\nscripts/test-b.sh\n");
        for name in ["a", "b", "c"] {
            write(root, &format!("scripts/test-{name}.sh"), "exit 0\n");
        }
        let patterns = ["scripts/test-*.sh".to_owned()];
        let scripts = Scripts { root, patterns: &patterns, exclude: &[], exclude_file: None, first_file: Some("first.txt") };
        let chosen = choose(&scripts).expect("a list");
        assert_eq!(chosen.files, ["scripts/test-c.sh", "scripts/test-b.sh", "scripts/test-a.sh"]);
        assert_eq!(chosen.not_first, Vec::<String>::new());
    }

    #[test]
    fn a_script_without_a_tool_it_needs_fails_and_doesnt_run() {
        let scratch = mek_testkit::Scratch::new("tool-shell-test-needs");
        let root = scratch.path();
        write(root, "scripts/test-needs.sh", "#!/usr/bin/env bash\n\n# needs: sh, no-such-tool-here\ntouch ran\n");
        let (code, log) = run_in(root, &[], None, None);
        assert_eq!(code, 1);
        assert_eq!(log, ["0 of 1 passed", "failed: scripts/test-needs.sh (not run: it needs no-such-tool-here, not on this machine)"]);
        assert!(!root.join("ran").exists(), "a script that skips itself would pass");
    }

    #[cfg(unix)]
    #[test]
    fn a_tool_is_a_program_that_runs_and_no_stand_in_for_a_package() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = mek_testkit::Scratch::new("tool-shell-test-tools");
        let root = &std::fs::canonicalize(scratch.path()).expect("the scratch");
        let unnamed = root.join("unnamed");
        let path = std::env::join_paths([root.join("bin"), root.join("later")]).expect("a PATH");
        write(root, "bin/ffmpeg", "#!/bin/sh\n");
        assert!(!on(&path, "ffmpeg", &unnamed), "a file that can't be run");
        let make = |name: &str| {
            write(root, name, "#!/bin/sh\n");
            std::fs::set_permissions(root.join(name), std::fs::Permissions::from_mode(0o755)).expect("chmod");
        };
        make("bin/ffmpeg");
        assert!(on(&path, "ffmpeg", &unnamed));
        make("unnamed/nasm");
        make("later/nasm");
        std::os::unix::fs::symlink(unnamed.join("nasm"), root.join("bin/nasm")).expect("link");
        assert!(!on(&path, "nasm", &unnamed), "the shell finds the stand-in first");
        assert!(!on(&path, "mold", &unnamed));
    }

    #[test]
    fn needs_are_read_above_the_first_command_only() {
        let script = "#!/bin/sh\r\n\r\n# Tests x: y.\r\n#needs: git, jq\r\n\r\n  # Needs: python3\r\nset -e\r\n# needs: later\r\n";
        assert_eq!(needs(script), ["git", "jq", "python3"]);
        assert_eq!(needs("printf '# needs: fixture'\n"), Vec::<String>::new());
    }
}
