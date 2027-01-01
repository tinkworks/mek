//! Settings stored on mek's server: values for a tenant (a GitHub owner) and for one of its
//! repositories, and an audit log of every write (docs/settings.md).
//!
//! A [`Write`] is checked when it is made: a known key, one of its choices, a layer in its scope, and a
//! named [`Actor`]. A store applies it and appends its [`Entry`] together, so a value never changes
//! without a line in the log saying who changed it. A write that changes nothing writes nothing.
//! [`MemStore`] is for tests and a server without a database; [`PgStore`] (feature `postgres`) is the
//! same contract on Postgres, checked by [`conformance`].
#![deny(clippy::arithmetic_side_effects)]

use crate::{Error, Key, Layer, Source, Stored, Value};
use mek_core::cache::BoxFut;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;

#[cfg(feature = "postgres")]
mod pg;
#[cfg(feature = "postgres")]
pub use pg::PgStore;

/// The most log entries one read returns.
pub const MAX_LOG: usize = 100;

/// The longest [`Actor`], in bytes.
pub const MAX_ACTOR_BYTES: usize = 256;

/// GitHub's longest owner name.
const MAX_OWNER: usize = 39;
/// GitHub's longest repository name.
const MAX_REPOSITORY: usize = 100;

/// Why a name or an actor was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    #[error("`{0}` isn't a GitHub owner: 1 to 39 letters, digits and hyphens")]
    Owner(String),
    #[error("`{0}` isn't a GitHub repository name: 1 to 100 letters, digits, `.`, `-` and `_`")]
    Repository(String),
    #[error("an actor is 1 to {MAX_ACTOR_BYTES} bytes of printable text")]
    Actor,
}

/// What a value is stored for: a tenant, or one of its repositories. Names are GitHub's, which ignores
/// their case, so they are kept lowercased.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Scope {
    tenant: String,
    repository: Option<String>,
}

impl Scope {
    pub fn tenant(owner: &str) -> Result<Scope, NameError> {
        Ok(Scope { tenant: owner_name(owner)?, repository: None })
    }

    pub fn repository(owner: &str, name: &str) -> Result<Scope, NameError> {
        let ok = !name.is_empty()
            && name.len() <= MAX_REPOSITORY
            && name != "."
            && name != ".."
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
        if !ok {
            return Err(NameError::Repository(name.to_owned()));
        }
        Ok(Scope { tenant: owner_name(owner)?, repository: Some(name.to_ascii_lowercase()) })
    }

    /// `OWNER/NAME` for a repository, `OWNER` for a tenant.
    pub fn parse(text: &str) -> Result<Scope, NameError> {
        match text.split_once('/') {
            Some((owner, name)) => Scope::repository(owner, name),
            None => Scope::tenant(text),
        }
    }

    pub fn tenant_name(&self) -> &str {
        &self.tenant
    }

    /// The repository's name, without its owner; `None` for a tenant.
    pub fn repository_name(&self) -> Option<&str> {
        self.repository.as_deref()
    }

    /// The layer a value stored here is read as.
    pub fn source(&self) -> Source {
        if self.repository.is_some() { Source::Repository } else { Source::Tenant }
    }

    /// The tenant this scope belongs to: itself for a tenant.
    #[must_use]
    pub fn owner(&self) -> Scope {
        Scope { tenant: self.tenant.clone(), repository: None }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.repository {
            Some(name) => write!(f, "{}/{name}", self.tenant),
            None => f.write_str(&self.tenant),
        }
    }
}

fn owner_name(owner: &str) -> Result<String, NameError> {
    let ok = !owner.is_empty()
        && owner.len() <= MAX_OWNER
        && !owner.starts_with('-')
        && owner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if ok { Ok(owner.to_ascii_lowercase()) } else { Err(NameError::Owner(owner.to_owned())) }
}

/// Who made a write, as the audit log names them: `user:NAME`, or `agent:NAME for user:NAME` for an
/// agent acting under a person's grant. The server builds it from the credential it checked, never
/// from what the request says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Actor(String);

