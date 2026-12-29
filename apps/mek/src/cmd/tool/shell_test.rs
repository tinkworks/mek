//! `mek tool shell-test`: a repository's shell script tests, several at once, each with its time.
//!
//! Which scripts don't run here and which start first can be in files of the repository's, the ones its own runner
//! reads, so the two can't differ. An entry for a script that is gone fails the run, so a list can't rot.

use std::ffi::{OsStr, OsString};
use std::path::Path;

use anyhow::{Context as _, bail};

use super::{Ran, glob, parallel_on, walk};

/// Programs of the machine image that only these scripts see, after everything on `PATH` (ci/machine/Dockerfile): a
/// JDK where Bazel or Gradle would find it could change what a build uses.
pub(super) const TOOLS: &str = "/opt/mek/shell-test-tools";

/// What to run.
pub(super) struct Scripts<'a> {
    pub root: &'a Path,
    pub patterns: &'a [String],
    pub exclude: &'a [String],
    pub exclude_file: Option<&'a str>,
    pub first_file: Option<&'a str>,
    /// [`TOOLS`], or a test's.
    pub tools: &'a Path,
}

/// Runs them: 0 when each passed, 1 when one failed or lacked a tool, 2 when there is nothing to run.
pub(super) fn run(scripts: &Scripts<'_>) -> anyhow::Result<i32> {
    let files = in_order(scripts)?;
    if files.is_empty() {
        println!("mek tool shell-test: no script to run");
        return Ok(2);
    }
    let path = path_with(scripts.tools, std::env::var_os("PATH").as_deref())?;
    let (mut ready, mut failed) = (Vec::new(), Vec::new());
    for file in files {
        let text = std::fs::read(scripts.root.join(&file)).with_context(|| format!("reading {file}"))?;
        let missing: Vec<String> = needs(&String::from_utf8_lossy(&text)).into_iter().filter(|tool| !on(&path, tool)).collect();
        if missing.is_empty() {
            ready.push(file);
        } else {
            failed.push(format!("{file} (not run: it needs {}, not on this machine)", missing.join(", ")));
        }
    }
    // Several at once, as a repository's own runner does: each test makes its own scratch.
    let ran = parallel_on(scripts.root, ready.iter().map(|f| vec!["bash".to_owned(), f.clone()]).collect(), Some(&path))?;
    // The failed ones last: a check shows its log's end.
    let of = |passed: bool| ready.iter().zip(&ran).filter(move |(_, ran)| ran.passed == passed);
    for (file, Ran { said, took, .. }) in of(true).chain(of(false)) {
        println!("== {file} ({:.1} s)", took.as_secs_f64());
        print!("{said}");
        if !said.is_empty() && !said.ends_with('\n') {
            println!();
        }
    }
    failed.extend(of(false).map(|(file, _)| file.clone()));
    let mut slowest: Vec<(&String, &Ran)> = ready.iter().zip(&ran).collect();
    slowest.sort_by_key(|(_, ran)| std::cmp::Reverse(ran.took));
    let slowest: Vec<String> = slowest.iter().take(5).map(|(file, ran)| format!("{file} {:.1} s", ran.took.as_secs_f64())).collect();
    println!("slowest: {}", slowest.join(", "));
    println!("{} of {} passed", of(true).count(), ran.len().saturating_add(failed.len()).saturating_sub(of(false).count()));
    if failed.is_empty() {
        return Ok(0);
    }
    println!("failed: {}", failed.join(", "));
    Ok(1)
}

/// The scripts to run, in the order they start: the listed ones in their order, then the others by name.
fn in_order(scripts: &Scripts<'_>) -> anyhow::Result<Vec<String>> {
    let default = ["scripts/*.test.sh".to_owned()];
    let patterns = if scripts.patterns.is_empty() { &default[..] } else { scripts.patterns };
    let left_out = listed(scripts.root, scripts.exclude_file)?;
    let first = listed(scripts.root, scripts.first_file)?;
    let mut files = Vec::new();
    walk(scripts.root, scripts.root, &mut |path| {
        let out = scripts.exclude.iter().any(|p| glob(p, path)) || left_out.iter().any(|p| p == path);
        if !out && patterns.iter().any(|p| glob(p, path)) {
            files.push(path.to_owned());
        }
    })?;
    files.sort_by_cached_key(|file| (first.iter().position(|f| f == file).unwrap_or(usize::MAX), file.clone()));
    Ok(files)
}

/// The paths `file` lists, each a file of the repository's.
fn listed(root: &Path, file: Option<&str>) -> anyhow::Result<Vec<String>> {
    let Some(file) = file else { return Ok(Vec::new()) };
    let text = std::fs::read_to_string(root.join(file)).with_context(|| format!("reading {file}"))?;
    let entry = |line: &str| line.split(['#', '|']).next().unwrap_or_default().trim().to_owned();
    let paths: Vec<String> = text.lines().map(entry).filter(|path| !path.is_empty()).collect();
    if let Some(gone) = paths.iter().find(|path| !root.join(path).is_file()) {
        bail!("{file}: {gone} doesn't exist: delete the entry");
    }
    Ok(paths)
}

/// The tools a script says it needs: `# needs: TOOL...` in the comment at its top, apart by spaces or commas.
fn needs(script: &str) -> Vec<String> {
    let top = script.lines().take_while(|line| line.starts_with('#'));
    let named = top.filter_map(|line| line.strip_prefix("# needs:"));
    named.flat_map(|tools| tools.split([' ', ',', '\t'])).filter(|tool| !tool.is_empty()).map(str::to_owned).collect()
}

