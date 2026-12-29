//! Incremental compilation where the job's target directory outlives it (#409): a warm slot, a runner's slot and
//! a box, each of which has a cache ([`super::job_cache`]). Only here is it known which machine a job got, so the
//! default is set here and not in the spec: on with a cache, and nothing at all on a clean machine, which would
//! only write state it throws away. `incremental: true | false` is in the spec's environment already and wins.
//!
//! Kept state can also break a build that is fine, so a failure that says so ([`stale`]) has it dropped and the
//! command run once more (docs/ci.md, "A broken target dir"); and it grows, so it is held under [`MAX_STATE`].
//!
//! `mek job` may be root where the target directory is the job's: nothing here follows a symlink, and the caller
//! ends the job's processes first.

#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use mek_machines::job::Spec;

const VARIABLE: &str = "CARGO_INCREMENTAL";
const TARGET_DIR: &str = "CARGO_TARGET_DIR";

/// The most a kept target directory's `incremental/` directories hold when a job's command starts: a choice, not a
/// measurement, that leaves most of a 100 GB slot to the build itself.
pub(super) const MAX_STATE: u64 = 10 << 30;

/// How much of the end of a command's stderr is kept for [`stale`]: cargo stops soon after the first failure.
pub(super) const MAX_STDERR: usize = 256 << 10;

/// Where state is renamed to, beside its `incremental/`, before it is deleted: a machine can stop at any moment, and
/// rustc crashes on a crate's state that is half there.
const DROPPED: &str = "incremental.dropped";

/// How deep below the target directory an `incremental/` is: `llvm-cov-target/<triple>/<profile>/incremental`, and the same
/// below a `brrrlift-...`.
const DEPTH: usize = 4;

/// How every directory of Cranelift output in the kept target directory is named, so the ones to drop are found.
const CRANELIFT: &str = "brrrlift";

/// The Cranelift target directory of a build whose backend has no name: empty before the build, gone after it.
const UNNAMED: &str = "brrrlift-unnamed";

/// A command as `env NAME=VALUE... program args` gives it: the variables, then the program and its arguments. An
/// `env` with a flag of its own (`-u`, `-i`) isn't read: its program is `env`.
fn read(argv: &[String]) -> (Vec<(&str, &str)>, &[String]) {
    let Some((_, rest)) = argv.split_first().filter(|(program, _)| *program == "env") else { return (Vec::new(), argv) };
    let set: Vec<(&str, &str)> = rest.iter().map_while(|a| a.split_once('=').filter(|(name, _)| !name.starts_with('-'))).collect();
    let program = rest.get(set.len()..).unwrap_or_default();
    if program.first().is_some_and(|p| p.starts_with('-')) { (Vec::new(), argv) } else { (set, program) }
}

/// Whether `argv` builds with cargo: cargo itself, or mek's tool for the functions that run
/// it more than once. An `env NAME=VALUE...` before it is read past.
fn builds(argv: &[String]) -> bool {
    let (_, argv) = read(argv);
    let argv: Vec<&str> = argv.iter().take(3).map(String::as_str).collect();
    matches!(argv.as_slice(), ["cargo", ..] | ["brrrlift", "cargo", ..] | ["mek", "tool", "coverage" | "features" | "rustdoc" | "with-cfg"])
}

/// The command that names the backend a Cranelift build in the kept target directory will use, run as the job in the
/// build's directory and environment after `prepare`, which may install one. It writes two SHA-256 sums to `to`, of
/// brrrlift itself and of the file `brrrlift path` answers, and fails when either can't be read. `None` for a build that is
/// not brrrlift's, or that says where its output goes.
pub(super) fn ask_backend(spec: &Spec, to: &str) -> Option<Vec<String>> {
    let (set, program) = read(&spec.argv);
    let ["brrrlift", "cargo", ..] = program.iter().take(2).map(String::as_str).collect::<Vec<_>>()[..] else { return None };
    if spec.env.contains_key(TARGET_DIR) || set.iter().any(|(name, _)| *name == TARGET_DIR) {
        return None;
    }
    // `brrrlift cargo`'s own options pick the backend, and `brrrlift path` takes the same ones.
    let mut options = Vec::new();
    let mut rest = program.iter().skip(2);
    while let Some(option) = rest.next() {
        if ["--tag=", "--toolchain="].iter().any(|o| option.starts_with(o)) {
            options.push(option.clone());
        } else if ["--tag", "--toolchain"].contains(&option.as_str()) {
            options.push(option.clone());
            options.extend(rest.next().cloned());
        } else {
            break;
        }
    }
    let script = r#"b=$(brrrlift path "$@") && w=$(command -v brrrlift) && { sha256sum <"$w" && sha256sum <"$b"; } >"$0""#;
    let before = spec.argv.len().saturating_sub(program.len());
    let mut argv: Vec<String> = spec.argv.iter().take(before).cloned().collect();
    argv.extend(["sh", "-c", script, to].map(str::to_owned));
    argv.extend(options);
    Some(argv)
}

