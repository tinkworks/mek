use crate::store::may_release;
use crate::{
    Ask, By, Caps, Claim, Event, MAX_CLAIMS, MAX_PAGE, MAX_PAGE_BYTES, NewClaim, NewEvent, Page, Store, StoreError, Subject, kept_as,
};
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use mek_settings::store::Scope;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

/// [`Store`] in memory, for tests and a server without a database: lost at a restart.
pub struct MemStore {
    caps: Caps,
    repositories: Mutex<BTreeMap<Scope, Repository>>,
}

#[derive(Default)]
struct Repository {
    /// Each with the bytes of the log up to and with it, as Postgres keeps them.
    events: VecDeque<(Event, u64, u64)>,
    claims: BTreeMap<String, Claim>,
}

impl Repository {
    fn end(&self) -> u64 {
        self.events.back().map_or(0, |(e, _, _)| e.id)
    }

    fn record(&mut self, event: &NewEvent, caps: Caps) -> Result<Event, StoreError> {
        let id = self.end().checked_add(1).ok_or_else(|| StoreError::Store("ids ran out".into()))?;
        let bytes = event.bytes();
        let total = self.events.back().map_or(0, |(_, _, total)| *total).saturating_add(bytes);
        let event = event.kept(id);
        self.events.push_back((event.clone(), bytes, total));
        let (gone, over) = (id.saturating_sub(caps.events), total.saturating_sub(caps.bytes));
        // What is left of the log once an event goes is the total less the total up to it.
        while self.events.len() > 1 && self.events.front().is_some_and(|(e, bytes, t)| e.id <= gone || t.saturating_sub(*bytes) < over) {
            self.events.pop_front();
        }
        Ok(event)
    }

    /// Claim `id` on `subject`, if it is held at `now_ms`.
    fn held(&mut self, subject: &Subject, id: u64, now_ms: u64) -> Result<&mut Claim, StoreError> {
        let names = kept_as(subject.as_str());
        let mine = self.claims.values_mut().find(|c| c.id == id && names.contains(&c.subject));
        mine.filter(|c| !c.lapsed(now_ms)).ok_or(StoreError::Over)
    }
}

impl MemStore {
    pub fn new() -> Self {
        MemStore::with_caps(Caps::SERVER)
    }

    pub fn with_caps(caps: Caps) -> Self {
        MemStore { caps, repositories: Mutex::default() }
    }
}

impl Default for MemStore {
    fn default() -> Self {
        MemStore::new()
    }
}

impl Store for MemStore {
    fn take<'a>(&'a self, claim: &'a NewClaim) -> BoxFut<'a, Result<Claim, StoreError>> {
        Box::pin(async move {
            let mut all = lock(&self.repositories);
            let repository = all.entry(claim.scope.clone()).or_default();
            repository.claims.retain(|_, c| !c.lapsed(claim.at_ms));
            if let Some(held) = kept_as(claim.subject.as_str()).iter().find_map(|name| repository.claims.get(name)) {
                return Err(StoreError::Held(Box::new(held.clone())));
            }
            if repository.claims.len() >= MAX_CLAIMS {
                return Err(StoreError::Full);
            }
            let held = claim.held(repository.record(&claim.event(), self.caps)?.id);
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
            repository.record(&claim.released(scope, by, now_ms), self.caps)?;
            repository.claims.remove(&claim.subject);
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
        Box::pin(async move { lock(&self.repositories).entry(event.scope.clone()).or_default().record(event, self.caps) })
    }

    fn events<'a>(&'a self, scope: &'a Scope, ask: &'a Ask) -> BoxFut<'a, Result<Page, StoreError>> {
        Box::pin(async move {
            let all = lock(&self.repositories);
            let Some(repository) = all.get(scope) else { return Ok(Page::of(Vec::new(), false, ask.after, 0, 0)) };
            let about = ask.about.as_deref().map(kept_as);
            let wanted = |e: &Event| {
                e.id > ask.after
                    && ask.kind.is_none_or(|k| k.as_str() == e.kind)
                    && about.as_ref().is_none_or(|names| names.contains(&e.about))
            };
            let (mut events, mut size, mut more) = (Vec::new(), 0u64, false);
            for (event, bytes, _) in repository.events.iter().filter(|(e, _, _)| wanted(e)) {
                size = size.saturating_add(*bytes);
                if events.len() >= ask.limit.min(MAX_PAGE) || (size > MAX_PAGE_BYTES && !events.is_empty()) {
                    more = true;
                    break;
                }
                events.push(event.clone());
            }
            let oldest = repository.events.front().map_or(0, |(e, _, _)| e.id);
            Ok(Page::of(events, more, ask.after, oldest, repository.end()))
        })
    }
}
