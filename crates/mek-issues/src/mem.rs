use crate::{
    Ask, Cursor, Entry, MAX_PAGE, Own, Page, Scope, Store, StoreError, Synced, Written, acceptance, accepted_before, accepting, changed,
    logged, person, replaced, replaced_by, target,
};
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use mek_settings::action::{self, Action, Principal};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// [`Store`] in memory, for tests and a server without a database: lost at a restart.
pub struct MemStore {
    repositories: Mutex<BTreeMap<Scope, Repository>>,
    actions: Arc<action::MemStore>,
}

#[derive(Default)]
struct Repository {
    synced: Option<Synced>,
    /// When it stopped following GitHub; `None` while it follows.
    stopped_ms: Option<i64>,
    /// By number, each with when GitHub changed it.
    issues: BTreeMap<u64, (Entry, i64)>,
    /// mek's own fields as they were, by number and revision.
    replaced: BTreeMap<(u64, u64), Own>,
}

impl MemStore {
    /// Changes of mek's fields are logged in `actions`.
    pub fn new(actions: Arc<action::MemStore>) -> Self {
        MemStore { repositories: Mutex::default(), actions }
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

    fn set_own<'a>(
        &'a self,
        scope: &'a Scope,
        number: u64,
        revision: u64,
        own: &'a Own,
        who: &'a Principal,
    ) -> BoxFut<'a, Result<Written, StoreError>> {
        Box::pin(async move {
            let own = own.kept(scope, number)?;
            let mut all = lock(&self.repositories);
            let repository = all.get_mut(scope).ok_or(StoreError::Missing)?;
            let (entry, _) = repository.issues.get_mut(&number).ok_or(StoreError::Missing)?;
            if entry.revision != revision {
                return Err(StoreError::Moved);
            }
            let next = revision.checked_add(1).ok_or(StoreError::Moved)?;
            let logged = self.actions.append_issue_now(&changed(who, scope, number, revision)?).map_err(logged)?;
            repository.replaced.insert((number, revision), std::mem::replace(&mut entry.own, own));
            entry.revision = next;
            Ok(Written { revision: next, entry: logged.id })
        })
    }

    fn undo_own<'a>(&'a self, scope: &'a Scope, number: u64, id: u64, who: &'a Principal) -> BoxFut<'a, Result<Written, StoreError>> {
        Box::pin(async move {
            let mut all = lock(&self.repositories);
            let repository = all.get_mut(scope).ok_or(StoreError::Missing)?;
            let (entry, _) = repository.issues.get_mut(&number).ok_or(StoreError::Missing)?;
            let done = self.actions.get_now(id).ok_or(StoreError::NoChange)?;
            let was = replaced_by(&done, &target(scope, number)).ok_or(StoreError::NoChange)?;
            let revision = entry.revision;
            if was.checked_add(1) != Some(revision) {
                return Err(StoreError::Moved);
            }
            let own = repository.replaced.get(&(number, was)).cloned().ok_or(StoreError::NoChange)?;
            let next = revision.checked_add(1).ok_or(StoreError::Moved)?;
            let undo = Action::undo(who.clone(), &done, &replaced(revision)).map_err(|e| StoreError::Store(e.to_string()))?;
            let logged = self.actions.append_issue_now(&undo).map_err(logged)?;
            repository.replaced.insert((number, revision), std::mem::replace(&mut entry.own, own));
            entry.revision = next;
            Ok(Written { revision: next, entry: logged.id })
        })
    }

    fn accept<'a>(&'a self, scope: &'a Scope, number: u64, text: &'a str, who: &'a Principal) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            let mut all = lock(&self.repositories);
            let repository = all.get_mut(scope).ok_or(StoreError::Missing)?;
            let (entry, _) = repository.issues.get_mut(&number).ok_or(StoreError::Missing)?;
            entry.may_accept(text, who)?;
            let action = accepting(who, scope, number, entry.accepted.as_deref(), text)?;
            let logged = self.actions.append_issue_now(&action).map_err(logged)?;
            entry.accepted = Some(text.to_owned());
            entry.accepted_entry = Some(logged.id);
            Ok(logged.id)
        })
    }

    fn undo_accept<'a>(&'a self, scope: &'a Scope, number: u64, id: u64, who: &'a Principal) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            person(who)?;
            let mut all = lock(&self.repositories);
            let repository = all.get_mut(scope).ok_or(StoreError::Missing)?;
            let (entry, _) = repository.issues.get_mut(&number).ok_or(StoreError::Missing)?;
            let done = self.actions.get_now(id).ok_or(StoreError::NoChange)?;
            let was = accepted_before(&done, &target(scope, number))?;
            if entry.accepted_entry != Some(id) {
                return Err(StoreError::Moved);
            }
            let redo = acceptance(entry.accepted.as_deref(), was.as_deref());
            let undo = Action::undo(who.clone(), &done, &redo).map_err(|e| StoreError::Store(e.to_string()))?;
            let logged = self.actions.append_issue_now(&undo).map_err(logged)?;
            entry.accepted = was;
            entry.accepted_entry = Some(logged.id);
            Ok(logged.id)
        })
    }
}
