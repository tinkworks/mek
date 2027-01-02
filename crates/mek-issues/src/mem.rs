use crate::{Ask, Cursor, Entry, MAX_PAGE, Own, Page, Scope, Store, StoreError, Synced};
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// [`Store`] in memory, for tests and a server without a database: lost at a restart.
#[derive(Default)]
pub struct MemStore {
    repositories: Mutex<BTreeMap<Scope, Repository>>,
}

#[derive(Default)]
struct Repository {
    synced: Option<Synced>,
    /// When it stopped following GitHub; `None` while it follows.
    stopped_ms: Option<i64>,
    /// By number, each with when GitHub changed it.
    issues: BTreeMap<u64, (Entry, i64)>,
}

impl MemStore {
    pub fn new() -> Self {
        MemStore::default()
    }
}

impl Store for MemStore {
    fn synced<'a>(&'a self, scope: &'a Scope) -> BoxFut<'a, Result<Option<Synced>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.repositories).get(scope).and_then(|r| r.synced)) })
    }

    fn follows_github<'a>(&'a self, scope: &'a Scope) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move { Ok(lock(&self.repositories).get(scope).is_none_or(|r| r.stopped_ms.is_none())) })
    }

    fn set_follows_github<'a>(&'a self, scope: &'a Scope, stopped_ms: Option<i64>) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            lock(&self.repositories).entry(scope.clone()).or_default().stopped_ms = stopped_ms;
            Ok(())
        })
    }

    fn import<'a>(&'a self, scope: &'a Scope, from: Cursor, page: &'a Page) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut all = lock(&self.repositories);
            let repository = all.entry(scope.clone()).or_default();
            let synced = repository.synced.unwrap_or_default();
            if repository.stopped_ms.is_some() || synced.at != from {
                return Ok(false);
            }
            repository.synced = Some(Synced { at: page.next, complete: synced.complete || page.complete });
            for (number, (issue, updated_ms)) in page.by_number() {
                let (entry, kept_ms) = repository.issues.entry(number).or_insert_with(|| (Entry::default(), i64::MIN));
                if *kept_ms <= *updated_ms {
                    entry.issue = issue.clone();
                    *kept_ms = *updated_ms;
                }
            }
            Ok(true)
        })
    }

    fn list<'a>(&'a self, scope: &'a Scope, ask: Ask) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let all = lock(&self.repositories);
            let Some(repository) = all.get(scope) else { return Ok(Vec::new()) };
            let below = repository.issues.range(..ask.before.unwrap_or(u64::MAX)).rev().map(|(_, (entry, _))| entry);
            let wanted = |e: &&Entry| ask.open.is_none_or(|open| e.issue.state == if open { "open" } else { "closed" });
            Ok(below.filter(wanted).take(ask.limit.min(MAX_PAGE)).cloned().collect())
        })
    }

    fn one<'a>(&'a self, scope: &'a Scope, number: u64) -> BoxFut<'a, Result<Option<Entry>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.repositories).get(scope).and_then(|r| r.issues.get(&number)).map(|(e, _)| e.clone())) })
    }

    fn set_own<'a>(&'a self, scope: &'a Scope, number: u64, revision: u64, own: &'a Own) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            own.check()?;
            let mut all = lock(&self.repositories);
            let (entry, _) = all.get_mut(scope).and_then(|r| r.issues.get_mut(&number)).ok_or(StoreError::Missing)?;
            if entry.revision != revision {
                return Err(StoreError::Moved);
            }
            entry.revision = revision.checked_add(1).ok_or(StoreError::Moved)?;
            entry.own = own.clone();
            Ok(entry.revision)
        })
    }
}
