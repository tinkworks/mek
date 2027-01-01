//! `mek tool tla` and `mek tool loom`, what `verify({ check })` runs: the formal checks of a repository, by the
//! conventions of `scripts/verify.sh`.
//!
//! `tla`: tlala on each `<Spec>.cfg` in `docs/verification/`, with `<Spec>.tla` beside it. A config with a second
//! name (`<Spec>.liveness.cfg`, `<Spec>.trace.cfg`) is run by hand. A violation fails, with tlala's trace in the log.
//!
//! `loom`: each workspace package that depends on loom, its `loom_tests` under `--cfg loom`.

use std::path::Path;
use std::process::Stdio;

use anyhow::{Context as _, ensure};
use serde_json::Value;

use super::{cfgflags, exit_of, process};

/// Where the specs and their configs are, from the repository's root.
const SPECS: &str = "docs/verification";

/// Each safety config below `root`, as (config, spec), sorted.
fn configs(root: &Path) -> anyhow::Result<Vec<(String, String)>> {
    let dir = root.join(SPECS);
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {SPECS}/"))? {
        let name = entry.with_context(|| format!("reading {SPECS}/"))?.file_name();
        let Some(base) = name.to_str().and_then(|n| n.strip_suffix(".cfg")) else { continue };
        if !base.is_empty() && !base.contains('.') {
            found.push((format!("{SPECS}/{base}.cfg"), format!("{SPECS}/{base}.tla")));
        }
    }
    found.sort();
    Ok(found)
}

/// Runs `tlala` on every config, each even when one before it failed: 0 all passed, else the last failure's code.
pub(super) fn tla(root: &Path, tlala: &str) -> anyhow::Result<i32> {
    let configs = configs(root)?;
    ensure!(!configs.is_empty(), "no <Spec>.cfg in {SPECS}/: there is nothing to check");
    let mut code = 0;
    for (config, spec) in configs {
        println!("== tlala check {config}");
        let status = process(tlala)
            .args(["check", &spec, "--config", &config])
            .current_dir(root)
            .stdin(Stdio::null())
            .status()
            .with_context(|| format!("running {tlala}"))?;
        if !status.success() {
            println!("{config}: failed ({status})");
            code = exit_of(status);
        }
    }
    Ok(code)
}

/// The packages of `cargo metadata --no-deps` that depend on loom, in any table, sorted.
fn loom_packages(metadata: &Value) -> anyhow::Result<Vec<String>> {
    let packages = metadata.get("packages").and_then(Value::as_array).context("cargo metadata has `packages`")?;
    let uses_loom = |package: &&Value| {
        let dependencies = package.get("dependencies").and_then(Value::as_array);
        dependencies.is_some_and(|all| all.iter().any(|d| d.get("name").and_then(Value::as_str) == Some("loom")))
    };
    let mut names = packages
        .iter()
        .filter(uses_loom)
        .map(|p| p.get("name").and_then(Value::as_str).map(str::to_owned).context("a package has `name`"))
        .collect::<anyhow::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

/// The `cargo test` of one package's loom tests.
fn loom_argv(package: &str) -> Vec<String> {
    ["cargo", "test", "--locked", "--offline", "--package", package, "--lib", "--", "loom_tests"].map(str::to_owned).to_vec()
}

/// Runs each loom package's tests, each even when one before it failed.
pub(super) fn loom() -> anyhow::Result<i32> {
    let out = process("cargo")
        .args(["metadata", "--no-deps", "--offline", "--format-version", "1"])
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("running cargo metadata")?;
    ensure!(out.status.success(), "cargo metadata failed: {}", out.status);
    let packages = loom_packages(&serde_json::from_slice(&out.stdout).context("cargo metadata's output")?)?;
    ensure!(!packages.is_empty(), "no package of this workspace depends on loom: there is nothing to check");
    let mut code = 0;
    for package in packages {
        println!("== loom {package}");
        let ran = cfgflags::run(&["loom".to_owned()], None, &loom_argv(&package))?;
        if ran != 0 {
            code = ran;
        }
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use mek_testkit::Scratch;
    use serde_json::json;

    use super::*;

    fn specs(names: &[&str]) -> Scratch {
        let scratch = Scratch::new("verify");
        let dir = scratch.join(SPECS);
        std::fs::create_dir_all(&dir).expect("the directory");
        for name in names {
            std::fs::write(dir.join(name), "").expect("a file");
        }
        scratch
    }

    #[test]
    fn only_the_safety_configs_are_checked() {
        let scratch = specs(&["B.cfg", "A.cfg", "A.tla", "A.liveness.cfg", "A.trace.cfg", "notes.md"]);
        let pair = |name: &str| (format!("{SPECS}/{name}.cfg"), format!("{SPECS}/{name}.tla"));
        assert_eq!(configs(scratch.path()).expect("configs"), [pair("A"), pair("B")]);
    }

    #[test]
    fn a_repository_without_a_config_is_not_a_pass() {
        let scratch = specs(&["A.liveness.cfg"]);
        assert!(tla(scratch.path(), "true").is_err());
        assert!(tla(&scratch.join("missing"), "true").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_config_that_fails_is_the_answer_though_a_later_one_passes() {
        let scratch = specs(&["A.cfg", "B.cfg"]);
        assert_eq!(tla(scratch.path(), "true").expect("ran"), 0);
        // `false` answers 1 for every config, as tlala does for a violation.
        assert_eq!(tla(scratch.path(), "false").expect("ran"), 1);
        assert!(tla(scratch.path(), "no-such-tlala").is_err());
    }

    #[test]
    fn loom_is_run_for_the_packages_that_depend_on_it() {
        let metadata = json!({"packages": [
            {"name": "z", "dependencies": [{"name": "loom", "kind": "dev", "target": "cfg(loom)"}]},
            {"name": "plain", "dependencies": [{"name": "serde"}]},
            {"name": "a", "dependencies": [{"name": "loom", "kind": null}]},
        ]});
        assert_eq!(loom_packages(&metadata).expect("packages"), ["a", "z"]);
        assert_eq!(loom_argv("a").join(" "), "cargo test --locked --offline --package a --lib -- loom_tests");
    }
}