impl Actor {
    pub fn new(name: &str) -> Result<Actor, NameError> {
        let ok = !name.is_empty() && name.len() <= MAX_ACTOR_BYTES && !name.chars().any(char::is_control);
        if ok { Ok(Actor(name.to_owned())) } else { Err(NameError::Actor) }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One change to a stored value, checked: a known key, one of its choices or none (unset), at a layer
/// in the key's scope, by a named actor, at a time from the caller's clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Write {
    scope: Scope,
    key: Key,
    value: Option<Value>,
    actor: Actor,
    at_ms: u64,
}

impl Write {
    /// Sets `key` to `raw` at `scope`: an error if `raw` isn't one of its choices or the scope's layer
    /// may not set it.
    pub fn set(scope: Scope, key: Key, raw: &str, actor: Actor, at_ms: u64) -> Result<Write, Error> {
        let layer = scope.source();
        if !key.allows(layer) {
            return Err(key.not_allowed(layer));
        }
        let value = key.parse(layer, raw)?;
        Ok(Write { scope, key, value: Some(value), actor, at_ms })
    }

    /// Removes `key`'s value at `scope`, so the layer below decides. Allowed whatever the key's scope,
    /// so a value left by another version of mek can be cleared.
    pub fn unset(scope: Scope, key: Key, actor: Actor, at_ms: u64) -> Write {
        Write { scope, key, value: None, actor, at_ms }
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    pub fn key(&self) -> Key {
        self.key
    }

    pub fn value(&self) -> Option<&Value> {
        self.value.as_ref()
    }

    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    pub fn at_ms(&self) -> u64 {
        self.at_ms
    }

    fn entry(&self, id: u64, old: Option<String>) -> Entry {
        Entry {
            id,
            at_ms: self.at_ms,
            actor: self.actor.0.clone(),
            scope: self.scope.clone(),
            key: self.key.name().to_owned(),
            old,
            new: self.value.as_ref().map(|v| v.as_str().to_owned()),
        }
    }
}

/// One line of the audit log. `key`, `old` and `new` are text: the log keeps what another version of
/// mek wrote too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Increasing in the order the writes happened.
    pub id: u64,
    pub at_ms: u64,
    pub actor: String,
    pub scope: Scope,
    pub key: String,
    /// The value before; `None`: it was unset.
    pub old: Option<String>,
    /// The value after; `None`: it is unset now.
    pub new: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("settings store: {0}")]
    Store(String),
    /// Another tenant holds, or once held, that value, and the key's values are unique ([`Key::unique_across_tenants`]).
    #[error("another tenant holds that value")]
    Taken,
    /// The key's values are unique and this one isn't claimed for the tenant ([`Store::claim`]).
    #[error("that value isn't claimed for the tenant")]
    NotClaimed,
}

/// A value of a key whose values are unique across tenants ([`Key::unique_across_tenants`]), for one tenant. Only
/// [`Claim::grotz`] makes one: no other key has such values.
#[derive(Clone, PartialEq, Eq)]
pub struct Claim {
    tenant: Scope,
    key: Key,
    value: Value,
}

// Without the value: an app's name may be a secret (docs/hosting.md, `GROTZ_APP`).
impl fmt::Debug for Claim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Claim").field("tenant", &self.tenant).field("key", &self.key).finish_non_exhaustive()
    }
}

impl Claim {
    /// The grotz app `app` for `scope`'s tenant: an error if it isn't a name mek may use.
    pub fn grotz(scope: &Scope, app: &str) -> Result<Claim, Error> {
        let value = Key::Grotz.parse(Source::Tenant, app)?;
        Ok(Claim { tenant: scope.owner(), key: Key::Grotz, value })
    }

    pub fn tenant(&self) -> &Scope {
        &self.tenant
    }

    pub fn value(&self) -> &str {
        self.value.as_str()
    }
}

