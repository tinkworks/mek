//! `mek tool release-check`, what `releaseCheck()` runs (#467): does the release build still work, in minutes?
//!
//! What a merge breaks in a release build is nearly always a compile error under its profile's `cfg`s and features, not LTO.
//! So the package's binaries are built under the repository's own profile with what makes it slow taken out: no LTO, many
//! codegen units, incremental. Then each check's tests run under that profile, where `CARGO_BIN_EXE_<name>` is its binary.
//!
//! The profile is mek's own, [`PROFILE`], which inherits the repository's: cargo gives each profile a directory of its own
//! below `target/`, so nothing another command built there is overwritten, and `mek job` can hold and drop it apart.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::Stdio;

use anyhow::Context as _;
use mek_github::release_check::Built;
use serde_json::Value;

use super::process;

/// The profile, and so its directory in `target/`.
pub(crate) const PROFILE: &str = "mek-release-check";

/// What nextest exits with when a filter matches no test.
const NO_TESTS: i32 = 4;

/// The profile as cargo's `--config` takes it. Always incremental, on a clean machine too: how the code is split into object
/// files changes a binary's size, and two sizes are compared only if both were built the same way.
fn profile(inherits: &str) -> Vec<String> {
    [format!("inherits=\"{inherits}\""), "lto=\"off\"".to_owned(), "codegen-units=256".to_owned(), "incremental=true".to_owned()]
        .into_iter()
        .flat_map(|setting| ["--config".to_owned(), format!("profile.{PROFILE}.{setting}")])
        .collect()
}

/// The binary a line of cargo's JSON messages says it made: its name and where it is.
fn binary(line: &str) -> Option<(String, String)> {
    let message: Value = serde_json::from_str(line).ok()?;
    let is_bin = message.pointer("/target/kind")?.as_array()?.iter().any(|kind| kind == "bin");
    let name = message.pointer("/target/name")?.as_str()?;
    let path = message.get("executable")?.as_str()?;
    (is_bin && message.get("reason")? == "compiler-artifact").then(|| (name.to_owned(), path.to_owned()))
}

/// Builds, and the size of each binary; `None` when the build failed, which cargo said on stderr.
fn build(root: &Path, shared: &[String]) -> anyhow::Result<Option<BTreeMap<String, u64>>> {
    let mut cargo = process("cargo")
        .args(["build", "--locked", "--offline", "--bins", "--message-format", "json-render-diagnostics", "--profile", PROFILE])
        .args(shared)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("running cargo build")?;
    let mut made = Vec::new();
    for line in BufReader::new(cargo.stdout.take().context("cargo's stdout")?).lines() {
        made.extend(binary(&line.context("reading cargo's messages")?));
    }
    if !cargo.wait().context("waiting for cargo build")?.success() {
        return Ok(None);
    }
    // Now, before a test build with other features puts its own binary in the same place.
    let size = |path: &str| std::fs::metadata(path).map(|m| m.len()).with_context(|| format!("the size of {path}"));
    made.into_iter().map(|(name, path)| Ok((name, size(&path)?))).collect::<anyhow::Result<_>>().map(Some)
}

pub(super) fn run(root: &Path, inherits: &str, args: &str, checks: &[String]) -> anyhow::Result<i32> {
    let args: Vec<String> = serde_json::from_str(args).with_context(|| format!("--args {args:.200} is not a JSON list of strings"))?;
    let shared: Vec<String> = profile(inherits).into_iter().chain(args).collect();
    println!("== the release build: `{inherits}` with no LTO, in {PROFILE}/");
    let mut built = Built::default();
    match build(root, &shared)? {
        Some(binaries) => built.binaries = binaries,
        None => built.broken = true,
    }
    if built.binaries.is_empty() {
        println!("no binary was built");
    } else {
        // Each on its own: together, one that matches nothing would hide behind the others.
        for (place, check) in (1usize..).zip(checks) {
            println!("== check {place}: {check}");
            let mut nextest = process("cargo");
            nextest.args(["nextest", "run", "--locked", "--offline", "--no-fail-fast", "--no-tests=fail", "--cargo-profile", PROFILE]);
            match nextest
                .args(&shared)
                .arg("-E")
                .arg(check)
                .current_dir(root)
                .stdin(Stdio::null())
                .status()
                .context("running nextest")?
                .code()
            {
                Some(0) => {}
                Some(NO_TESTS) => built.empty.push(place),
                _ => built.failed.push(place),
            }
        }
    }
    println!("{}", built.line());
    Ok(i32::from(!built.passed()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_binary_of_cargos_messages_counts() {
        let of = |kind: &str, executable: &str| {
            format!(r#"{{"reason":"compiler-artifact","target":{{"kind":["{kind}"],"name":"app"}},"executable":{executable}}}"#)
        };
        assert_eq!(binary(&of("bin", r#""/t/app""#)), Some(("app".to_owned(), "/t/app".to_owned())));
        for other in
            [of("lib", "null"), of("custom-build", r#""/t/b""#), r#"{"reason":"build-finished","success":true}"#.to_owned(), "x".to_owned()]
        {
            assert_eq!(binary(&other), None, "{other}");
        }
    }
}
