//! Warm slots: for a repository the operator names, a few machines that are stopped, not destroyed, between
//! jobs, each with a volume of its own that keeps the repository's build (`CARGO_HOME`, `CARGO_TARGET_DIR`,
//! `RUSTUP_HOME`), as a Mac runner's slot does ([#162](https://github.com/tinkworks/mek/issues/162), the owner's
//! choice of 2026-12-19 over forking main's volume for each job: Fly takes about 18 s to fork a used volume and
//! reads it over the network until it is whole).
//!
//! Only the repositories in `MEK_MACHINE_SLOTS` get one, so what one job leaves is read by a later job of the
//! same repository and no other. A job gets a free slot or, when every slot is busy, a clean machine, unless it
//! would outgrow one's disk: that job waits for a slot ([`Slots::take_waiting`]). This module is the plan and who holds which slot; [`crate::FlyProvider`] makes the volumes
//! and machines.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use crate::money::Cents;

/// Where a slot's volume is mounted: `mek job` reads it as `MEK_JOB_CACHE`.
pub const MOUNT: &str = "/cache";

/// The environment variable with a slot's number on its machine, for `mek job`'s log.
pub const SLOT_ENV: &str = "MEK_SLOT";

/// The metadata key that names a machine's slot.
pub const SLOT_KEY: &str = "mek_slot";

/// The metadata key that says whether a slot's volume holds Bazel's output base: `1` or `0`. It is how a restart of
/// mek learns it again ([`Slots::restore`]).
pub const BAZEL_KEY: &str = "mek_bazel";

/// Whether a job of `kind` ([`crate::provider::Pool::kind`]) is a `bazel` job.
#[must_use]
pub fn is_bazel(kind: &str) -> bool {
    kind.split(' ').next() == Some("bazel")
}

/// Fly's price for a volume, per GB and 30 days: $0.15 (docs/design.md, "What Fly bills").
pub const CENTS_PER_GB_MONTH: u64 = 15;

/// The most slots one repository gets, and the largest volume.
pub const MAX_COUNT: u8 = 16;
pub const MAX_GB: u32 = 500;

/// A repository's slots: how many, and each one's volume in GB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub count: u8,
    pub gb: u32,
}

/// `MEK_MACHINE_SLOTS`: `owner/name=count:gb`, comma-separated, such as `auto-mobile-oss/simee=2:100`.
///
/// # Errors
/// The entry that isn't one, or a count or size out of range.
pub fn parse(s: &str) -> Result<BTreeMap<String, Plan>, String> {
    let mut plans = BTreeMap::new();
    for entry in s.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let bad = || format!("{entry:?} isn't owner/name=count:gb");
        let (repo, plan) = entry.split_once('=').ok_or_else(bad)?;
        let (count, gb) = plan.split_once(':').ok_or_else(bad)?;
        let (count, gb): (u8, u32) = (count.trim().parse().map_err(|_| bad())?, gb.trim().parse().map_err(|_| bad())?);
        let repo = repo.trim();
        let named = repo.split_once('/').is_some_and(|(o, n)| {
            [o, n].iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
        });
        if !named {
            return Err(bad());
        }
        if !(1..=MAX_COUNT).contains(&count) || !(1..=MAX_GB).contains(&gb) {
            return Err(format!("{entry:?}: 1 to {MAX_COUNT} slots of 1 to {MAX_GB} GB"));
        }
        plans.insert(repo.to_ascii_lowercase(), Plan { count, gb });
    }
    Ok(plans)
}

/// `MEK_BOXES`: `owner/name=gb`, comma-separated, such as `auto-mobile-oss/simee=100`: the repositories with a box
/// (#277), one slot each with a volume of `gb` GB.
///
/// # Errors
/// The entry that isn't one, or a size out of range.
pub fn parse_boxes(s: &str) -> Result<BTreeMap<String, u32>, String> {
    let mut boxes = BTreeMap::new();
    for entry in s.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (repo, gb) = entry.split_once('=').ok_or_else(|| format!("{entry:?} isn't owner/name=gb"))?;
        let plans =
            parse(&format!("{}=1:{}", repo.trim(), gb.trim())).map_err(|_| format!("{entry:?} isn't owner/name=gb, 1 to {MAX_GB} GB"))?;
        boxes.extend(plans.into_iter().map(|(repo, plan)| (repo, plan.gb)));
    }
    Ok(boxes)
}

/// The slot plans of `boxes` ([`parse_boxes`]): one slot each, keyed `box:<owner>/<name>`, so a box's slot is never a
/// CI job's, and [`monthly`] of `box:<owner>` is what the owner's boxes' volumes cost.
#[must_use]
pub fn box_plans(boxes: &BTreeMap<String, u32>) -> BTreeMap<String, Plan> {
    boxes.iter().map(|(repo, gb)| (format!("box:{repo}"), Plan { count: 1, gb: *gb })).collect()
}

/// The most GB of slot volumes the plans keep: each repository's `count × gb`, added up.
#[must_use]
pub fn planned_gb(plans: &BTreeMap<String, Plan>) -> u64 {
    plans.values().map(|plan| u64::from(plan.count).saturating_mul(u64::from(plan.gb))).fold(0, u64::saturating_add)
}