/// Who has a [`Claim`]'s value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    Nobody,
    /// Another tenant, whether it claimed the value or only wrote it once.
    Another,
    /// The claim's own tenant. `claimed_at_ms`: when it was claimed; `None`: the tenant only wrote it, before claims.
    Tenant {
        claimed_at_ms: Option<u64>,
    },
}

/// Where stored values and their audit log live.
pub trait Store: Send + Sync {
    /// The values stored for `scope`'s tenant and, for a repository, for the repository.
    fn stored<'a>(&'a self, scope: &'a Scope) -> BoxFut<'a, Result<Stored, StoreError>>;

    /// Applies `write` and appends its entry as one: both or neither. A write that changes nothing
    /// (the same value, or unsetting what isn't set) writes nothing and answers `None`. A new value of a key
    /// whose values are unique across tenants has to be claimed for the tenant first ([`Store::claim`]).
    fn write<'a>(&'a self, write: &'a Write) -> BoxFut<'a, Result<Option<Entry>, StoreError>>;

    /// The newest `limit` entries (at most [`MAX_LOG`]), newest first: for a tenant, its own and its
    /// repositories'; for a repository, its own.
    fn log<'a>(&'a self, scope: &'a Scope, limit: usize) -> BoxFut<'a, Result<Vec<Entry>, StoreError>>;

    /// Who has `claim`'s value.
    fn holder<'a>(&'a self, claim: &'a Claim) -> BoxFut<'a, Result<Holder, StoreError>>;

    /// Makes the value the tenant's, which a caller does only on proof: mek made the app, or its operator says so.
    /// Never for a request of the tenant's alone. Answers when it was claimed: `at_ms`, or earlier if it was the
    /// tenant's already. [`StoreError::Taken`] if another tenant has it. It stores no setting.
    fn claim<'a>(&'a self, claim: &'a Claim, at_ms: u64) -> BoxFut<'a, Result<u64, StoreError>>;

    /// Ends the claim made at `claimed_at_ms`, so any tenant's may be next, and unsets the tenant's setting if it
    /// still has the value (the answer is that change's entry): all of it or nothing. Only once nothing of what the
    /// value names is left. [`StoreError::NotClaimed`] if there is no such claim, as when it was made again since.
    fn release<'a>(
        &'a self,
        claim: &'a Claim,
        claimed_at_ms: u64,
        actor: &'a Actor,
        at_ms: u64,
    ) -> BoxFut<'a, Result<Option<Entry>, StoreError>>;
}

/// [`Store`] in memory, for tests and a server without a database: lost at a restart.
#[derive(Default)]
pub struct MemStore {
    state: Mutex<MemState>,
}

#[derive(Default)]
struct MemState {
    /// `(tenant, repository or "", key)` → value, as the table is keyed.
    values: BTreeMap<(String, String, String), String>,
    /// `(key, value)` → the tenant that has it and when it was claimed, for a key whose values are unique.
    /// Unsetting keeps it.
    owners: BTreeMap<(String, String), (String, Option<u64>)>,
    log: Vec<Entry>,
}

impl MemState {
    fn holder(&self, tenant: &str, key: &str, value: &str) -> Holder {
        if let Some((owner, claimed_at_ms)) = self.owners.get(&(key.to_owned(), value.to_owned())) {
            return if owner == tenant { Holder::Tenant { claimed_at_ms: *claimed_at_ms } } else { Holder::Another };
        }
        // Stored with no owner, as by hand in the database: still not free for another tenant.
        let mut having = self.values.iter().filter(|((_, _, k), v)| k == key && *v == value).map(|((t, _, _), _)| t).peekable();
        if having.peek().is_none() {
            Holder::Nobody
        } else if having.all(|t| t == tenant) {
            Holder::Tenant { claimed_at_ms: None }
        } else {
            Holder::Another
        }
    }

    fn append(&mut self, write: &Write, old: Option<String>) -> Result<Entry, StoreError> {
        let id = u64::try_from(self.log.len()).ok().and_then(|n| n.checked_add(1)).ok_or_else(|| StoreError::Store("log full".into()))?;
        let entry = write.entry(id, old);
        self.log.push(entry.clone());
        Ok(entry)
    }
}

