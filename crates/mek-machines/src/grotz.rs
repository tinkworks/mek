//! grotz, Bazel's remote cache, over Fly's private network (#59).
//!
//! A Bazel job's command has no network, so it reaches grotz through `mek job`: a unix socket in the
//! job's home ([`SOCKET`]) that `mek job` serves outside the job's network namespace and forwards to
//! `<app>.flycast:8081`, adding grotz's key and the client's name. The job never sees the key, and a
//! pull request's job can't write an action result: the proxy refuses `UpdateActionResult` unless the
//! spec allows it ([`RemoteCache::action_results`]).
//!
//! Each tenant has its own grotz, an app in mek's own Fly organization named by the tenant's `grotz` setting
//! (`mek-settings`, found through [`Apps`]). No key is stored: it is `HMAC-SHA256(MEK_GROTZ_ROOT, "grotz-key/v1/" +
//! app)`, in hex, derived when a job's spec needs it (docs/hosting.md). Repositories whose tenant has no grotz
//! keep the one pair `GROTZ_APP` and `GROTZ_KEY`, the fallback.

pub mod apps;

use mek_core::cache::BoxFut;
use ring::hmac;
use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// The proxy's socket, relative to the job's home.
pub const SOCKET: &str = ".mek-cache.sock";

/// grotz's port on Fly's private network (tinkworks/grotz#6).
pub const PORT: u16 = 8081;

/// The secret every tenant's key comes from.
pub const ROOT_ENV: &str = "MEK_GROTZ_ROOT";

/// The fallback's variables, both needed.
pub const ENV: [&str; 2] = ["GROTZ_APP", "GROTZ_KEY"];

/// What a derived key is made from, before the app's name. Rotating bumps `v1` (and resets the key on each app).
const KEY_CONTEXT: &str = "grotz-key/v1/";

/// The shortest root secret, in bytes.
const MIN_ROOT: usize = 32;

/// Where a repository's tenant's grotz app is found: the tenant's `grotz` setting.
pub trait Apps: Send + Sync {
    /// The Fly app of the tenant of `repository` (`owner/name`), or `None` when the tenant has none. The name is
    /// checked again by [`Grotz::remote_cache`], whatever this says.
    fn app<'a>(&'a self, repository: &'a str) -> BoxFut<'a, Result<Option<String>, String>>;
}

/// What `mek job` forwards the job's remote cache to.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCache {
    /// `host:port`, plain HTTP/2 (gRPC without TLS: Fly's private network is `WireGuard` already).
    pub upstream: String,
    /// Headers added to every call, replacing any the job sent by the same name.
    pub headers: BTreeMap<String, String>,
    /// Whether the job may write action results (`UpdateActionResult`).
    #[serde(default)]
    pub action_results: bool,
}

// Neither the upstream, which has the app's name, nor a header's value, which has the key.
impl std::fmt::Debug for RemoteCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteCache")
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("action_results", &self.action_results)
            .finish_non_exhaustive()
    }
}

/// The root secret, as the HMAC key: never shown, never returned.
#[derive(Clone)]
struct Root(hmac::Key);

impl std::fmt::Debug for Root {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Root").finish_non_exhaustive()
    }
}

impl Root {
    fn new(secret: &str) -> Option<Root> {
        let ok = secret.len() >= MIN_ROOT && secret.bytes().all(|b| b.is_ascii_graphic());
        ok.then(|| Root(hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes())))
    }

    /// `app`'s key: HMAC-SHA256 of `grotz-key/v1/<app>`, in lowercase hex (a header value).
    fn key_for(&self, app: &str) -> String {
        hex(hmac::sign(&self.0, format!("{KEY_CONTEXT}{app}").as_bytes()).as_ref())
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len().saturating_mul(2)), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// The one grotz of repositories whose tenant has none: mek's secrets.
#[derive(Clone)]
struct Fallback {
    app: String,
    key: String,
}

/// grotz for each tenant's repositories, and the fallback.
#[derive(Clone)]
pub struct Grotz {
    root: Option<Root>,
    fallback: Option<Fallback>,
    apps: Option<Arc<dyn Apps>>,
    unusable: Vec<&'static str>,
}

impl std::fmt::Debug for Grotz {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // grotz keeps its apps' names to itself: whoever knows one can wake the machine.
        f.debug_struct("Grotz").field("tenants", &self.root.is_some()).field("fallback", &self.fallback.is_some()).finish_non_exhaustive()
    }
}

