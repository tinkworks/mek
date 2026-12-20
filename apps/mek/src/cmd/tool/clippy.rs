//! `mek tool clippy`: clippy over every target and feature set of a repository in one plan, on one target
//! directory, linting a crate once for every set where it can't tell the difference.
//!
//! For each set the tool reads cargo's unit graph (nothing is compiled), and keys each workspace crate by what
//! its lint depends on: the unit graph below it (every dependency's version, features and profile), the source of
//! it and of every path dependency, the locked commit or checksum of every other one, the toolchain's and clippy's
//! version, and the files and variables that configure them (`inputs`). A crate is then linted in the first set
//! that reaches its key and skipped in the later ones whose key is the same; a key that passed before, in a stamp
//! the machine kept, is not linted again. A crate's key always holds the target: types of the standard library have
//! other sizes on another one, and lints go by size. It holds the `--cfg` names and the environment unless the crate
//! surely can't tell them apart: it and its path dependencies name no cfg or variable of the set
//! (`Source::sensitive`), and nothing below it is a build script or a package from elsewhere.
//!
//! What mek can't prove unchanged it lints. A crate above a build script or a procedural macro of the repository,
//! which can read anything, has no stamp. Nor has one that read something its key doesn't hold (`#[path]`,
//! `include!`, a variable of the machine): rustc lists what it read, so that is known after the lint, and no
//! later set is answered from that lint either.
//!
//! The sets run in order, each as one `cargo clippy --no-deps` over its crates, so they share one target directory
//! and every unit their graphs have in common is built once.
//!
//! Exit codes are `mek tool`'s: 0 passed, 1 a lint failed, 2 couldn't check.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context as _, bail, ensure};
use serde_json::Value;

use super::process;
use inputs::{Base, Sources, digest, feed, finish};

mod inputs;

/// Part of every key: a change to how keys are made starts every stamp over.
const KEY_VERSION: &str = "mek-clippy-3";

/// One target and feature set, as `commands.rs` writes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Set {
    pub name: String,
    pub target: Option<String>,
    /// `["cargo"]`, or `["cargo", "xwin"]` for the Windows target.
    pub program: Vec<String>,
    /// Cargo's build options: features, `--no-default-features`, `--profile`.
    pub args: Vec<String>,
    pub cfg: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// The directory of the workspace below the repository's root; empty for the root's.
    pub workspace: String,
    /// Lint every crate in this set, whether or not an earlier one gave it the same key.
    pub exhaustive: bool,
    /// The `--config` that carries `cfg`, once [`Set::resolve`] has read what cargo would use without it.
    rustflags: Option<String>,
}

impl Set {
    pub(super) fn parse(text: &str) -> anyhow::Result<Set> {
        let v: Value = serde_json::from_str(text).with_context(|| format!("--set {text:.200} is not JSON"))?;
        let strings = |key: &str| -> Vec<String> {
            v.get(key).and_then(Value::as_array).map_or_else(Vec::new, |a| a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect())
        };
        let text_of = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
        let name = text_of("name").filter(|n| !n.is_empty()).context("a set has a `name`")?;
        let mut program = strings("program");
        if program.is_empty() {
            program.push("cargo".to_owned());
        }
        let env = v
            .get("env")
            .and_then(Value::as_object)
            .map_or_else(BTreeMap::new, |o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect());
        Ok(Set {
            name,
            target: text_of("target"),
            program,
            args: strings("args"),
            cfg: strings("cfg"),
            env,
            workspace: text_of("workspace").unwrap_or_default(),
            exhaustive: v.get("exhaustive").and_then(Value::as_bool).unwrap_or(false),
            rustflags: None,
        })
    }

    /// Works out how `cfg` reaches every unit the set builds. cargo reads rustflags from one place only, the first
    /// of `RUSTFLAGS`, the `target.<triple>.rustflags` that match (the host's when there is no `--target`) and
    /// `build.rustflags`, so a `--config build.rustflags` is dropped as soon as the repository's own configuration
    /// has a `target.<host>.rustflags`, and the code behind the cfg is never linted. So the names go in
    /// `target.<triple>.rustflags`, which joins the repository's own entry of that name; and when it has none, what
    /// `build.rustflags` holds goes in with them, as that entry now shadows it. A `RUSTFLAGS` in the environment
    /// beats all of these: the cfg couldn't be passed, so nothing is linted.
    fn resolve(&mut self, root: &Path) -> anyhow::Result<()> {
        if self.cfg.is_empty() {
            return Ok(());
        }
        for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
            ensure!(
                !self.env.contains_key(name) && std::env::var_os(name).is_none(),
                "{name} is set, and cargo then ignores the rustflags the cfg of set `{}` travels in: nothing was linted",
                self.name
            );
        }
        let dir = root.join(&self.workspace);
        let program = self.program.first().map_or("cargo", String::as_str);
        let triple = if let Some(target) = &self.target {
            target.clone()
        } else {
            let out =
                process("rustc").arg("-vV").envs(&self.env).current_dir(&dir).stdin(Stdio::null()).output().context("running rustc")?;
            ensure!(out.status.success(), "rustc -vV failed: {}", String::from_utf8_lossy(&out.stderr));
            let said = String::from_utf8_lossy(&out.stdout).into_owned();
            said.lines().find_map(|l| l.strip_prefix("host: ")).map(str::to_owned).context("rustc -vV names no host")?
        };
        // `config get` is unstable; RUSTC_BOOTSTRAP lets the pinned stable toolchain take it.
        let out = process(program)
            .args(["config", "get", "-Zunstable-options", "--format", "json-value"])
            .env("RUSTC_BOOTSTRAP", "1")
            .envs(&self.env)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .context("running cargo config get")?;
        ensure!(out.status.success(), "cargo couldn't say what it is configured with: {}", String::from_utf8_lossy(&out.stderr));
        let config: Value = serde_json::from_slice(&out.stdout).context("cargo's configuration")?;
        let flags = |value: Option<&Value>| -> Vec<String> {
            match value {
                Some(Value::Array(items)) => items.iter().filter_map(|i| i.as_str().map(str::to_owned)).collect(),
                Some(Value::String(text)) => text.split_whitespace().map(str::to_owned).collect(),
                _ => Vec::new(),
            }
        };
        let own = config.pointer(&format!("/target/{}/rustflags", triple.replace('~', "~0").replace('/', "~1")));
        let mut all = if own.is_some() { Vec::new() } else { flags(config.pointer("/build/rustflags")) };
        all.extend(self.cfg.iter().flat_map(|c| ["--cfg".to_owned(), c.clone()]));
        self.rustflags = Some(format!("target.{triple}.rustflags={}", Value::from(all)));
        Ok(())
    }

    /// What names the set in a diagnostic: its target and its build options.
    fn describe(&self) -> String {
        let args = if self.args.is_empty() { "default features".to_owned() } else { self.args.join(" ") };
        format!("{}, {args}", self.target.as_deref().unwrap_or("host target"))
    }

    /// `selection` is `--workspace` or `-p` and a name for each crate. A set with a `cfg` that [`Set::resolve`] hasn't
    /// seen is an error, never a call without it.
    fn cargo_args(&self, selection: &[String]) -> anyhow::Result<Vec<String>> {
        let mut argv: Vec<String> = ["--locked", "--offline", "--all-targets"].iter().map(|s| (*s).to_owned()).collect();
        argv.extend(selection.iter().cloned());
        argv.extend(self.args.iter().cloned());
        if let Some(target) = &self.target {
            argv.extend(["--target".to_owned(), target.clone()]);
        }
        if !self.cfg.is_empty() {
            let config = self.rustflags.clone().with_context(|| format!("the cfg of set `{}` has nowhere to go yet", self.name))?;
            argv.extend(["--config".to_owned(), config]);
        }
        Ok(argv)
    }
}