/// `MEK_MACHINE_VOLUME_GB_MAX`: the most GB of slot volumes mek keeps on Fly, a whole number.
///
/// # Errors
/// What isn't one.
pub fn parse_gb_max(s: &str) -> Result<u64, String> {
    s.trim().parse().map_err(|_| format!("{s:?} isn't a whole number of GB"))
}

/// Whether `plans` stay within `gb_max` GB of volumes (none: no cap).
///
/// # Errors
/// How many GB the plans keep, over the cap.
pub fn within(plans: &BTreeMap<String, Plan>, gb_max: Option<u64>) -> Result<(), String> {
    let gb = planned_gb(plans);
    match gb_max {
        Some(max) if gb > max => Err(format!("the slots keep {gb} GB of volumes, over the cap of {max} GB")),
        _ => Ok(()),
    }
}

/// What `tenant`'s slots would cost in 30 days by their plans: their volumes. What is booked is [`monthly_held`], from
/// the volumes on Fly; this is the plan's, booked until those are read.
pub fn monthly(plans: &BTreeMap<String, Plan>, tenant: &str) -> Cents {
    let gb: u64 = plans
        .iter()
        .filter(|(repo, _)| repo.split_once('/').is_some_and(|(owner, _)| owner.eq_ignore_ascii_case(tenant)))
        .map(|(_, plan)| u64::from(plan.count).saturating_mul(u64::from(plan.gb)))
        .fold(0, u64::saturating_add);
    Cents(gb.saturating_mul(CENTS_PER_GB_MONTH))
}

/// What `tenant`'s slot volumes cost in 30 days, whether their machines run or not, from `held` (each slot volume's name
/// and `size_gb`, as Fly lists it): each slot of the plan at the plan's size or the size on Fly, the larger, so a slot
/// the reconcile just emptied is booked for the volume its next job makes; and each of the repository's volumes past
/// its count as Fly has it. At [`CENTS_PER_GB_MONTH`]. Fly bills a volume's provisioned size, so a volume of 100 GB the
/// plan wants at 50 costs 100 until it is replaced. Never less than [`monthly`].
pub fn monthly_held(plans: &BTreeMap<String, Plan>, held: &[(String, u32)], tenant: &str) -> Cents {
    let mut on_fly: BTreeMap<&str, u64> = BTreeMap::new();
    for (volume, gb) in held {
        let sum = on_fly.entry(volume.as_str()).or_default();
        *sum = sum.saturating_add(u64::from(*gb));
    }
    let gb: u64 = plans
        .iter()
        .filter(|(repo, _)| repo.split_once('/').is_some_and(|(owner, _)| owner.eq_ignore_ascii_case(tenant)))
        .flat_map(|(repo, plan)| {
            let on_fly = &on_fly;
            (0..MAX_COUNT).map(move |n| {
                let there = on_fly.get(volume(&name(repo, n)).as_str()).copied().unwrap_or(0);
                if n < plan.count { there.max(u64::from(plan.gb)) } else { there }
            })
        })
        .fold(0, u64::saturating_add);
    Cents(gb.saturating_mul(CENTS_PER_GB_MONTH))
}

/// The volumes of `held` that no repository of `plans` owns, so no budget pays for them: a repository whose plan is
/// gone, until the reconcile at start removes them.
#[must_use]
pub fn unowned(plans: &BTreeMap<String, Plan>, held: &[(String, u32)]) -> Vec<(String, u32)> {
    let owners = owners(plans);
    held.iter().filter(|(volume, _)| !owners.contains_key(volume.as_str())).cloned().collect()
}

/// Each volume name a repository of `plans` could have, any `n` up to [`MAX_COUNT`], with its repository.
fn owners(plans: &BTreeMap<String, Plan>) -> BTreeMap<String, &str> {
    plans.keys().flat_map(|repo| (0..MAX_COUNT).map(move |n| (volume(&name(repo, n)), repo.as_str()))).collect()
}

/// The slot `name` as its hash and number when it is one [`name`] makes: 12 lowercase hex digits, `_` and a
/// number written as [`name`] writes it. `None` for anything else, which mek never touches.
#[must_use]
pub fn parse_name(name: &str) -> Option<(&str, u8)> {
    let (hex, n) = name.split_once('_')?;
    let hex_ok = hex.len() == 12 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let n_ok = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && (n == "0" || !n.starts_with('0'));
    if !hex_ok || !n_ok {
        return None;
    }
    Some((hex, n.parse().ok()?))
}

/// The slot whose volume is `volume` when it is named `mek_<12 hex>_<n>` ([`parse_name`]).
#[must_use]
pub fn of_volume(volume: &str) -> Option<&str> {
    let name = volume.strip_prefix("mek_")?;
    parse_name(name).map(|_| name)
}

/// A slot's name, in its machine's metadata and its volume's name: `<12 hex of the repository's SHA-256>_<n>`. A
/// Fly volume's name is at most 30 lowercase letters, digits and `_`, so the repository is hashed.
#[must_use]
pub fn name(repo: &str, n: u8) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, repo.to_ascii_lowercase().as_bytes());
    let hex: String = digest.as_ref().iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{hex}_{n}")
}

