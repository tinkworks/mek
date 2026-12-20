//! `mek tool with-cfg`: a cargo command with `--cfg` names on the rustflags of every unit it builds.
//!
//! **Where cargo takes rustflags from.** A unit gets the first of these that has any, and cargo never combines two:
//!
//! 1. `CARGO_ENCODED_RUSTFLAGS`, then `RUSTFLAGS`, in the environment;
//! 2. every `target.<triple>.rustflags` of the unit's target (the environment form is `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`)
//!    and every `target.'cfg(..)'.rustflags` whose cfg the target satisfies, joined, as long as the join isn't empty:
//!    an empty list, or none, counts as not set;
//! 3. `build.rustflags` (`CARGO_BUILD_RUSTFLAGS` in the environment).
//!
//! The triples are `--target`, else `CARGO_BUILD_TARGET`, else `build.target` (one, or a list: a unit is built for
//! each), else the machine's. A rustflags value is a list, or a string cargo splits at white space; a `--config` list
//! joins the files' list (the file's flags first), and can't join a string, which it replaces.
//!
//! **So the names go where nothing shadows them.** In `target.<triple>.rustflags` for each triple, which makes the
//! second place non-empty, and so drops what the third held: `build.rustflags` goes into the entry with the names,
//! unless the second place already had flags, which stay (the entry joins them). What can't be carried is an error,
//! never a build without the names (and so never a pass for code behind them):
//!
//! - step 1's variables, which win over everything;
//! - `CARGO_BUILD_RUSTFLAGS` and `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`, which `cargo config get` doesn't show;
//! - a `target.'cfg(..)'.rustflags` of the repository while a triple has no flags of its own and `build.rustflags` has
//!   some: whether the cfg matches is whether `build.rustflags` applies, and mek doesn't evaluate cfg expressions;
//! - a target that is a path (`.json`), whose key is not its name.
//!
//! Exit codes are `mek tool`'s.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;

use anyhow::{Context as _, bail, ensure};
use serde_json::Value;

use super::{exit_of, process};

/// The environment's variable `name`: the command's own `env` first, then mek's.
fn var(env: &BTreeMap<String, String>, name: &str) -> Option<String> {
    env.get(name).cloned().or_else(|| std::env::var(name).ok()).filter(|v| !v.is_empty())
}

