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

use crate::cmd::tool::RELEASE_CHECK;

use super::{HOME_CACHE, KEPT_NAME, incremental, remove_any};

/// How much of a volume is kept free before any job: a fifth.
const KEEP_FREE_PERCENT: u64 = 20;

/// How much a `bazel` job needs on its volume to start at all, free or in Bazel's caches there. A choice, not a
/// measurement (docs/machines.md): the real figures are in the job's log, `mek job: disk ...`.
pub(super) const BAZEL_FREE: u64 = 16 << 30;

/// How much of a volume a whole Bazel build takes, its repository cache and output base together, at most two thirds of
/// the volume: about 29 GiB for simee's Android build (2026-12-28, docs/machines.md). A job wants what its caches don't
/// hold of it free when it starts, and `target/` goes for that.
pub(super) const BAZEL_BUILD: u64 = 30 << 30;

/// How much a cargo build wants free on its volume when it starts, at most a third of the volume: what a build of every
/// crate writes, for a repository of simee's size. Its whole `test()` build is 6.7 GiB of output on a clean machine and
/// about 6 GiB of incremental state on a slot (2026-12-28, docs/machines.md), and it goes beside the old output when a
/// version bump builds every crate again.
pub(super) const BUILD_FREE: u64 = 16 << 30;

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

    /// The free bytes `rung` of `ladder` is dropped for. Beyond a fifth, for the room the job would like (`build`): Bazel's
    /// caches go for a cargo build, and before them, only when `bazel_there`, its own incremental state (with none there
    /// it would be written again by the job and be gone again before the next, for nothing), and `target/` for a Bazel
    /// one. What Bazel's caches there `held` counts towards a Bazel
    /// job's figures, but `target/` goes for the whole `need`: they may be of another commit, and built again beside it.
    fn wanted_of(self, rung: Rung, ladder: &[Rung], need: u64, build: u64, held: u64, bazel_there: bool) -> u64 {
        let cargo = ladder.contains(&Rung::BazelRepository);
        let cargos = || self.wanted(need.saturating_sub(held)).max(build.min(self.total / 3));
        match rung {
            // The release check's build goes for the most that any rung after it does.
            Rung::ReleaseCheck | Rung::BazelOutput | Rung::BazelRepository if cargo => cargos(),
            Rung::Incremental if cargo && bazel_there => cargos(),
            Rung::ReleaseCheck | Rung::Incremental | Rung::Target if !cargo => {
                self.wanted(need).max(build.min((self.total / 3).saturating_mul(2)).saturating_sub(held))
            }
            _ => self.wanted(need.saturating_sub(held)),
        }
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
    let out = Command::new(super::own("df")).arg("-Pk").arg(dir).output().ok()?;
    parse_df(&String::from_utf8_lossy(&out.stdout))
}

/// What can be dropped from a slot's volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rung {
    /// What `releaseCheck()` built, in its own directory below `target/`: its next build is a cold one.
    ReleaseCheck,
    /// `target/`'s `incremental/` directories: the next build compiles the crates it held again.
    Incremental,
    /// Bazel's output base, `~/.cache/bazel`: rebuilt from the repository cache.
    BazelOutput,
    /// Bazel's repository cache, `~/.cache/bazel-repo`: downloaded or restored again.
    BazelRepository,
    /// The whole `target/`: a cold build.
    Target,
    /// All of `~/.cache`: the repository cache too, downloaded or restored again.
    HomeCache,
}

