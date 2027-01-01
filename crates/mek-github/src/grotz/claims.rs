//! Whose a grotz app's name is (#489, docs/settings.md): a tenant's once mek made the app and then claimed the name, or
//! once mek's operator assigned it, until Fly says that the app and its volumes are gone. Nothing here destroys an app.
//!
//! No error has the app's name, and the shared app's is refused in the words of any name that is in use.

use mek_core::clock::SharedClock;
use mek_machines::fly::Http;
use mek_machines::grotz::apps::{AppsError, FlyApps};
use mek_settings::Key;
use mek_settings::store::{Actor, Claim, Entry, Holder, Scope, Store, StoreError, Write};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ClaimError {
    #[error("{0}")]
    Name(#[from] mek_settings::Error),
    #[error("that name can't be used: choose another")]
    Unavailable,
    #[error("the owner has that app already")]
    Already,
    #[error("that app isn't claimed for the owner")]
    NotClaimed,
    #[error("the app or a volume of it is still there: the name stays the owner's")]
    StillThere,
    #[error(transparent)]
    Fly(AppsError),
    /// The app was made and has no tenant: mek leaves it, and its operator can assign it.
    #[error("the app was made, but its name wasn't claimed ({0}): mek's operator can assign it")]
    MadeNotClaimed(StoreError),
    #[error(transparent)]
    Store(StoreError),
}

impl From<StoreError> for ClaimError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Taken => ClaimError::Unavailable,
            StoreError::NotClaimed => ClaimError::NotClaimed,
            StoreError::Store(_) => ClaimError::Store(e),
        }
    }
}

/// Makes tenants' apps and claims their names, and releases the names of apps that are gone.
pub struct Claims<H> {
    fly: FlyApps<H>,
    store: Arc<dyn Store>,
    /// The shared app, `GROTZ_APP`, if there is one: no tenant's to make.
    shared: Option<String>,
    clock: SharedClock,
}

impl<H: Http> Claims<H> {
    pub fn new(fly: FlyApps<H>, store: Arc<dyn Store>, shared: Option<String>, clock: SharedClock) -> Self {
        Claims { fly, store, shared, clock }
    }

    /// Makes the app on Fly, then claims its name for `scope`'s tenant. It stores no setting: the app is empty yet.
    pub async fn create(&self, scope: &Scope, app: &str) -> Result<(), ClaimError> {
        let claim = Claim::grotz(scope, app)?;
        if self.shared.as_deref() == Some(app) {
            return Err(ClaimError::Unavailable);
        }
        match self.store.holder(&claim).await? {
            Holder::Another => return Err(ClaimError::Unavailable),
            Holder::Tenant { claimed_at_ms: Some(_) } => return Err(ClaimError::Already),
            Holder::Nobody | Holder::Tenant { claimed_at_ms: None } => {}
        }
        self.fly.create(app).await.map_err(|e| match e {
            // What Fly answers for a name in use.
            AppsError::Refused(409 | 422) => ClaimError::Unavailable,
            e => ClaimError::Fly(e),
        })?;
        self.store.claim(&claim, self.now_ms()).await.map_err(ClaimError::MadeNotClaimed)?;
        Ok(())
    }

    /// Ends the tenant's claim once Fly says that the app and its volumes are gone, and unsets its setting if that
    /// still names the app. For whoever destroyed the app to call, again after [`ClaimError::StillThere`].
    pub async fn release(&self, scope: &Scope, app: &str, actor: &Actor) -> Result<Option<Entry>, ClaimError> {
        let claim = Claim::grotz(scope, app)?;
        // Read before Fly is asked, so a claim made after that answer isn't the one that ends.
        let Holder::Tenant { claimed_at_ms: Some(claimed_at_ms) } = self.store.holder(&claim).await? else {
            return Err(ClaimError::NotClaimed);
        };
        if !self.fly.gone(app).await.map_err(ClaimError::Fly)? {
            return Err(ClaimError::StillThere);
        }
        Ok(self.store.release(&claim, claimed_at_ms, actor, self.now_ms()).await?)
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.clock.unix().as_millis()).unwrap_or(u64::MAX)
    }
}

