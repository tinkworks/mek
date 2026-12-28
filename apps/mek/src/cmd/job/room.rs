//! Room on a warm slot's volume before a job starts (#456), and the disk figures a job's log carries.
//!
//! A slot's volume holds a kept `target/` (with its incremental state), Bazel's output base and repository cache
//! (`~/.cache`), the checkout and the toolchains. A job that finds too little free drops what is cheapest to build
//! again, one rung at a time, and stops as soon as there is room. The rungs are not the same for every job: what the
//! job itself reads goes last. Free space is counted in bytes, not as the volume's percentage alone: `bazel` needs
//! more than the 20% a 100 GB volume leaves, and a Bazel build that has no room says which limit it hit.

#![deny(clippy::arithmetic_side_effects)]

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context as _;

use super::{HOME_CACHE, incremental};

/// How much of a volume is kept free before any job: a fifth.
const KEEP_FREE_PERCENT: u64 = 20;

/// How much a `bazel` job needs free on its volume when it starts: the repository cache, the output base's
/// extracted repositories and what the build writes, for simee's Android build. A choice, not a measurement
/// (docs/machines.md): the real figure is in the job's log, `mek job: disk: ...`, before and after the fetch phase.
pub(super) const BAZEL_FREE: u64 = 16 << 30;

/// Below this much free on a file system a failing fetch phase, or a failing build, is taken for a full disk: mek's
/// limit, not the repository's.
const FULL_BELOW: u64 = 1 << 30;

/// A file system's size and use, from `df -Pk`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Space {
    pub total: u64,
    pub used: u64,
    pub free: u64,
}

impl Space {
    /// The free bytes a job starts with: a fifth of the volume, and `need` when the job says more.
    fn wanted(self, need: u64) -> u64 {
        (self.total.saturating_mul(KEEP_FREE_PERCENT) / 100).max(need)
    }
}

/// Space from the second line of `df -Pk`: 1024-byte blocks, total, used and available.
fn parse_df(text: &str) -> Option<Space> {
    let mut columns = text.lines().nth(1)?.split_whitespace().skip(1);
    let mut next = || columns.next()?.parse::<u64>().ok()?.checked_mul(1024);
    let (total, used, free) = (next()?, next()?, next()?);
    Some(Space { total, used, free })
}

/// The file system holding `dir`.
#[expect(clippy::disallowed_methods, reason = "a few times per job on a slot: how full its volume is")]
pub(super) fn space(dir: &Path) -> Option<Space> {
    let out = Command::new("df").arg("-Pk").arg(dir).output().ok()?;
    parse_df(&String::from_utf8_lossy(&out.stdout))
}

/// What can be dropped from a slot's volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rung {
    /// `target/`'s `incremental/` directories: the next build compiles the crates it held again.
    Incremental,
    /// Bazel's output base, `~/.cache/bazel`: rebuilt from the repository cache.
    BazelOutput,
    /// The whole `target/`: a cold build.
    Target,
    /// All of `~/.cache`: the repository cache too, downloaded or restored again.
    HomeCache,
}

impl Rung {
    fn name(self) -> &'static str {
        match self {
            Rung::Incremental => "target's incremental state",
            Rung::BazelOutput => "Bazel's output base",
            Rung::Target => "target/",
            Rung::HomeCache => "~/.cache",
        }
    }

    fn path(self, cache: &Path) -> PathBuf {
        match self {
            Rung::Incremental | Rung::Target => cache.join("target"),
            Rung::BazelOutput => cache.join(HOME_CACHE).join("bazel"),
            Rung::HomeCache => cache.join(HOME_CACHE),
        }
    }

    /// Drops it; whether anything was there.
    fn drop_from(self, cache: &Path) -> std::io::Result<bool> {
        let path = self.path(cache);
        match self {
            Rung::Incremental => incremental::drop_all(&path),
            _ => discard(&path),
        }
    }
}