/// The units of cargo's `--unit-graph`, as much of each as can change a lint.
struct Unit {
    pkg: String,
    /// Its target's kind and name, as [`target_id`] has them.
    id: String,
    /// The file the target starts at.
    src: PathBuf,
    target: String,
    mode: String,
    profile: String,
    features: Vec<String>,
    /// Built for the machine's own platform, not the set's target: build scripts and procedural macros.
    host: bool,
    deps: Vec<(String, usize)>,
}

struct Graph {
    units: Vec<Unit>,
    roots: Vec<usize>,
}

/// What names a target of a package, the same in a unit graph and in cargo's messages.
fn target_id(target: Option<&Value>) -> String {
    let part = |k: &str| target.and_then(|t| t.get(k)).map_or_else(String::new, Value::to_string);
    format!("{}|{}", part("kind"), part("name"))
}

fn parse_graph(v: &Value) -> anyhow::Result<Graph> {
    let units = v.get("units").and_then(Value::as_array).context("a unit graph has `units`")?;
    let mut out = Vec::with_capacity(units.len());
    for unit in units {
        let text = |p: &str| unit.pointer(p).and_then(Value::as_str).unwrap_or_default().to_owned();
        let mut features: Vec<String> = unit
            .get("features")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |f| f.iter().filter_map(|f| f.as_str().map(str::to_owned)).collect());
        features.sort();
        let deps = unit.get("dependencies").and_then(Value::as_array).map_or_else(Vec::new, |d| {
            d.iter()
                .filter_map(|d| Some((d.get("extern_crate_name")?.as_str()?.to_owned(), usize::try_from(d.get("index")?.as_u64()?).ok()?)))
                .collect()
        });
        let target = unit.get("target").map_or_else(String::new, |t| {
            let part = |k: &str| t.get(k).map_or_else(String::new, Value::to_string);
            format!("{}|{}|{}|{}", part("kind"), part("crate_types"), part("name"), part("edition"))
        });
        out.push(Unit {
            pkg: text("/pkg_id"),
            id: target_id(unit.get("target")),
            src: PathBuf::from(text("/target/src_path")),
            target,
            mode: text("/mode"),
            // `split_debuginfo` defaults per target and changes no lint.
            profile: unit.get("profile").map_or_else(String::new, |p| {
                let mut p = p.clone();
                if let Some(fields) = p.as_object_mut() {
                    fields.remove("split_debuginfo");
                }
                p.to_string()
            }),
            features,
            host: unit.get("platform").is_none_or(Value::is_null),
            deps,
        });
    }
    let roots = v
        .get("roots")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |r| r.iter().filter_map(|i| usize::try_from(i.as_u64()?).ok()).collect());
    if out.iter().any(|u| u.deps.iter().any(|(_, i)| *i >= out.len())) || roots.iter().any(|i| *i >= out.len()) {
        bail!("a unit graph names a unit it doesn't have");
    }
    Ok(Graph { units: out, roots })
}

/// A package's name and, for a path package, its directory, from a unit graph's `pkg_id`
/// (`path+file:///dir#1.0.0`, or `path+file:///dir#name@1.0.0` when the directory isn't the name). The directory is
/// a URL's path, so a space in it is `%20` and a `%` is `%25`.
fn package(id: &str) -> (String, Option<PathBuf>) {
    let Some((location, rest)) = id.rsplit_once('#') else { return (id.to_owned(), None) };
    let named = rest.split_once('@').map(|(name, _)| name.to_owned());
    if let Some(dir) = location.strip_prefix("path+file://") {
        let dir = PathBuf::from(percent_decoded(dir));
        let name = named.or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
        (name, Some(dir))
    } else {
        // A git source can end in `?rev=...`.
        let url = location.split('?').next().unwrap_or(location);
        let name = named.or_else(|| url.rsplit('/').next().map(str::to_owned)).unwrap_or_default();
        (name, None)
    }
}

/// `text` with each `%XX` as its byte; a `%` that isn't followed by two hex digits stays as it is.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let decoded = (byte == b'%')
            .then(|| bytes.get(at.checked_add(1)?..at.checked_add(3)?))
            .flatten()
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        if let Some(decoded) = decoded {
            out.push(decoded);
            at = at.saturating_add(3);
        } else {
            out.push(byte);
            at = at.saturating_add(1);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What `crate_keys` knows about one set's crate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub digest: String,
    /// Whether the key holds the cfgs and the environment.
    pub sensitive: bool,
    /// Why the key can't hold all that the lint reads, so that no stamp says it passed.
    pub unprovable: Option<&'static str>,
}

