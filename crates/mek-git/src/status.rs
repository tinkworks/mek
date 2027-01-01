//! Whether each mirror is current (#542): what the webhook was told, and what came of the fetches, since this mek
//! started.
//!
//! In memory only. A mirror on a machine's own disk is gone after a deploy, and mek fetches every repository at
//! start, so there is nothing older to remember, and nothing here asks the database.
//!
//! **Current** means a fetch that began after the newest delivery succeeded, and the mirror then had the commit the
//! default branch's newest delivery named. The order is counted, not timed: a push that arrives while a fetch runs
//! leaves the mirror behind until the next one.

use crate::{Name, Ref, Store};
use mek_core::clock::{Clock, lock};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The share of the disk, in percent, from which mek warns after a fetch.
pub const DISK_WARNING: u64 = 80;
/// The most of an error that is kept, in characters.
const MAX_ERROR: usize = 300;

/// Fetches given up on in a row at which a mirror is failing (#542).
pub const ALERT_AFTER: u32 = 3;

/// A `push` delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivery {
    /// When mek got it, in milliseconds since the Unix epoch.
    pub at_ms: i64,
    /// The ref that moved, by its full name.
    pub reference: String,
    /// The commit it moved to; all zeros when it was deleted.
    pub after: String,
}

/// One try at a fetch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fetch {
    /// When it ended, in milliseconds since the Unix epoch.
    pub at_ms: i64,
    /// How long it took.
    pub total: Duration,
    /// Why it failed; `None` when it didn't.
    pub error: Option<String>,
}

/// What is known of one mirror.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// The newest delivery.
    pub delivered: Option<Delivery>,
    /// The newest try at a fetch.
    pub fetched: Option<Fetch>,
    /// Fetches given up on ([`Watch::gave_up`]) since the last try that didn't fail. A fetch's retries are one.
    pub failed_in_a_row: u32,
    /// Whether the mirror is current: `None` when this mek has neither fetched it nor been told of a push.
    pub current: Option<bool>,
}

#[derive(Debug, Default)]
struct Seen {
    /// Deliveries so far.
    deliveries: u64,
    delivered: Option<Delivery>,
    /// The default branch's newest delivery.
    default: Option<Delivery>,
    fetched: Option<Fetch>,
    failed_in_a_row: u32,
    /// How many deliveries there were when the last fetch that succeeded began.
    covers: Option<u64>,
    /// Whether that fetch brought the commit of the default branch's delivery.
    holds: bool,
}

impl Seen {
    fn current(&self) -> Option<bool> {
        match self.covers {
            Some(covers) => Some(covers == self.deliveries && self.holds),
            None => (self.deliveries > 0 || self.fetched.is_some()).then_some(false),
        }
    }
}

#[derive(Debug, Default)]
struct State {
    mirrors: HashMap<Name, Seen>,
    /// Every try that failed.
    failed: u64,
}

/// The mirrors' statuses. Clones share them.
#[derive(Clone, Debug, Default)]
pub struct Watch(Arc<Mutex<State>>);

/// A fetch that began.
pub(crate) struct Begun {
    deliveries: u64,
    default: Option<Delivery>,
}

impl Watch {
    /// Records a `push` delivery of `name`; `default` when it is the default branch's. Call it before the fetch is
    /// queued.
    pub fn delivered(&self, name: &Name, delivery: Delivery, default: bool) {
        let mut state = lock(&self.0);
        let seen = state.mirrors.entry(name.clone()).or_default();
        seen.deliveries = seen.deliveries.saturating_add(1);
        if default {
            seen.default = Some(delivery.clone());
        }
        seen.delivered = Some(delivery);
    }

    /// What is known of `name`'s mirror.
    #[must_use]
    pub fn status(&self, name: &Name) -> Status {
        lock(&self.0).mirrors.get(name).map_or_else(Status::default, |seen| Status {
            delivered: seen.delivered.clone(),
            fetched: seen.fetched.clone(),
            failed_in_a_row: seen.failed_in_a_row,
            current: seen.current(),
        })
    }

    /// How many tries at a fetch failed, of every mirror.
    #[must_use]
    pub fn failed(&self) -> u64 {
        lock(&self.0).failed
    }

    /// Records a try at a fetch that failed, `total` after it began: one that [`Store::fetch`] made records itself,
    /// so this is for a try that never got as far, such as one with no token.
    pub fn try_failed(&self, clock: &dyn Clock, name: &Name, total: Duration, error: &str) {
        let at_ms = i64::try_from(clock.unix().as_millis()).unwrap_or(i64::MAX);
        let mut state = lock(&self.0);
        state.failed = state.failed.saturating_add(1);
        let error = Some(error.chars().take(MAX_ERROR).collect());
        state.mirrors.entry(name.clone()).or_default().fetched = Some(Fetch { at_ms, total, error });
    }