/// The order, cheapest to build again first, the job's own state last: what a job that works in `~/.cache` (Bazel)
/// reads is the output base and the repository cache, so `target/` goes before them; for a cargo job it is the
/// other way. An order chosen from what each costs: cargo's cold build is minutes, Bazel's output base is
/// extracted again from the repository cache, and the repository cache is gigabytes from the network.
pub(super) fn ladder(works_in_home_cache: bool) -> Vec<Rung> {
    if works_in_home_cache {
        vec![Rung::Incremental, Rung::Target, Rung::BazelOutput, Rung::HomeCache]
    } else {
        vec![Rung::Incremental, Rung::BazelOutput, Rung::HomeCache, Rung::Target]
    }
}

/// Deletes what a [`discard`] of `dir` that was cut off left, and gives the name it has.
fn clear_leftover(dir: &Path) -> std::io::Result<PathBuf> {
    let name = dir.file_name().map_or_default(|n| n.to_string_lossy().into_owned());
    let dropped = dir.with_file_name(format!("{name}.dropped"));
    match std::fs::remove_dir_all(&dropped) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(dropped),
    }
}

/// Deletes `dir` whole or not at all when this is cut off: renamed beside itself first. What an earlier one left goes
/// too, with `dir` there or not. Whether it was there.
fn discard(dir: &Path) -> std::io::Result<bool> {
    let dropped = clear_leftover(dir)?;
    if std::fs::symlink_metadata(dir).is_err() {
        return Ok(false);
    }
    std::fs::rename(dir, &dropped)?;
    std::fs::remove_dir_all(dropped)?;
    Ok(true)
}

/// Drops the whole `target/` after a build that failed for want of room, which [`make_room`] can't foresee (a version
/// bump builds every crate again beside its old output). A build that `said` so needs less than a fifth free, or it was
/// another file system that filled. One that failed in other words needs less than [`FULL_BELOW`]: tools report a full
/// disk in many ways, but what they had half written is deleted by now, so a little is free again. `None` when the
/// volume has room, or when there was nothing to drop.
pub(super) fn drop_target(cache: &Path, said: bool, space: &mut dyn FnMut() -> Option<Space>) -> anyhow::Result<Option<Made>> {
    let short = |s: &Space| s.free < if said { s.wanted(0) } else { FULL_BELOW };
    let Some(before) = space().filter(short) else { return Ok(None) };
    if !Rung::Target.drop_from(cache).context("dropping target/")? {
        return Ok(None);
    }
    Ok(Some(Made { before, after: space().unwrap_or(before), dropped: vec![Rung::Target] }))
}

/// What [`make_room`] did.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Made {
    pub before: Space,
    pub after: Space,
    pub dropped: Vec<Rung>,
}

impl Made {
    /// What went for a build that filled the volume, and the room it made.
    pub(super) fn filled(&self) -> String {
        format!("{} ({} free then, {} now)", names(&self.dropped), gib(self.before.free), gib(self.after.free))
    }

    /// A line for the job's log: nothing when nothing was needed.
    pub(super) fn line(&self) -> String {
        if self.dropped.is_empty() {
            return format!("mek job: room: {} free on the volume: nothing dropped\n", gib(self.after.free));
        }
        let names: Vec<&str> = self.dropped.iter().map(|r| r.name()).collect();
        format!(
            "mek job: room: {} free on the volume, too little: dropped {}; {} free now\n",
            gib(self.before.free),
            names.join(", then "),
            gib(self.after.free)
        )
    }
}

/// Drops what `ladder` names, in its order, until the volume has a fifth free and `need` bytes: each rung only while
/// short, after measuring (`space`) again. A job that `need`s room and has none after every rung is refused, with the
/// numbers: the volume is too small or holds what mek can't drop, and that is mek's limit, not the repository's.
/// `None` when the volume can't be measured: nothing is dropped.
pub(super) fn make_room(
    cache: &Path,
    ladder: &[Rung],
    need: u64,
    space: &mut dyn FnMut() -> Option<Space>,
) -> anyhow::Result<Option<Made>> {
    let Some(before) = space() else { return Ok(None) };
    let (mut now, mut dropped) = (before, Vec::new());
    if now.free < now.wanted(need) {
        // Of every rung, before the first: what nobody can use goes before what the next job can.
        for rung in ladder {
            clear_leftover(&rung.path(cache)).with_context(|| format!("clearing what was left of {}", rung.name()))?;
        }
        now = space().unwrap_or(now);
    }
    for rung in ladder {
        if now.free >= now.wanted(need) {
            break;
        }
        if rung.drop_from(cache).with_context(|| format!("dropping {}", rung.name()))? {
            dropped.push(*rung);
            now = space().unwrap_or(now);
        }
    }
    let made = Made { before, after: now, dropped };
    anyhow::ensure!(
        now.free >= need,
        "mek's own limit, not the repository's: the slot's volume has {} free of {} after dropping {}, and `bazel` needs {} free \
         to start. A larger volume (`MEK_MACHINE_SLOTS`) is the owner's decision.\n{}",
        gib(now.free),
        gib(now.total),
        if made.dropped.is_empty() { "nothing (nothing was kept to drop)".to_owned() } else { names(&made.dropped) },
        gib(need),
        made.line().trim_end()
    );
    Ok(Some(made))
}