impl MemStore {
    pub fn new() -> Self {
        MemStore::default()
    }

    /// Stores a row as another version of mek might have, unchecked: for tests of what a read skips.
    #[cfg(any(test, feature = "conformance"))]
    pub fn insert_raw(&self, scope: &Scope, key: &str, value: &str) {
        let mut state = self.state.lock().expect("settings lock");
        state.values.insert(row_key(scope, key), value.to_owned());
    }
}

fn row_key(scope: &Scope, key: &str) -> (String, String, String) {
    (scope.tenant.clone(), scope.repository.clone().unwrap_or_default(), key.to_owned())
}

fn stored_from(tenant: Vec<(String, String)>, repository: Vec<(String, String)>) -> Stored {
    Stored { tenant: Layer::from_stored(Source::Tenant, tenant), repository: Layer::from_stored(Source::Repository, repository) }
}

impl Store for MemStore {
    fn stored<'a>(&'a self, scope: &'a Scope) -> BoxFut<'a, Result<Stored, StoreError>> {
        Box::pin(async move {
            let state = self.state.lock().expect("settings lock");
            let rows = |repository: &str| -> Vec<(String, String)> {
                state
                    .values
                    .iter()
                    .filter(|((t, r, _), _)| *t == scope.tenant && r == repository)
                    .map(|((_, _, k), v)| (k.clone(), v.clone()))
                    .collect()
            };
            let repository = scope.repository.as_deref().map_or_else(Vec::new, rows);
            Ok(stored_from(rows(""), repository))
        })
    }

    fn write<'a>(&'a self, write: &'a Write) -> BoxFut<'a, Result<Option<Entry>, StoreError>> {
        Box::pin(async move {
            let mut state = self.state.lock().expect("settings lock");
            let at = row_key(&write.scope, write.key.name());
            let old = state.values.get(&at).cloned();
            if old.as_deref() == write.value.as_ref().map(Value::as_str) {
                return Ok(None);
            }
            let (tenant, key) = (&write.scope.tenant, write.key.name());
            if write.key.unique_across_tenants() {
                if let Some(new) = &write.value {
                    match state.holder(tenant, key, new.as_str()) {
                        Holder::Another => return Err(StoreError::Taken),
                        Holder::Tenant { claimed_at_ms: Some(_) } => {}
                        Holder::Nobody | Holder::Tenant { claimed_at_ms: None } => return Err(StoreError::NotClaimed),
                    }
                }
                // A value once held stays its tenant's, also one that had no owner.
                if let Some(old) = &old {
                    state.owners.entry((key.to_owned(), old.clone())).or_insert_with(|| (tenant.clone(), None));
                }
            }
            match &write.value {
                Some(v) => state.values.insert(at, v.as_str().to_owned()),
                None => state.values.remove(&at),
            };
            let entry = state.append(write, old)?;
            Ok(Some(entry))
        })
    }

    fn log<'a>(&'a self, scope: &'a Scope, limit: usize) -> BoxFut<'a, Result<Vec<Entry>, StoreError>> {
        Box::pin(async move {
            let state = self.state.lock().expect("settings lock");
            let covers =
                |e: &&Entry| e.scope.tenant == scope.tenant && (scope.repository.is_none() || e.scope.repository == scope.repository);
            Ok(state.log.iter().rev().filter(covers).take(limit.min(MAX_LOG)).cloned().collect())
        })
    }

    fn holder<'a>(&'a self, claim: &'a Claim) -> BoxFut<'a, Result<Holder, StoreError>> {
        Box::pin(async move {
            let state = self.state.lock().expect("settings lock");
            Ok(state.holder(&claim.tenant.tenant, claim.key.name(), claim.value()))
        })
    }