/// Each workspace crate's key in `set`, by name: the crates are the packages of the graph's root units.
fn crate_keys(graph: &Graph, set: &Set, sources: &mut Sources, base: &Base) -> anyhow::Result<BTreeMap<String, Key>> {
    /// What a unit and everything below it come to.
    #[derive(Clone, Copy)]
    struct Below {
        hash: [u8; 32],
        sensitive: bool,
        unprovable: Option<&'static str>,
    }
    struct Walk<'a> {
        graph: &'a Graph,
        set: &'a Set,
        base: &'a Base,
        done: Vec<Option<Below>>,
    }
    impl Walk<'_> {
        fn unit(&mut self, i: usize, sources: &mut Sources) -> anyhow::Result<Below> {
            if let Some(Some(done)) = self.done.get(i) {
                return Ok(*done);
            }
            let graph = self.graph;
            let u = graph.units.get(i).context("a unit graph names a unit it doesn't have")?;
            let mut ctx = digest();
            let (name, dir) = package(&u.pkg);
            let (mut sensitive, mut unprovable) = (true, None);
            if let Some(dir) = dir {
                let source = sources.get(&dir)?;
                feed(&mut ctx, format!("path {name}"));
                ctx.update(&source.digest);
                // These run, and can read anything.
                if u.mode == "run-custom-build" {
                    unprovable = Some("a build script of the repository can read anything");
                } else if u.id.contains("proc-macro") {
                    unprovable = Some("a procedural macro of the repository can read anything");
                } else {
                    sensitive = source.sensitive(self.set);
                }
            } else {
                // A package from elsewhere can have another interface under another cfg, and isn't read to find out.
                feed(&mut ctx, &u.pkg);
                let version = u.pkg.rsplit(['#', '@']).next().unwrap_or_default();
                match self.base.locked(&name, version, &u.src) {
                    Some(sources) => sources.iter().for_each(|source| feed(&mut ctx, source)),
                    None => unprovable = Some("a dependency's source isn't pinned by Cargo.lock and downloaded by cargo"),
                }
            }
            for part in [&u.target, &u.mode, &u.profile, &u.features.join(",")] {
                feed(&mut ctx, part);
            }
            // Built for the target, which the key holds, or for the machine.
            feed(&mut ctx, if u.host { "host" } else { "target" });
            let mut deps = Vec::new();
            for (extern_name, index) in &u.deps {
                let below = self.unit(*index, sources)?;
                sensitive |= below.sensitive;
                unprovable = unprovable.or(below.unprovable);
                deps.push((extern_name.clone(), below.hash));
            }
            deps.sort();
            for (extern_name, hash) in deps {
                feed(&mut ctx, &extern_name);
                ctx.update(&hash);
            }
            let below = Below { hash: finish(ctx), sensitive, unprovable };
            if let Some(slot) = self.done.get_mut(i) {
                *slot = Some(below);
            }
            Ok(below)
        }
    }
    let mut walk = Walk { graph, set, base, done: vec![None; graph.units.len()] };
    let mut roots: BTreeMap<String, Vec<Below>> = BTreeMap::new();
    for root in &graph.roots {
        let unit = graph.units.get(*root).context("a root unit")?;
        roots.entry(unit.pkg.clone()).or_default().push(walk.unit(*root, sources)?);
    }
    let mut keys = BTreeMap::new();
    for (pkg, mut units) in roots {
        units.sort_unstable_by_key(|u| u.hash);
        let (name, dir) = package(&pkg);
        let dir = dir.with_context(|| format!("{name} is linted and is no path package"))?;
        let sensitive = set.exhaustive || base.sensitive || units.iter().any(|u| u.sensitive);
        let unprovable = base
            .unprovable
            .or_else(|| units.iter().find_map(|u| u.unprovable))
            .or(sources.get(&dir)?.cargo_lints.then_some(inputs::READS_METADATA));
        let mut ctx = digest();
        feed(&mut ctx, KEY_VERSION);
        ctx.update(&base.digest);
        ctx.update(base.clippy(&dir)?);
        for unit in &units {
            ctx.update(&unit.hash);
        }
        feed(&mut ctx, set.target.as_deref().unwrap_or("host"));
        if sensitive {
            feed(&mut ctx, set.cfg.join(","));
            for (k, v) in &set.env {
                feed(&mut ctx, k);
                feed(&mut ctx, v);
            }
        }
        keys.insert(name, Key { digest: hex(&finish(ctx)), sensitive, unprovable });
    }
    Ok(keys)
}

/// What a set's lint read of each unit, by package and target: `Some` is something no key holds.
type Read = HashMap<(String, String), Option<String>>;

/// Why a lint of the crate `name` can't have a stamp after it passed: a unit of it, or of a path package below it,
/// read something its key doesn't hold, or cargo didn't say what it read.
fn read_outside(graph: &Graph, name: &str, read: &Read) -> Option<String> {
    let mut seen = BTreeSet::new();
    let mut next: Vec<usize> =
        graph.roots.iter().copied().filter(|r| graph.units.get(*r).is_some_and(|u| package(&u.pkg).0 == name)).collect();
    while let Some(i) = next.pop() {
        let Some(unit) = graph.units.get(i).filter(|_| seen.insert(i)) else { continue };
        next.extend(unit.deps.iter().map(|(_, i)| *i));
        let (package, dir) = package(&unit.pkg);
        // A crate above a build script has no stamp anyway.
        if dir.is_none() || unit.mode == "run-custom-build" {
            continue;
        }
        match read.get(&(unit.pkg.clone(), unit.id.clone())) {
            Some(None) => {}
            Some(Some(what)) => return Some(format!("`{package}` read {what}")),
            None => return Some(format!("cargo didn't say what `{package}` read")),
        }
    }
    None
}

/// What one set does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Plan {
    /// Crates to lint here, with their keys.
    pub lint: BTreeMap<String, String>,
    /// Crates a stamp says passed already.
    pub reused: Vec<String>,
    /// Crates that have the same key as one an earlier set lints (or reuses): crate and set.
    pub same: Vec<(String, String)>,
}

/// Assigns each wanted crate to the first set that reaches its key. `keys` holds each set's crates' keys, in the
/// sets' order; `wanted` is the crates to lint, or all; `passed` says whether a stamp holds a key.
pub(super) fn assign(
    sets: &[Set],
    keys: &[BTreeMap<String, Key>],
    wanted: Option<&BTreeSet<String>>,
    passed: &dyn Fn(&str) -> bool,
) -> Vec<Plan> {
    let mut first: HashMap<String, String> = HashMap::new();
    let mut plans = Vec::new();
    for (set, keys) in sets.iter().zip(keys) {
        let mut plan = Plan::default();
        for (name, key) in keys {
            if wanted.is_some_and(|w| !w.contains(name)) {
                continue;
            }
            if let Some(earlier) = first.get(&key.digest).filter(|_| !set.exhaustive) {
                plan.same.push((name.clone(), earlier.clone()));
            } else {
                first.entry(key.digest.clone()).or_insert_with(|| set.name.clone());
                if key.unprovable.is_none() && passed(&key.digest) {
                    plan.reused.push(name.clone());
                } else {
                    plan.lint.insert(name.clone(), key.digest.clone());
                }
            }
        }
        plans.push(plan);
    }
    plans
}

/// The most stamps a directory keeps; the ones used longest ago go first ([`prune`]).
const MAX_STAMPS: usize = 10_000;