fn names(rungs: &[Rung]) -> String {
    rungs.iter().map(|r| r.name()).collect::<Vec<_>>().join(", then ")
}

/// Bytes in GiB with one decimal.
pub(super) fn gib(bytes: u64) -> String {
    let tenths = bytes.saturating_mul(10) >> 30;
    format!("{}.{} GiB", tenths / 10, tenths % 10)
}

/// A job's log line of the disk: the root file system and the slot's volume, used and free. `when` says where in the
/// job it was taken.
pub(super) fn figures(when: &str, cache: Option<&Path>) -> String {
    let one = |what: &str, s: Option<Space>| match s {
        Some(s) => format!("{what} {} used, {} free of {}", gib(s.used), gib(s.free), gib(s.total)),
        None => format!("{what} unknown"),
    };
    let volume = cache.map_or_default(|c| one("; volume", space(c)));
    format!("mek job: disk {when}: {}{volume}\n", one("root", space(Path::new("/"))))
}

/// Whether a file system the job writes to has almost no room left: root, or the slot's volume.
pub(super) fn is_full(cache: Option<&Path>) -> bool {
    [Some(Path::new("/")), cache].into_iter().flatten().filter_map(space).any(|s| s.free < FULL_BELOW)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_testkit::Scratch;

    const GIB: u64 = 1 << 30;

    /// A volume of `total` bytes holding what is under `cache`: its use is the size of its files.
    fn volume(cache: &Path, total: u64) -> impl FnMut() -> Option<Space> + '_ {
        move || {
            let used = incremental::size(cache);
            Some(Space { total, used, free: total.saturating_sub(used) })
        }
    }

    /// A file of `len` bytes, sparse, at `path`.
    fn file(path: &Path, len: u64) {
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("dir");
        std::fs::File::create(path).and_then(|f| f.set_len(len)).expect("file");
    }

    fn kept(cache: &Path) {
        file(&cache.join("target/debug/incremental/a-1/data"), 10 * GIB);
        file(&cache.join("target/debug/deps/liba.rlib"), 20 * GIB);
        file(&cache.join(HOME_CACHE).join("bazel/_bazel_job/output"), 30 * GIB);
        file(&cache.join(HOME_CACHE).join("bazel-repo/content_addressable/x"), 10 * GIB);
        file(&cache.join("src/main.rs"), GIB);
    }

    #[test]
    fn df_gives_total_used_and_available_in_bytes() {
        let df =
            "Filesystem     1024-blocks     Used Available Capacity Mounted on\n/dev/vdb  103081248 84541216  13280768      87% /cache\n";
        assert_eq!(parse_df(df), Some(Space { total: 103_081_248 * 1024, used: 84_541_216 * 1024, free: 13_280_768 * 1024 }));
        assert_eq!(parse_df("Filesystem\n"), None);
        assert_eq!(parse_df(""), None);
    }

    #[test]
    fn a_cargo_job_loses_incremental_state_then_bazels_then_its_own_target_last() {
        assert_eq!(ladder(false), [Rung::Incremental, Rung::BazelOutput, Rung::HomeCache, Rung::Target]);
        assert_eq!(ladder(true), [Rung::Incremental, Rung::Target, Rung::BazelOutput, Rung::HomeCache]);
    }

    #[test]
    fn with_room_nothing_is_dropped() {
        let scratch = Scratch::new("room-enough");
        let cache = scratch.path();
        kept(cache);
        let made = make_room(cache, &ladder(true), BAZEL_FREE, &mut volume(cache, 200 * GIB)).expect("fits").expect("measured");
        assert!(made.dropped.is_empty() && made.line().contains("nothing dropped"), "{made:?}");
        assert!(cache.join("target/debug/deps/liba.rlib").is_file());
    }

    #[test]
    fn a_bazel_job_drops_the_cheapest_first_and_stops_when_there_is_room() {
        let scratch = Scratch::new("room-bazel");
        let cache = scratch.path();
        kept(cache);
        // 71 GiB used of 80: 9 free. The incremental state (10) leaves 19, above a fifth (16) and the 16 needed.
        let made = make_room(cache, &ladder(true), BAZEL_FREE, &mut volume(cache, 80 * GIB)).expect("fits").expect("measured");
        assert_eq!(made.dropped, [Rung::Incremental]);
        assert!(!cache.join("target/debug/incremental").exists());
        assert!(cache.join("target/debug/deps/liba.rlib").is_file(), "the build itself is kept");
        assert!(cache.join(HOME_CACHE).join("bazel/_bazel_job/output").is_file(), "so is bazel's own state");
        assert!(made.line().contains("target's incremental state"), "{}", made.line());
    }

    #[test]
    fn a_bazel_job_drops_target_before_its_own_output_base_and_repository_cache() {
        let scratch = Scratch::new("room-order");
        let cache = scratch.path();
        kept(cache);
        file(&cache.join("cargo/registry/x"), 8 * GIB);
        // 79 used of 80: after incremental (69) 11 free is short of 16; target (49) is enough.
        let made = make_room(cache, &ladder(true), BAZEL_FREE, &mut volume(cache, 80 * GIB)).expect("fits").expect("measured");
        assert_eq!(made.dropped, [Rung::Incremental, Rung::Target]);
        assert!(!cache.join("target").exists());
        assert!(cache.join(HOME_CACHE).join("bazel/_bazel_job/output").is_file(), "bazel's output base is kept");
        assert!(cache.join(HOME_CACHE).join("bazel-repo/content_addressable/x").is_file(), "and its repository cache");
    }

    #[test]
    fn a_cargo_job_drops_bazels_state_before_its_own_target() {
        let scratch = Scratch::new("room-cargo");
        let cache = scratch.path();
        kept(cache);
        // 71 used of 72: incremental (61), the output base (31) and the repository cache and target remain.
        let made = make_room(cache, &ladder(false), 0, &mut volume(cache, 72 * GIB)).expect("no need").expect("measured");
        assert_eq!(made.dropped, [Rung::Incremental, Rung::BazelOutput]);
        assert!(cache.join("target/debug/deps/liba.rlib").is_file(), "its own target stays");
        assert!(!cache.join(HOME_CACHE).join("bazel").exists());
        assert!(cache.join(HOME_CACHE).join("bazel-repo").exists(), "the repository cache is dearer: still there");
        assert!(!cache.join(HOME_CACHE).join("bazel.dropped").exists(), "nothing half-deleted is left");
    }

    #[test]
    fn what_a_delete_that_was_cut_off_left_is_the_room_that_was_missing() {
        // `target/`'s is the last rung's for a cargo job, and the output base's for a Bazel one is late too.
        for (cargo, left) in [(true, "target.dropped/x"), (false, "home-cache/bazel.dropped/x"), (true, "home-cache.dropped/x")] {
            let scratch = Scratch::new("room-leftover");
            let cache = scratch.path();
            file(&cache.join(left), 60 * GIB);
            file(&cache.join(HOME_CACHE).join("bazel/_bazel_job/output"), 10 * GIB);
            file(&cache.join("target/debug/incremental/a-1/data"), 5 * GIB);
            let made = make_room(cache, &ladder(!cargo), 0, &mut volume(cache, 80 * GIB)).expect("no need").expect("measured");
            assert!(made.dropped.is_empty() && made.after.free == 65 * GIB, "{left}: {made:?}");
            assert!(!cache.join(left).exists() && cache.join(HOME_CACHE).join("bazel").exists(), "{left}");
            assert!(cache.join("target/debug/incremental").exists(), "{left}: what is in use stays");
        }
    }

    #[test]
    fn a_build_that_filled_the_volume_loses_target_and_one_that_did_not_keeps_it() {
        let scratch = Scratch::new("room-filled");
        let cache = scratch.path();
        kept(cache);
        // 71 GiB used: of 100, 29 are free, so it was not this volume that filled.
        assert_eq!(drop_target(cache, true, &mut volume(cache, 100 * GIB)).expect("measured"), None);
        // One GiB free of 72 isn't under one: a build that didn't say why it failed keeps `target/`.
        assert_eq!(drop_target(cache, false, &mut volume(cache, 72 * GIB)).expect("measured"), None);
        assert!(cache.join("target/debug/deps/liba.rlib").is_file());
        let made = drop_target(cache, true, &mut volume(cache, 72 * GIB)).expect("dropped").expect("short");
        assert_eq!((made.dropped, made.after.free / GIB), (vec![Rung::Target], 31));
        assert!(!cache.join("target").exists() && cache.join(HOME_CACHE).join("bazel").is_dir());
        // A delete that was cut off: `target/` is gone, and what it held isn't.
        file(&cache.join("target.dropped/debug/deps/liba.rlib"), GIB);
        file(&cache.join("git/pack"), 40 * GIB);
        assert_eq!(drop_target(cache, true, &mut volume(cache, 72 * GIB)).expect("measured"), None, "nothing left to drop");
        assert!(!cache.join("target.dropped").exists());
        assert_eq!(drop_target(cache, true, &mut || None).expect("not measured"), None);
    }

    #[test]
    fn a_failed_build_that_did_not_say_why_loses_target_on_an_almost_full_volume() {
        let scratch = Scratch::new("room-unsaid");
        let cache = scratch.path();
        kept(cache);
        let made = drop_target(cache, false, &mut volume(cache, 72 * GIB - 1)).expect("dropped").expect("short");
        assert_eq!(made.dropped, [Rung::Target]);
        assert!(!cache.join("target").exists());
    }

    #[test]
    fn a_job_that_still_does_not_fit_says_which_limit_it_hit_and_by_how_much() {
        let scratch = Scratch::new("room-short");
        let cache = scratch.path();
        kept(cache);
        // What mek can't drop (the git mirror) leaves 80 - 71 = 9 GiB free at best.
        file(&cache.join("git/pack"), 70 * GIB);
        let e = make_room(cache, &ladder(true), BAZEL_FREE, &mut volume(cache, 80 * GIB)).expect_err("too small");
        let text = format!("{e:#}");
        assert!(text.contains("mek's own limit, not the repository's"), "{text}");
        assert!(text.contains("9.0 GiB free of 80.0 GiB") && text.contains("needs 16.0 GiB"), "{text}");
        assert!(text.contains("target's incremental state, then target/, then Bazel's output base, then ~/.cache"), "{text}");
        assert!(text.contains("owner's decision"), "{text}");
        assert!(!cache.join(HOME_CACHE).exists() && cache.join("git/pack").is_file(), "only what mek keeps for the build goes");
    }

    #[test]
    fn a_job_that_needs_nothing_goes_on_when_the_ladder_is_spent() {
        let scratch = Scratch::new("room-spent");
        let cache = scratch.path();
        file(&cache.join("git/pack"), 70 * GIB);
        let made = make_room(cache, &ladder(false), 0, &mut volume(cache, 80 * GIB)).expect("goes on").expect("measured");
        assert!(made.dropped.is_empty(), "nothing of it to drop: {made:?}");
    }

    #[test]
    fn a_volume_that_cannot_be_measured_is_left_alone() {
        let scratch = Scratch::new("room-unknown");
        kept(scratch.path());
        assert_eq!(make_room(scratch.path(), &ladder(true), BAZEL_FREE, &mut || None).expect("fine"), None);
        assert!(scratch.path().join("target/debug/incremental").exists());
    }

    #[test]
    fn gib_has_one_decimal() {
        assert_eq!(gib(0), "0.0 GiB");
        assert_eq!(gib(3 * GIB + GIB / 4), "3.2 GiB");
    }
}