    fn claim<'a>(&'a self, claim: &'a Claim, at_ms: u64) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            let mut state = self.state.lock().expect("settings lock");
            let (tenant, key) = (&claim.tenant.tenant, claim.key.name());
            match state.holder(tenant, key, claim.value()) {
                Holder::Another => Err(StoreError::Taken),
                Holder::Tenant { claimed_at_ms: Some(at) } => Ok(at),
                Holder::Nobody | Holder::Tenant { claimed_at_ms: None } => {
                    state.owners.insert((key.to_owned(), claim.value().to_owned()), (tenant.clone(), Some(at_ms)));
                    Ok(at_ms)
                }
            }
        })
    }

    fn release<'a>(
        &'a self,
        claim: &'a Claim,
        claimed_at_ms: u64,
        actor: &'a Actor,
        at_ms: u64,
    ) -> BoxFut<'a, Result<Option<Entry>, StoreError>> {
        Box::pin(async move {
            let mut state = self.state.lock().expect("settings lock");
            let (tenant, key) = (&claim.tenant.tenant, claim.key.name());
            if state.holder(tenant, key, claim.value()) != (Holder::Tenant { claimed_at_ms: Some(claimed_at_ms) }) {
                return Err(StoreError::NotClaimed);
            }
            state.owners.remove(&(key.to_owned(), claim.value().to_owned()));
            let at = row_key(&claim.tenant, key);
            if state.values.get(&at).map(String::as_str) != Some(claim.value()) {
                return Ok(None);
            }
            let old = state.values.remove(&at);
            state.append(&Write::unset(claim.tenant.clone(), claim.key, actor.clone(), at_ms), old).map(Some)
        })
    }
}