    /// Records that a fetch of `name` failed after every try it gets; how many have in a row.
    pub fn gave_up(&self, name: &Name) -> u32 {
        let mut state = lock(&self.0);
        let seen = state.mirrors.entry(name.clone()).or_default();
        seen.failed_in_a_row = seen.failed_in_a_row.saturating_add(1);
        seen.failed_in_a_row
    }

    pub(crate) fn begin(&self, name: &Name) -> Begun {
        lock(&self.0)
            .mirrors
            .get(name)
            .map_or(Begun { deliveries: 0, default: None }, |seen| Begun { deliveries: seen.deliveries, default: seen.default.clone() })
    }

    /// Records how the fetch `begun` ended: the refs after it, or why it failed.
    pub(crate) fn end(
        &self,
        store: &Store,
        clock: &dyn Clock,
        name: &Name,
        begun: &Begun,
        total: Duration,
        result: Result<&[Ref], String>,
    ) {
        let refs = match result {
            Ok(refs) => refs,
            Err(error) => return self.try_failed(clock, name, total, &error),
        };
        let holds = begun.default.as_ref().is_none_or(|d| holds(store, name, d, refs));
        let at_ms = i64::try_from(clock.unix().as_millis()).unwrap_or(i64::MAX);
        let mut state = lock(&self.0);
        let seen = state.mirrors.entry(name.clone()).or_default();
        seen.fetched = Some(Fetch { at_ms, total, error: None });
        seen.failed_in_a_row = 0;
        seen.covers = Some(begun.deliveries);
        seen.holds = holds;
    }
}

/// Whether the mirror has what the default branch's `delivery` named. The ref may be past it: deliveries can come
/// late, and the branch moves on. Then the commit is there all the same, unless a force push dropped it, and the next
/// delivery settles that.
fn holds(store: &Store, name: &Name, delivery: &Delivery, refs: &[Ref]) -> bool {
    delivery.after.bytes().all(|b| b == b'0')
        || refs.iter().any(|r| r.name == delivery.reference && r.object == delivery.after)
        || store.has(name, &[&delivery.after]).unwrap_or(false)
}

/// A disk's size and what is used of it, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Disk {
    /// What it holds.
    pub total: u64,
    /// What is used of that.
    pub used: u64,
}

impl Disk {
    /// The share that is used, in percent, rounded down.
    #[must_use]
    pub fn percent(&self) -> u64 {
        self.used.saturating_mul(100).checked_div(self.total).unwrap_or(0)
    }

    /// Reads `df -Pk`: a heading, then file system, 1024-byte blocks, used, available, share and mount point. What
    /// can be used is what is used and available: a file system keeps some back.
    fn parse(text: &str) -> Option<Disk> {
        let mut columns = text.lines().nth(1)?.split_whitespace().skip(2);
        let mut bytes = || columns.next()?.parse::<u64>().ok()?.checked_mul(1024);
        let (used, free) = (bytes()?, bytes()?);
        Some(Disk { total: used.checked_add(free)?, used })
    }
}

impl Store {
    /// The disk the mirrors are on, as `df` has it; `None` when it can't say. One process.
    #[must_use]
    pub fn disk(&self) -> Option<Disk> {
        #[expect(clippy::disallowed_methods, reason = "std has no call for a disk's size; one df per fetch or listing")]
        let output = std::process::Command::new("df").arg("-Pk").arg(&self.root).stdin(std::process::Stdio::null()).output().ok()?;
        Disk::parse(&String::from_utf8_lossy(&output.stdout)).filter(|_| output.status.success())
    }

    /// The bytes of `name`'s files; 0 without a mirror. A file git removes meanwhile isn't counted. Call it off the
    /// async runtime.
    #[must_use]
    pub fn size(&self, name: &Name) -> u64 {
        size(&self.path(name))
    }
}

