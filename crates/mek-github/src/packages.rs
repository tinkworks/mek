//! Which packages of mek's list a repository's jobs see: the `packages` setting (mek-settings, docs/settings.md), read
//! once for each run from the stored layers only, so no change (a fork's least of all) names one for itself.

use mek_core::packages::{self, Package};
use mek_settings::store::{Scope, Store};
use mek_settings::{Change, Key, Layer, Settings};
use std::sync::Arc;

/// The `packages` setting from the settings store, over mek's built-in defaults.
pub struct SettingsPackages {
    store: Arc<dyn Store>,
    server: Layer,
}

impl SettingsPackages {
    pub fn new(store: Arc<dyn Store>) -> Self {
        SettingsPackages { store, server: Settings::builtin_server() }
    }

    /// The packages `repository` (`owner/name`) names; `None` while neither it nor its owner has set the setting, and its
    /// jobs see them all ([`packages::seen`]).
    ///
    /// # Errors
    /// The store didn't answer. That isn't "none": a job would fail for a package its repository names.
    pub async fn named(&self, repository: &str) -> Result<Option<Vec<&'static Package>>, String> {
        let scope = Scope::parse(repository).map_err(|e| e.to_string())?;
        let stored = self.store.stored(&scope).await.map_err(|e| e.to_string())?;
        if stored.tenant.was_dropped(Key::Packages.name()) || stored.repository.was_dropped(Key::Packages.name()) {
            tracing::warn!(repository, "a stored `packages` setting names a package this mek doesn't have: skipped");
        }
        let settings = Settings::read(self.server.clone(), stored, Change { message: "", fork: false }).map_err(|e| e.to_string())?;
        // The default, `all`, isn't a value `parse` takes.
        Ok(packages::parse(settings.get(Key::Packages).value.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_settings::store::{Actor, MemStore, Write};

    async fn set(store: &MemStore, scope: Scope, value: &str) {
        let write = Write::set(scope, Key::Packages, value, Actor::new("owner").expect("an actor"), 1).expect("a write");
        store.write(&write).await.expect("stored");
    }

    #[tokio::test]
    async fn the_setting_is_not_set_until_a_repository_or_its_owner_names_packages() {
        let store = Arc::new(MemStore::new());
        let packages = SettingsPackages::new(store.clone());
        let named =
            async |repository: &str| packages.named(repository).await.map(|p| p.map_or("not set".to_owned(), |p| packages::text(&p)));
        assert_eq!(named("acme/widgets").await.as_deref(), Ok("not set"), "the server's default");
        set(&store, Scope::tenant("acme").expect("a tenant"), "nasm,mold").await;
        assert_eq!(named("Acme/Widgets").await.as_deref(), Ok("mold,nasm"), "the tenant's, in any case");
        set(&store, Scope::repository("acme", "widgets").expect("a repository"), "none").await;
        assert_eq!(named("acme/widgets").await.as_deref(), Ok("none"), "the repository's wins");
        assert!(named("not a repository/").await.is_err());
    }

    /// The image installs exactly mek's list, at the versions that name a job's inputs.
    #[test]
    fn the_machine_image_installs_the_list_at_its_versions() {
        let installed: Vec<&str> = include_str!("../machine/listed-packages.txt").lines().filter(|l| !l.starts_with('#')).collect();
        let listed: Vec<String> = packages::LIST.iter().map(|p| format!("{}={}", p.name, p.version)).collect();
        assert_eq!(installed, listed);
        let always = include_str!("../machine/packages.txt");
        for p in packages::LIST {
            assert!(!always.lines().any(|l| l == p.name), "{} would be there for every job", p.name);
        }
    }
}