impl Grotz {
    /// grotz from `MEK_GROTZ_ROOT`, for tenants' apps, and from `GROTZ_APP` and `GROTZ_KEY`, the fallback. Neither
    /// is required: what is missing or malformed is left off and named by [`Grotz::unusable`], for the boot log.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Grotz {
        let mut unusable = Vec::new();
        let root = get(ROOT_ENV).as_deref().and_then(Root::new);
        if root.is_none() {
            unusable.push(ROOT_ENV);
        }
        let fallback = match Grotz::fallback_from(&get) {
            Ok(fallback) => Some(fallback),
            Err(variable) => {
                unusable.push(variable);
                None
            }
        };
        Grotz { root, fallback, apps: None, unusable }
    }

    fn fallback_from(get: &impl Fn(&str) -> Option<String>) -> Result<Fallback, &'static str> {
        let app = get("GROTZ_APP").filter(|a| !a.is_empty()).ok_or("GROTZ_APP")?;
        if !app.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return Err("GROTZ_APP");
        }
        let key = get("GROTZ_KEY").filter(|k| !k.is_empty()).ok_or("GROTZ_KEY")?;
        if !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("GROTZ_KEY");
        }
        Ok(Fallback { app, key })
    }

    /// Finds each tenant's app through `apps`.
    #[must_use]
    pub fn with_apps(mut self, apps: Arc<dyn Apps>) -> Grotz {
        self.apps = Some(apps);
        self
    }

    /// The variables that are missing or malformed, by name only, for the boot log.
    pub fn unusable(&self) -> &[&'static str] {
        &self.unusable
    }

    /// Whether any repository can have a remote cache: the root is usable, or the fallback is.
    pub fn is_on(&self) -> bool {
        self.root.is_some() || self.fallback.is_some()
    }

    /// The job's remote cache for `repository` (`owner/name`): its tenant's grotz over flycast, which wakes it;
    /// for a tenant with none, the fallback. `None`: the job builds without one, as when the tenant's app isn't
    /// one mek may use, there is no root to derive its key from, or the setting can't be read. A repository
    /// whose tenant has a grotz never gets the fallback instead.
    pub async fn remote_cache(&self, repository: &str, action_results: bool) -> Option<RemoteCache> {
        let Some(apps) = &self.apps else { return self.fallback_cache(repository, action_results) };
        match apps.app(repository).await {
            Ok(Some(app)) => self.tenant_cache(repository, &app, action_results),
            Ok(None) => self.fallback_cache(repository, action_results),
            Err(error) => {
                tracing::warn!(repository, error, "could not read the grotz setting: this job has no remote cache");
                None
            }
        }
    }

    fn tenant_cache(&self, repository: &str, app: &str, action_results: bool) -> Option<RemoteCache> {
        // Checked when read, as when stored: a setting never points a key or a job at another app.
        if !mek_core::grotz::valid_app(app) {
            tracing::warn!(repository, "the tenant's grotz setting is not an app mek may use: this job has no remote cache");
            return None;
        }
        // The operator gave the tenant the shared app for its own (docs/settings.md): it keeps the key it has.
        if self.fallback.as_ref().is_some_and(|f| f.app == app) {
            return self.fallback_cache(repository, action_results);
        }
        let Some(root) = &self.root else {
            tracing::warn!(
                repository,
                variable = ROOT_ENV,
                "the tenant has a grotz but no key can be derived: this job has no remote cache"
            );
            return None;
        };
        Some(cache(repository, app, root.key_for(app), action_results))
    }

    fn fallback_cache(&self, repository: &str, action_results: bool) -> Option<RemoteCache> {
        self.fallback.as_ref().map(|f| cache(repository, &f.app, f.key.clone(), action_results))
    }
}

fn cache(repository: &str, app: &str, key: String, action_results: bool) -> RemoteCache {
    let headers = BTreeMap::from([("x-grotz-client".to_owned(), format!("{repository}/mek")), ("x-grotz-key".to_owned(), key)]);
    RemoteCache { upstream: format!("{app}.flycast:{PORT}"), headers, action_results }
}