/// The volume of slot `name`.
#[must_use]
pub fn volume(name: &str) -> String {
    format!("mek_{name}")
}

/// One slot as held in memory: whether a job has it, and its machine once known.
#[derive(Clone, Debug, Default)]
struct Held {
    busy: bool,
    machine: Option<String>,
    /// The kind of job it last took ([`crate::provider::Pool::kind`]): its target directory is warm for that.
    last: Option<String>,
    /// Whether the job that holds it is a `bazel` one: not what `last` says, which a job of no kind leaves.
    bazel_job: bool,
    /// Whether its volume holds Bazel's output base: as its last job reported ([`Slots::note`]), else as its machine's
    /// metadata said ([`Slots::restore`]). `None`: not known.
    bazel: Option<bool>,
    /// Its machine's metadata is to be written ([`Slots::to_record`]).
    unrecorded: bool,
}

impl Held {
    /// How much a job of `kind` wants this slot: the least first.
    fn rank(&self, kind: &str) -> (bool, u8) {
        let exact = !kind.is_empty() && self.last.as_deref() == Some(kind);
        let holds = self.bazel == Some(true);
        let fresh = self.last.is_none();
        if is_bazel(kind) {
            // A slot with an output base first: without one the job sets every external repository up again.
            let n = match (holds, exact) {
                (true, true) => 0,
                (true, false) => 1,
                (false, true) => 2,
                (false, false) if fresh => 3,
                (false, false) => 4,
            };
            (false, n)
        } else {
            // A slot with an output base last: a cargo build's room may cost it.
            let n = match (exact, fresh) {
                (true, _) => 0,
                (false, true) => 1,
                (false, false) => 2,
            };
            (holds, n)
        }
    }
}

/// A slot a job holds: give it back with [`Slots::release`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Taken {
    pub repo: String,
    pub n: u8,
    pub gb: u32,
    /// Its machine, when mek has seen it in this process.
    pub machine: Option<String>,
}

impl Taken {
    /// Its name ([`name`]).
    #[must_use]
    pub fn name(&self) -> String {
        name(&self.repo, self.n)
    }
}

/// The slots of every repository with a plan, and which are held. Who holds a slot is known only to this
/// process: after a restart a slot's machine is found again by its name, and one still running is busy.
#[derive(Debug, Default)]
pub struct Slots {
    plans: BTreeMap<String, Plan>,
    held: Mutex<BTreeMap<String, Vec<Held>>>,
    /// Told whenever a slot is freed, for the jobs that wait for one.
    freed: tokio::sync::Notify,
    /// How long each repository's last jobs took to get a slot, newest last: at most [`ACQUIRED_KEPT`].
    acquired: Mutex<BTreeMap<String, VecDeque<Duration>>>,
}

/// How many of a repository's last slot acquisitions [`Slots::patience`] reads.
pub const ACQUIRED_KEPT: usize = 100;

/// What a build waits on top of the 90th percentile of the last acquisitions (the owner's floor, 2026-12-19).
pub const PATIENCE_MARGIN: Duration = Duration::from_secs(1);

impl Slots {
    #[must_use]
    pub fn new(plans: BTreeMap<String, Plan>) -> Self {
        let held = plans.iter().map(|(repo, plan)| (repo.clone(), vec![Held::default(); usize::from(plan.count)])).collect();
        Slots { plans, held: Mutex::new(held), freed: tokio::sync::Notify::new(), acquired: Mutex::new(BTreeMap::new()) }
    }

    /// The plans.
    #[must_use]
    pub fn plans(&self) -> &BTreeMap<String, Plan> {
        &self.plans
    }

    /// A free slot of `repo`, now held, or `None` when it has none or all are busy.
    pub fn take(&self, repo: &str) -> Option<Taken> {
        self.take_for(repo, "")
    }

    /// A free slot of `repo` for a job of `kind`, now held. A `bazel` job gets one that holds Bazel's output base when
    /// one is free; any other job gets such a slot only when no other is free. Among those, the one that last took a job
    /// of that kind (its build is warm for the same target and features), else one that has taken none, else any. Of
    /// equal ones a `bazel` job gets the last and any other job the first: Bazel's cache is larger than a cargo build, so
    /// the two tend to slots of their own.
    pub fn take_for(&self, repo: &str, kind: &str) -> Option<Taken> {
        self.take_for_except(repo, kind, &BTreeSet::new())
    }

    /// [`Slots::take_for`], never slot `n` for an `n` in `skip`: one this job's start was refused.
    pub fn take_for_except(&self, repo: &str, kind: &str, skip: &BTreeSet<u8>) -> Option<Taken> {
        let repo = repo.to_ascii_lowercase();
        let gb = self.plans.get(&repo)?.gb;
        let mut held = mek_core::clock::lock(&self.held);
        let slots = held.get_mut(&repo)?;
        let (n, slot) = slots
            .iter_mut()
            .enumerate()
            .filter(|(n, s)| !s.busy && u8::try_from(*n).is_ok_and(|n| !skip.contains(&n)))
            .min_by_key(|(n, s)| (s.rank(kind), if is_bazel(kind) { usize::MAX.saturating_sub(*n) } else { *n }))?;
        slot.busy = true;
        slot.bazel_job = is_bazel(kind);
        if !kind.is_empty() {
            slot.last = Some(kind.to_owned());
        }
        Some(Taken { repo, n: u8::try_from(n).ok()?, gb, machine: slot.machine.clone() })
    }

