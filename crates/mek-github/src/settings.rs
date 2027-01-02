//! The App's settings, from the environment only: a flag would show a secret to `ps`.

use mek_github_app::{AppKey, MIN_SECRET, WebhookSecret};
use std::fmt;

const APP_ID: &str = "MEK_GITHUB_APP_ID";
const APP_KEY: &str = "MEK_GITHUB_APP_KEY";
const WEBHOOK_SECRET: &str = "MEK_GITHUB_WEBHOOK_SECRET";
const REPOSITORIES: &str = "MEK_GITHUB_REPOSITORIES";
const API: &str = "MEK_GITHUB_API";
const CHECKS: &str = "MEK_CHECKS";

// The error for a short webhook secret says "at least 20 characters long".
const _: () = assert!(MIN_SECRET == 20);

/// What is wrong with the settings. It names the variable, never its value.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    #[error("{0} is not set, but another setting of the GitHub App is: set all of them or none (docs/hosting.md)")]
    Missing(&'static str),
    #[error("{0} is not {1}")]
    Bad(&'static str, &'static str),
}

/// A repository, as `owner/name`. Its characters are safe in a URL's path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository(String);

impl Repository {
    pub(crate) fn parse(text: &str) -> Option<Repository> {
        let (owner, name) = text.split_once('/')?;
        let ok = |part: &str| {
            !part.is_empty()
                && !part.chars().all(|c| c == '.')
                && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        (ok(owner) && ok(name)).then(|| Repository(text.to_owned()))
    }

    /// Whether `full_name` is this repository. GitHub ignores case in names.
    pub(crate) fn is(&self, full_name: &str) -> bool {
        self.0.eq_ignore_ascii_case(full_name)
    }

    /// The name without its owner.
    pub(crate) fn name(&self) -> &str {
        self.0.split_once('/').map_or("", |(_, name)| name)
    }
}

impl fmt::Display for Repository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The GitHub App mek is, and the repositories it looks at.
#[derive(Debug)]
pub struct Settings {
    pub(crate) app_id: u64,
    pub(crate) key: AppKey,
    pub(crate) webhook_secret: WebhookSecret,
    pub(crate) repositories: Vec<Repository>,
    pub(crate) api: String,
    pub(crate) checks: bool,
}

impl Settings {
    /// Reads the settings with `get`, the environment. An empty value counts as none.
    ///
    /// None of the App's id, key and webhook secret: `None`, and mek has no webhook. Only some of them,
    /// or no repository: an error, so a half-done setup is said to be one.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Option<Settings>, SettingsError> {
        let get = |name: &str| get(name).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        let (id, key, secret) = (get(APP_ID), get(APP_KEY), get(WEBHOOK_SECRET));
        if id.is_none() && key.is_none() && secret.is_none() {
            return Ok(None);
        }
        let id = id.ok_or(SettingsError::Missing(APP_ID))?;
        let key = key.ok_or(SettingsError::Missing(APP_KEY))?;
        let secret = secret.ok_or(SettingsError::Missing(WEBHOOK_SECRET))?;
        let repositories = get(REPOSITORIES).ok_or(SettingsError::Missing(REPOSITORIES))?;
        let api = get(API).unwrap_or_else(|| "https://api.github.com".to_owned());

        let webhook_secret = WebhookSecret::new(&secret).ok_or(SettingsError::Bad(WEBHOOK_SECRET, "at least 20 characters long"))?;
        Ok(Some(Settings {
            app_id: id.parse().map_err(|_| SettingsError::Bad(APP_ID, "a number"))?,
            key: AppKey::parse(&key).ok_or(SettingsError::Bad(APP_KEY, "an RSA private key in PEM, or that in base64"))?,
            webhook_secret,
            repositories: repositories
                .split(',')
                .map(|r| Repository::parse(r.trim()))
                .collect::<Option<_>>()
                .ok_or(SettingsError::Bad(REPOSITORIES, "a list of owner/name, separated by commas"))?,
            api: api_url(&api).ok_or(SettingsError::Bad(API, "an https URL"))?,
            checks: get(CHECKS).is_none_or(|v| v != "off"),
        }))
    }