/// The name of the target directory for what [`ask_backend`]'s command wrote: 16 hex digits of each sum.
pub(super) fn backend_name(sums: &str) -> Option<String> {
    let sums: Vec<&str> = sums.lines().filter_map(|l| l.split_whitespace().next()).collect();
    let [wrapper, backend] = sums[..] else { return None };
    let short = |sum: &str| (sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit())).then(|| sum[..16].to_owned());
    Some(format!("{CRANELIFT}-{}-{}", short(backend)?, short(wrapper)?))
}

/// Readies the kept `target` for a Cranelift build whose directory is called `name` ([`backend_name`]): every other
/// Cranelift directory goes, all of them when there is no name. The directory to build in.
pub(super) fn ready_cranelift(target: &Path, name: Option<&str>) -> std::io::Result<PathBuf> {
    if is_directory(target) {
        // What a delete that was cut off left.
        clear(&target.join(DROPPED))?;
        for (path, _) in directories(target).into_iter().filter(|(_, n)| n.starts_with(CRANELIFT) && Some(n.as_str()) != name) {
            discard(&path, &path)?;
        }
    }
    Ok(target.join(name.unwrap_or(UNNAMED)))
}

/// Drops what a Cranelift build with no name for its backend left in the kept `target`.
pub(super) fn drop_unnamed(target: &Path) -> std::io::Result<()> {
    if is_directory(target) { clear(&target.join(UNNAMED)) } else { Ok(()) }
}

/// Turns incremental on for a cargo build whose target directory is kept in `cache`, unless the spec or an `env`
/// before the command says. The kept target directory, when the command builds incrementally in it.
///
/// Which directory a build gets there, so that cargo never takes another compiler's output as fresh. cargo's
/// fingerprints have what `rustc -vV` says, so two toolchains are told apart in one directory. They don't have
/// `RUSTC_WRAPPER`, which is how brrrlift works: not that there is one, nor which brrrlift it is, nor the backend it
/// loads (cargo 1.100.1, 2026-12-20: after a build through one wrapper, a build through another and one with none are both
/// `Fresh`; another toolchain compiles). So:
///
/// - an LLVM build uses `target` itself;
/// - a Cranelift build (`brrrlift cargo`), incremental or not, uses `cranelift`: `target/brrrlift-<backend>-<brrrlift>`, named by
///   the SHA-256 of the backend's file and of brrrlift's own, asked when the job runs ([`ask_backend`]). A slot's
///   volume outlives the image, so a new pin must not find the old one's output. Only the directory of the backend in use
///   is kept ([`ready_cranelift`]);
/// - a Cranelift build whose backend can't be named uses `target/brrrlift-unnamed`, empty before it and dropped after it
///   ([`drop_unnamed`]), with no incremental state.
///
/// Only the command itself is read, after an `env NAME=VALUE...`: a script that runs brrrlift gets `target`, as LLVM does.
pub(super) fn where_kept(spec: &mut Spec, cache: Option<&Path>, cranelift: Option<&Path>) -> Option<PathBuf> {
    let cache = cache?;
    let (set, _) = read(&spec.argv);
    if !builds(&spec.argv) || spec.env.contains_key(TARGET_DIR) || set.iter().any(|(name, _)| *name == TARGET_DIR) {
        return None;
    }
    let said = set.iter().rev().find(|(name, _)| *name == VARIABLE).map(|(_, value)| (*value).to_owned());
    if let Some(dir) = cranelift {
        spec.env.insert(TARGET_DIR.to_owned(), dir.display().to_string());
        if dir.ends_with(UNNAMED) {
            return None;
        }
    }
    let value = said.unwrap_or_else(|| spec.env.entry(VARIABLE.to_owned()).or_insert_with(|| "1".to_owned()).clone());
    (value == "1").then(|| cache.join("target"))
}

/// Why a build failed, when kept state did it and not the code.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Stale {
    /// What the log says about it.
    pub why: &'static str,
    /// The crates whose metadata is stale, as rustc names them: they are built again too.
    crates: BTreeSet<String>,
}