/// What a `rustflags` value says: a list, or a string split at white space.
fn flags(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(|i| i.as_str().map(str::to_owned)).collect(),
        Some(Value::String(text)) => text.split_whitespace().map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

/// A key a TOML file takes bare.
fn bare(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The machine's own triple.
fn host(dir: &Path, env: &BTreeMap<String, String>) -> anyhow::Result<String> {
    let out = process("rustc").arg("-vV").envs(env).current_dir(dir).stdin(Stdio::null()).output().context("running rustc")?;
    ensure!(out.status.success(), "rustc -vV failed: {}", String::from_utf8_lossy(&out.stderr));
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    said.lines().find_map(|l| l.strip_prefix("host: ")).map(str::to_owned).context("rustc -vV names no host")
}

/// The `--config` values (`key=value`) that put `cfg` on the rustflags of the cargo command `program` would run in
/// `dir` for `target`, by the rule in the module's comment. `env` is what the command adds to mek's environment.
pub(super) fn config(
    program: &str,
    dir: &Path,
    env: &BTreeMap<String, String>,
    target: Option<&str>,
    cfg: &[String],
) -> anyhow::Result<Vec<String>> {
    if cfg.is_empty() {
        return Ok(Vec::new());
    }
    for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS"] {
        ensure!(
            var(env, name).is_none(),
            "{name} is set, and cargo then ignores the rustflags the cfg travels in, or this tool can't see them: nothing was linted"
        );
    }
    let in_env = |name: &str| env.contains_key(name) || std::env::var_os(name).is_some();
    let mut names: Vec<String> = env.keys().cloned().chain(std::env::vars_os().map(|(k, _)| k.to_string_lossy().into_owned())).collect();
    names.sort();
    if let Some(name) = names.iter().find(|n| n.starts_with("CARGO_TARGET_") && n.ends_with("_RUSTFLAGS") && in_env(n)) {
        bail!("{name} is set, and this tool can't see what it adds to the target's rustflags: nothing was linted");
    }
    // `config get` is unstable; RUSTC_BOOTSTRAP lets the pinned stable toolchain take it.
    let out = process(program)
        .args(["config", "get", "-Zunstable-options", "--format", "json-value"])
        .env("RUSTC_BOOTSTRAP", "1")
        .envs(env)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .context("running cargo config get")?;
    ensure!(out.status.success(), "cargo couldn't say what it is configured with: {}", String::from_utf8_lossy(&out.stderr));
    let config: Value = serde_json::from_slice(&out.stdout).context("cargo's configuration")?;
    let triples: Vec<String> = if let Some(target) = target {
        vec![target.to_owned()]
    } else if let Some(target) = var(env, "CARGO_BUILD_TARGET") {
        vec![target]
    } else {
        match config.pointer("/build/target") {
            Some(Value::String(t)) if !t.is_empty() => vec![t.clone()],
            Some(Value::Array(list)) if !list.is_empty() => list
                .iter()
                .map(|t| t.as_str().map(str::to_owned).context("build.target holds something but a name"))
                .collect::<Result<_, _>>()?,
            _ => vec![host(dir, env)?],
        }
    };
    let table = config.pointer("/target").and_then(Value::as_object);
    let by_cfg = table.is_some_and(|t| t.iter().any(|(k, v)| k.starts_with("cfg(") && !flags(v.get("rustflags")).is_empty()));
    let build = flags(config.pointer("/build/rustflags"));
    let ours: Vec<String> = cfg.iter().flat_map(|c| ["--cfg".to_owned(), c.clone()]).collect();
    let mut out = Vec::new();
    for triple in triples {
        ensure!(bare(&triple), "the target `{triple}` is not a name cargo's configuration can be given rustflags for: nothing was linted");
        let given = table.and_then(|t| t.get(&triple)).and_then(|t| t.get("rustflags"));
        let own = flags(given);
        let mut all = Vec::new();
        if own.is_empty() {
            ensure!(
                !by_cfg || build.is_empty(),
                "a `target.'cfg(..)'.rustflags` and `build.rustflags` are both set: whether the second applies to `{triple}` depends on \
                 the cfg, which this tool doesn't evaluate, so nothing was linted"
            );
            all.extend(build.iter().cloned());
        }
        all.extend(ours.iter().cloned());
        // A list joins a list; a string in the file can only be replaced by a string, with the same words.
        let value = if given.is_some_and(Value::is_string) {
            Value::from(own.iter().chain(&all).cloned().collect::<Vec<_>>().join(" "))
        } else {
            Value::from(all)
        };
        out.push(format!("target.{triple}.rustflags={value}"));
    }
    Ok(out)
}

/// `mek tool with-cfg`: `argv` (cargo's) with the `--config`s that carry `cfg`, before its first `--` (or last), run;
/// its exit code is the command's.
pub(super) fn run(cfg: &[String], target: Option<&str>, argv: &[String]) -> anyhow::Result<i32> {
    let (program, rest) = argv.split_first().context("with-cfg needs a command")?;
    let given = config(program, Path::new("."), &BTreeMap::new(), target, cfg)?;
    let at = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
    let (before, after) = rest.split_at(at);
    let mut args: Vec<String> = before.to_vec();
    for value in given {
        args.extend(["--config".to_owned(), value]);
    }
    args.extend(after.iter().cloned());
    let status = process(program).args(&args).stdin(Stdio::null()).status().with_context(|| format!("running {program}"))?;
    Ok(exit_of(status))
}

#[cfg(test)]
mod tests;