    /// A free slot of `repo`, now held, waiting for one to be freed while all are busy; `None` at once when it
    /// has none.
    pub async fn take_waiting(&self, repo: &str) -> Option<Taken> {
        self.take_waiting_for(repo, "").await
    }

    /// [`Slots::take_waiting`] for a job of `kind` ([`Slots::take_for`]).
    pub async fn take_waiting_for(&self, repo: &str, kind: &str) -> Option<Taken> {
        self.take_waiting_except(repo, kind, &BTreeSet::new()).await
    }

    /// [`Slots::take_waiting_for`], never a slot in `skip` ([`Slots::take_for_except`]): it waits on while every
    /// other slot is busy, and for ever when `skip` has them all.
    pub async fn take_waiting_except(&self, repo: &str, kind: &str, skip: &BTreeSet<u8>) -> Option<Taken> {
        if !self.plans.contains_key(&repo.to_ascii_lowercase()) {
            return None;
        }
        loop {
            // Made before the look, so a release between the two still wakes it.
            let freed = self.freed.notified();
            if let Some(taken) = self.take_for_except(repo, kind, skip) {
                return Some(taken);
            }
            freed.await;
        }
    }

    /// Notes that a job of `repo` got a slot after `waited` (zero when one was free).
    pub fn acquired(&self, repo: &str, waited: Duration) {
        let mut acquired = mek_core::clock::lock(&self.acquired);
        let last = acquired.entry(repo.to_ascii_lowercase()).or_default();
        if last.len() >= ACQUIRED_KEPT {
            last.pop_front();
        }
        last.push_back(waited);
    }

    /// How long a build of `repo` waits for a busy slot before it takes a clean machine: [`PATIENCE_MARGIN`] over
    /// the 90th percentile of its last acquisitions, so a clean machine starts as soon as a warm one is unlikely to
    /// come in time; never more than `cap` (what a cold build costs), and `cap` before any acquisition is seen. A
    /// job that gave up waiting is no acquisition: what it would have waited is unknown.
    #[must_use]
    pub fn patience(&self, repo: &str, cap: Duration) -> Duration {
        let acquired = mek_core::clock::lock(&self.acquired);
        let Some(last) = acquired.get(&repo.to_ascii_lowercase()).filter(|l| !l.is_empty()) else { return cap };
        let mut sorted: Vec<Duration> = last.iter().copied().collect();
        sorted.sort_unstable();
        // The nearest-rank 90th percentile: the smallest wait at least 90% of them are no longer than.
        let rank = sorted.len().saturating_mul(9).div_ceil(10).saturating_sub(1);
        let p90 = sorted.get(rank).copied().unwrap_or_default();
        p90.saturating_add(PATIENCE_MARGIN).min(cap)
    }

    /// Whether slot `n` of `repo` holds Bazel's output base; `None` when that isn't known.
    #[must_use]
    pub fn holds_bazel(&self, repo: &str, n: u8) -> Option<bool> {
        mek_core::clock::lock(&self.held).get(&repo.to_ascii_lowercase())?.get(usize::from(n))?.bazel
    }

    /// What the job on `machine`'s slot reported at its end: whether the volume holds Bazel's output base. Nothing when
    /// no job holds a slot with that machine.
    pub fn note(&self, machine: &str, holds: bool) {
        let mut held = mek_core::clock::lock(&self.held);
        if let Some(slot) = held.values_mut().flatten().find(|s| s.busy && s.machine.as_deref() == Some(machine)) {
            // Not known reads as not holding one, on the machine as here.
            slot.unrecorded |= holds != (slot.bazel == Some(true));
            slot.bazel = Some(holds);
        }
    }

    /// What `machine`'s metadata is to say of its slot, once after a [`Slots::note`] that changed whether the slot holds an
    /// output base; `None` otherwise. A `bazel` job's start writes its own.
    #[must_use]
    pub fn to_record(&self, machine: &str) -> Option<bool> {
        let mut held = mek_core::clock::lock(&self.held);
        let slot = held.values_mut().flatten().find(|s| s.machine.as_deref() == Some(machine))?;
        std::mem::take(&mut slot.unrecorded).then_some(slot.bazel).flatten()
    }

    /// What an earlier mek recorded of slot `n` of `repo`; what this one knows already stands.
    pub fn restore(&self, repo: &str, n: u8, holds: bool) {
        let mut held = mek_core::clock::lock(&self.held);
        if let Some(slot) = held.get_mut(&repo.to_ascii_lowercase()).and_then(|s| s.get_mut(usize::from(n))) {
            slot.bazel.get_or_insert(holds);
        }
    }