/// Bazel's flags for the proxy: the cache through [`SOCKET`], and local results uploaded only where the
/// proxy would take them.
pub fn bazel_flags(remote: &RemoteCache) -> Vec<String> {
    vec![
        "--remote_cache=grpc://mek-cache".to_owned(),
        format!("--remote_proxy=unix:{}{SOCKET}", crate::fetch::HOME),
        format!("--remote_upload_local_results={}", remote.action_results),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "0123456789abcdef0123456789abcdef";
    const ACME_KEY: &str = "2386795e57849a7012d0e7a38a864a24eed3506cd2a8c6b24757edfb03f9c3c0";
    const OTHER_KEY: &str = "7348ccfc14797ac9cbb2f1fcc35e773d2bab2e4ae8e996982fc69e5401f38fe4";

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        move |name| map.get(name).cloned()
    }

    /// Each tenant's app, or the error reading it: what the `grotz` setting says.
    struct Tenants(Vec<(&'static str, Result<&'static str, &'static str>)>);

    impl Apps for Tenants {
        fn app<'a>(&'a self, repository: &'a str) -> BoxFut<'a, Result<Option<String>, String>> {
            Box::pin(async move {
                let tenant = repository.split('/').next().unwrap_or_default();
                match self.0.iter().find(|(t, _)| *t == tenant) {
                    Some((_, Ok(app))) => Ok(Some((*app).to_owned())),
                    Some((_, Err(error))) => Err((*error).to_owned()),
                    None => Ok(None),
                }
            })
        }
    }

    fn tenants(list: &[(&'static str, &'static str)]) -> Arc<Tenants> {
        Arc::new(Tenants(list.iter().map(|(t, a)| (*t, Ok(*a))).collect()))
    }

    fn header<'a>(remote: &'a RemoteCache, name: &str) -> &'a str {
        remote.headers.get(name).map_or("", String::as_str)
    }

    /// RFC 4231, test case 2: the primitive is HMAC-SHA256.
    #[test]
    fn hmac_sha256_is_the_one_of_rfc_4231() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"Jefe");
        let tag = hmac::sign(&key, b"what do ya want for nothing?");
        assert_eq!(hex(tag.as_ref()), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    /// Computed apart from this code, with Python's `hmac` and `hashlib`:
    /// `hmac.new(ROOT, b"grotz-key/v1/" + app, hashlib.sha256).hexdigest()`.
    #[test]
    fn a_key_is_the_hmac_of_the_root_over_the_context_and_the_app() {
        let root = Root::new(ROOT).expect("a root");
        assert_eq!(root.key_for("grotz-acme"), ACME_KEY);
        assert_eq!(root.key_for("grotz-other"), OTHER_KEY);
    }

    #[tokio::test]
    async fn two_tenants_get_two_apps_and_two_keys() {
        let apps = tenants(&[("acme", "grotz-acme"), ("other", "grotz-other")]);
        let grotz = Grotz::from_env(env(&[(ROOT_ENV, ROOT)])).with_apps(apps);
        let acme = grotz.remote_cache("acme/app", false).await.expect("acme's");
        let other = grotz.remote_cache("other/tool", true).await.expect("other's");
        assert_eq!(acme.upstream, "grotz-acme.flycast:8081");
        assert_eq!(other.upstream, "grotz-other.flycast:8081");
        assert_eq!(header(&acme, "x-grotz-key"), ACME_KEY);
        assert_eq!(header(&other, "x-grotz-key"), OTHER_KEY);
        assert_eq!(header(&acme, "x-grotz-client"), "acme/app/mek");
        assert!(!acme.action_results && other.action_results);
        // The same tenant's other repository: the same app and key.
        let second = grotz.remote_cache("acme/second", false).await.expect("acme's");
        assert_eq!((&second.upstream, header(&second, "x-grotz-key")), (&acme.upstream, ACME_KEY));
    }

    #[tokio::test]
    async fn a_repository_with_no_tenant_grotz_uses_the_fallback() {
        let both = [(ROOT_ENV, ROOT), ("GROTZ_APP", "grotz"), ("GROTZ_KEY", "fallback-key")];
        let grotz = Grotz::from_env(env(&both)).with_apps(tenants(&[("acme", "grotz-acme")]));
        let plain = grotz.remote_cache("simee/app", false).await.expect("the fallback");
        assert_eq!((plain.upstream.as_str(), header(&plain, "x-grotz-key")), ("grotz.flycast:8081", "fallback-key"));
        assert_eq!(grotz.remote_cache("acme/app", false).await.expect("acme's").upstream, "grotz-acme.flycast:8081");
        // Without a root, the fallback is all there is.
        let only = Grotz::from_env(env(&both[1..]));
        assert_eq!(only.unusable(), [ROOT_ENV]);
        assert!(only.is_on());
        assert_eq!(only.remote_cache("acme/app", false).await.expect("the fallback").upstream, "grotz.flycast:8081");
    }

    #[tokio::test]
    async fn a_tenant_with_a_grotz_never_falls_back_to_the_shared_one() {
        let fallback = [("GROTZ_APP", "grotz"), ("GROTZ_KEY", "fallback-key")];
        // No root: no key can be derived, and the shared cache isn't a substitute.
        let grotz = Grotz::from_env(env(&fallback)).with_apps(tenants(&[("acme", "grotz-acme")]));
        assert_eq!(grotz.remote_cache("acme/app", false).await, None);
        assert!(grotz.remote_cache("simee/app", false).await.is_some());
        // The setting can't be read.
        let broken = Grotz::from_env(env(&[(ROOT_ENV, ROOT), fallback[0], fallback[1]]))
            .with_apps(Arc::new(Tenants(vec![("acme", Err("db down"))])));
        assert_eq!(broken.remote_cache("acme/app", false).await, None);
    }

    /// An operator may assign the shared app to a tenant: its jobs go on with the key that app has, not a derived one.
    #[tokio::test]
    async fn a_tenant_given_the_shared_app_keeps_its_key() {
        let both = [(ROOT_ENV, ROOT), ("GROTZ_APP", "grotz-shared"), ("GROTZ_KEY", "fallback-key")];
        for pairs in [&both[..], &both[1..]] {
            let grotz = Grotz::from_env(env(pairs)).with_apps(tenants(&[("acme", "grotz-shared")]));
            let acme = grotz.remote_cache("acme/app", false).await.expect("the shared app");
            assert_eq!((acme.upstream.as_str(), header(&acme, "x-grotz-key")), ("grotz-shared.flycast:8081", "fallback-key"));
        }
    }

    #[test]
    fn without_a_usable_root_grotz_is_off_and_only_its_variable_is_named() {
        let off = Grotz::from_env(env(&[]));
        assert_eq!((off.is_on(), off.unusable()), (false, [ROOT_ENV, "GROTZ_APP"].as_slice()));
        for bad in ["", "short", "0123456789abcdef0123456789abcde ", "0123456789abcdef0123456789abcdé"] {
            let grotz = Grotz::from_env(env(&[(ROOT_ENV, bad), ("GROTZ_APP", "g"), ("GROTZ_KEY", "k")]));
            assert_eq!(grotz.unusable(), [ROOT_ENV], "{bad:?}");
            assert!(grotz.root.is_none());
        }
        let ok = Grotz::from_env(env(&[(ROOT_ENV, ROOT)]));
        assert_eq!((ok.is_on(), ok.unusable()), (true, ["GROTZ_APP"].as_slice()));
    }

    #[test]
    fn the_fallback_needs_both_variables() {
        assert_eq!(Grotz::from_env(env(&[("GROTZ_APP", "grotz")])).unusable(), [ROOT_ENV, "GROTZ_KEY"]);
        assert_eq!(Grotz::from_env(env(&[("GROTZ_APP", "grotz.evil:1"), ("GROTZ_KEY", "k")])).unusable(), [ROOT_ENV, "GROTZ_APP"]);
        assert_eq!(Grotz::from_env(env(&[("GROTZ_APP", "grotz"), ("GROTZ_KEY", "a b")])).unusable(), [ROOT_ENV, "GROTZ_KEY"]);
    }

    #[tokio::test]
    async fn an_app_that_is_not_grotz_is_refused_when_read() {
        for bad in ["other-app", "grotz", "grotz-", "grotz.evil", "grotz-a:1", "Grotz-a", "grotz-a b", "grotz-é"] {
            let grotz =
                Grotz::from_env(env(&[(ROOT_ENV, ROOT), ("GROTZ_APP", "grotz"), ("GROTZ_KEY", "k")])).with_apps(tenants(&[("acme", bad)]));
            assert_eq!(grotz.remote_cache("acme/app", false).await, None, "{bad:?}: no key, no job, and no fallback");
        }
    }

    #[tokio::test]
    async fn no_key_and_no_app_is_shown_in_debug_output() {
        let grotz = Grotz::from_env(env(&[(ROOT_ENV, ROOT), ("GROTZ_APP", "grotz-fb"), ("GROTZ_KEY", "sekrit")]))
            .with_apps(tenants(&[("acme", "grotz-acme")]));
        let remote = grotz.remote_cache("acme/app", false).await.expect("acme's");
        let fallback = grotz.remote_cache("simee/app", false).await.expect("the fallback");
        let shown = format!("{grotz:?} {:?} {remote:?} {fallback:?}", grotz.root);
        for secret in [ROOT, "sekrit", "grotz-fb", "grotz-acme", ACME_KEY] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }

    #[test]
    fn bazel_reads_through_the_socket_and_uploads_only_where_allowed() {
        let remote = |action_results| cache("a/b", "grotz", "k".to_owned(), action_results);
        assert_eq!(
            bazel_flags(&remote(false)),
            ["--remote_cache=grpc://mek-cache", "--remote_proxy=unix:~/.mek-cache.sock", "--remote_upload_local_results=false"]
        );
        assert!(bazel_flags(&remote(true)).contains(&"--remote_upload_local_results=true".to_owned()));
    }
}
