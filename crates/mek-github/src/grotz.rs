//! Which grotz app a repository's tenant has: the `grotz` setting (mek-settings, docs/settings.md), read for each
//! `bazel()` job with its repository's other settings. The key is not here: `mek_machines::grotz` derives it.

use mek_core::cache::BoxFut;
use mek_machines::grotz::Apps;
use mek_settings::store::{Scope, Store};
use mek_settings::{Change, Layer, Settings};
use std::sync::Arc;

/// [`Apps`] from the settings store, over mek's built-in defaults.
pub struct SettingsApps {
    store: Arc<dyn Store>,
    server: Layer,
}

impl SettingsApps {
    pub fn new(store: Arc<dyn Store>) -> Self {
        SettingsApps { store, server: Settings::builtin_server() }
    }
}

impl Apps for SettingsApps {
    fn app<'a>(&'a self, repository: &'a str) -> BoxFut<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let scope = Scope::parse(repository).map_err(|e| e.to_string())?;
            let stored = self.store.stored(&scope).await.map_err(|e| e.to_string())?;
            let settings = Settings::read(self.server.clone(), stored, Change { message: "", fork: false }).map_err(|e| e.to_string())?;
            Ok(settings.grotz())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_machines::grotz::{Grotz, ROOT_ENV};
    use mek_settings::Key;
    use mek_settings::store::{Actor, MemStore, Write};

    const ROOT: &str = "0123456789abcdef0123456789abcdef";

    async fn set(store: &MemStore, owner: &str, app: &str) {
        let write = Write::set(Scope::tenant(owner).expect("a tenant"), Key::Grotz, app, Actor::new("owner").expect("an actor"), 1);
        store.write(&write.expect("a write")).await.expect("stored");
    }

    #[tokio::test]
    async fn each_tenant_has_its_own_app_and_key_and_the_rest_the_fallback() {
        let store = Arc::new(MemStore::new());
        set(&store, "acme", "grotz-acme").await;
        set(&store, "other", "grotz-other").await;
        let env = |name: &str| match name {
            ROOT_ENV => Some(ROOT.to_owned()),
            "GROTZ_APP" => Some("grotz".to_owned()),
            "GROTZ_KEY" => Some("fallback-key".to_owned()),
            _ => None,
        };
        let grotz = Grotz::from_env(env).with_apps(Arc::new(SettingsApps::new(store)));
        let key = |remote: &mek_machines::grotz::RemoteCache| remote.headers.get("x-grotz-key").cloned().unwrap_or_default();
        let acme = grotz.remote_cache("Acme/widgets", false).await.expect("acme's");
        let other = grotz.remote_cache("other/tool", false).await.expect("other's");
        let neither = grotz.remote_cache("simee/app", false).await.expect("the fallback");
        assert_eq!((acme.upstream.as_str(), other.upstream.as_str()), ("grotz-acme.flycast:8081", "grotz-other.flycast:8081"));
        assert_eq!(neither.upstream, "grotz.flycast:8081");
        assert_ne!(key(&acme), key(&other));
        assert_eq!(key(&neither), "fallback-key");
        assert_eq!(key(&acme).len(), 64, "a hex HMAC-SHA256");
        assert!(grotz.remote_cache("not a repository/", false).await.is_none(), "an unreadable setting is no cache");
    }
}