    /// Forgets what `taken`'s volume held: it was destroyed.
    pub fn emptied(&self, taken: &Taken) {
        if let Some(slot) = mek_core::clock::lock(&self.held).get_mut(&taken.repo).and_then(|s| s.get_mut(usize::from(taken.n))) {
            (slot.bazel, slot.unrecorded, slot.last) = (None, false, None);
        }
    }

    /// Remembers `taken`'s machine, where its job has started: a `bazel` job's leaves an output base.
    pub fn placed(&self, taken: &Taken, machine: &str) {
        if let Some(slot) = mek_core::clock::lock(&self.held).get_mut(&taken.repo).and_then(|s| s.get_mut(usize::from(taken.n))) {
            slot.machine = Some(machine.to_owned());
            if slot.bazel_job {
                slot.bazel = Some(true);
            }
        }
    }

    /// Frees `taken`; `forget` drops its machine too, so the next job looks it up again.
    pub fn release(&self, taken: &Taken, forget: bool) {
        if let Some(slot) = mek_core::clock::lock(&self.held).get_mut(&taken.repo).and_then(|s| s.get_mut(usize::from(taken.n))) {
            slot.busy = false;
            if forget {
                slot.machine = None;
            }
        }
        self.freed.notify_waiters();
    }

    /// Slot `n` of `repo`, now held, when it is free: the reconcile at start holds a slot while it replaces it.
    pub fn hold(&self, repo: &str, n: u8) -> Option<Taken> {
        let repo = repo.to_ascii_lowercase();
        let gb = self.plans.get(&repo)?.gb;
        let mut held = mek_core::clock::lock(&self.held);
        let slot = held.get_mut(&repo)?.get_mut(usize::from(n)).filter(|s| !s.busy)?;
        (slot.busy, slot.bazel_job) = (true, false);
        Some(Taken { repo, n, gb, machine: slot.machine.clone() })
    }

