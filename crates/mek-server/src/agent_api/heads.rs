//! Where each repository's log of events ends, as far as this process knows, so that an agent that asks for news
//! again and again keeps no database awake (docs/hosting.md, "How often it asks the database").
//!
//! It may say "nothing new" only while this process is the one that writes. A deploy runs two for a while, so
//! nothing is answered from here before [`SETTLE`] has passed since the start.

use mek_core::clock::{SharedClock, lock};
use mek_settings::store::Scope;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Longer than an old mek lives beside a new one: fly.toml's `wait_timeout` and `kill_timeout` are under 3 minutes.
pub(super) const SETTLE: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
struct Head {
    /// Writes that began, and how many of them haven't ended.
    began: u64,
    writing: u64,
    end: Option<u64>,
}

pub(super) struct Heads {
    clock: SharedClock,
    from: Instant,
    /// Served repositories only, so it can't grow with what is asked.
    of: Mutex<BTreeMap<Scope, Head>>,
}

/// A read that began: what it finds counts only if no write began or was under way since.
pub(super) struct Reading(Option<u64>);

/// A write under way. The end is unknown until a read after it is dropped.
pub(super) struct Writing {
    heads: Arc<Heads>,
    scope: Scope,
}

impl Heads {
    pub(super) fn new(clock: SharedClock) -> Self {
        let from = clock.now();
        Heads { clock, from, of: Mutex::default() }
    }

    /// Whether the log of `scope` is known to end at `after`.
    pub(super) fn ends_at(&self, scope: &Scope, after: u64) -> bool {
        lock(&self.of).get(scope).is_some_and(|h| h.end == Some(after))
    }

    pub(super) fn reading(&self, scope: &Scope) -> Reading {
        if self.clock.now().saturating_duration_since(self.from) < SETTLE {
            return Reading(None);
        }
        let mut of = lock(&self.of);
        let head = of.entry(scope.clone()).or_default();
        Reading((head.writing == 0).then_some(head.began))
    }

    /// A read found the log's end.
    pub(super) fn read(&self, scope: &Scope, reading: &Reading, end: u64) {
        if let Some(head) = lock(&self.of).get_mut(scope)
            && reading.0 == Some(head.began)
        {
            head.end = Some(end);
        }
    }

    pub(super) fn writing(self: &Arc<Self>, scope: Scope) -> Writing {
        let mut of = lock(&self.of);
        let head = of.entry(scope.clone()).or_default();
        head.began = head.began.wrapping_add(1);
        head.writing = head.writing.saturating_add(1);
        head.end = None;
        Writing { heads: self.clone(), scope }
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        if let Some(head) = lock(&self.heads.of).get_mut(&self.scope) {
            head.writing = head.writing.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_core::clock::Fake;

    #[test]
    fn a_log_ends_where_a_read_without_a_write_beside_it_found() {
        let clock = Fake::default();
        let heads = Arc::new(Heads::new(Arc::new(clock.clone())));
        let scope = Scope::repository("acme", "widgets").expect("a repository");
        let read = |end| {
            let reading = heads.reading(&scope);
            heads.read(&scope, &reading, end);
            heads.ends_at(&scope, end)
        };
        assert!(!read(1), "another mek may still write");
        clock.advance(SETTLE);
        assert!(read(1));
        assert!(!heads.ends_at(&scope, 0), "one that is behind asks the store");

        // A read that began before a write, or during one, says nothing of the end after it.
        let before = heads.reading(&scope);
        let writing = heads.writing(scope.clone());
        assert!(!heads.ends_at(&scope, 1));
        heads.read(&scope, &before, 1);
        assert!(!heads.ends_at(&scope, 1));
        let during = heads.reading(&scope);
        drop(writing);
        heads.read(&scope, &during, 1);
        assert!(!heads.ends_at(&scope, 1));
        assert!(read(2));
    }
}