/// The stamp of a key: a file named by it. One that answers is written again, so that its modification time says
/// when a run last used it.
fn stamped(dir: Option<&Path>, key: &str) -> bool {
    let Some(file) = dir.map(|d| d.join(key)).filter(|f| f.is_file()) else { return false };
    let _ = std::fs::write(file, b"");
    true
}

/// Removes the stamps beyond `max`, the least recently used first (the name breaks a tie). Best effort: a stamp that
/// stays only costs a file.
fn prune(dir: &Path, max: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut stamps: Vec<(std::time::SystemTime, std::ffi::OsString)> =
        entries.filter_map(Result::ok).filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.file_name()))).collect();
    if stamps.len() <= max {
        return;
    }
    stamps.sort();
    for (_, name) in stamps.iter().take(stamps.len().saturating_sub(max)) {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

/// Stamps the crates of `plan` that passed and whose key held all that was linted: `linted` is their keys as cargo
/// built them (`graph`), `after` their keys made again once cargo had passed (a file edited while it ran is not what
/// the key says was linted), and `read` what rustc read. The keys that say nothing about another set with the same key.
fn stamp(
    plan: &Plan,
    linted: &BTreeMap<String, Key>,
    after: &BTreeMap<String, Key>,
    graph: &Graph,
    read: &Read,
    stamps: Option<&Path>,
) -> Vec<String> {
    let mut unproven = Vec::new();
    for (name, key) in &plan.lint {
        let Some(of) = linted.get(name).filter(|k| k.digest == *key) else {
            unproven.push(key.clone());
            continue;
        };
        if after.get(name).is_none_or(|k| k.digest != *key) {
            println!("   {name}: changed while it was linted: no stamp");
            unproven.push(key.clone());
            continue;
        }
        let outside = read_outside(graph, name, read);
        // What was read outside was the same for a set with the same target, cfgs and environment.
        if outside.is_some() && !of.sensitive {
            unproven.push(key.clone());
        }
        if let Some(why) = of.unprovable.map(str::to_owned).or(outside) {
            println!("   {name}: linted every time: {why}");
        } else if let Some(dir) = stamps {
            // Best effort: a stamp that can't be written only means the crate is linted again.
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(dir.join(key), b"");
            prune(dir, MAX_STAMPS);
        }
    }
    unproven
}

fn selection(names: &[String], all: usize) -> Vec<String> {
    if names.len() == all { vec!["--workspace".to_owned()] } else { names.iter().flat_map(|n| ["-p".to_owned(), n.clone()]).collect() }
}

/// Cargo's unit graph for `set` over `names` (all of the workspace's crates when empty).
fn unit_graph(root: &Path, set: &Set, names: &[String]) -> anyhow::Result<Option<Graph>> {
    let select = if names.is_empty() { vec!["--workspace".to_owned()] } else { selection(names, usize::MAX) };
    let mut cmd = process(set.program.first().map_or("cargo", String::as_str));
    cmd.arg("check").args(set.cargo_args(&select)?).args(["-Zunstable-options", "--unit-graph"]);
    // `--unit-graph` is unstable; RUSTC_BOOTSTRAP lets the pinned stable toolchain take it.
    cmd.env("RUSTC_BOOTSTRAP", "1").envs(&set.env).current_dir(root.join(&set.workspace)).stdin(Stdio::null());
    let out = cmd.output().context("running cargo")?;
    if !out.status.success() {
        println!("cargo couldn't say what `{}` lints: {}\n{}", set.name, out.status, String::from_utf8_lossy(&out.stderr));
        return Ok(None);
    }
    Ok(Some(parse_graph(&serde_json::from_slice(&out.stdout).context("cargo's unit graph")?)?))
}

/// The toolchain: rustc's and clippy's own words about themselves, as the workspace's `rust-toolchain.toml` pins.
fn toolchain(dir: &Path, set: &Set) -> anyhow::Result<Option<String>> {
    let mut said = String::new();
    for argv in [&["rustc", "-vV"][..], &["cargo", "clippy", "-V"][..]] {
        let Some((program, args)) = argv.split_first() else { continue };
        let out = process(program)
            .args(args)
            .envs(&set.env)
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("running {program}"))?;
        if !out.status.success() {
            println!("`{}` failed: {}", argv.join(" "), String::from_utf8_lossy(&out.stderr));
            return Ok(None);
        }
        said.push_str(&String::from_utf8_lossy(&out.stdout));
    }
    Ok(Some(said))
}

/// What one `cargo clippy` came to.
struct Linted {
    code: i32,
    /// The crates that had an error.
    failed: BTreeSet<String>,
    /// What cargo has of each path package's target, built now or before: its package, target and first file.
    artifacts: Vec<(String, String, PathBuf)>,
}

impl Linted {
    /// What each unit read that no key holds, by the dep-info rustc wrote beside its artifact
    /// (`lib<name>-<hash>.rmeta`, `<name>-<hash>.d`).
    fn read(&self, set: &Set, base: &Base, sources: &mut Sources) -> anyhow::Result<Read> {
        let mut out = Read::new();
        for (pkg, id, file) in &self.artifacts {
            let Some(dir) = package(pkg).1 else { continue };
            let stem = file.file_stem().map_or_default(|s| s.to_string_lossy().into_owned());
            let dep_info = file.with_file_name(format!("{}.d", stem.strip_prefix("lib").unwrap_or(&stem)));
            let outside = match std::fs::read_to_string(&dep_info) {
                Ok(text) => base.read_outside(&dir, &*sources.get(&dir)?, set, &text),
                Err(_) => Some("something: rustc's list of it is missing".to_owned()),
            };
            let known = out.entry((pkg.clone(), id.clone())).or_default();
            // A library and its tests are one target.
            *known = known.take().or(outside);
        }
        Ok(out)
    }
}