/// Reads a command's exit code and stderr for a failure that kept state caused: an ICE in `rustc_incremental` or the
/// dep graph, a crate's stale metadata (E0460, E0786), or a link that misses a name only LLVM gives. rustc's own lines start the line; a failing test's output
/// is indented by nextest, so a test that prints one of these isn't run again.
pub(super) fn stale(exit: Option<i32>, stderr: &str) -> Option<Stale> {
    if exit.is_none_or(|code| code == 0) {
        return None;
    }
    let metadata: Vec<&str> = stderr.lines().filter(|l| ["error[E0460]", "error[E0786]"].iter().any(|code| l.starts_with(code))).collect();
    if !metadata.is_empty() {
        // Every name in backticks: "found possibly newer version of crate `a` which `b` depends on".
        let crates = metadata.iter().flat_map(|l| l.split('`').skip(1).step_by(2)).map(str::to_owned).collect();
        return Some(Stale { why: "a crate's metadata is stale", crates });
    }
    if stderr.lines().any(|l| l.starts_with("error: linking with")) && stderr.lines().any(misses_llvms_name) {
        return Some(Stale { why: "a crate's object files are from two builds", crates: stderr.lines().filter_map(linked).collect() });
    }
    let ice = stderr.lines().any(|l| l.starts_with("error: internal compiler error") || l.starts_with("thread 'rustc'"));
    // The last is a lost `query-cache.bin`: only its backtrace names `rustc_incremental`, and that can be off.
    let incremental = ["rustc_incremental", "dep graph", "dep-graph", "incremental compilation error", "failed to load disk-cached value"];
    (ice && incremental.iter().any(|s| stderr.contains(s)))
        .then(|| Stale { why: "rustc crashed on its incremental state", crates: BTreeSet::new() })
}

/// Whether `argv` builds with cargo in the kept `target/`, incrementally or not, and so can fill its volume.
pub(super) fn fills_target(argv: &[String]) -> bool {
    let (_, program) = read(argv);
    builds(argv) || program.iter().take(3).eq(["mek", "tool", "clippy"])
}

/// Whether a command's exit code and stderr say that a build ended for want of room: an error of rustc's or cargo's, the
/// cause cargo gives below one, or what a linker said, which rustc puts in a note. Not a line of source that rustc shows,
/// nor a failing test's output, which nextest indents.
///
/// A linker killed by a bus error counts: lld maps its output file, which has holes until it is written, so on a full
/// volume the kernel can send it SIGBUS and nobody says "No space left on device" (probably so in simee's `test()`,
/// 2026-12-28 19:19 UTC: 10.6 GiB free at the start of a build that writes about 13).
/// The volume's free space is asked too (`super::room::drop_for_build`).
pub(super) fn out_of_room(exit: Option<i32>, stderr: &str) -> bool {
    const FULL: &str = "No space left on device";
    let (mut cause, mut linking) = (false, false);
    exit.is_some_and(|code| code != 0)
        && stderr.lines().any(|line| {
            let error = line.starts_with("error") || line.starts_with("rustc-LLVM ERROR");
            linking |= line.starts_with("error: linking with");
            // As gcc's driver says it, or rustc of a linker it started itself.
            let bus_error = linking && ["terminated with signal 7 [", "failed: signal: 7 ("].iter().any(|s| line.contains(s));
            let said = bus_error || line.contains(FULL) && (error || cause || linking);
            cause = line == "Caused by:";
            said
        })
}