fn size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries.flatten().fold(0, |sum, entry| {
        // Not through a symlink: git makes none here.
        let of = entry.metadata().map_or(0, |found| if found.is_dir() { size(&entry.path()) } else { found.len() });
        sum.saturating_add(of)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{commit, head, remote};
    use mek_core::clock::Fake;
    use mek_testkit::Scratch;

    fn delivery(reference: &str, after: &str) -> Delivery {
        Delivery { at_ms: 1, reference: reference.to_owned(), after: after.to_owned() }
    }

    #[test]
    fn a_mirror_is_current_once_a_fetch_covers_the_newest_delivery() {
        let scratch = Scratch::new("git-status");
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let url = remote(&source);
        let store = Store::new(scratch.join("git"));
        let (clock, name) = (Fake::at_unix(1_000), Name::parse("o/r").expect("a name"));
        let status = || store.watch().status(&name);
        assert_eq!((status(), store.size(&name)), (Status::default(), 0));

        let first = head(&source, "HEAD");
        store.watch().delivered(&name, delivery("refs/heads/main", &first), true);
        assert_eq!(status().current, Some(false), "told, not fetched");
        store.fetch(&clock, &name, &url, None).expect("fetch");
        let now = status();
        assert_eq!((now.current, now.failed_in_a_row), (Some(true), 0));
        assert_eq!(now.fetched, Some(Fetch { at_ms: 1_000_000, total: Duration::ZERO, error: None }));
        assert!(store.size(&name) > 0);

        // A push whose fetch didn't come, or failed, leaves it behind; the next fetch repairs it.
        commit(&source, "second");
        let second = head(&source, "HEAD");
        store.watch().delivered(&name, delivery("refs/heads/topic", &second), false);
        assert_eq!(status().current, Some(false));
        // Two tries of one fetch: one in a row, once it is given up on.
        for _ in 0..2 {
            store.fetch(&clock, &name, "/nowhere/at/all", None).expect_err("no remote");
            let now = status();
            assert_eq!((now.current, now.failed_in_a_row), (Some(false), 0));
            assert!(now.fetched.and_then(|f| f.error).is_some_and(|e| e.contains("fetch")));
        }
        assert_eq!((store.watch().gave_up(&name), store.watch().gave_up(&name)), (1, 2));
        assert_eq!(status().failed_in_a_row, 2);
        store.watch().try_failed(&clock, &name, Duration::ZERO, "no token");
        assert_eq!(status().fetched.and_then(|f| f.error).as_deref(), Some("no token"));
        store.fetch(&clock, &name, &url, None).expect("fetch");
        assert_eq!((status().current, status().failed_in_a_row, store.watch().failed()), (Some(true), 0, 3));

        // A delivery overtaken by the next one names a commit the mirror has.
        store.watch().delivered(&name, delivery("refs/heads/main", &first), true);
        store.fetch(&clock, &name, &url, None).expect("fetch");
        assert_eq!(status().current, Some(true), "past it");
        // GitHub answered the fetch without the commit it told of.
        store.watch().delivered(&name, delivery("refs/heads/main", &"ab".repeat(20)), true);
        store.fetch(&clock, &name, &url, None).expect("fetch");
        assert_eq!(status().current, Some(false), "without it");
    }

    #[test]
    fn a_delivery_during_a_fetch_is_not_covered_by_it() {
        let scratch = Scratch::new("git-status-during");
        let (store, clock) = (Store::new(scratch.join("git")), Fake::at_unix(1_000));
        let name = Name::parse("o/r").expect("a name");
        let begun = store.watch().begin(&name);
        store.watch().delivered(&name, delivery("refs/heads/main", &"ab".repeat(20)), true);
        store.watch().end(&store, &clock, &name, &begun, Duration::ZERO, Ok(&[]));
        assert_eq!(store.watch().status(&name).current, Some(false));
    }

    #[test]
    fn a_first_fetch_that_fails_is_behind_not_unknown() {
        let scratch = Scratch::new("git-status-failed");
        let store = Store::new(scratch.join("git"));
        let name = Name::parse("o/r").expect("a name");
        store.fetch(&Fake::at_unix(1_000), &name, "/nowhere/at/all", None).expect_err("no remote");
        assert_eq!(store.watch().status(&name).current, Some(false));
    }

    #[test]
    fn df_reads() {
        let text = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vdb 1000 700 100 88% /data\n";
        let disk = Disk::parse(text).expect("df");
        assert_eq!((disk, disk.percent()), (Disk { total: 800 * 1024, used: 700 * 1024 }, 87));
        assert_eq!(Disk { total: 0, used: 0 }.percent(), 0);
        for bad in ["", "Filesystem\n", "h\n/dev/vdb 1000 x 100 88% /data", "h\n/dev/vdb 1 18446744073709551615 1 1% /"] {
            assert_eq!(Disk::parse(bad), None, "{bad:?}");
        }
    }
}