/// Runs `cargo clippy` over `names` for `set`; what it said in diagnostics goes to stdout with the crate and the
/// set named. Cargo takes a crate it has linted as fresh although a `clippy.toml` was added, so clippy is also given
/// `configuration` as a cfg nothing reads: cargo lints again when clippy's own arguments change.
fn lint(root: &Path, set: &Set, names: &[String], all: usize, configuration: &[u8; 32]) -> anyhow::Result<Linted> {
    let mut cmd = process(set.program.first().map_or("cargo", String::as_str));
    cmd.args(set.program.get(1..).unwrap_or_default()).arg("clippy").args(set.cargo_args(&selection(names, all))?);
    cmd.args(["--keep-going", "--message-format=json", "--no-deps", "--", "-D", "warnings"]);
    cmd.args(["--cfg".to_owned(), format!("mek_configuration=\"{}\"", hex(configuration))]);
    cmd.envs(&set.env).current_dir(root.join(&set.workspace)).stdin(Stdio::null()).stdout(Stdio::piped());
    let mut child = cmd.spawn().context("running cargo clippy")?;
    let (mut failed, mut artifacts) = (BTreeSet::new(), Vec::new());
    let describe = set.describe();
    for line in std::io::BufReader::new(child.stdout.take().context("cargo's output")?).lines() {
        let Ok(message) = serde_json::from_str::<Value>(&line?) else { continue };
        let pkg = message.get("package_id").and_then(Value::as_str).unwrap_or_default();
        match message.get("reason").and_then(Value::as_str) {
            Some("compiler-message") => {}
            Some("compiler-artifact") => {
                let file = message.pointer("/filenames/0").and_then(Value::as_str).unwrap_or_default();
                artifacts.push((pkg.to_owned(), target_id(message.get("target")), PathBuf::from(file)));
                continue;
            }
            _ => continue,
        }
        let name = package(pkg).0;
        let level = message.pointer("/message/level").and_then(Value::as_str).unwrap_or_default();
        if let Some(rendered) = message.pointer("/message/rendered").and_then(Value::as_str) {
            println!("{}", rendered.trim_end());
            if matches!(level, "error" | "warning") {
                println!("   = mek: in crate `{name}`, set `{}` ({describe})\n", set.name);
            }
        }
        if level == "error" {
            failed.insert(name);
        }
    }
    let status = child.wait().context("waiting for cargo clippy")?;
    let code = match (status.success(), failed.is_empty()) {
        (true, _) => 0,
        (false, true) => 2,
        (false, false) => 1,
    };
    Ok(Linted { code, failed, artifacts })
}

/// The packages a set's `--features` qualify (`package/feature`, `package?/feature`).
fn qualified(args: &[String]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let list = match arg.as_str() {
            "--features" | "-F" => args.next().map(String::as_str),
            other => other.strip_prefix("--features="),
        };
        for feature in list.unwrap_or_default().split([',', ' ']) {
            if let Some((package, _)) = feature.split_once('/') {
                found.insert(package.trim_end_matches('?').to_owned());
            }
        }
    }
    found
}

