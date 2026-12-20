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

/// How deep below the target directory an `incremental/` is: `llvm-cov-target/<triple>/<profile>/incremental`.
const DEPTH: usize = 4;

/// Whether `argv` builds with cargo: cargo itself, or mek's tool for the functions that run it more than once.
fn builds(argv: &[String]) -> bool {
    let argv: Vec<&str> = argv.iter().take(3).map(String::as_str).collect();
    matches!(argv.as_slice(), ["cargo", ..] | ["brrrlift", "cargo", ..] | ["mek", "tool", "coverage" | "features" | "rustdoc"])
}

/// Turns incremental on for a cargo build whose target directory is kept in `cache`, unless the spec says. The kept
/// target directory, when the command builds incrementally in it.
///
/// A Cranelift build (`brrrlift cargo`) gets a directory of its own in the kept one, whether incremental or not: a slot
/// takes jobs of any kind, and cargo's fingerprints don't name the `RUSTC_WRAPPER` brrrlift works through, so in one
/// directory each backend's build would take the other's output as fresh.
pub(super) fn where_kept(spec: &mut Spec, cache: Option<&Path>) -> Option<PathBuf> {
    let cache = cache?;
    if !builds(&spec.argv) || spec.env.contains_key(TARGET_DIR) {
        return None;
    }
    if spec.argv.first().is_some_and(|program| program == "brrrlift") {
        spec.env.insert(TARGET_DIR.to_owned(), cache.join("target/brrrlift").display().to_string());
    }
    let value = spec.env.entry(VARIABLE.to_owned()).or_insert_with(|| "1".to_owned());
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
/// dep graph, or a crate's stale metadata (E0460, E0786). rustc's own lines start the line; a failing test's output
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
    let ice = stderr.lines().any(|l| l.starts_with("error: internal compiler error") || l.starts_with("thread 'rustc'"));
    // The last is a lost `query-cache.bin`: only its backtrace names `rustc_incremental`, and that can be off.
    let incremental = ["rustc_incremental", "dep graph", "dep-graph", "incremental compilation error", "failed to load disk-cached value"];
    (ice && incremental.iter().any(|s| stderr.contains(s)))
        .then(|| Stale { why: "rustc crashed on its incremental state", crates: BTreeSet::new() })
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
    let mut level = if std::fs::symlink_metadata(target).is_ok_and(|m| m.is_dir()) { vec![target.to_path_buf()] } else { Vec::new() };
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
            let kept = where_kept(&mut spec, cache);
            (spec.env.get(VARIABLE).cloned(), kept)
        };
        let target = Some(PathBuf::from("/cache/target"));
        let (on, off) = (Some("1".to_owned()), Some("0".to_owned()));
        for argv in [
            &["cargo", "clippy"][..],
            &["brrrlift", "cargo", "nextest", "run"],
            &["mek", "tool", "coverage", "--floor", "1"],
            &["mek", "tool", "features"],
            &["mek", "tool", "rustdoc", "--run", "{}"],
        ] {
            assert_eq!(of(argv, &[], Some(cache)), (on.clone(), target.clone()), "{argv:?}");
            assert_eq!(of(argv, &[(VARIABLE, "1")], Some(cache)), (on.clone(), target.clone()), "{argv:?}");
            assert_eq!(of(argv, &[(VARIABLE, "0")], Some(cache)), (off.clone(), None), "{argv:?}");
            // A clean machine: what the call says, and no more.
            assert_eq!(of(argv, &[], None), (None, None), "{argv:?}");
            assert_eq!(of(argv, &[(VARIABLE, "1")], None), (on.clone(), None), "{argv:?}");
        }
        // Not cargo's, or not in the kept target directory.
        assert_eq!(of(&["bazel", "build"], &[], Some(cache)), (None, None));
        assert_eq!(of(&["mek", "tool", "shell-test"], &[("CARGO_TARGET_DIR", "")], Some(cache)), (None, None));
        assert_eq!(of(&["cargo", "test"], &[("CARGO_TARGET_DIR", "")], Some(cache)), (None, None));
    }

    /// A slot takes jobs of any kind, and cargo takes an LLVM build's output for a Cranelift build's: the wrapper
    /// brrrlift sets is in no fingerprint of cargo's.
    #[test]
    fn a_cranelift_build_never_uses_the_target_directory_of_an_llvm_one() {
        let of = |argv: &[&str], env: &[(&str, &str)], cache: Option<&Path>| {
            let mut spec = spec(argv, env);
            let kept = where_kept(&mut spec, cache);
            (spec.env.get("CARGO_TARGET_DIR").cloned(), kept)
        };
        let cache = Some(Path::new("/cache"));
        let (cranelift, llvm) = (["brrrlift", "cargo", "nextest", "run"], ["cargo", "nextest", "run"]);
        let apart = Some("/cache/target/brrrlift".to_owned());
        assert_eq!(of(&cranelift, &[], cache), (apart.clone(), Some(PathBuf::from("/cache/target"))));
        assert_eq!(of(&cranelift, &[(VARIABLE, "0")], cache), (apart, None), "with no incremental state too");
        assert_eq!(of(&llvm, &[], cache).0, None, "the slot's own");
        assert_eq!(of(&cranelift, &[], None), (None, None), "a clean machine: brrrlift's own target/brrrlift");
        assert_eq!(of(&cranelift, &[("CARGO_TARGET_DIR", "target")], cache).0.as_deref(), Some("target"), "what the spec says wins");
    }

    #[test]
    fn a_clean_machines_spec_is_as_it_was() {
        let mut given = spec(&["cargo", "clippy"], &[("CARGO_TERM_COLOR", "never")]);
        let before = given.clone();
        assert_eq!(where_kept(&mut given, None), None);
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

    /// A file of `len` bytes at `path`, and the directories above it.
    fn file(path: &Path, len: usize) {
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
        std::fs::write(path, vec![0; len]).expect("file");
    }

    #[test]
    fn dropping_state_takes_every_profiles_incremental_and_the_named_crates_only() {
        let scratch = Scratch::new("incremental-drop");
        let target = scratch.path().join("target");
        for profile in ["debug", "wasm32-unknown-unknown/ci", "llvm-cov-target/x86_64-unknown-linux-gnu/debug", "brrrlift/debug"] {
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
        assert!(outside.join("incremental/a-1/x").exists());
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
