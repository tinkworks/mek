//! `mek tool with-cfg`: a cargo command with `--cfg` names on the rustflags of every unit it builds.
//!
//! **Where cargo takes rustflags from.** A unit gets the first of these that has any, and cargo never combines two:
//!
//! 1. `CARGO_ENCODED_RUSTFLAGS`, then `RUSTFLAGS`, in the environment, even when empty;
//! 2. every `target.<triple>.rustflags` of the unit's target (the environment form is `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`)
//!    and every `target.'cfg(..)'.rustflags` whose cfg the target satisfies, joined, as long as the join isn't empty:
//!    an empty list, or none, counts as not set;
//! 3. `build.rustflags` (`CARGO_BUILD_RUSTFLAGS` in the environment).
//!
//! The triples are `--target`, else `CARGO_BUILD_TARGET`, else `build.target` (one, or a list: a unit is built for
//! each), else the machine's; `host-tuple` in any of them is the machine's. A rustflags value is a list, or a string
//! cargo splits at white space; a `--config` list joins the files' list (the file's flags first), and can't join a
//! string, which it replaces.
//!
//! **So the names go where nothing shadows them.** In `target.<triple>.rustflags` for each triple, which makes the
//! second place non-empty, and so drops what the third held: `build.rustflags` goes into the entry with the names,
//! unless the second place already had flags, which stay (the entry joins them).
//!
//! **An allow-list, not a deny-list.** Every way cargo lets a call set rustflags or choose a target is below. Those
//! marked "read" are what the rule above carries; the rest can make cargo ignore the names, or this tool unable to
//! tell, and are an error (exit 2) that lints nothing. A way that is not on this list, and not under "Not seen", is a gap in the list, not a pass:
//!
//! - read: `build.target` (string or list), `CARGO_BUILD_TARGET`, the command's `--target` (which must be the one
//!   given to `--target` of this tool), `build.rustflags`, `target.<triple>.rustflags`, and
//!   `target.'cfg(..)'.rustflags` as far as "the shapes that may be refused" below says;
//! - error, environment: `CARGO_ENCODED_RUSTFLAGS` and `RUSTFLAGS` when present at all, `CARGO_BUILD_RUSTFLAGS` and
//!   `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` when not empty (which `cargo config get` doesn't show);
//! - error, configuration: a rustflags that is neither a list of strings nor a string; `host`,
//!   `target-applies-to-host`, `profile.<name>.rustflags` and `[unstable]` `host-config`, `target-applies-to-host`
//!   and `profile-rustflags` (other places rustflags come from); a target that is a path (its key isn't its name);
//! - error, the command: its own `--config` and `-Z` (which can set any of the above), and a `--target` other than
//!   the tool's;
//! - error, can't tell: a `target.'cfg(..)'.rustflags` of the repository while a triple has none of its own and
//!   `build.rustflags` has some: whether the cfg matches is whether `build.rustflags` applies, and mek doesn't
//!   evaluate cfg expressions.
//!
//! Not seen: what a program in `argv` does to its own environment (`cargo xwin` sets rustflags for the Windows target).
//!
//! Exit codes are `mek tool`'s.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;

use anyhow::{Context as _, bail, ensure};
use serde_json::Value;

use super::{exit_of, process};

/// The environment's variable `name`, empty or not: the command's own `env` first, then mek's.
fn var(env: &BTreeMap<String, String>, name: &str) -> Option<String> {
    env.get(name).cloned().or_else(|| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()))
}

/// What a `rustflags` value (at `key`) says: a list of strings, or a string split at white space; anything else is an
/// error, as it is for cargo.
fn flags(value: Option<&Value>, key: &str) -> anyhow::Result<Vec<String>> {
    Ok(match value {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| i.as_str().map(str::to_owned).with_context(|| format!("{key} holds something but strings")))
            .collect::<Result<_, _>>()?,
        Some(Value::String(text)) => text.split_whitespace().map(str::to_owned).collect(),
        Some(_) => bail!("{key} is neither a list nor a string"),
    })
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
    carry(program, dir, env, target, cfg).context("the cfg can't be carried, so nothing was linted")
}