/// The unit graph of each set over the crates its entry names (`Some` and empty: the workspace's), all at once:
/// resolving compiles nothing, and each reads only the registry. A set with no entry has none.
fn unit_graphs(root: &Path, sets: &[Set], over: &[Option<&[String]>]) -> Vec<anyhow::Result<Option<Graph>>> {
    std::thread::scope(|scope| {
        let running: Vec<_> = sets
            .iter()
            .zip(over)
            .map(|(set, names)| scope.spawn(move || names.map_or(Ok(None), |names| unit_graph(root, set, names))))
            .collect();
        running.into_iter().map(|t| t.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a cargo thread panicked")))).collect()
    })
}

/// What each set's crates are keyed on, and the key's base: the toolchain and the configuration. `None` when a
/// toolchain can't be read.
fn keys_of(root: &Path, sets: &[Set], graphs: &[Graph], sources: &mut Sources) -> anyhow::Result<Option<Keyed>> {
    // A toolchain is a workspace's, unless the set's own variables pick another.
    let mut toolchains: HashMap<(String, BTreeMap<String, String>), String> = HashMap::new();
    let (mut keys, mut bases) = (Vec::new(), Vec::new());
    for (set, graph) in sets.iter().zip(graphs) {
        let dir = root.join(&set.workspace);
        let which = (set.workspace.clone(), inputs::configuring(set));
        let said = if let Some(said) = toolchains.get(&which) {
            said.clone()
        } else {
            let Some(said) = toolchain(&dir, set)? else { return Ok(None) };
            toolchains.insert(which, said.clone());
            said
        };
        let packages = graph.roots.iter().filter_map(|r| package(&graph.units.get(*r)?.pkg).1).collect();
        let base = Base::new(&dir, set, &said, &packages)?;
        keys.push(crate_keys(graph, set, sources, &base)?);
        bases.push(base);
    }
    Ok(Some((keys, bases)))
}

/// Each set's crates' keys, and each set's base.
type Keyed = (Vec<BTreeMap<String, Key>>, Vec<Base>);

/// The crates cargo is asked for, to lint `plan`'s: cargo takes `package/feature` only for a package it is asked to
/// build, so those are linted too.
fn asked(set: &Set, plan: &Plan, keys: &BTreeMap<String, Key>) -> Vec<String> {
    let mut names: BTreeSet<String> = plan.lint.keys().cloned().collect();
    if !names.is_empty() {
        names.extend(qualified(&set.args).into_iter().filter(|name| keys.contains_key(name)));
    }
    names.into_iter().collect()
}

/// Whether every one of `packages` is in a set's workspace: a crate nothing linted is not a pass.
fn all_known(packages: &[String], keys: &[BTreeMap<String, Key>]) -> bool {
    let unknown: Vec<&str> = packages.iter().filter(|p| !keys.iter().any(|k| k.contains_key(*p))).map(String::as_str).collect();
    if !unknown.is_empty() {
        println!("clippy linted nothing: no set's workspace has {}", unknown.join(", "));
    }
    unknown.is_empty()
}

/// [`super::Command::Clippy`]: see the module's comment. `stamps` is the directory a warm machine keeps.
pub(super) fn clippy(root: &Path, sets: &[String], packages: &[String], stamps: Option<&Path>) -> anyhow::Result<i32> {
    let mut sets: Vec<Set> = sets.iter().map(|s| Set::parse(s)).collect::<anyhow::Result<_>>()?;
    if sets.is_empty() {
        bail!("clippy needs a --set");
    }
    for set in &mut sets {
        set.resolve(root)?;
    }
    let mut graphs = Vec::new();
    for graph in unit_graphs(root, &sets, &vec![Some(&[][..]); sets.len()]) {
        match graph? {
            Some(graph) => graphs.push(graph),
            None => return Ok(2),
        }
    }
    let mut sources = Sources::new(
        graphs.iter().flat_map(|g| g.units.iter()).filter_map(|u| package(&u.pkg).1),
        sets.iter().map(|set| inputs::target_dir(&root.join(&set.workspace), set)),
    );
    let Some((keys, bases)) = keys_of(root, &sets, &graphs, &mut sources)? else { return Ok(2) };
    if !all_known(packages, &keys) {
        return Ok(2);
    }
    let wanted: Option<BTreeSet<String>> = (!packages.is_empty()).then(|| packages.iter().cloned().collect());
    let plans = assign(&sets, &keys, wanted.as_ref(), &|key| stamped(stamps, key));
    let selected: Vec<Vec<String>> = sets.iter().zip(&plans).zip(&keys).map(|((set, plan), keys)| asked(set, plan, keys)).collect();
    // Cargo resolves features for the crates it is asked about: fewer than the workspace's may get other features
    // than the whole did, and then a key made from the workspace's graph is not what was linted. So the graph of
    // each selection is read as well (again at once), and a crate is stamped only when both give it one key.
    let over: Vec<Option<&[String]>> = selected
        .iter()
        .zip(&keys)
        .map(|(names, keys)| (!names.is_empty() && names.len() != keys.len()).then_some(names.as_slice()))
        .collect();
    let narrow = unit_graphs(root, &sets, &over);
    let mut failed: Vec<String> = Vec::new();
    let mut code = 0;
    // The keys whose lint passed here without saying so for another set with the same key.
    let mut unproven: BTreeSet<String> = BTreeSet::new();
    for (n, narrow) in narrow.into_iter().enumerate() {
        let (Some(set), Some(mut plan), Some(keys), Some(base), Some(mut names), Some(whole)) =
            (sets.get(n), plans.get(n).cloned(), keys.get(n), bases.get(n), selected.get(n).cloned(), graphs.get(n))
        else {
            continue;
        };
        let mut narrow = narrow?;
        let again: BTreeMap<String, String> = plan
            .same
            .iter()
            .filter_map(|(name, _)| Some((name.clone(), keys.get(name)?.digest.clone())))
            .filter(|(_, key)| unproven.contains(key))
            .collect();
        if !again.is_empty() {
            plan.same.retain(|(name, _)| !again.contains_key(name));
            plan.lint.extend(again);
            names = asked(set, &plan, keys);
            narrow = if names.len() == keys.len() { None } else { unit_graph(root, set, &names)? };
        }
        println!("== clippy {}: {}", set.name, set.describe());
        println!(
            "   {} of {} crates to lint: {} passed before with these inputs, {} the same as another set's",
            plan.lint.len(),
            plan.lint.len().saturating_add(plan.reused.len()).saturating_add(plan.same.len()),
            plan.reused.len(),
            plan.same.len()
        );
        for (name, earlier) in &plan.same {
            println!("   {name}: same inputs as in set `{earlier}`");
        }
        if names.is_empty() {
            continue;
        }
        // With no graph of a narrower selection (cargo couldn't say), nothing shows that a key is what was linted.
        let linted = match &narrow {
            Some(graph) => crate_keys(graph, set, &mut sources, base)?,
            None if names.len() == keys.len() => keys.clone(),
            None => BTreeMap::new(),
        };
        let result = lint(root, set, &names, keys.len(), &base.configuration())?;
        if result.code == 0 {
            // What was hashed before cargo ran may not be what it read: hash it all again.
            sources.forget();
            let after = crate_keys(narrow.as_ref().unwrap_or(whole), set, &mut sources, &base.again(set)?)?;
            let read = result.read(set, base, &mut sources)?;
            unproven.extend(stamp(&plan, &linted, &after, narrow.as_ref().unwrap_or(whole), &read, stamps));
        } else {
            code = if code == 1 { 1 } else { result.code };
            failed.extend(result.failed.into_iter().map(|c| format!("{c} ({})", set.name)));
        }
    }
    if code != 0 {
        failed.sort();
        println!("clippy failed: {}", failed.join(", "));
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    //! The tests that name `with_cargo_` run cargo and clippy over fixture workspaces: Bazel skips them (`BUILD.bazel`).
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt as _;

    mod leftovers;
    mod reuse;

    fn write(root: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
            std::fs::write(path, text).expect("write");
        }
    }

    fn manifest(name: &str, extra: &str) -> String {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{extra}\n")
    }

    /// A workspace of `core` (a feature `codec`), `app` that uses it and `plain` that has nothing to do with them.
    fn workspace(root: &Path) {
        write(
            root,
            &[
                ("Cargo.toml", "[workspace]\nmembers = [\"core\", \"app\", \"plain\"]\nresolver = \"3\"\n"),
                ("core/Cargo.toml", &manifest("core", "[features]\ncodec = []\n")),
                ("core/src/lib.rs", "pub fn id(x: i32) -> i32 {\n    x\n}\n"),
                ("app/Cargo.toml", &manifest("app", "[dependencies]\ncore = { path = \"../core\", features = [] }\n")),
                ("app/src/lib.rs", "pub fn id(x: i32) -> i32 {\n    core::id(x)\n}\n"),
                ("plain/Cargo.toml", &manifest("plain", "")),
                ("plain/src/lib.rs", "pub fn one() -> i32 {\n    1\n}\n"),
            ],
        );
        lock(root);
    }

    fn lock(root: &Path) {
        let out = process("cargo").args(["generate-lockfile", "--offline"]).current_dir(root).output().expect("cargo");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    /// A `cargo` that records each `clippy` it is asked for (one line each in `clippy.log`) and is cargo otherwise,
    /// except that clippy for another target than this machine's does nothing and passes: a machine needn't have
    /// that target's standard library.
    fn recording_cargo(root: &Path) -> String {
        let path = root.join("recording-cargo");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = clippy ]; then\n  echo \"$*\" >> \"$LOG\"\n  case \"$*\" in\n    *\"--target {}\"*) ;;\n    *--target*) exit 0 ;;\n  esac\nfi\nexec cargo \"$@\"\n",
            host()
        );
        write(root, &[("recording-cargo", &script)]);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path.display().to_string()
    }

    fn set(root: &Path, extra: Value) -> String {
        let mut set = json!({"name": "linux", "env": {"CARGO_TARGET_DIR": root.join("target").display().to_string()}});
        for (k, v) in extra.as_object().expect("an object") {
            set[k] = v.clone();
        }
        set.to_string()
    }

    fn host() -> String {
        let out = process("rustc").arg("-vV").output().expect("rustc");
        String::from_utf8_lossy(&out.stdout).lines().find_map(|l| l.strip_prefix("host: ").map(str::to_owned)).expect("a host")
    }

    #[test]
    fn features_name_the_packages_they_qualify() {
        let args: Vec<String> =
            ["--features", "simee/openh264,dep?/x plain", "--profile", "ci", "--features=b/y"].iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(qualified(&args).into_iter().collect::<Vec<_>>(), ["b", "dep", "simee"]);
    }

    #[test]
    fn a_package_id_names_its_directory_and_crate() {
        assert_eq!(package("path+file:///w/crates/sim-core#0.5.1"), ("sim-core".to_owned(), Some(PathBuf::from("/w/crates/sim-core"))));
        assert_eq!(
            package("path+file:///w/crates/sim-core#simee-core@0.5.1"),
            ("simee-core".to_owned(), Some(PathBuf::from("/w/crates/sim-core")))
        );
        assert_eq!(package("registry+https://github.com/rust-lang/crates.io-index#serde@1.0.1").0, "serde");
        assert_eq!(package("registry+https://github.com/rust-lang/crates.io-index#serde@1.0.1").1, None);
        assert_eq!(package("git+https://example.com/org/dep?rev=a/b#1.0.0").0, "dep");
    }

    #[test]
    fn a_crate_is_assigned_to_the_first_set_with_its_inputs_unless_that_set_is_exhaustive() {
        let sets: Vec<Set> =
            ["a", "b", "c"].iter().map(|n| Set::parse(&json!({"name": n, "exhaustive": *n == "c"}).to_string()).expect("set")).collect();
        let key = |k: &str| Key { digest: k.to_owned(), sensitive: false, unprovable: None };
        let keys = vec![
            BTreeMap::from([("x".to_owned(), key("1")), ("y".to_owned(), key("2"))]),
            BTreeMap::from([("x".to_owned(), key("1")), ("y".to_owned(), key("3"))]),
            BTreeMap::from([("x".to_owned(), key("1"))]),
        ];
        let plans = assign(&sets, &keys, None, &|k| k == "2");
        assert_eq!(plans[0].lint.keys().collect::<Vec<_>>(), ["x"]);
        assert_eq!(plans[0].reused, ["y"]);
        assert_eq!(plans[1].lint.keys().collect::<Vec<_>>(), ["y"]);
        assert_eq!(plans[1].same, [("x".to_owned(), "a".to_owned())]);
        assert!(plans[2].lint.contains_key("x") && plans[2].same.is_empty(), "{:?}: an exhaustive set lints it again", plans[2]);
        let wanted = BTreeSet::from(["y".to_owned()]);
        let only = assign(&sets, &keys, Some(&wanted), &|_| false);
        assert!(only[0].lint.contains_key("y") && !only[0].lint.contains_key("x"));
    }

    /// The sets of an exhaustive one lint what another set would have given the same inputs.
    #[test]
    fn an_exhaustive_set_lints_every_crate() {
        let sets: Vec<Set> = [("a", false), ("b", true)]
            .iter()
            .map(|(n, e)| Set::parse(&json!({"name": n, "exhaustive": e}).to_string()).expect("set"))
            .collect();
        let keys = vec![BTreeMap::from([("x".to_owned(), Key { digest: "1".to_owned(), sensitive: false, unprovable: None })]); 2];
        let plans = assign(&sets, &keys, None, &|_| false);
        assert!(plans[0].lint.contains_key("x") && plans[1].lint.contains_key("x"));
    }

    #[test]
    fn with_cargo_every_crate_is_linted_on_every_target() {
        let scratch = mek_testkit::Scratch::new("clippy-targets");
        let root = scratch.path();
        workspace(root);
        // Names no platform, but `PathBuf` is larger on Windows: `result_large_err` fails there and not here.
        write(
            root,
            &[(
                "plain/src/lib.rs",
                "use std::path::PathBuf;\npub struct Moved {\n    pub from: PathBuf,\n    pub to: PathBuf,\n    pub cwd: PathBuf,\n    pub home: PathBuf,\n}\npub fn f(x: u8) -> Result<u8, Moved> {\n    Ok(x)\n}\n",
            )],
        );
        let log = root.join("clippy.log");
        let program = recording_cargo(root);
        let on = |name: &str, target: &str| {
            set(
                root,
                json!({"name": name, "target": target, "program": [program], "env": {"LOG": log.display().to_string(), "CARGO_TARGET_DIR": root.join("target").display().to_string()}}),
            )
        };
        // A third target that is no machine's this runs on.
        let sets = [on("here", &host()), on("windows", "x86_64-pc-windows-msvc"), on("arm", "aarch64-unknown-linux-musl")];
        assert_eq!(clippy(root, &sets, &[], None).expect("ran"), 0);
        let lines: Vec<String> = std::fs::read_to_string(&log).expect("log").lines().map(str::to_owned).collect();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains("--workspace") && lines[0].contains(&format!("--target {}", host())), "{}", lines[0]);
        for line in &lines {
            assert!(line.contains("--workspace") && line.contains("--no-deps") && line.contains("--keep-going"), "{line}");
        }
        assert!(lines[1].contains("--target x86_64-pc-windows-msvc") && lines[2].contains("--target aarch64-unknown-linux-musl"));
    }

    #[test]
    fn with_cargo_a_feature_set_lints_only_the_crates_the_features_reach() {
        let scratch = mek_testkit::Scratch::new("clippy-features");
        let root = scratch.path();
        workspace(root);
        let log = root.join("clippy.log");
        let program = recording_cargo(root);
        let on = |name: &str, args: Value| {
            set(
                root,
                json!({"name": name, "args": args, "program": [program], "env": {"LOG": log.display().to_string(), "CARGO_TARGET_DIR": root.join("target").display().to_string()}}),
            )
        };
        let sets = [on("default", json!([])), on("codec", json!(["--features", "core/codec"]))];
        assert_eq!(clippy(root, &sets, &[], None).expect("ran"), 0);
        let lines: Vec<String> = std::fs::read_to_string(&log).expect("log").lines().map(str::to_owned).collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[1].contains("-p app") && lines[1].contains("-p core") && !lines[1].contains("plain"),
            "plain has the same units in both: {}",
            lines[1]
        );
    }

    #[test]
    fn with_cargo_a_stamp_skips_a_crate_until_it_or_what_it_uses_changes() {
        let scratch = mek_testkit::Scratch::new("clippy-stamps");
        let root = scratch.path();
        workspace(root);
        let log = root.join("clippy.log");
        let stamps = root.join("stamps");
        let program = recording_cargo(root);
        let sets = [set(
            root,
            json!({"program": [program], "env": {"LOG": log.display().to_string(), "CARGO_TARGET_DIR": root.join("target").display().to_string()}}),
        )];
        let runs = || std::fs::read_to_string(&log).map_or_else(|_| Vec::new(), |t| t.lines().map(str::to_owned).collect::<Vec<_>>());
        assert_eq!(clippy(root, &sets, &[], Some(&stamps)).expect("ran"), 0);
        assert_eq!(runs().len(), 1);
        assert_eq!(clippy(root, &sets, &[], Some(&stamps)).expect("ran"), 0);
        assert_eq!(runs().len(), 1, "everything passed with these inputs: nothing to lint");
        // A change to `core` lints it and `app`, which uses it; `plain` stays.
        write(root, &[("core/src/lib.rs", "pub fn id(x: i32) -> i32 {\n    x + 1\n}\n")]);
        assert_eq!(clippy(root, &sets, &[], Some(&stamps)).expect("ran"), 0);
        let last = runs().pop().expect("a run");
        assert!(last.contains("-p core") && last.contains("-p app") && !last.contains("plain"), "{last}");
        // A change to `app` lints `app` alone.
        write(root, &[("app/src/lib.rs", "pub fn id(x: i32) -> i32 {\n    core::id(x) + 1\n}\n")]);
        assert_eq!(clippy(root, &sets, &[], Some(&stamps)).expect("ran"), 0);
        let last = runs().pop().expect("a run");
        assert!(last.contains("-p app") && !last.contains("-p core") && !last.contains("plain"), "{last}");
        // clippy's own configuration is an input of every crate.
        write(root, &[("clippy.toml", "msrv = \"1.80\"\n")]);
        assert_eq!(clippy(root, &sets, &[], Some(&stamps)).expect("ran"), 0);
        assert!(runs().pop().expect("a run").contains("--workspace"));
        // Without a stamp directory every run lints.
        let before = runs().len();
        assert_eq!(clippy(root, &sets, &[], None).expect("ran"), 0);
        assert_eq!(runs().len(), before + 1);
    }

    /// Cargo gives a crate's dependencies the features the crates it is asked about want: a selection narrower than the
    /// workspace can build them otherwise, and then the workspace's graph is not what was linted.
    #[test]
    fn with_cargo_a_crate_linted_with_other_features_than_the_workspace_has_is_not_stamped() {
        let scratch = mek_testkit::Scratch::new("clippy-narrow");
        let root = scratch.path();
        workspace(root);
        write(
            root,
            &[
                ("core/Cargo.toml", &manifest("core", "[features]\ncodec = []\nextra = []\n")),
                ("other/Cargo.toml", &manifest("other", "[dependencies]\ncore = { path = \"../core\", features = [\"extra\"] }\n")),
                ("other/src/lib.rs", "pub use core::id;\n"),
                ("Cargo.toml", "[workspace]\nmembers = [\"core\", \"app\", \"plain\", \"other\"]\nresolver = \"3\"\n"),
            ],
        );
        lock(root);
        let (log, stamps, program) = (root.join("clippy.log"), root.join("stamps"), recording_cargo(root));
        let sets = [set(
            root,
            json!({"program": [program], "env": {"LOG": log.display().to_string(), "CARGO_TARGET_DIR": root.join("target").display().to_string()}}),
        )];
        let only_app = ["app".to_owned()];
        for runs in 1..=2 {
            assert_eq!(clippy(root, &sets, &only_app, Some(&stamps)).expect("ran"), 0);
            assert_eq!(std::fs::read_to_string(&log).expect("log").lines().count(), runs, "linted again: its stamp isn't there");
        }
        assert!(!stamps.exists(), "no stamp for a key that isn't what was linted");
        // Asked about everything, the workspace's own graph is what is linted, and that is stamped.
        assert_eq!(clippy(root, &sets, &[], Some(&stamps)).expect("ran"), 0);
        assert_eq!(std::fs::read_dir(&stamps).expect("stamps").count(), 4);
    }

    #[test]
    fn with_cargo_only_the_named_crates_are_linted() {
        let scratch = mek_testkit::Scratch::new("clippy-packages");
        let root = scratch.path();
        workspace(root);
        let log = root.join("clippy.log");
        let program = recording_cargo(root);
        let sets = [set(
            root,
            json!({"program": [program], "env": {"LOG": log.display().to_string(), "CARGO_TARGET_DIR": root.join("target").display().to_string()}}),
        )];
        assert_eq!(clippy(root, &sets, &["plain".to_owned()], None).expect("ran"), 0);
        let lines = std::fs::read_to_string(&log).expect("log");
        assert!(lines.contains("-p plain") && !lines.contains("-p core"), "{lines}");
    }

    /// A lint that fails today fails here, in the set it fails in and in no other: one fixture for each way a set
    /// differs (its features, its cfgs, its target), linted by the real clippy. A target other than this machine's
    /// needs its standard library installed, which a test can't count on: the arguments for one are checked above.
    #[test]
    fn with_cargo_a_lint_that_fails_in_one_set_fails_there_and_names_it() {
        let bad = "pub fn one() -> i32 {\n    return 1;\n}\n";
        let host = host();
        for (gate, failing) in [
            ("feature = \"codec\"", json!({"args": ["--features", "core/codec"]})),
            ("simee_no_sdk", json!({"cfg": ["simee_no_sdk"]})),
            ("simee_on_target", json!({"target": host, "cfg": ["simee_on_target"]})),
        ] {
            let scratch = mek_testkit::Scratch::new("clippy-fails");
            let root = scratch.path();
            workspace(root);
            write(
                root,
                &[(
                    "core/Cargo.toml",
                    &manifest(
                        "core",
                        "[features]\ncodec = []\n[lints.rust]\nunexpected_cfgs = { level = \"warn\", check-cfg = ['cfg(simee_no_sdk)', 'cfg(simee_on_target)'] }",
                    ),
                )],
            );
            write(root, &[("core/src/lib.rs", &format!("pub fn id(x: i32) -> i32 {{\n    x\n}}\n#[cfg({gate})]\n{bad}"))]);
            let plain = set(root, json!({"name": "plain"}));
            let mut failing = failing;
            failing["name"] = json!("failing");
            let failing = set(root, failing);
            assert_eq!(clippy(root, std::slice::from_ref(&plain), &[], None).expect("ran"), 0, "{gate}: the default set");
            assert_eq!(clippy(root, std::slice::from_ref(&failing), &[], None).expect("ran"), 1, "{gate}: its own set");
            assert_eq!(clippy(root, &[plain, failing], &[], None).expect("ran"), 1, "{gate}: both");
        }
    }

    #[test]
    fn with_cargo_a_failed_set_leaves_no_stamp_and_a_later_run_still_fails() {
        let scratch = mek_testkit::Scratch::new("clippy-failed-stamp");
        let root = scratch.path();
        workspace(root);
        write(root, &[("plain/src/lib.rs", "pub fn one() -> i32 {\n    return 1;\n}\n")]);
        let stamps = root.join("stamps");
        let sets = [set(root, json!({}))];
        for _ in 0..2 {
            assert_eq!(clippy(root, &sets, &[], Some(&stamps)).expect("ran"), 1);
        }
        assert!(!stamps.exists(), "a failed set stamps nothing");
    }
}