impl Rung {
    fn name(self) -> &'static str {
        match self {
            Rung::ReleaseCheck => "the release check's build",
            Rung::Incremental => "target's incremental state",
            Rung::BazelOutput => "Bazel's output base",
            Rung::BazelRepository => "Bazel's repository cache",
            Rung::Target => "target/",
            Rung::HomeCache => "~/.cache",
        }
    }

    fn path(self, cache: &Path) -> PathBuf {
        match self {
            Rung::ReleaseCheck => cache.join("target").join(RELEASE_CHECK),
            Rung::Incremental | Rung::Target => cache.join("target"),
            Rung::BazelOutput => cache.join(HOME_CACHE).join("bazel"),
            Rung::BazelRepository => cache.join(HOME_CACHE).join("bazel-repo"),
            Rung::HomeCache => cache.join(HOME_CACHE),
        }
    }

    /// Drops it; whether anything was there.
    fn drop_from(self, cache: &Path) -> std::io::Result<bool> {
        let path = self.path(cache);
        match self {
            Rung::Incremental => incremental::drop_all(&path),
            Rung::BazelRepository => {
                // First: a record with no cache would have the next `bazel` job restore nothing.
                forget_repository_cache(cache)?;
                discard(&path)
            }
            _ => discard(&path),
        }
    }
}

/// What a job reads of a slot's volume, which goes last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reads {
    /// A cargo build: `target/`.
    Target,
    /// A cargo build with a cache of its own in `~/.cache` (cargo-xwin's), which takes longer to get than a build.
    TargetAndCache,
    /// Bazel: its output base and repository cache.
    Bazel,
}

/// The order. What `releaseCheck()` keeps goes first for every job, its own too, so that it never pushes out what another
/// command built. Then: what a Bazel job reads is the output base and the repository cache, so `target/` goes before them. A cargo
/// job gives up its own incremental state first, which costs a compile of the crates it held, then Bazel's caches, which
/// cost the next Bazel job there its fetch and its action cache.
pub(super) fn ladder(reads: Reads) -> Vec<Rung> {
    match reads {
        Reads::Target => {
            vec![Rung::ReleaseCheck, Rung::Incremental, Rung::BazelOutput, Rung::BazelRepository, Rung::HomeCache, Rung::Target]
        }
        Reads::TargetAndCache => {
            vec![Rung::ReleaseCheck, Rung::Incremental, Rung::BazelOutput, Rung::BazelRepository, Rung::Target, Rung::HomeCache]
        }
        Reads::Bazel => vec![Rung::ReleaseCheck, Rung::Incremental, Rung::Target, Rung::BazelOutput, Rung::HomeCache],
    }
}

/// Deletes the slot's records of the fetch phase caches that hold Bazel's repository cache (`super::KEPT`: a file for each
/// set of directories, named by them).
fn forget_repository_cache(cache: &Path) -> std::io::Result<()> {
    let records = cache.join(HOME_CACHE).join(KEPT_NAME);
    // The job's user can write there: a link leads out of it, and what isn't a directory holds no record.
    if !std::fs::symlink_metadata(&records).is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    for entry in std::fs::read_dir(records)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().contains("bazel-repo") {
            remove_any(&entry.path()).map_err(std::io::Error::other)?;
        }
    }
    Ok(())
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

/// The bytes of a Bazel build that the slot already holds: its output base and repository cache.
fn bazel_holds(cache: &Path) -> u64 {
    let held = |rung: Rung| incremental::size(&rung.path(cache));
    held(Rung::BazelOutput).saturating_add(held(Rung::BazelRepository))
}

/// A build that failed on a slot, as [`drop_for_build`] looks at it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Failed {
    /// It said that it had no room.
    pub said: bool,
    /// It is `releaseCheck()`'s.
    pub release_check: bool,
    /// It is a `bazel` job's.
    pub bazel: bool,
    /// It also lost a file its output base remembers (`super::bazel`).
    pub lost_input: bool,
}

