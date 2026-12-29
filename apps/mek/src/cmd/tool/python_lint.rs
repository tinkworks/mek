//! `mek tool python-lint`: ruff and mypy at the versions a repository's `uv.lock` pins, from the `.venv` that `uv sync`
//! made in the fetch phase.
//!
//! The programs are the repository's choice (its lockfile names them, and from where), so this runs what the repository
//! picked, as its tests do: never before a check whose answer a later run may reuse (`commands::stage` of mek-github).

use std::path::Path;

use anyhow::bail;

use super::{parallel, walk};

/// Each tool by its name in a pipeline, with its program and arguments, in the order the log has them.
const TOOLS: &[(&str, &[&str])] =
    &[("ruff", &["ruff", "check", "."]), ("ruff-format", &["ruff", "format", "--check", "."]), ("mypy", &["mypy"])];

/// Runs the tools `named`, or all of them, in `root`: 0 when each passed, 1 when one failed or isn't in `.venv`, 2
/// when there is no Python file: ruff passes then.
pub(super) fn run(root: &Path, named: &[String]) -> anyhow::Result<i32> {
    if let Some(unknown) = named.iter().find(|n| !TOOLS.iter().any(|(tool, _)| tool == n)) {
        bail!("mek tool python-lint: no tool {unknown}");
    }
    let mut any = false;
    walk(root, root, &mut |path| {
        any |= !path.starts_with(".venv/") && Path::new(path).extension().is_some_and(|e| e == "py" || e == "pyi");
    })?;
    if !any {
        println!("mek tool python-lint: no Python file here");
        return Ok(2);
    }
    let bin = root.join(".venv/bin");
    let (mut failed, mut jobs) = (Vec::new(), Vec::new());
    for (tool, argv) in TOOLS.iter().filter(|(tool, _)| named.is_empty() || named.iter().any(|n| n == tool)) {
        let mut argv: Vec<String> = argv.iter().map(|w| (*w).to_owned()).collect();
        let Some(program) = argv.first_mut() else { continue };
        let at = bin.join(&*program);
        if at.is_file() {
            *program = at.display().to_string();
            jobs.push((*tool, argv));
        } else {
            println!("== {tool}\n`uv.lock`'s group `dev` has no {program}");
            failed.push(*tool);
        }
    }
    let ran = parallel(root, jobs.iter().map(|(_, argv)| argv.clone()).collect())?;
    for ((tool, _), (passed, said)) in jobs.iter().zip(&ran) {
        println!("== {tool}");
        print!("{said}");
        if !passed {
            failed.push(tool);
        }
    }
    if failed.is_empty() {
        return Ok(0);
    }
    println!("failed: {}", failed.join(", "));
    Ok(1)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    /// A program of the `.venv` that says what it was called with and ends with `code`.
    fn program(root: &Path, name: &str, code: u8) {
        let file = root.join(".venv/bin").join(name);
        std::fs::create_dir_all(root.join(".venv/bin")).expect("dirs");
        std::fs::write(&file, format!("#!/bin/sh\necho \"$@\" >> {name}.ran\nexit {code}\n")).expect("write");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    #[test]
    fn a_tool_that_fails_or_isnt_locked_fails_the_check() {
        let scratch = mek_testkit::Scratch::new("tool-python-lint");
        let root = scratch.path();
        program(root, "ruff", 0);
        std::fs::write(root.join(".venv/a.py"), "").expect("write");
        assert_eq!(run(root, &[]).expect("ran"), 2, "the environment's own files are no Python of the repository's");
        std::fs::write(root.join("a.py"), "").expect("write");
        assert_eq!(run(root, &[]).expect("ran"), 1, "no mypy");
        assert_eq!(run(root, &["ruff".to_owned(), "ruff-format".to_owned()]).expect("ran"), 0);
        program(root, "mypy", 0);
        assert_eq!(run(root, &[]).expect("ran"), 0);
        let said = std::fs::read_to_string(root.join("ruff.ran")).expect("ruff ran");
        assert!(said.contains("check .") && said.contains("format --check ."), "{said}");
        program(root, "mypy", 1);
        assert_eq!(run(root, &[]).expect("ran"), 1);
        assert!(run(root, &["black".to_owned()]).is_err());
    }
}