/// Makes `app` the tenant's own and its `grotz` setting, on the word of mek's operator alone. Again after a failure
/// does what is left.
pub async fn assign(store: &dyn Store, scope: &Scope, app: &str, operator: &Actor, at_ms: u64) -> Result<Option<Entry>, ClaimError> {
    let claim = Claim::grotz(scope, app)?;
    store.claim(&claim, at_ms).await?;
    let write = Write::set(claim.tenant().clone(), Key::Grotz, claim.value(), operator.clone(), at_ms)?;
    Ok(store.write(&write).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http::{HeaderName, HeaderValue, Method};
    use mek_core::clock::{Fake, lock};
    use mek_machines::fly::Answer;
    use mek_settings::store::MemStore;
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::sync::Mutex;

    /// Fly with apps, each with how many volumes it has.
    #[derive(Default)]
    struct Fly {
        apps: Mutex<BTreeMap<String, usize>>,
        volumes_left: Mutex<BTreeMap<String, usize>>,
        asked: Mutex<Vec<Method>>,
    }

    impl Fly {
        fn answer(&self, method: &Method, path: &str, body: &[u8]) -> (u16, serde_json::Value) {
            let mut apps = lock(&self.apps);
            if *method == Method::POST && path.is_empty() {
                let body: serde_json::Value = serde_json::from_slice(body).expect("json");
                let name = body["app_name"].as_str().expect("a name").to_owned();
                if apps.contains_key(&name) {
                    return (422, serde_json::json!({ "error": "Name has already been taken" }));
                }
                apps.insert(name, 1);
                return (201, serde_json::json!({}));
            }
            if path.starts_with("?org_slug=") {
                let list: Vec<_> = apps.keys().map(|name| serde_json::json!({ "name": name })).collect();
                return (200, serde_json::json!({ "total_apps": list.len(), "apps": list }));
            }
            let app = path.trim_start_matches('/').trim_end_matches("/volumes");
            let volumes = apps.get(app).or(lock(&self.volumes_left).get(app)).copied();
            volumes.map_or((404, serde_json::json!({})), |n| (200, serde_json::json!(vec![serde_json::json!({ "id": "vol" }); n])))
        }
    }

    /// The same Fly, as the client sees it.
    struct Api(Arc<Fly>);

    impl Http for Api {
        fn send(
            &self,
            method: Method,
            url: &str,
            _: &[(HeaderName, HeaderValue)],
            body: Option<Bytes>,
        ) -> impl Future<Output = Result<Answer, String>> + Send {
            let path = url.split_once("/v1/apps").expect("apps").1;
            let (status, answer) = self.0.answer(&method, path, &body.unwrap_or_default());
            lock(&self.0.asked).push(method);
            std::future::ready(Ok(Answer { status, body: Bytes::from(answer.to_string()) }))
        }
    }

    struct Setup {
        fly: Arc<Fly>,
        store: Arc<MemStore>,
        claims: Claims<Api>,
    }

    fn setup() -> Setup {
        let (fly, store) = (Arc::new(Fly::default()), Arc::new(MemStore::new()));
        let apps = FlyApps::new(Api(fly.clone()), "org", "token").expect("apps");
        let claims = Claims::new(apps, store.clone(), Some("grotz-shared".to_owned()), Arc::new(Fake::at_unix(1_000)));
        Setup { fly, store, claims }
    }

    fn tenant(name: &str) -> Scope {
        Scope::tenant(name).expect("a tenant")
    }

    fn actor() -> Actor {
        Actor::new("user:alice").expect("an actor")
    }

    async fn set(store: &MemStore, owner: &str, app: &str) -> Result<Option<Entry>, StoreError> {
        store.write(&Write::set(tenant(owner), Key::Grotz, app, actor(), 2).expect("a write")).await
    }

    #[tokio::test]
    async fn a_name_is_a_tenants_once_mek_made_the_app() {
        let s = setup();
        assert_eq!(set(&s.store, "acme", "grotz-acme").await, Err(StoreError::NotClaimed), "asking isn't enough");
        s.claims.create(&tenant("acme"), "grotz-acme").await.expect("made and claimed");
        set(&s.store, "acme", "grotz-acme").await.expect("its own").expect("a change");
        assert_eq!(s.claims.create(&tenant("acme"), "grotz-acme").await, Err(ClaimError::Already));
        assert_eq!(s.claims.create(&tenant("other"), "grotz-acme").await, Err(ClaimError::Unavailable));
        // An app someone made without mek isn't the tenant's, and is not claimed.
        lock(&s.fly.apps).insert("grotz-theirs".to_owned(), 1);
        assert_eq!(s.claims.create(&tenant("other"), "grotz-theirs").await, Err(ClaimError::Unavailable));
        assert_eq!(set(&s.store, "other", "grotz-theirs").await, Err(StoreError::NotClaimed));
        assert!(matches!(s.claims.create(&tenant("other"), "mek").await, Err(ClaimError::Name(_))));
    }

    #[tokio::test]
    async fn the_shared_app_is_refused_to_tenants_and_the_operator_may_assign_it() {
        let s = setup();
        assert_eq!(s.claims.create(&tenant("acme"), "grotz-shared").await, Err(ClaimError::Unavailable));
        assert!(lock(&s.fly.asked).is_empty(), "Fly wasn't asked");
        assert_eq!(set(&s.store, "acme", "grotz-shared").await, Err(StoreError::NotClaimed));
        let operator = Actor::new("operator").expect("an actor");
        let entry = assign(s.store.as_ref(), &tenant("acme"), "grotz-shared", &operator, 5).await.expect("assigned").expect("a change");
        assert_eq!((entry.actor.as_str(), entry.new.as_deref()), ("operator", Some("grotz-shared")));
        assert_eq!(assign(s.store.as_ref(), &tenant("acme"), "grotz-shared", &operator, 6).await, Ok(None), "again changes nothing");
        assert_eq!(assign(s.store.as_ref(), &tenant("other"), "grotz-shared", &operator, 7).await, Err(ClaimError::Unavailable));
    }

    #[tokio::test]
    async fn a_claim_ends_only_when_fly_says_the_app_and_its_volumes_are_gone() {
        let s = setup();
        s.claims.create(&tenant("acme"), "grotz-acme").await.expect("made");
        set(&s.store, "acme", "grotz-acme").await.expect("set");
        let release = || async { s.claims.release(&tenant("acme"), "grotz-acme", &actor()).await };
        assert_eq!(s.claims.release(&tenant("other"), "grotz-acme", &actor()).await, Err(ClaimError::NotClaimed));
        assert_eq!(release().await, Err(ClaimError::StillThere));
        // The app went, its volume didn't yet: the next tenant would read the cache on it.
        lock(&s.fly.apps).remove("grotz-acme");
        lock(&s.fly.volumes_left).insert("grotz-acme".to_owned(), 1);
        assert_eq!(release().await, Err(ClaimError::StillThere));
        assert_eq!(s.claims.create(&tenant("other"), "grotz-acme").await, Err(ClaimError::Unavailable));
        lock(&s.fly.volumes_left).clear();
        let entry = release().await.expect("released").expect("the setting went too");
        assert_eq!((entry.old.as_deref(), entry.new), (Some("grotz-acme"), None));
        assert_eq!(release().await, Err(ClaimError::NotClaimed));
        s.claims.create(&tenant("other"), "grotz-acme").await.expect("free for the next");
        assert!(lock(&s.fly.asked).iter().all(|m| *m == Method::GET || *m == Method::POST), "nothing was destroyed");
    }
}