/// The [`Store`] contract, for the e2e suite to run on memory and on Postgres. It expects an empty store.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{Actor, Claim, Entry, Holder, MAX_LOG, Scope, Store, StoreError, Write};
    use crate::{Key, Source};

    fn actor(name: &str) -> Actor {
        Actor::new(name).expect("an actor")
    }

    fn values(layer: &crate::Layer) -> Vec<(&'static str, &'static str)> {
        layer.values().map(|(k, v)| (k.name(), &*Box::leak(v.as_str().to_owned().into_boxed_str()))).collect()
    }

    /// Writes land at their scope, are read back as their layer, and each one that changes something
    /// is in the log with who made it; one that changes nothing isn't.
    pub async fn run(store: &dyn Store) {
        let acme = Scope::tenant("Acme").expect("tenant");
        let widgets = Scope::repository("acme", "Widgets").expect("repository");
        let gadgets = Scope::repository("acme", "gadgets").expect("repository");
        let other = Scope::repository("other", "widgets").expect("repository");

        let empty = store.stored(&widgets).await.expect("stored");
        assert_eq!((values(&empty.tenant), values(&empty.repository)), (vec![], vec![]));
        assert_eq!(store.log(&acme, MAX_LOG).await.expect("log"), Vec::<Entry>::new());

        let alice = actor("user:alice");
        let set = |scope: &Scope, raw: &str, at: u64| Write::set(scope.clone(), Key::Trust, raw, alice.clone(), at).expect("a write");
        let first = store.write(&set(&acme, "local", 10)).await.expect("write").expect("a change");
        assert_eq!((first.at_ms, first.actor.as_str(), first.key.as_str()), (10, "user:alice", "trust"));
        assert_eq!((first.old, first.new.as_deref()), (None, Some("local")));
        assert_eq!(first.scope, acme);
        // The same value again changes nothing, and logs nothing.
        assert_eq!(store.write(&set(&acme, "local", 11)).await.expect("write"), None);

        let bot = actor("agent:waaagh for user:alice");
        let second = store
            .write(&Write::set(widgets.clone(), Key::Trust, "remote", bot, 12).expect("a write"))
            .await
            .expect("write")
            .expect("a change");
        assert!(second.id > first.id, "ids increase: {} then {}", first.id, second.id);
        assert_eq!(second.actor, "agent:waaagh for user:alice");
        assert_eq!(second.scope, widgets);

        // Each scope reads its own layers; a tenant's value reaches every repository of its own only.
        let read = store.stored(&widgets).await.expect("stored");
        assert_eq!((read.tenant.source(), read.repository.source()), (Source::Tenant, Source::Repository));
        assert_eq!((values(&read.tenant), values(&read.repository)), (vec![("trust", "local")], vec![("trust", "remote")]));
        let read = store.stored(&gadgets).await.expect("stored");
        assert_eq!((values(&read.tenant), values(&read.repository)), (vec![("trust", "local")], vec![]));
        let read = store.stored(&acme).await.expect("stored");
        assert_eq!((values(&read.tenant), values(&read.repository)), (vec![("trust", "local")], vec![]));
        let read = store.stored(&other).await.expect("stored");
        assert_eq!((values(&read.tenant), values(&read.repository)), (vec![], vec![]));

        // Unset: the old value is in the log; unsetting again changes nothing.
        let third = store.write(&Write::unset(widgets.clone(), Key::Trust, alice.clone(), 13)).await.expect("write").expect("a change");
        assert_eq!((third.old.as_deref(), third.new.as_deref()), (Some("remote"), None));
        assert_eq!(store.write(&Write::unset(widgets.clone(), Key::Trust, alice.clone(), 14)).await.expect("write"), None);
        assert_eq!(values(&store.stored(&widgets).await.expect("stored").repository), vec![]);

        // The log: newest first, a tenant's covers its repositories, a repository's only itself.
        let ids = |log: Vec<Entry>| log.iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(ids(store.log(&acme, MAX_LOG).await.expect("log")), vec![third.id, second.id, first.id]);
        assert_eq!(ids(store.log(&widgets, MAX_LOG).await.expect("log")), vec![third.id, second.id]);
        assert_eq!(ids(store.log(&acme, 1).await.expect("log")), vec![third.id]);
        assert_eq!(store.log(&gadgets, MAX_LOG).await.expect("log"), Vec::<Entry>::new());
        assert_eq!(store.log(&other.owner(), MAX_LOG).await.expect("log"), Vec::<Entry>::new());
        assert_eq!(store.log(&acme, MAX_LOG).await.expect("log")[0], third);

        unique_values(store).await;

        // The limit is capped.
        for at in 0..=u64::try_from(MAX_LOG).expect("small") {
            let raw = if at % 2 == 0 { "remote" } else { "local" };
            store.write(&set(&gadgets, raw, at)).await.expect("write");
        }
        assert_eq!(store.log(&gadgets, usize::MAX).await.expect("log").len(), MAX_LOG);
    }

    /// A value of a key whose values are unique is a tenant's once claimed for it, until the claim is released.
    async fn unique_values(store: &dyn Store) {
        let alice = actor("user:alice");
        let acme = Scope::tenant("acme").expect("tenant");
        let widgets = Scope::repository("acme", "widgets").expect("repository");
        let other = Scope::repository("other", "widgets").expect("repository");

        // A tenant's grotz is free text, `grotz-*`, and one tenant's alone: the name is all its key comes from.
        let grotz = |scope: &Scope, raw: &str| Write::set(scope.clone(), Key::Grotz, raw, alice.clone(), 20);
        assert!(grotz(&acme, "other-app").is_err());
        assert!(grotz(&widgets, "grotz-acme").is_err(), "a repository can't set it");
        // Asking for a name doesn't make it the tenant's, and keeps nothing: only a claim does.
        let claim = |scope: &Scope, app: &str| Claim::grotz(scope, app).expect("a claim");
        assert!(Claim::grotz(&acme, "other-app").is_err());
        assert_eq!(store.write(&grotz(&acme, "grotz-acme").expect("a write")).await, Err(StoreError::NotClaimed));
        assert_eq!(store.holder(&claim(&acme, "grotz-acme")).await, Ok(Holder::Nobody));
        assert_eq!(store.claim(&claim(&acme, "grotz-acme"), 15).await, Ok(15));
        assert_eq!(store.claim(&claim(&acme, "grotz-acme"), 16).await, Ok(15), "its own already");
        assert_eq!(store.claim(&claim(&acme, "grotz-acme-2"), 17).await, Ok(17));
        assert_eq!(store.stored(&acme).await.expect("stored").tenant.get(Key::Grotz), None, "a claim stores no setting");
        let mine = store.write(&grotz(&acme, "grotz-acme").expect("a write")).await.expect("write").expect("a change");
        assert_eq!(mine.new.as_deref(), Some("grotz-acme"));
        let read = store.stored(&widgets).await.expect("stored");
        assert_eq!(read.tenant.get(Key::Grotz).as_ref().map(crate::Value::as_str), Some("grotz-acme"));
        let theirs = other.owner();
        assert_eq!(store.write(&grotz(&theirs, "grotz-acme").expect("a write")).await, Err(StoreError::Taken));
        assert_eq!(store.claim(&claim(&theirs, "grotz-acme"), 18).await, Err(StoreError::Taken));
        assert_eq!(store.holder(&claim(&theirs, "grotz-acme")).await, Ok(Holder::Another));
        assert_eq!(store.write(&grotz(&acme, "grotz-acme").expect("a write")).await, Ok(None), "its own again changes nothing");
        assert_eq!(values(&store.stored(&other).await.expect("stored").tenant), vec![]);
        let moved = store.write(&grotz(&acme, "grotz-acme-2").expect("a write")).await.expect("write").expect("a change");
        assert_eq!(moved.old.as_deref(), Some("grotz-acme"));
        // A name once held stays its tenant's: after a change, after unsetting, and for the tenant to take back.
        assert_eq!(store.write(&grotz(&theirs, "grotz-acme").expect("a write")).await, Err(StoreError::Taken), "left by a change");
        store.write(&Write::unset(acme.clone(), Key::Grotz, alice.clone(), 21)).await.expect("write").expect("a change");
        assert_eq!(store.stored(&acme).await.expect("stored").tenant.get(Key::Grotz), None);
        assert_eq!(store.write(&grotz(&theirs, "grotz-acme").expect("a write")).await, Err(StoreError::Taken), "left by unsetting");
        assert_eq!(store.write(&grotz(&theirs, "grotz-acme-2").expect("a write")).await, Err(StoreError::Taken), "left by unsetting");
        assert_eq!(store.stored(&theirs).await.expect("stored").tenant.get(Key::Grotz), None);
        store.write(&grotz(&acme, "grotz-acme").expect("a write")).await.expect("its own back").expect("a change");
        store.write(&Write::unset(acme.clone(), Key::Grotz, alice.clone(), 22)).await.expect("write");
        store.claim(&claim(&theirs, "grotz-theirs"), 22).await.expect("a name of its own");
        store.write(&grotz(&theirs, "grotz-theirs").expect("a write")).await.expect("write").expect("a change");
        store.write(&Write::unset(theirs.clone(), Key::Grotz, alice.clone(), 23)).await.expect("write");

        // A release ends the claim it names and no other, and takes the setting with it; then the name is free.
        store.write(&grotz(&acme, "grotz-acme").expect("a write")).await.expect("write").expect("a change");
        let held = claim(&acme, "grotz-acme");
        assert_eq!(store.release(&held, 16, &alice, 24).await, Err(StoreError::NotClaimed), "not when it was claimed");
        assert_eq!(store.release(&claim(&theirs, "grotz-acme"), 15, &alice, 24).await, Err(StoreError::NotClaimed), "another tenant");
        assert_eq!(store.holder(&held).await, Ok(Holder::Tenant { claimed_at_ms: Some(15) }));
        let unset = store.release(&held, 15, &alice, 24).await.expect("released").expect("the setting went");
        assert_eq!((unset.at_ms, unset.old.as_deref(), unset.new.as_deref()), (24, Some("grotz-acme"), None));
        assert_eq!(store.log(&acme, 1).await.expect("log"), vec![unset]);
        assert_eq!(store.stored(&acme).await.expect("stored").tenant.get(Key::Grotz), None);
        assert_eq!(store.release(&held, 15, &alice, 25).await, Err(StoreError::NotClaimed), "once");
        assert_eq!(store.write(&grotz(&acme, "grotz-acme").expect("a write")).await, Err(StoreError::NotClaimed));
        assert_eq!(store.claim(&claim(&theirs, "grotz-acme"), 26).await, Ok(26), "free for the next");
        // With no setting that has the value, or with another value set, the release changes no setting.
        store.write(&grotz(&theirs, "grotz-theirs").expect("a write")).await.expect("write").expect("a change");
        assert_eq!(store.release(&claim(&theirs, "grotz-acme"), 26, &alice, 27).await, Ok(None));
        assert_eq!(
            store.stored(&theirs).await.expect("stored").tenant.get(Key::Grotz).map(|v| v.as_str().to_owned()),
            Some("grotz-theirs".into())
        );
        store.write(&Write::unset(theirs, Key::Grotz, alice.clone(), 28)).await.expect("write");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alice() -> Actor {
        Actor::new("user:alice").expect("an actor")
    }

    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        conformance::run(&MemStore::new()).await;
    }

    #[test]
    fn names_are_githubs_and_lowercased() {
        assert_eq!(Scope::parse("Acme/My.Repo_1").expect("ok").to_string(), "acme/my.repo_1");
        assert_eq!(Scope::parse("Acme").expect("ok").source(), Source::Tenant);
        assert_eq!(Scope::parse("acme/w").expect("ok").source(), Source::Repository);
        assert_eq!(Scope::parse("acme/w").expect("ok").owner(), Scope::tenant("acme").expect("ok"));
        for bad in ["", "-acme", "ac me", "acme/", "acme/..", "acme/a/b", "acme/a b", "a_b", &"a".repeat(40)] {
            assert!(Scope::parse(bad).is_err(), "{bad:?}");
        }
        assert!(Scope::parse(&"a".repeat(39)).is_ok());
        assert!(Scope::repository("acme", &"r".repeat(100)).is_ok());
        assert!(Scope::repository("acme", &"r".repeat(101)).is_err());
    }

    #[test]
    fn an_actor_is_short_printable_text() {
        assert!(Actor::new("agent:waaagh for user:alice").is_ok());
        assert_eq!(Actor::new(""), Err(NameError::Actor));
        assert_eq!(Actor::new("user:a\nuser:b"), Err(NameError::Actor));
        assert_eq!(Actor::new(&"a".repeat(MAX_ACTOR_BYTES + 1)), Err(NameError::Actor));
    }

    #[test]
    fn a_write_is_checked_when_it_is_made() {
        let acme = Scope::tenant("acme").expect("ok");
        let widgets = Scope::repository("acme", "widgets").expect("ok");
        let e = Write::set(acme.clone(), Key::Trust, "maybe", alice(), 0).expect_err("an error");
        assert_eq!(e.to_string(), "tenant: `trust` can't be `maybe` (allowed: remote, local)");
        let e = Write::set(acme.clone(), Key::Local, "b", alice(), 0).expect_err("an error");
        assert_eq!(e.to_string(), "tenant: `local` can't be set here (allowed: server, repository)");
        assert!(Write::set(widgets, Key::Local, "b", alice(), 0).is_ok());
        // Unset is always allowed, to clear what another version left.
        assert_eq!(Write::unset(acme, Key::Local, alice(), 0).value(), None);
    }

    #[tokio::test]
    async fn a_row_another_version_left_is_skipped_on_read() {
        let store = MemStore::new();
        let widgets = Scope::repository("acme", "widgets").expect("ok");
        store.insert_raw(&widgets, "retired", "on");
        store.insert_raw(&widgets, "trust", "local");
        let stored = store.stored(&widgets).await.expect("stored");
        assert_eq!(stored.repository.get(Key::Trust).as_ref().map(Value::as_str), Some("local"));
        assert_eq!(stored.repository.warnings().len(), 1);
        assert!(stored.repository.was_dropped("retired") && !stored.repository.was_dropped("trust"));
    }
}