/// Whether a linker's line says that a symbol named `<name>.llvm.<number>` is missing. LLVM gives a crate's private item
/// that name when it shares it between the crate's object files, so no source can ask for one: the object files are not
/// from one build. A job that was cancelled as it compiled left a slot of simee's so, and the next five that built there
/// were red (2026-12-26).
fn misses_llvms_name(line: &str) -> bool {
    ["undefined", "isn't defined"].iter().any(|s| line.contains(s))
        && line.split(".llvm.").skip(1).any(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

/// The crate whose object file a linker's line names: `>>>  <target>/deps/<crate>-<hash>.<unit>.rcgu.o:(...)`, or the
/// `lib<crate>-<hash>.rlib` it is in.
fn linked(line: &str) -> Option<String> {
    let (_, file) = line.trim_start().strip_prefix(">>>")?.rsplit_once("/deps/")?;
    let (name, rest) = file.split_once('-')?;
    let hash = rest.get(..16).filter(|hash| hash.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let library = rest.strip_prefix(hash).is_some_and(|end| end.starts_with(".rlib"));
    Some(name.strip_prefix("lib").filter(|_| library).unwrap_or(name).to_owned())
}

/// Drops every `incremental/` under `target`, and the build of each crate `stale` names, so cargo builds it again.
pub(super) fn drop_state(target: &Path, stale: &Stale) -> std::io::Result<()> {
    for state in states(target) {
        discard(&state, &state)?;
        let Some(profile) = state.parent().filter(|_| !stale.crates.is_empty()) else { continue };
        // cargo's fingerprints: `.fingerprint/<package>-<hash>`, or `build/<package>/<hash>` in its newer layout.
        for dir in [profile.join(".fingerprint"), profile.join("build")] {
            for (path, name) in directories(&dir) {
                if stale.crates.iter().any(|c| is_build_of(&name, c)) {
                    std::fs::remove_dir_all(path)?;
                }
            }
        }
    }
    Ok(())
}

/// Drops every `incremental/` under `target`, to make room (`super::room`): the next build compiles again what it
/// held. Whether there was any.
pub(super) fn drop_all(target: &Path) -> std::io::Result<bool> {
    let states = states(target);
    for state in &states {
        discard(state, state)?;
    }
    Ok(!states.is_empty())
}

/// Drops the pages rustdoc wrote under the kept `target` (`doc/`, and a `<triple>/doc/`). Whether there were any. rustdoc
/// merges each crate into files that all crates share, under one lock, so on what earlier commits left each `cargo doc`
/// takes longer than the last; nobody reads a check's pages.
pub(super) fn drop_docs(target: &Path) -> std::io::Result<bool> {
    // A symlink in the target directory's own place leads out of it.
    if !is_directory(target) {
        return Ok(false);
    }
    let mut any = false;
    for dir in std::iter::once(target.to_path_buf()).chain(directories(target).into_iter().map(|(path, _)| path)) {
        let doc = dir.join("doc");
        if is_directory(&doc) {
            discard(&doc, &doc)?;
            any = true;
        }
    }
    Ok(any)
}

/// Deletes `path`, an `incremental/` directory (`state`) or a crate's in it, so that it is there whole or not at all
/// whenever this is cut off. What an earlier one left goes first.
fn discard(path: &Path, state: &Path) -> std::io::Result<()> {
    let dropped = state.with_file_name(DROPPED);
    clear(&dropped)?;
    std::fs::rename(path, &dropped)?;
    std::fs::remove_dir_all(dropped)
}

/// Deletes `dir` when it is there.
fn clear(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Whether cargo's directory `name` is of the package that rustc calls `krate`.
fn is_build_of(name: &str, krate: &str) -> bool {
    let name = name.replace('-', "_");
    let Some(rest) = name.strip_prefix(&krate.replace('-', "_")) else { return false };
    rest.is_empty() || rest.strip_prefix('_').is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Holds `target`'s `incremental/` directories to `max` bytes together, dropping the crates' state that was written
/// longest ago first. How many bytes it dropped.
pub(super) fn prune(target: &Path, max: u64) -> std::io::Result<u64> {
    let mut crates: Vec<(SystemTime, PathBuf, PathBuf, u64)> = Vec::new();
    for state in states(target) {
        clear(&state.with_file_name(DROPPED))?;
        for (path, _) in directories(&state) {
            let written = std::fs::symlink_metadata(&path)?.modified()?;
            let size = size(&path);
            crates.push((written, path, state.clone(), size));
        }
    }
    crates.sort();
    let mut total = crates.iter().fold(0u64, |sum, (.., size)| sum.saturating_add(*size));
    let mut dropped = 0u64;
    for (_, path, state, size) in crates {
        if total <= max {
            break;
        }
        discard(&path, &state)?;
        total = total.saturating_sub(size);
        dropped = dropped.saturating_add(size);
    }
    Ok(dropped)
}

/// The `incremental/` directories under `target`, at most [`DEPTH`] down.
fn states(target: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    // A symlink in the target directory's own place leads out of it.
    let mut level = if is_directory(target) { vec![target.to_path_buf()] } else { Vec::new() };
    for _ in 0..DEPTH {
        let mut next = Vec::new();
        for (path, name) in level.iter().flat_map(|dir| directories(dir)) {
            match name.as_str() {
                "incremental" => found.push(path),
                // Large, and never above one.
                DROPPED | ".fingerprint" | "build" | "deps" | "doc" | "examples" => {}
                _ => next.push(path),
            }
        }
        level = next;
    }
    found
}

/// Whether `path` is a directory itself, not a symlink to one.
fn is_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// The directories in `dir`, with their names; a symlink isn't one, and what can't be read isn't there.
fn directories(dir: &Path) -> Vec<(PathBuf, String)> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| (e.path(), e.file_name().to_string_lossy().into_owned()))
        .collect()
}

/// The bytes of the files under `dir`.
pub(super) fn size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries.flatten().fold(0u64, |sum, entry| {
        sum.saturating_add(match entry.metadata() {
            Ok(m) if m.is_dir() => size(&entry.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_testkit::Scratch;
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn spec(argv: &[&str], env: &[(&str, &str)]) -> Spec {
        let mut spec: Spec = serde_json::from_value(serde_json::json!({
            "id": "",
            "function": "test",
            "workspace": "",
            "env": {},
            "source": { "kind": "tarball", "url": "", "token": "", "commit": "" },
            "argv": argv,
            "time_limit_secs": 1,
        }))
        .expect("a spec");
        spec.env = env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect::<BTreeMap<_, _>>();
        spec
    }

    #[test]
    fn incremental_is_on_where_the_target_is_kept_unless_the_call_says() {
        let cache = Path::new("/cache");
        let of = |argv: &[&str], env: &[(&str, &str)], cache: Option<&Path>| {
            let mut spec = spec(argv, env);
            let kept = where_kept(&mut spec, cache, None);
            (spec.env.get(VARIABLE).cloned(), kept)
        };
        let target = Some(PathBuf::from("/cache/target"));
        let (on, off) = (Some("1".to_owned()), Some("0".to_owned()));
        for argv in [
            &["cargo", "clippy"][..],
            &["env", "FOO=1", "cargo", "clippy"],
            &["mek", "tool", "coverage", "--floor", "1"],
            &["mek", "tool", "features"],
            &["mek", "tool", "rustdoc", "--run", "{}"],
            &["mek", "tool", "with-cfg", "--cfg", "a", "--", "cargo", "clippy"],
        ] {
            assert_eq!(of(argv, &[], Some(cache)), (on.clone(), target.clone()), "{argv:?}");
            assert_eq!(of(argv, &[(VARIABLE, "1")], Some(cache)), (on.clone(), target.clone()), "{argv:?}");
            assert_eq!(of(argv, &[(VARIABLE, "0")], Some(cache)), (off.clone(), None), "{argv:?}");
            // A clean machine: what the call says, and no more.
            assert_eq!(of(argv, &[], None), (None, None), "{argv:?}");
            assert_eq!(of(argv, &[(VARIABLE, "1")], None), (on.clone(), None), "{argv:?}");
        }
        // An `env` before the command says it too (docs/machines.md), and wins.
        assert_eq!(of(&["env", "CARGO_INCREMENTAL=0", "cargo", "build"], &[], Some(cache)), (None, None));
        assert_eq!(of(&["env", "CARGO_INCREMENTAL=1", "cargo", "build"], &[(VARIABLE, "0")], Some(cache)), (off, target));
        assert_eq!(of(&["env", "CARGO_TARGET_DIR=t", "cargo", "build"], &[], Some(cache)), (None, None));
        assert_eq!(of(&["env", "-u", "FOO", "cargo", "build"], &[], Some(cache)), (None, None), "not read");
        // Not cargo's, or not in the kept target directory.
        assert_eq!(of(&["bazel", "build"], &[], Some(cache)), (None, None));
        assert_eq!(of(&["mek", "tool", "shell-test"], &[("CARGO_TARGET_DIR", "")], Some(cache)), (None, None));
        assert_eq!(of(&["cargo", "test"], &[("CARGO_TARGET_DIR", "")], Some(cache)), (None, None));
    }

    const ONE: &str = "brrrlift-aaaaaaaaaaaaaaaa-cccccccccccccccc";
    const TWO: &str = "brrrlift-bbbbbbbbbbbbbbbb-cccccccccccccccc";

    #[test]
    fn a_cranelift_build_never_uses_the_target_directory_of_an_llvm_one() {
        let cache = Some(Path::new("/cache"));
        let kept = Some(PathBuf::from("/cache/target"));
        let of = |argv: &[&str], env: &[(&str, &str)], dir: &str| {
            let mut spec = spec(argv, env);
            let kept = where_kept(&mut spec, cache, Some(&Path::new("/cache/target").join(dir)));
            (spec.env.get(TARGET_DIR).cloned(), spec.env.get(VARIABLE).cloned(), kept)
        };
        let cranelift = ["brrrlift", "cargo", "nextest", "run"];
        let (dir, on, off) = (Some(format!("/cache/target/{ONE}")), Some("1".to_owned()), Some("0".to_owned()));
        assert_eq!(of(&cranelift, &[], ONE), (dir.clone(), on, kept));
        assert_eq!(of(&cranelift, &[(VARIABLE, "0")], ONE), (dir.clone(), off, None), "with no incremental state too");
        assert_eq!(of(&["env", "CARGO_INCREMENTAL=0", "brrrlift", "cargo", "build"], &[], ONE), (dir, None, None), "on a box");
        assert_eq!(of(&cranelift, &[], UNNAMED), (Some("/cache/target/brrrlift-unnamed".to_owned()), None, None), "nothing is kept");
        let mut llvm = spec(&["cargo", "nextest", "run"], &[]);
        assert!(ask_backend(&llvm, "to").is_none());
        where_kept(&mut llvm, cache, None);
        assert_eq!(llvm.env.get(TARGET_DIR), None, "the slot's own");
    }

    #[test]
    fn the_backend_is_asked_for_as_the_build_will_ask() {
        let ask = |argv: &[&str], env: &[(&str, &str)]| {
            ask_backend(&spec(argv, env), "~/to").map(|a| a.into_iter().filter(|a| !a.contains("sha256sum")).collect::<Vec<_>>().join(" "))
        };
        assert_eq!(ask(&["brrrlift", "cargo", "build", "--tag", "x"], &[]).as_deref(), Some("sh -c ~/to"), "cargo's own option");
        let tagged = ["env", "BRRRLIFT_HOME=/b", "brrrlift", "cargo", "--tag", "rustc-1.100.1-2", "--toolchain=1.100.1", "build"];
        assert_eq!(ask(&tagged, &[]).as_deref(), Some("env BRRRLIFT_HOME=/b sh -c ~/to --tag rustc-1.100.1-2 --toolchain=1.100.1"));
        assert_eq!(ask(&["brrrlift", "cargo", "build"], &[(TARGET_DIR, "target")]), None, "what the spec says wins");
        assert_eq!(ask(&["env", "CARGO_TARGET_DIR=t", "brrrlift", "cargo", "build"], &[]), None);
        for other in [&["cargo", "build"][..], &["brrrlift", "path"], &["env", "-i", "brrrlift", "cargo", "build"], &["env"], &[]] {
            assert_eq!(ask(other, &[]), None, "{other:?}");
        }
    }

    #[test]
    fn a_directory_is_named_by_both_sums_or_not_at_all() {
        let (a, b, c) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
        assert_eq!(backend_name(&format!("{c}  -\n{a}  -\n")).as_deref(), Some(ONE));
        assert_eq!(backend_name(&format!("{c}  -\n{b}  -\n")).as_deref(), Some(TWO), "another backend");
        assert_ne!(backend_name(&format!("{b}  -\n{a}  -\n")).as_deref(), Some(ONE), "another brrrlift");
        for bad in [String::new(), format!("{c}  -\n"), format!("{c}  -\n{}  -\n", &a[1..]), format!("{c}  -\n../{}  -\n", &a[3..])] {
            assert_eq!(backend_name(&bad), None, "{bad}");
        }
    }

    #[test]
    fn only_the_backend_in_use_keeps_its_output() {
        let scratch = Scratch::new("cranelift-kept");
        let target = scratch.path().join("target");
        assert_eq!(ready_cranelift(&target, Some(ONE)).expect("no target yet"), target.join(ONE));
        for dir in [ONE, TWO, "brrrlift", UNNAMED, "debug", DROPPED] {
            file(&target.join(dir).join("debug/deps/liba.rlib"), 1);
        }
        let there = || directories(&target).into_iter().map(|(_, name)| name).collect::<BTreeSet<_>>();
        assert_eq!(ready_cranelift(&target, Some(TWO)).expect("readied"), target.join(TWO));
        assert_eq!(there(), BTreeSet::from(["debug".to_owned(), TWO.to_owned()]), "LLVM's stays");
        assert!(target.join(TWO).join("debug/deps/liba.rlib").exists());
        assert_eq!(ready_cranelift(&target, None).expect("readied"), target.join(UNNAMED));
        assert_eq!(there(), BTreeSet::from(["debug".to_owned()]), "no name: nothing to trust");
        file(&target.join(UNNAMED).join("debug/deps/liba.rlib"), 1);
        drop_unnamed(&target).expect("dropped");
        assert_eq!(there(), BTreeSet::from(["debug".to_owned()]));
    }

    #[test]
    fn a_clean_machines_spec_is_as_it_was() {
        let mut given = spec(&["cargo", "clippy"], &[("CARGO_TERM_COLOR", "never")]);
        let before = given.clone();
        assert_eq!(where_kept(&mut given, None, None), None);
        assert_eq!(given, before);
    }

    #[test]
    fn only_a_failure_kept_state_caused_is_retried() {
        let ice = "thread 'rustc' (71) panicked at compiler/rustc_incremental/src/persist/load.rs:1:2:\nerror: the compiler unexpectedly panicked. this is a bug.\n";
        assert!(stale(Some(101), ice).is_some_and(|s| s.crates.is_empty()));
        let fingerprints = "error: internal compiler error: encountered incremental compilation error with type_of(a)\n";
        assert!(stale(Some(1), fingerprints).is_some());
        // With `RUST_BACKTRACE=0`, the state's file that is missing is all it says.
        let lost = "thread 'rustc' (9) panicked at compiler/rustc_query_impl/src/incremental.rs:1:2:\nerror: internal compiler error: failed to load disk-cached value for green node\n";
        assert!(stale(Some(101), lost).is_some());
        assert_eq!(stale(Some(0), ice), None, "it passed");
        assert_eq!(stale(None, ice), None, "killed, or out of time");

        let newer = "error[E0460]: found possibly newer version of crate `mek_core` which `mek_db` depends on\n --> src/lib.rs:1:5\n";
        let crates = |s: Option<Stale>| s.expect("stale metadata").crates.into_iter().collect::<Vec<_>>();
        assert_eq!(crates(stale(Some(101), newer)), ["mek_core", "mek_db"]);
        assert_eq!(crates(stale(Some(101), "error[E0786]: found invalid metadata files for crate `a`\n")), ["a"]);

        let link = |symbol: &str| {
            format!(
                "error: linking with `cc` failed: exit status: 1\n  |\n  = note:  \"cc\" \"-m64\"\n\
                 \x20         rust-lld: error: undefined hidden symbol: {symbol}\n\
                 \x20         >>> referenced by eirvlntuc6t5\n\
                 \x20         >>>               /cache/target/ci/deps/a_b-9a33556c5f7c0b8c.eirvlntuc6t5.0b2y9mj.rcgu.o:(<&T as Debug>::fmt)\n\
                 \x20         >>>               c.0b2.rcgu.o:(f) in archive /cache/target/ci/deps/libc_d-0123456789abcdef.rlib\n"
            )
        };
        assert_eq!(crates(stale(Some(101), &link("anon.5f2a.6.llvm.15948215714798442390"))), ["a_b", "c_d"]);
        assert_eq!(stale(Some(101), &link("sqlite3_open")), None, "a library that isn't linked is the change's own");
        let printed = link("anon.5f2a.6.llvm.15948215714798442390").replace("error: linking", "    error: linking");
        assert_eq!(stale(Some(101), &printed), None, "in a failing test's output");

        for other in [
            "error[E0308]: mismatched types\n",
            "error: internal compiler error: compiler/rustc_codegen_ssa/src/back.rs: oh no\n",
            "note: rustc_incremental is a crate\nerror: could not compile `a`\n",
            "    error[E0460]: found possibly newer version of crate `a`, in a failing test's output\n",
            "",
        ] {
            assert_eq!(stale(Some(101), other), None, "{other}");
        }
    }

    #[test]
    fn only_the_builds_own_want_of_room_counts() {
        for full in [
            "rustc-LLVM ERROR: IO failure on output stream: No space left on device\nerror: could not compile `a`\n",
            "error: failed to write /cache/target/a.rmeta: No space left on device (os error 28)\n",
            "error: could not compile `a` (lib test)\n\nCaused by:\n  No space left on device (os error 28)\n",
            "error: linking with `cc` failed: exit status: 1\n  |\n  = note: ld.lld: error: failed to write output: No space left on device\n",
            "error: linking with `cc` failed: exit status: 1\n  |\n  = note: collect2: fatal error: ld terminated with signal 7 [Bus error]\n",
            "error: linking with `rust-lld` failed: signal: 7 (SIGBUS) (core dumped)\n",
        ] {
            assert!(out_of_room(Some(101), full), "{full}");
            assert!(!out_of_room(Some(0), full) && !out_of_room(None, full), "it passed, or was killed");
        }
        for other in [
            "",
            "error[E0308]: mismatched types\n",
            "error[E0308]: mismatched types\n  |\n11 |     let x: u32 = \"No space left on device\";\n",
            "  stderr ───\n    write: No space left on device (os error 28)\n",
            "collect2: fatal error: ld terminated with signal 7 [Bus error]\n",
            "error: linking with `cc` failed: exit status: 1\n  |\n  = note: collect2: fatal error: ld terminated with signal 9 [Killed]\n",
            "cp: write error: No space left on device\nerror: test failed, to rerun pass `--lib`\n",
        ] {
            assert!(!out_of_room(Some(100), other), "{other}");
        }
    }

    #[test]
    fn what_can_fill_the_kept_target() {
        let fills = |argv: &[&str]| fills_target(&argv.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>());
        for build in
            [&["cargo", "test"][..], &["env", "A=b", "cargo", "test"], &["mek", "tool", "clippy", "--"], &["mek", "tool", "coverage"]]
        {
            assert!(fills(build), "{build:?}");
        }
        for other in [&["bazel", "test"][..], &["mek", "tool"], &["mek", "tool", "once"], &["sh", "-c", "cargo test"], &[]] {
            assert!(!fills(other), "{other:?}");
        }
    }

    /// A file of `len` bytes at `path`, and the directories above it.
    fn file(path: &Path, len: usize) {
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
        std::fs::write(path, vec![0; len]).expect("file");
    }

    #[test]
    fn dropping_state_takes_every_profiles_incremental_and_the_named_crates_only() {
        let scratch = Scratch::new("incremental-drop");
        let target = scratch.path().join("target");
        for profile in [
            "debug",
            "wasm32-unknown-unknown/ci",
            "llvm-cov-target/x86_64-unknown-linux-gnu/debug",
            "brrrlift-a-b/x86_64-unknown-linux-gnu/debug",
        ] {
            let dir = target.join(profile);
            file(&dir.join("incremental/a-1/s-x/dep-graph.bin"), 1);
            file(&dir.join(".fingerprint/mek-core-0123456789abcdef/lib"), 1);
            file(&dir.join(".fingerprint/mek-core-extra-0123456789abcdef/lib"), 1);
            file(&dir.join("build/mek-core/0123456789abcdef/out"), 1);
            file(&dir.join("deps/libmek_core.rlib"), 1);
        }
        assert_eq!(states(&target).len(), 4);
        let of = |crates: &[&str]| Stale { why: "", crates: crates.iter().map(|c| (*c).to_owned()).collect() };
        drop_state(&target, &of(&["mek_core"])).expect("dropped");
        assert_eq!(states(&target), Vec::<PathBuf>::new());
        let debug = target.join("debug");
        assert!(!debug.join(".fingerprint/mek-core-0123456789abcdef").exists() && !debug.join("build/mek-core").exists());
        assert!(debug.join(".fingerprint/mek-core-extra-0123456789abcdef").exists() && debug.join("deps/libmek_core.rlib").exists());
        drop_state(&scratch.path().join("none"), &of(&[])).expect("nothing to drop");
    }

    /// A machine that stopped while state was being deleted (#451's review).
    #[test]
    fn what_a_cut_off_delete_left_goes_first() {
        let scratch = Scratch::new("incremental-cut-off");
        let debug = scratch.path().join("debug");
        let left = debug.join(DROPPED);
        file(&debug.join("incremental/a-1/s-x/dep-graph.bin"), 10);
        file(&left.join("s-x/dep-graph.bin"), 10);
        assert_eq!(prune(scratch.path(), 10).expect("fits"), 0, "what was left isn't counted");
        assert!(!left.exists() && debug.join("incremental/a-1").exists());
        file(&left.join("s-x/dep-graph.bin"), 10);
        assert_eq!(prune(scratch.path(), 0).expect("pruned"), 10);
        assert!(!left.exists() && !debug.join("incremental/a-1").exists());
        file(&left.join("s-x/dep-graph.bin"), 10);
        drop_state(scratch.path(), &Stale { why: "", crates: BTreeSet::new() }).expect("dropped");
        assert!(!left.exists() && !debug.join("incremental").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_in_the_target_is_not_followed() {
        let scratch = Scratch::new("incremental-link");
        let (target, outside) = (scratch.path().join("target"), scratch.path().join("outside"));
        file(&outside.join("incremental/a-1/x"), 9);
        std::fs::create_dir_all(&target).expect("target");
        std::os::unix::fs::symlink(&outside, target.join("debug")).expect("a link");
        std::os::unix::fs::symlink(&outside, scratch.path().join("link")).expect("a link");
        for at in [&target, &scratch.path().join("link")] {
            drop_state(at, &Stale { why: "", crates: BTreeSet::new() }).expect("dropped");
            assert_eq!(prune(at, 0).expect("pruned"), 0);
        }
        file(&outside.join("brrrlift-a-b/x"), 9);
        file(&outside.join(UNNAMED).join("x"), 9);
        ready_cranelift(&scratch.path().join("link"), None).expect("readied");
        drop_unnamed(&scratch.path().join("link")).expect("dropped");
        assert!(outside.join("brrrlift-a-b/x").exists() && outside.join(UNNAMED).join("x").exists());
        assert!(outside.join("incremental/a-1/x").exists());
    }

    /// Each kept `docs()` starts with no pages: the host's and a target's go, a crate's own output and what a symlink
    /// leads to stay.
    #[test]
    fn a_docs_job_starts_without_the_pages_earlier_ones_left() {
        let scratch = Scratch::new("incremental-docs");
        let (target, outside) = (scratch.path().join("target"), scratch.path().join("outside"));
        for page in ["doc/a/index.html", "aarch64-apple-darwin/doc/trait.impl/x.js", "ci/deps/doc/x", "ci/.fingerprint/a-1/doc-lib-a"] {
            file(&target.join(page), 1);
        }
        file(&outside.join("doc/x"), 1);
        std::os::unix::fs::symlink(&outside, target.join("wasm32-unknown-unknown")).expect("a link");
        std::os::unix::fs::symlink(outside.join("doc"), target.join("ci/doc")).expect("a link");
        assert!(drop_docs(&target).expect("dropped"));
        assert!(!target.join("doc").exists() && !target.join("aarch64-apple-darwin/doc").exists());
        assert!(target.join("ci/deps/doc/x").exists() && target.join("ci/.fingerprint/a-1/doc-lib-a").exists());
        assert!(outside.join("doc/x").exists());
        assert!(!drop_docs(&target).expect("nothing left"));
        std::os::unix::fs::symlink(&outside, scratch.path().join("link")).expect("a link");
        assert!(!drop_docs(&scratch.path().join("link")).expect("not followed"));
        assert!(!drop_docs(&scratch.path().join("none")).expect("no target"));
    }

    #[test]
    fn pruning_drops_the_oldest_state_until_it_fits() {
        let scratch = Scratch::new("incremental-prune");
        let state = scratch.path().join("debug/incremental");
        for (name, at) in [("new-3", 30), ("old-1", 10), ("mid-2", 20)] {
            file(&state.join(name).join("s-x/query-cache.bin"), 100);
            let dir = std::fs::File::open(state.join(name)).expect("the crate's directory");
            dir.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(at)).expect("its time");
        }
        assert_eq!(prune(scratch.path(), 300).expect("fits"), 0);
        assert_eq!(prune(scratch.path(), 299).expect("pruned"), 100);
        assert!(!state.join("old-1").exists() && state.join("mid-2").exists() && state.join("new-3").exists());
        assert_eq!(prune(scratch.path(), 100).expect("pruned"), 100);
        assert!(!state.join("mid-2").exists() && state.join("new-3").exists());
    }
}