    /// The held slot whose machine is `machine`, if any: a stop frees it.
    #[must_use]
    pub fn of_machine(&self, machine: &str) -> Option<Taken> {
        let held = mek_core::clock::lock(&self.held);
        for (repo, slots) in held.iter() {
            for (n, slot) in slots.iter().enumerate() {
                if slot.busy && slot.machine.as_deref() == Some(machine) {
                    let gb = self.plans.get(repo).map_or(0, |p| p.gb);
                    return Some(Taken { repo: repo.clone(), n: u8::try_from(n).ok()?, gb, machine: slot.machine.clone() });
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boxes_parse_into_their_own_slots_and_cost_their_owners_box_budget() {
        let boxes = parse_boxes("Auto-Mobile-OSS/simee=100, tinkworks/mek=20").expect("parse");
        assert_eq!(boxes.get("auto-mobile-oss/simee"), Some(&100));
        let plans = box_plans(&boxes);
        assert_eq!(plans.get("box:auto-mobile-oss/simee"), Some(&Plan { count: 1, gb: 100 }));
        assert_eq!(monthly(&plans, "box:auto-mobile-oss"), Cents(1500), "$0.15 a GB of the box's volume");
        assert_eq!(monthly(&plans, "auto-mobile-oss"), Cents(0), "the CI budget pays nothing of it");
        assert!(parse_boxes("simee=100").is_err());
        assert!(parse_boxes("o/r=0").is_err());
    }

    #[test]
    fn plans_parse_and_cost_their_volumes() {
        let plans = parse(" auto-mobile-oss/simee=2:100, tinkworks/mek=1:20 ,").expect("parse");
        assert_eq!(plans.get("auto-mobile-oss/simee"), Some(&Plan { count: 2, gb: 100 }));
        assert_eq!(monthly(&plans, "auto-mobile-oss"), Cents(3_000), "200 GB at 15 cents");
        assert_eq!(monthly(&plans, "tinkworks"), Cents(300));
        assert_eq!(monthly(&plans, "else"), Cents::ZERO);
        for bad in ["simee=2:100", "a/b=2", "a/b=x:1", "a/b=0:10", "a/b=2:0", "a/b=17:10", "a/b=1:501", "a b/c=1:1", "/b=1:1"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(parse("").expect("empty"), BTreeMap::new());
    }

    #[test]
    fn what_is_booked_is_the_volumes_on_fly_not_the_plan() {
        let plans = parse("o/r=4:50").expect("parse");
        let on_fly: Vec<(String, u32)> =
            [(0, 100), (1, 100), (2, 50), (3, 50)].iter().map(|(n, gb)| (volume(&name("o/r", *n)), *gb)).collect();
        assert_eq!(monthly(&plans, "o"), Cents(3_000), "the plan: 200 GB");
        assert_eq!(monthly_held(&plans, &on_fly, "o"), Cents(4_500), "on Fly: 300 GB, $45.00");
        assert_eq!(monthly_held(&plans, &on_fly, "else"), Cents::ZERO);
        let dropped = parse("o/r=2:50").expect("parse");
        assert_eq!(monthly_held(&dropped, &on_fly, "o"), Cents(4_500), "slots past the count are still the owner's");
        assert_eq!(unowned(&dropped, &on_fly), Vec::new());
        let gone = (volume(&name("gone/repo", 0)), 20);
        assert_eq!(unowned(&plans, std::slice::from_ref(&gone)), vec![gone]);
    }

    /// Review of #545: after the reconcile emptied a slot its next job makes the plan's volume again, so the booking is
    /// never under what can be on Fly this month: each planned slot at the larger of the plan and Fly.
    #[test]
    fn a_planned_slot_is_booked_at_the_plan_or_fly_whichever_is_larger() {
        let plans = parse("o/r=4:50").expect("parse");
        assert_eq!(monthly_held(&plans, &[], "o"), monthly(&plans, "o"), "nothing on Fly yet: the plan's 200 GB");
        let on_fly: Vec<(String, u32)> = [(0, 100), (1, 20), (5, 10)].iter().map(|(n, gb)| (volume(&name("o/r", *n)), *gb)).collect();
        // Slot 0 at 100 (Fly's), 1 to 3 at 50 (the plan's), and 10 past the count: 260 GB.
        assert_eq!(monthly_held(&plans, &on_fly, "o"), Cents(3_900));
        let some = parse("o/r=2:10,o/s=1:30,p/q=1:40").expect("parse");
        for held in [Vec::new(), on_fly] {
            assert!(monthly_held(&some, &held, "o") >= monthly(&some, "o"), "{held:?}");
        }
    }

    #[test]
    fn the_cap_refuses_a_plan_over_it() {
        let plans = parse("o/r=4:50,o/s=1:20").expect("parse");
        assert_eq!(planned_gb(&plans), 220);
        assert!(within(&plans, None).is_ok(), "no cap");
        assert!(within(&plans, Some(220)).is_ok());
        assert_eq!(within(&plans, Some(219)), Err("the slots keep 220 GB of volumes, over the cap of 219 GB".to_owned()));
        assert_eq!(parse_gb_max(" 300 "), Ok(300));
        for bad in ["", "-1", "1.5", "300GB"] {
            assert!(parse_gb_max(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_names_mek_makes_are_slots() {
        let n = name("o/r", 12);
        assert_eq!(parse_name(&n).map(|(_, n)| n), Some(12));
        assert_eq!(of_volume(&volume(&n)), Some(n.as_str()));
        for bad in [
            "mek_f0985d381ea2",
            "f0985d381ea2_0",
            "mek_F0985D381EA2_0",
            "mek_f0985d381ea_0",
            "mek_f0985d381ea2_01",
            "mek_f0985d381ea2_x",
            "mek_f0985d381ea2_256",
            "cache",
            "mek_f0985d381ea2_0_1",
        ] {
            assert_eq!(of_volume(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_reconcile_holds_one_slot_by_its_number() {
        let slots = Slots::new(parse("o/r=2:10").expect("parse"));
        let one = slots.hold("o/r", 1).expect("free");
        assert_eq!(slots.hold("o/r", 1), None, "held");
        assert_eq!(slots.hold("o/r", 2), None, "past the count");
        assert_eq!(slots.take("o/r").map(|t| t.n), Some(0), "a job gets the other");
        assert_eq!(slots.take("o/r"), None);
        slots.release(&one, true);
        assert_eq!(slots.take("o/r").map(|t| t.n), Some(1));
    }

    #[test]
    fn a_slots_name_fits_a_fly_volume_name_and_differs_by_repository_and_number() {
        let a = name("auto-mobile-oss/simee", 0);
        assert_eq!(a, name("Auto-Mobile-OSS/simee", 0));
        assert_ne!(a, name("auto-mobile-oss/simee", 1));
        assert_ne!(a, name("tinkworks/mek", 0));
        let v = volume(&name("x/y", 15));
        assert!(v.len() <= 30 && v.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'), "{v}");
    }

    #[test]
    fn a_job_takes_a_free_slot_and_gives_it_back() {
        let slots = Slots::new(parse("o/r=2:10").expect("parse"));
        let first = slots.take("O/R").expect("first");
        let second = slots.take("o/r").expect("second");
        assert_eq!((first.n, second.n, first.gb), (0, 1, 10));
        assert_eq!(slots.take("o/r"), None, "both busy: the job gets a clean machine");
        assert_eq!(slots.take("o/other"), None, "no plan");
        slots.placed(&first, "m1");
        assert_eq!(slots.of_machine("m1").map(|t| t.n), Some(0));
        slots.release(&first, false);
        assert_eq!(slots.of_machine("m1"), None, "a free slot is no one's");
        assert_eq!(slots.take("o/r").and_then(|t| t.machine), Some("m1".to_owned()), "the machine is remembered");
        slots.release(&second, true);
        assert_eq!(slots.take("o/r").map(|t| (t.n, t.machine)), Some((1, None)));
    }

    #[test]
    fn a_job_takes_the_free_slot_that_last_ran_its_kind() {
        let slots = Slots::new(parse("o/r=3:10").expect("parse"));
        let a = slots.take_for("o/r", "lint").expect("a");
        let b = slots.take_for("o/r", "test").expect("b");
        assert_eq!((a.n, b.n), (0, 1));
        slots.release(&a, false);
        slots.release(&b, false);
        assert_eq!(slots.take_for("o/r", "test").map(|t| t.n), Some(1), "the slot warm for tests");
        assert_eq!(slots.take_for("o/r", "check").map(|t| t.n), Some(2), "a fresh one before another kind's");
        assert_eq!(slots.take_for("o/r", "lint").map(|t| t.n), Some(0));
        assert_eq!(slots.take_for("o/r", "lint"), None, "all busy");
    }

    #[test]
    fn bazel_jobs_fill_the_slots_from_the_other_end() {
        let slots = Slots::new(parse("o/r=4:10").expect("parse"));
        let taken = |kind: &str| slots.take_for("o/r", kind).expect("a free slot");
        let (a, b, c) = (taken("bazel {\"config\":\"ci\"}"), taken("test"), taken("bazel"));
        assert_eq!((a.n, b.n, c.n), (3, 0, 2));
        for t in [&a, &b, &c] {
            slots.release(t, false);
        }
        assert_eq!(taken("bazel").n, 2, "the slot warm for it comes first");
        assert_eq!(taken("lint").n, 1, "a fresh one");
        assert_eq!(taken("lint --all").n, 0);
        assert_eq!(taken("lint --all").n, 3, "any slot when no other is free");
    }

    /// Runs a job of `kind` to its end on whatever slot it gets, which then reports `holds`.
    fn ran(slots: &Slots, kind: &str, holds: bool) -> u8 {
        let taken = slots.take_for("o/r", kind).expect("a free slot");
        let machine = format!("m{}", taken.n);
        slots.placed(&taken, &machine);
        slots.note(&machine, holds);
        slots.release(&taken, false);
        taken.n
    }

    #[test]
    fn bazel_returns_to_the_output_base_and_cargo_keeps_off_it() {
        let slots = Slots::new(parse("o/r=3:10").expect("parse"));
        assert_eq!(ran(&slots, "bazel", true), 2);
        // A cargo job ran there since, and left the output base: it still comes before a slot that never had one.
        assert_eq!((ran(&slots, "lint", false), ran(&slots, "test", false)), (0, 1));
        let held: Vec<_> = (0..2).filter_map(|n| slots.hold("o/r", n)).collect();
        assert_eq!(ran(&slots, "test", true), 2, "no other is free");
        for taken in &held {
            slots.release(taken, false);
        }
        assert_eq!(ran(&slots, "bazel", true), 2, "not the fresher ones");
        assert_eq!(ran(&slots, "check", false), 0, "nor does another kind");
        // A cargo job that had no other slot dropped it: a bazel job no longer goes there for it.
        let held: Vec<_> = (0..2).filter_map(|n| slots.hold("o/r", n)).collect();
        assert_eq!(ran(&slots, "test", false), 2);
        for taken in &held {
            slots.release(taken, false);
        }
        assert_eq!(slots.holds_bazel("o/r", 2), Some(false));
    }

    /// The model test's finding on #609: `placed` read the slot's last kind, which a job of none leaves as it was.
    #[test]
    fn a_job_of_no_kind_after_a_bazel_job_leaves_what_is_known_of_the_output_base() {
        let slots = Slots::new(parse("o/r=1:10").expect("parse"));
        assert_eq!(ran(&slots, "bazel", false), 0);
        let taken = slots.take_for("o/r", "").expect("free");
        slots.placed(&taken, "m0");
        assert_eq!(slots.holds_bazel("o/r", 0), Some(false));
    }

    #[test]
    fn what_an_earlier_mek_recorded_is_restored_and_never_over_what_this_one_knows() {
        let slots = Slots::new(parse("o/r=3:10").expect("parse"));
        slots.restore("O/R", 1, true);
        assert_eq!(ran(&slots, "lint", false), 0);
        assert_eq!(ran(&slots, "bazel", true), 1);
        slots.restore("o/r", 0, true);
        slots.restore("o/r", 1, false);
        assert_eq!((slots.holds_bazel("o/r", 0), slots.holds_bazel("o/r", 1)), (Some(false), Some(true)));
        slots.restore("o/r", 9, true);
        slots.restore("o/else", 0, true);
    }

    #[test]
    fn a_machine_is_told_once_what_changed_of_its_output_base() {
        let slots = Slots::new(parse("o/r=1:10").expect("parse"));
        let taken = slots.take_for("o/r", "lint").expect("free");
        slots.placed(&taken, "m");
        slots.note("m", false);
        assert_eq!(slots.to_record("m"), None, "nothing to say of a slot that never had one");
        slots.note("m", true);
        assert_eq!((slots.to_record("m"), slots.to_record("m")), (Some(true), None));
        slots.note("m", true);
        assert_eq!(slots.to_record("m"), None, "it says so already");
        slots.note("m", false);
        assert_eq!(slots.to_record("m"), Some(false));
        slots.release(&taken, false);
        slots.note("m", true);
        assert_eq!(slots.holds_bazel("o/r", 0), Some(false), "no job holds it");
        let taken = slots.hold("o/r", 0).expect("free");
        slots.emptied(&taken);
        assert_eq!(slots.holds_bazel("o/r", 0), None);
    }

    /// Any order of jobs, reports, restores and releases against what a slot may be given: never a held one; a `bazel`
    /// job never one without an output base while one with it is free, and any other job never one with it while one
    /// without is free.
    #[test]
    fn jobs_and_output_bases_find_each_other() {
        use tear_pbt::prelude::*;
        use tear_pbt::property;
        let ops = gens::vec(gens::tuple((gens::u8_range(0..=4), gens::u8_range(0..=14), gens::bool())), 0..=40);
        property(ops, |_cx, ops: Vec<(u8, u8, bool)>| {
            const COUNT: u8 = 3;
            let slots = Slots::new(parse("o/r=3:10").expect("parse"));
            let mut running: Vec<Taken> = Vec::new();
            // What each slot's volume is believed to hold.
            let mut model: [Option<bool>; 3] = [None; 3];
            for (op, arg, flag) in ops {
                let pick = usize::from(arg) % running.len().max(1);
                match op % 5 {
                    0 => {
                        let kind = ["bazel", "bazel {}", "lint", "test", ""][usize::from(arg % 5)];
                        let free: Vec<usize> = (0..COUNT).filter(|n| !running.iter().any(|t| t.n == *n)).map(usize::from).collect();
                        let Some(taken) = slots.take_for("o/r", kind) else {
                            assert_eq!(free, Vec::<usize>::new(), "a free slot wasn't given");
                            continue;
                        };
                        let n = usize::from(taken.n);
                        assert!(free.contains(&n), "slot {n} is held");
                        let holds = |n: usize| model[n] == Some(true);
                        if is_bazel(kind) {
                            assert!(holds(n) || !free.iter().any(|n| holds(*n)), "{kind} got {n}: {model:?}, free {free:?}");
                        } else {
                            assert!(!holds(n) || free.iter().all(|n| holds(*n)), "{kind} got {n}: {model:?}, free {free:?}");
                        }
                        if flag {
                            slots.placed(&taken, &format!("m{n}"));
                            if is_bazel(kind) {
                                model[n] = Some(true);
                            }
                        }
                        running.push(taken);
                    }
                    1 if !running.is_empty() => {
                        let taken = running.swap_remove(pick);
                        slots.release(&taken, false);
                    }
                    2 if !running.is_empty() => {
                        let taken = &running[pick];
                        let machine = format!("m{}", taken.n);
                        slots.placed(taken, &machine);
                        let held = slots.holds_bazel("o/r", taken.n) == Some(true);
                        slots.note(&machine, flag);
                        model[usize::from(taken.n)] = Some(flag);
                        assert_eq!(slots.to_record(&machine), (flag != held).then_some(flag), "written only on a change");
                    }
                    3 => {
                        let n = arg % COUNT;
                        slots.restore("o/r", n, flag);
                        model[usize::from(n)].get_or_insert(flag);
                    }
                    4 if !running.is_empty() => {
                        let taken = &running[pick];
                        slots.emptied(taken);
                        model[usize::from(taken.n)] = None;
                    }
                    _ => {}
                }
                for n in 0..COUNT {
                    assert_eq!(slots.holds_bazel("o/r", n), model[usize::from(n)], "slot {n}");
                }
            }
        })
        .check();
    }

    #[test]
    fn patience_is_a_second_over_the_90th_percentile_of_the_last_acquisitions() {
        let slots = Slots::new(parse("o/r=2:10").expect("parse"));
        let cap = Duration::from_secs(90);
        assert_eq!(slots.patience("o/r", cap), cap, "nothing seen yet: the cap");
        for _ in 0..9 {
            slots.acquired("O/R", Duration::ZERO);
        }
        slots.acquired("o/r", Duration::from_secs(30));
        assert_eq!(slots.patience("o/r", cap), Duration::from_secs(1), "9 of 10 at once: the wait is the floor");
        slots.acquired("o/r", Duration::from_secs(12));
        assert_eq!(slots.patience("o/r", cap), Duration::from_secs(13), "the 90th percentile of 11 is the 10th");
        for _ in 0..20 {
            slots.acquired("o/r", Duration::from_secs(200));
        }
        assert_eq!(slots.patience("o/r", cap), cap, "never past what a cold build costs");
        for _ in 0..ACQUIRED_KEPT {
            slots.acquired("o/r", Duration::from_millis(500));
        }
        assert_eq!(slots.patience("o/r", cap), Duration::from_millis(1_500), "only the last ones count");
        assert_eq!(slots.patience("o/other", cap), cap);
    }

    #[tokio::test]
    async fn a_job_that_needs_room_waits_for_a_slot_to_be_freed() {
        let slots = std::sync::Arc::new(Slots::new(parse("o/r=1:10").expect("parse")));
        assert_eq!(slots.take_waiting("o/other").await, None, "no plan: a clean machine at once");
        let held = slots.take_waiting("o/r").await.expect("a free one, at once");
        let waiting = tokio::spawn({
            let slots = slots.clone();
            async move { slots.take_waiting("o/r").await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "the only slot is busy");
        slots.release(&held, false);
        assert_eq!(waiting.await.expect("joined").map(|t| t.n), Some(0), "freed, then taken");
    }
}