/// Drops the whole `target/` after a build that failed for want of room, which [`make_room`] can't foresee (a version
/// bump builds every crate again beside its old output). A build that `said` so needs less than a fifth free, or it was
/// another file system that filled. One that failed in other words needs less than [`FULL_BELOW`]: tools report a full
/// disk in many ways, but what they had half written is deleted by now, so a little is free again. For a `bazel` build
/// that still has less than [`BAZEL_FREE`], or lost a file too, its output base goes as well, where outputs of older
/// commits pile up. A release check's build drops what it keeps itself and nothing else, and for another cargo build that
/// goes first, alone when it leaves [`BUILD_FREE`]. `None` when the volume has room, or when there was nothing to drop.
pub(super) fn drop_for_build(cache: &Path, failed: Failed, space: &mut dyn FnMut() -> Option<Space>) -> anyhow::Result<Option<Made>> {
    let short = |s: &Space| s.free < if failed.said { s.wanted(0) } else { FULL_BELOW };
    let Some(before) = space().filter(short) else { return Ok(None) };
    let (mut after, mut dropped) = (before, Vec::new());
    let rungs: &[Rung] = match (failed.release_check, failed.bazel) {
        (true, _) => &[Rung::ReleaseCheck],
        (_, true) => &[Rung::Target, Rung::BazelOutput],
        _ => &[Rung::ReleaseCheck, Rung::Target],
    };
    for &rung in rungs {
        if rung == Rung::Target && dropped == [Rung::ReleaseCheck] && after.free >= BUILD_FREE {
            break;
        }
        if rung == Rung::BazelOutput && after.free >= BAZEL_FREE && !failed.lost_input {
            break;
        }
        if rung.drop_from(cache).with_context(|| format!("dropping {}", rung.name()))? {
            dropped.push(rung);
        }
        after = space().unwrap_or(after);
    }
    Ok((!dropped.is_empty()).then_some(Made { before, after, dropped }))
}

/// Whether the volume holds Bazel's output base.
pub(super) fn has_output_base(cache: &Path) -> bool {
    Rung::BazelOutput.path(cache).is_dir()
}