fn carry(program: &str, dir: &Path, env: &BTreeMap<String, String>, target: Option<&str>, cfg: &[String]) -> anyhow::Result<Vec<String>> {
    if cfg.is_empty() {
        return Ok(Vec::new());
    }
    for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
        ensure!(
            var(env, name).is_none(),
            "{name} is set, even if empty, and cargo then ignores the rustflags the cfg travels in: nothing was linted"
        );
    }
    let mut names: Vec<String> = env.keys().cloned().chain(std::env::vars_os().map(|(k, _)| k.to_string_lossy().into_owned())).collect();
    names.sort();
    names.dedup();
    for name in &names {
        let rustflags = name == "CARGO_BUILD_RUSTFLAGS" || (name.starts_with("CARGO_TARGET_") && name.ends_with("_RUSTFLAGS"));
        if rustflags && var(env, name).is_some_and(|v| !v.is_empty()) {
            bail!("{name} is set, and this tool can't see what it adds to the rustflags: nothing was linted");
        }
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
    for key in
        ["/host", "/target-applies-to-host", "/unstable/host-config", "/unstable/target-applies-to-host", "/unstable/profile-rustflags"]
    {
        ensure!(
            config.pointer(key).is_none(),
            "the configuration sets `{}`, which can change the rustflags this tool can't see: nothing was linted",
            key.trim_start_matches('/').replace('/', ".")
        );
    }
    if let Some(profiles) = config.pointer("/profile").and_then(Value::as_object) {
        ensure!(
            profiles.values().all(|p| p.get("rustflags").is_none()),
            "a profile sets `rustflags`, which this tool can't see: nothing was linted"
        );
    }
    let named = |t: &str| -> anyhow::Result<String> { if t == "host-tuple" { host(dir, env) } else { Ok(t.to_owned()) } };
    let triples: Vec<String> = if let Some(target) = target {
        vec![named(target)?]
    } else if let Some(target) = var(env, "CARGO_BUILD_TARGET").filter(|t| !t.is_empty()) {
        vec![named(&target)?]
    } else {
        match config.pointer("/build/target") {
            Some(Value::String(t)) if !t.is_empty() => vec![named(t)?],
            Some(Value::Array(list)) if !list.is_empty() => {
                list.iter().map(|t| named(t.as_str().context("build.target holds something but a name")?)).collect::<Result<_, _>>()?
            }
            None => vec![host(dir, env)?],
            Some(_) => bail!("build.target is not a name or a list of names: nothing was linted"),
        }
    };
    let table = config.pointer("/target").and_then(Value::as_object);
    let mut by_cfg = false;
    for (key, value) in table.into_iter().flatten().filter(|(k, _)| k.starts_with("cfg(")) {
        by_cfg |= !flags(value.get("rustflags"), &format!("target.'{key}'.rustflags"))?.is_empty();
    }
    let build = flags(config.pointer("/build/rustflags"), "build.rustflags")?;
    let ours: Vec<String> = cfg.iter().flat_map(|c| ["--cfg".to_owned(), c.clone()]).collect();
    let mut out = Vec::new();
    for triple in triples {
        ensure!(bare(&triple), "the target `{triple}` is not a name cargo's configuration can be given rustflags for: nothing was linted");
        let given = table.and_then(|t| t.get(&triple)).and_then(|t| t.get("rustflags"));
        let own = flags(given, &format!("target.{triple}.rustflags"))?;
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

/// What of `args`, a cargo command, could set rustflags or the target behind `config`'s back.
pub(super) fn check_command(args: &[String], target: Option<&str>) -> anyhow::Result<()> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        ensure!(
            arg != "--config" && !arg.starts_with("--config=") && !arg.starts_with("-Z"),
            "the command has `{arg}`, which can set the rustflags or the target this tool sets: nothing was linted"
        );
        let given = if arg == "--target" { args.next().map(String::as_str) } else { arg.strip_prefix("--target=") };
        if let Some(given) = given {
            ensure!(Some(given) == target, "the command's `--target {given}` is not the tool's own: nothing was linted");
        }
    }
    Ok(())
}

/// `mek tool with-cfg`: `argv` (cargo's) with the `--config`s that carry `cfg`, before its first `--` (or last), run;
/// its exit code is the command's.
pub(super) fn run(cfg: &[String], target: Option<&str>, argv: &[String]) -> anyhow::Result<i32> {
    let (program, rest) = argv.split_first().context("with-cfg needs a command")?;
    let at = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
    check_command(rest.get(..at).unwrap_or_default(), target)?;
    let given = config(program, Path::new("."), &BTreeMap::new(), target, cfg)?;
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