/// `path` with the directory `tools` at its end.
fn path_with(tools: &Path, path: Option<&OsStr>) -> anyhow::Result<OsString> {
    let dirs = path.map(std::env::split_paths).into_iter().flatten().chain([tools.to_path_buf()]);
    std::env::join_paths(dirs).context("PATH")
}

/// Whether `path` has a program `tool`, as the shell would find it.
fn on(path: &OsStr, tool: &str) -> bool {
    std::env::split_paths(path).any(|dir| runs(&dir.join(tool)))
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

    /// Runs `scripts/**/test-*.sh` of `root` with the lists `exclude_file` and `first_file`.
    fn run_in(root: &Path, exclude: &[String], exclude_file: Option<&str>, first_file: Option<&str>) -> anyhow::Result<i32> {
        let patterns = ["scripts/**/test-*.sh".to_owned()];
        run(&Scripts { root, patterns: &patterns, exclude, exclude_file, first_file, tools: &root.join("tools") })
    }

    fn write(root: &Path, name: &str, text: &str) {
        let file = root.join(name);
        std::fs::create_dir_all(file.parent().expect("a directory")).expect("dirs");
        std::fs::write(file, text).expect("write");
    }

    #[test]
    fn runs_each_match_and_says_when_one_fails() {
        let scratch = mek_testkit::Scratch::new("tool-shell-test");
        let root = scratch.path();
        write(root, "scripts/ci/test-ok.sh", "exit 0\n");
        write(root, "target/scripts/test-skipped.sh", "exit 1\n");
        assert_eq!(run_in(root, &[], None, None).expect("ran"), 0);
        write(root, "scripts/test-bad.sh", "exit 3\n");
        assert_eq!(run_in(root, &[], None, None).expect("ran"), 1);
        assert_eq!(run_in(root, &["scripts/test-bad.sh".to_owned()], None, None).expect("ran"), 0);
        let all = ["scripts/**".to_owned()];
        assert_eq!(run_in(root, &all, None, None).expect("ran"), 2, "nothing left to run is no pass");
    }

    #[test]
    fn a_file_of_the_repositorys_names_the_scripts_left_out() {
        let scratch = mek_testkit::Scratch::new("tool-shell-test-exclude");
        let root = scratch.path();
        write(root, "scripts/test-ok.sh", "exit 0\n");
        write(root, "scripts/test-bad.sh", "exit 3\n");
        write(root, "out.txt", "# path|where|why\n\nscripts/test-bad.sh|ci.yml|needs a build\n");
        assert_eq!(run_in(root, &[], Some("out.txt"), None).expect("ran"), 0);
        write(root, "out.txt", "scripts/test-bad.sh|a|b\nscripts/test-gone.sh|a|b\n");
        let gone = run_in(root, &[], Some("out.txt"), None).expect_err("an entry for no file");
        assert!(gone.to_string().contains("scripts/test-gone.sh"), "{gone:#}");
        assert!(run_in(root, &[], Some("none.txt"), None).is_err(), "no such list");
    }

    #[test]
    fn the_listed_scripts_start_first_in_their_order() {
        let scratch = mek_testkit::Scratch::new("tool-shell-test-first");
        let root = scratch.path();
        write(root, "first.txt", "# slow\nscripts/test-c.sh # 40 s\nscripts/test-b.sh\nscripts/other.sh\n");
        write(root, "scripts/other.sh", "exit 9\n");
        for name in ["a", "b", "c"] {
            write(root, &format!("scripts/test-{name}.sh"), "exit 0\n");
        }
        let patterns = ["scripts/test-*.sh".to_owned()];
        let scripts = Scripts {
            root,
            patterns: &patterns,
            exclude: &[],
            exclude_file: None,
            first_file: Some("first.txt"),
            tools: &root.join("tools"),
        };
        assert_eq!(in_order(&scripts).expect("a list"), ["scripts/test-c.sh", "scripts/test-b.sh", "scripts/test-a.sh"]);
        assert_eq!(run(&scripts).expect("ran"), 0, "a listed script the globs don't match doesn't run");
        write(root, "first.txt", "scripts/test-gone.sh\n");
        assert!(run(&scripts).is_err(), "an entry for no file");
    }

    #[test]
    fn a_script_without_a_tool_it_needs_fails_and_doesnt_run() {
        let scratch = mek_testkit::Scratch::new("tool-shell-test-needs");
        let root = scratch.path();
        write(root, "scripts/test-needs.sh", "#!/usr/bin/env bash\n# needs: sh, no-such-tool-here\ntouch ran\n");
        assert_eq!(run_in(root, &[], None, None).expect("ran"), 1);
        assert!(!root.join("ran").exists(), "a script that skips itself would pass");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            write(root, "tools/no-such-tool-here", "#!/bin/sh\n");
            assert_eq!(run_in(root, &[], None, None).expect("ran"), 1, "a file that can't be run is no tool");
            std::fs::set_permissions(root.join("tools/no-such-tool-here"), std::fs::Permissions::from_mode(0o755)).expect("chmod");
            write(root, "scripts/test-needs.sh", "# needs: no-such-tool-here\ncommand -v no-such-tool-here && touch ran\n");
            assert_eq!(run_in(root, &[], None, None).expect("ran"), 0);
            assert!(root.join("ran").exists(), "the script finds the tool, too");
        }
    }

    #[test]
    fn needs_are_read_from_the_comment_at_the_top_only() {
        assert_eq!(
            needs("#!/bin/sh\n# Tests x.\n#\n# needs: git, jq\n# needs: python3\nset -e\n# needs: later\n"),
            ["git", "jq", "python3"]
        );
        assert_eq!(needs("printf '# needs: fixture'\n"), Vec::<String>::new());
    }
}
