use crate::store::may_release;
use crate::{Ask, By, Claim, Event, MAX_CLAIMS, MAX_PAGE, NewClaim, NewEvent, Page, Store, StoreError, Subject};
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use mek_settings::store::Scope;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// [`Store`] in memory, for tests and a server without a database: lost at a restart.
#[derive(Default)]
pub struct MemStore {
    repositories: Mutex<BTreeMap<Scope, Repository>>,
}

#[derive(Default)]
struct Repository {
    events: Vec<Event>,
    claims: BTreeMap<String, Claim>,
}

impl Repository {
    fn end(&self) -> u64 {
        self.events.last().map_or(0, |e| e.id)
    }

    fn record(&mut self, event: &NewEvent) -> Result<Event, StoreError> {
        let id = self.end().checked_add(1).ok_or_else(|| StoreError::Store("ids ran out".into()))?;
        let event = event.kept(id);
        self.events.push(event.clone());
        Ok(event)
    }

    /// Claim `id` on `subject`, if it is held at `now_ms`.
    fn held(&mut self, subject: &Subject, id: u64, now_ms: u64) -> Result<&mut Claim, StoreError> {
        self.claims.get_mut(subject.as_str()).filter(|c| c.id == id && !c.lapsed(now_ms)).ok_or(StoreError::Over)
    }
}

impl MemStore {
    pub fn new() -> Self {
        MemStore::default()
    }
}

impl Store for MemStore {
    fn take<'a>(&'a self, claim: &'a NewClaim) -> BoxFut<'a, Result<Claim, StoreError>> {
        Box::pin(async move {
            let mut all = lock(&self.repositories);
            let repository = all.entry(claim.scope.clone()).or_default();
            repository.claims.retain(|_, c| !c.lapsed(claim.at_ms));
            if let Some(held) = repository.claims.get(claim.subject.as_str()) {
                return Err(StoreError::Held(Box::new(held.clone())));
            }
            if repository.claims.len() >= MAX_CLAIMS {
                return Err(StoreError::Full);
            }
            let held = claim.held(repository.record(&claim.event())?.id);
            repository.claims.insert(held.subject.clone(), held.clone());
            Ok(held)
        })
    }

    fn renew<'a>(
        &'a self,
        scope: &'a Scope,
        subject: &'a Subject,
        id: u64,
        by: &'a By,
        now_ms: u64,
        until_ms: u64,
    ) -> BoxFut<'a, Result<Claim, StoreError>> {
        Box::pin(async move {
            let mut all = lock(&self.repositories);
            let claim = all.get_mut(scope).ok_or(StoreError::Over)?.held(subject, id, now_ms)?;
            if !claim.by.same(by) {
                return Err(StoreError::NotYours);
            }
            claim.until_ms = until_ms;
            Ok(claim.clone())
        })
    }

    fn release<'a>(
        &'a self,
        scope: &'a Scope,
        subject: &'a Subject,
        id: u64,
        by: &'a By,
        any: bool,
        now_ms: u64,
    ) -> BoxFut<'a, Result<Claim, StoreError>> {
        Box::pin(async move {
            let mut all = lock(&self.repositories);
            let repository = all.get_mut(scope).ok_or(StoreError::Over)?;
            let claim = repository.held(subject, id, now_ms)?.clone();
            if !may_release(&claim, by, any) {
                return Err(StoreError::NotYours);
            }
            repository.record(&claim.released(scope, by, now_ms))?;
            repository.claims.remove(subject.as_str());
            Ok(claim)
        })
    }

    fn claims<'a>(&'a self, scope: &'a Scope, now_ms: u64) -> BoxFut<'a, Result<Vec<Claim>, StoreError>> {
        Box::pin(async move {
            let all = lock(&self.repositories);
            let mut held: Vec<Claim> =
                all.get(scope).into_iter().flat_map(|r| r.claims.values()).filter(|c| !c.lapsed(now_ms)).cloned().collect();
            held.sort_by_key(|c| c.id);
            Ok(held)
        })
    }

    fn record<'a>(&'a self, event: &'a NewEvent) -> BoxFut<'a, Result<Event, StoreError>> {
        Box::pin(async move { lock(&self.repositories).entry(event.scope.clone()).or_default().record(event) })
    }

    fn events<'a>(&'a self, scope: &'a Scope, ask: &'a Ask) -> BoxFut<'a, Result<Page, StoreError>> {
        Box::pin(async move {
            let all = lock(&self.repositories);
            let Some(repository) = all.get(scope) else { return Ok(Page::of(Vec::new(), ask.limit, 0)) };
            let limit = ask.limit.min(MAX_PAGE);
            let wanted = |e: &&Event| {
                e.id > ask.after
                    && ask.kind.is_none_or(|k| k.as_str() == e.kind)
                    && ask.about.as_deref().is_none_or(|about| about == e.about)
            };
            let events = repository.events.iter().filter(wanted).take(limit).cloned().collect();
            Ok(Page::of(events, limit, repository.end()))
        })
    }
}