/// Drops Bazel's output base after a build that failed on what it remembers (`super::bazel`); the repository cache, which
/// is addressed by content, stays. Whether there was one.
pub(super) fn drop_output_base(cache: &Path) -> anyhow::Result<bool> {
    Rung::BazelOutput.drop_from(cache).context("dropping Bazel's output base")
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
/// short, after measuring (`space`) again. For a build that would like `build` bytes ([`BUILD_FREE`], [`BAZEL_BUILD`]) the
/// rungs it loses least by are dropped for that too ([`Space::wanted_of`]); it starts with less. For a job that `need`s
/// room, a Bazel one, what Bazel's caches hold counts as long as they stay ([`Space::wanted_of`]), so a slot with a whole
/// build of its own keeps it; they are only measured on a volume short of the figures. With too little after every rung it is
/// refused, with the numbers: the volume is too small or holds what mek can't drop, and that is mek's limit, not the
/// repository's. `None` when the volume can't be measured: nothing is dropped.
pub(super) fn make_room(
    cache: &Path,
    ladder: &[Rung],
    need: u64,
    build: u64,
    space: &mut dyn FnMut() -> Option<Space>,
) -> anyhow::Result<Option<Made>> {
    let Some(before) = space() else { return Ok(None) };
    let (mut now, mut dropped) = (before, Vec::new());
    let mut held = if need > 0 && now.free < need.max(build) { bazel_holds(cache) } else { 0 };
    let bazel_there = [Rung::BazelOutput, Rung::BazelRepository].iter().any(|r| r.path(cache).is_dir());
    let short = |now: Space, held: u64, rung: Rung| now.free < now.wanted_of(rung, ladder, need, build, held, bazel_there);
    if ladder.iter().any(|rung| short(now, held, *rung)) {
        // Of every rung there is, before the first: what nobody can use goes before what the next job can.
        for rung in [Rung::ReleaseCheck, Rung::Incremental, Rung::BazelOutput, Rung::BazelRepository, Rung::Target, Rung::HomeCache] {
            clear_leftover(&rung.path(cache)).with_context(|| format!("clearing what was left of {}", rung.name()))?;
        }
        now = space().unwrap_or(now);
    }
    for rung in ladder {
        if !short(now, held, *rung) {
            continue;
        }
        if rung.drop_from(cache).with_context(|| format!("dropping {}", rung.name()))? {
            dropped.push(*rung);
            now = space().unwrap_or(now);
            if held > 0 && !matches!(rung, Rung::ReleaseCheck | Rung::Incremental | Rung::Target) {
                held = bazel_holds(cache);
            }
        }
    }
    let made = Made { before, after: now, dropped };
    let need = need.saturating_sub(held);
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
    fn a_cargo_job_loses_its_incremental_state_then_bazels_and_its_target_last() {
        assert_eq!(
            ladder(Reads::Target),
            [Rung::ReleaseCheck, Rung::Incremental, Rung::BazelOutput, Rung::BazelRepository, Rung::HomeCache, Rung::Target]
        );
        assert_eq!(
            ladder(Reads::TargetAndCache),
            [Rung::ReleaseCheck, Rung::Incremental, Rung::BazelOutput, Rung::BazelRepository, Rung::Target, Rung::HomeCache]
        );
        assert_eq!(ladder(Reads::Bazel), [Rung::ReleaseCheck, Rung::Incremental, Rung::Target, Rung::BazelOutput, Rung::HomeCache]);
    }

    #[test]
    fn with_room_nothing_is_dropped() {
        let scratch = Scratch::new("room-enough");
        let cache = scratch.path();
        kept(cache);
        let made = make_room(cache, &ladder(Reads::Bazel), BAZEL_FREE, 0, &mut volume(cache, 200 * GIB)).expect("fits").expect("measured");
        assert!(made.dropped.is_empty() && made.line().contains("nothing dropped"), "{made:?}");
        assert!(cache.join("target/debug/deps/liba.rlib").is_file());
    }

    #[test]
    fn a_bazel_job_drops_the_cheapest_first_and_stops_when_there_is_room() {
        let scratch = Scratch::new("room-bazel");
        let cache = scratch.path();
        kept(cache);
        // 71 GiB used of 80: 9 free. The incremental state (10) leaves 19, above a fifth (16) and the 16 needed.
        let made = make_room(cache, &ladder(Reads::Bazel), BAZEL_FREE, 0, &mut volume(cache, 80 * GIB)).expect("fits").expect("measured");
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
        let made = make_room(cache, &ladder(Reads::Bazel), BAZEL_FREE, 0, &mut volume(cache, 80 * GIB)).expect("fits").expect("measured");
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
        // 71 used of 72: the incremental state (10) isn't a fifth, with the output base (30) it is, and the rest stays.
        let made = make_room(cache, &ladder(Reads::Target), 0, 0, &mut volume(cache, 72 * GIB)).expect("no need").expect("measured");
        assert_eq!(made.dropped, [Rung::Incremental, Rung::BazelOutput]);
        assert!(cache.join("target/debug/deps/liba.rlib").is_file(), "its own target stays");
        assert!(!cache.join(HOME_CACHE).join("bazel").exists());
        assert!(cache.join(HOME_CACHE).join("bazel-repo").exists(), "enough without the repository cache");
        assert!(!cache.join(HOME_CACHE).join("bazel.dropped").exists(), "nothing half-deleted is left");
    }

    /// simee's `test()` of 2026-12-28 19:15 UTC: 10.6 GiB free of 48.8, over a fifth, and too little for its build.
    #[test]
    fn a_cargo_build_gets_the_room_a_whole_build_takes_from_bazels_cache() {
        let scratch = Scratch::new("room-build");
        let cache = scratch.path();
        file(&cache.join("target/ci/incremental/a-1/data"), 5 * GIB);
        file(&cache.join("target/ci/deps/liba.rlib"), 6 * GIB);
        file(&cache.join("git/pack"), 15 * GIB);
        file(&cache.join(HOME_CACHE).join("bazel/_bazel_job/output"), 4 * GIB);
        file(&cache.join(HOME_CACHE).join("bazel-repo/content_addressable/x"), 7 * GIB);
        file(&cache.join(HOME_CACHE).join("cargo-xwin/xwin/x"), 7 * GIB);
        let keys = cache.join(HOME_CACHE).join(KEPT_NAME);
        for name in ["_cache_bazel-repo", "_cache_cargo-xwin"] {
            file(&keys.join(name), 1);
        }
        // 44 GiB and two bytes used of 49: under a fifth free for any job, and all three go for a build's 16.
        let made =
            make_room(cache, &ladder(Reads::Target), 0, BUILD_FREE, &mut volume(cache, 49 * GIB)).expect("no need").expect("measured");
        assert_eq!(made.dropped, [Rung::Incremental, Rung::BazelOutput, Rung::BazelRepository]);
        assert!(cache.join(HOME_CACHE).join("cargo-xwin").exists());
        assert!(!keys.join("_cache_bazel-repo").exists(), "a bazel job restores it again");
        assert!(keys.join("_cache_cargo-xwin").exists(), "that cache is still there");
        // With Bazel's caches gone, 11 GiB of 49 free is over a fifth: no build loses its incremental state for more.
        file(&cache.join("target/ci/incremental/a-1/data"), 5 * GIB);
        file(&cache.join("git/more"), 5 * GIB);
        for reads in [Reads::Target, Reads::TargetAndCache] {
            let made = make_room(cache, &ladder(reads), 0, BUILD_FREE, &mut volume(cache, 49 * GIB)).expect("no need").expect("measured");
            assert!(made.dropped.is_empty(), "{reads:?}: {made:?}");
        }
        // A record that is a directory, and records that are elsewhere, are the job's doing: no reason to stop.
        std::fs::create_dir_all(keys.join("bazel-repo/x")).expect("a directory");
        assert!(Rung::BazelRepository.drop_from(cache).is_ok() && !keys.join("bazel-repo").exists());
    }

    #[test]
    fn a_cargo_job_short_of_disk_gives_up_its_incremental_state_before_bazels_output_base() {
        let scratch = Scratch::new("room-incremental-first");
        let cache = scratch.path();
        file(&cache.join("target/ci/incremental/a-1/data"), 6 * GIB);
        file(&cache.join("target/ci/deps/liba.rlib"), 8 * GIB);
        file(&cache.join(HOME_CACHE).join("bazel/_bazel_job/output"), 24 * GIB);
        // 38 used of 49: 11 free is over a fifth and short of a build's 16, which the incremental state makes up.
        let made =
            make_room(cache, &ladder(Reads::Target), 0, BUILD_FREE, &mut volume(cache, 49 * GIB)).expect("no need").expect("measured");
        assert_eq!(made.dropped, [Rung::Incremental]);
        assert!(cache.join(HOME_CACHE).join("bazel").is_dir() && cache.join("target/ci/deps/liba.rlib").is_file());
        // With no Bazel state there, the next job's incremental state isn't dropped for that room: nothing else would be.
        let none = Scratch::new("room-incremental-kept");
        file(&none.path().join("target/ci/incremental/a-1/data"), 6 * GIB);
        file(&none.path().join("git/pack"), 32 * GIB);
        let made = make_room(none.path(), &ladder(Reads::Target), 0, BUILD_FREE, &mut volume(none.path(), 49 * GIB));
        assert_eq!(made.expect("no need").expect("measured").dropped, []);
    }

    /// simee's Android job of 2026-12-29 00:05 UTC, which filled its volume: over 16 GiB free at its start, and an old
    /// `target/` of 18 beside a build of 29.
    #[test]
    fn a_bazel_build_gets_the_room_a_whole_build_takes_from_target() {
        let scratch = Scratch::new("room-bazel-build");
        let cache = scratch.path();
        let fresh = |output: u64, target: u64| {
            for dir in ["target", "home-cache"] {
                let _ = std::fs::remove_dir_all(cache.join(dir));
            }
            file(&cache.join("target/ci/incremental/a-1/data"), GIB);
            file(&cache.join("target/ci/deps/liba.rlib"), (target - 1) * GIB);
            file(&cache.join("rustup/x"), 5 * GIB);
            file(&cache.join(HOME_CACHE).join("bazel-repo/content_addressable/x"), 7 * GIB);
            file(&cache.join(HOME_CACHE).join("bazel/_bazel_job/output"), output * GIB);
        };
        let make = |total: u64| make_room(cache, &ladder(Reads::Bazel), BAZEL_FREE, BAZEL_BUILD, &mut volume(cache, total * GIB));
        let dropped = |total: u64| make(total).expect("fits").expect("measured").dropped;
        fresh(1, 18);
        assert_eq!(bazel_holds(cache), 8 * GIB);
        // 31 used of 48: 17 free is enough to start, and not for the build.
        assert_eq!(dropped(48), [Rung::Incremental, Rung::Target]);
        assert!(cache.join(HOME_CACHE).join("bazel/_bazel_job/output").is_file(), "its own caches stay");
        // A volume that holds both, with the caches of a whole build there: nothing goes.
        fresh(22, 20);
        assert_eq!(dropped(79), []);
        // A slot of 48 with a whole build and no `target/`: 14 free is under 16, and the build that is there stays.
        std::fs::remove_dir_all(cache.join("target")).expect("no target");
        assert_eq!(dropped(48), []);
        // Caches of another commit may be built again beside them: 11 free is over a fifth, and `target/` goes for the 16.
        fresh(13, 12);
        assert_eq!(dropped(48), [Rung::Incremental, Rung::Target]);
        assert!(cache.join(HOME_CACHE).join("bazel/_bazel_job/output").is_file(), "they stay");
        // A small volume wants two thirds at most, 22 with the 10 that are there: 16 free is enough.
        fresh(3, 3);
        assert_eq!(dropped(33), [Rung::Incremental]);
        // What Bazel's caches held of the need has to be free once they went: 38 of 49 stay, and 11 is under 16.
        fresh(2, 1);
        file(&cache.join("git/pack"), 33 * GIB);
        let e = make(49).expect_err("too small");
        assert!(e.to_string().contains("mek's own limit") && !cache.join(HOME_CACHE).exists(), "{e:#}");
    }

    #[test]
    fn a_bazel_build_that_filled_the_volume_loses_target_then_its_output_base() {
        let scratch = Scratch::new("room-bazel-filled");
        let cache = scratch.path();
        kept(cache);
        let full = |failed: Failed| {
            let used = incremental::size(cache);
            drop_for_build(cache, failed, &mut volume(cache, used)).expect("measured").map(|made| made.dropped)
        };
        let bazel = Failed { bazel: true, ..Failed::default() };
        assert_eq!(full(bazel), Some(vec![Rung::Target]), "30 GiB: enough");
        assert_eq!(full(Failed::default()), None, "a cargo build has nothing more to lose");
        assert_eq!(full(bazel), Some(vec![Rung::BazelOutput]));
        assert_eq!(full(bazel), None);
        // A small `target/` isn't room enough, and one that lost a file fails again with the output base that lost it.
        for (target, lost_input) in [(3, false), (30, true)] {
            file(&cache.join("target/debug/deps/liba.rlib"), target * GIB);
            file(&cache.join(HOME_CACHE).join("bazel/_bazel_job/output"), 30 * GIB);
            assert_eq!(full(Failed { lost_input, ..bazel }), Some(vec![Rung::Target, Rung::BazelOutput]), "{target}");
        }
        assert!(cache.join(HOME_CACHE).join("bazel-repo").exists());
    }

    #[test]
    fn a_build_that_would_like_more_never_loses_its_target_for_it() {
        let scratch = Scratch::new("room-like");
        let cache = scratch.path();
        file(&cache.join("target/ci/deps/liba.rlib"), 38 * GIB);
        file(&cache.join(HOME_CACHE).join("cargo-xwin/x"), 1);
        let made =
            make_room(cache, &ladder(Reads::Target), 0, BUILD_FREE, &mut volume(cache, 49 * GIB)).expect("goes on").expect("measured");
        assert!(made.dropped.is_empty() && cache.join("target").exists(), "{made:?}");
        // A small volume keeps a third free at most: 7 of 20 is enough.
        let small = Scratch::new("room-small");
        file(&small.path().join(HOME_CACHE).join("bazel/output"), 13 * GIB);
        let made = make_room(small.path(), &ladder(Reads::Target), 0, BUILD_FREE, &mut volume(small.path(), 20 * GIB)).expect("goes on");
        assert_eq!(made.expect("measured").dropped, []);
    }

    #[test]
    fn what_a_delete_that_was_cut_off_left_is_the_room_that_was_missing() {
        // `target/`'s is the last rung's for a cargo job, and the output base's for a Bazel one is late too.
        for (cargo, left) in [
            (true, "target.dropped/x"),
            (false, "home-cache/bazel.dropped/x"),
            (false, "home-cache/bazel-repo.dropped/x"),
            (true, "home-cache.dropped/x"),
        ] {
            let scratch = Scratch::new("room-leftover");
            let cache = scratch.path();
            file(&cache.join(left), 60 * GIB);
            file(&cache.join(HOME_CACHE).join("bazel/_bazel_job/output"), 10 * GIB);
            file(&cache.join("target/debug/incremental/a-1/data"), 5 * GIB);
            let made = make_room(cache, &ladder(if cargo { Reads::Target } else { Reads::Bazel }), 0, 0, &mut volume(cache, 80 * GIB))
                .expect("no need")
                .expect("measured");
            assert!(made.dropped.is_empty() && made.after.free == 65 * GIB, "{left}: {made:?}");
            assert!(!cache.join(left).exists() && cache.join(HOME_CACHE).join("bazel").exists(), "{left}");
            assert!(cache.join("target/debug/incremental").exists(), "{left}: what is in use stays");
        }
    }

    /// What `releaseCheck()` keeps never costs another command its build: it goes before anything else, and its own job
    /// that fills the volume loses it and nothing more.
    #[test]
    fn a_release_checks_build_goes_before_anything_else() {
        let scratch = Scratch::new("room-release");
        let cache = scratch.path();
        let built = cache.join("target").join(RELEASE_CHECK).join("incremental/a-1/data");
        kept(cache);
        for (reads, build) in [(Reads::Target, BUILD_FREE), (Reads::Target, 0), (Reads::Bazel, BAZEL_BUILD)] {
            file(&built, 12 * GIB);
            // 83 GiB used: 7 or 17 free, under a fifth, and over it with the 12.
            let total = if build == BAZEL_BUILD { 100 } else { 90 };
            let need = if reads == Reads::Bazel { BAZEL_FREE } else { 0 };
            let made = make_room(cache, &ladder(reads), need, build, &mut volume(cache, total * GIB)).expect("fits").expect("measured");
            assert_eq!(made.dropped, [Rung::ReleaseCheck], "{reads:?} {build}");
        }
        assert!(cache.join("target/debug/incremental/a-1/data").is_file());
        let filled = |release_check: bool, free: u64| {
            let failed = Failed { said: true, release_check, ..Failed::default() };
            let used = incremental::size(cache);
            drop_for_build(cache, failed, &mut volume(cache, used + free * GIB)).expect("measured").map(|made| made.dropped)
        };
        for (release_check, size, dropped) in
            [(true, 1, vec![Rung::ReleaseCheck]), (false, 20, vec![Rung::ReleaseCheck]), (false, 1, vec![Rung::ReleaseCheck, Rung::Target])]
        {
            file(&built, size * GIB);
            assert_eq!(filled(release_check, 0), Some(dropped), "{release_check} {size}");
        }
        assert_eq!(filled(true, 0), None, "it has no more to lose");
    }

    #[test]
    fn a_build_that_filled_the_volume_loses_target_and_one_that_did_not_keeps_it() {
        let scratch = Scratch::new("room-filled");
        let cache = scratch.path();
        kept(cache);
        // 71 GiB used: of 100, 29 are free, so it was not this volume that filled.
        assert_eq!(
            drop_for_build(cache, Failed { said: true, ..Failed::default() }, &mut volume(cache, 100 * GIB)).expect("measured"),
            None
        );
        // One GiB free of 72 isn't under one: a build that didn't say why it failed keeps `target/`.
        assert_eq!(
            drop_for_build(cache, Failed { said: false, ..Failed::default() }, &mut volume(cache, 72 * GIB)).expect("measured"),
            None
        );
        assert!(cache.join("target/debug/deps/liba.rlib").is_file());
        let made = drop_for_build(cache, Failed { said: true, ..Failed::default() }, &mut volume(cache, 72 * GIB))
            .expect("dropped")
            .expect("short");
        assert_eq!((made.dropped, made.after.free / GIB), (vec![Rung::Target], 31));
        assert!(!cache.join("target").exists() && cache.join(HOME_CACHE).join("bazel").is_dir());
        // A delete that was cut off: `target/` is gone, and what it held isn't.
        file(&cache.join("target.dropped/debug/deps/liba.rlib"), GIB);
        file(&cache.join("git/pack"), 40 * GIB);
        assert_eq!(
            drop_for_build(cache, Failed { said: true, ..Failed::default() }, &mut volume(cache, 72 * GIB)).expect("measured"),
            None,
            "nothing left to drop"
        );
        assert!(!cache.join("target.dropped").exists());
        assert_eq!(drop_for_build(cache, Failed { said: true, ..Failed::default() }, &mut || None).expect("not measured"), None);
    }

    #[test]
    fn a_failed_build_that_did_not_say_why_loses_target_on_an_almost_full_volume() {
        let scratch = Scratch::new("room-unsaid");
        let cache = scratch.path();
        kept(cache);
        let made = drop_for_build(cache, Failed { said: false, ..Failed::default() }, &mut volume(cache, 72 * GIB - 1))
            .expect("dropped")
            .expect("short");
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
        let e = make_room(cache, &ladder(Reads::Bazel), BAZEL_FREE, 0, &mut volume(cache, 80 * GIB)).expect_err("too small");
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
        let made = make_room(cache, &ladder(Reads::Target), 0, 0, &mut volume(cache, 80 * GIB)).expect("goes on").expect("measured");
        assert!(made.dropped.is_empty(), "nothing of it to drop: {made:?}");
    }

    #[test]
    fn a_volume_that_cannot_be_measured_is_left_alone() {
        let scratch = Scratch::new("room-unknown");
        kept(scratch.path());
        assert_eq!(make_room(scratch.path(), &ladder(Reads::Bazel), BAZEL_FREE, 0, &mut || None).expect("fine"), None);
        assert!(scratch.path().join("target/debug/incremental").exists());
    }

    #[test]
    fn a_job_reports_an_output_base_only_while_the_volume_has_one() {
        let scratch = Scratch::new("room-output-base");
        let cache = scratch.path();
        assert!(!has_output_base(cache));
        file(&cache.join(HOME_CACHE).join("bazel-repo/content_addressable/x"), 1);
        assert!(!has_output_base(cache), "the repository cache alone isn't one");
        file(&cache.join(HOME_CACHE).join("bazel/_bazel_job/output"), 1);
        assert!(has_output_base(cache));
        assert!(drop_output_base(cache).expect("dropped") && !has_output_base(cache));
    }

    #[test]
    fn gib_has_one_decimal() {
        assert_eq!(gib(0), "0.0 GiB");
        assert_eq!(gib(3 * GIB + GIB / 4), "3.2 GiB");
    }
}