    /// Whether mek judges changes: not with `MEK_CHECKS=off`, when another CI does. The mirrors and the record of
    /// main's Actions runs go on.
    pub fn checks(&self) -> bool {
        self.checks
    }

    /// The repositories mek looks at.
    pub fn repositories(&self) -> &[Repository] {
        &self.repositories
    }
}

/// `url` if mek may send a token there: over TLS, or to this machine (the tests' fake GitHub).
fn api_url(url: &str) -> Option<String> {
    let uri: http::Uri = url.parse().ok()?;
    let local = matches!(uri.host(), Some("127.0.0.1" | "localhost"));
    let ok = uri.scheme_str() == Some("https") || (uri.scheme_str() == Some("http") && local);
    (ok && uri.query().is_none()).then(|| url.trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(vars: &[(&str, &str)]) -> Result<Option<Settings>, SettingsError> {
        Settings::from_env(|name| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_owned()))
    }

    #[test]
    fn all_settings_or_none() {
        assert!(matches!(read(&[]), Ok(None)));
        assert!(matches!(read(&[(REPOSITORIES, "o/r"), (APP_ID, ""), (APP_KEY, " ")]), Ok(None)), "fly.toml alone switches nothing on");

        let pem = mek_testkit::rsa_key();
        let all = [(APP_ID, "7"), (APP_KEY, pem.as_str()), (WEBHOOK_SECRET, "0123456789abcdef0123"), (REPOSITORIES, "o/r, a.b/c_d-e")];
        let settings = read(&all).expect("complete").expect("on");
        assert_eq!((settings.app_id, settings.repositories.len()), (7, 2));
        assert_eq!(settings.api, "https://api.github.com");
        let enterprise: Vec<_> = all.into_iter().chain([(API, "https://github.example.com/api/v3/")]).collect();
        assert_eq!(read(&enterprise).expect("complete").expect("on").api, "https://github.example.com/api/v3");
        assert!(settings.checks(), "checks are on unless turned off");
        for (value, on) in [("off", false), (" off ", false), ("on", true), ("", true)] {
            let with: Vec<_> = all.into_iter().chain([(CHECKS, value)]).collect();
            assert_eq!(read(&with).expect("complete").expect("on").checks(), on, "{value:?}");
        }
        for missing in all.iter().map(|(name, _)| *name) {
            let rest: Vec<_> = all.iter().copied().filter(|(name, _)| *name != missing).collect();
            assert_eq!(read(&rest).expect_err(missing).to_string().split(' ').next(), Some(missing));
        }
    }

    #[test]
    fn a_bad_value_is_refused_by_name_and_never_shown() {
        let pem = mek_testkit::rsa_key();
        let good = [(APP_ID, "7"), (APP_KEY, pem.as_str()), (WEBHOOK_SECRET, "0123456789abcdef0123"), (REPOSITORIES, "o/r")];
        let bad = [
            (APP_ID, "Iv1.seven"),
            (APP_KEY, "not-a-key"),
            (WEBHOOK_SECRET, "too-short"),
            (REPOSITORIES, "o/r,nonsense"),
            (REPOSITORIES, "o/.."),
            (REPOSITORIES, "o/r?x"),
            (API, "http://example.com"),
            (API, "ftp://localhost"),
        ];
        for (name, value) in bad {
            let mut vars = vec![(name, value)];
            vars.extend(good);
            let error = read(&vars).expect_err(value).to_string();
            assert!(error.starts_with(name) && !error.contains(value), "{error}");
        }
        let shown = format!("{:?}", read(&good).expect("good"));
        assert!(!shown.contains("0123456789abcdef0123") && shown.contains("Secret(..)"), "{shown}");
    }
}
