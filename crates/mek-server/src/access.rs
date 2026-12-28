//! Cloudflare Access (Zero Trust) in front of the pages a person reads: `/`, `/app/` and `/admin/`.
//!
//! Cloudflare signs in whoever reaches mek's own domain and adds a token to each request it passes on,
//! `Cf-Access-Jwt-Assertion`: a JWT signed RS256 by the team's keys. mek checks that token itself, so
//! the Fly address (`mek.fly.dev`), which doesn't go through Cloudflare, shows nothing either: no token,
//! or one that isn't the team's, for this application, still valid and an admin's, is a 403.
//!
//! The keys are the team's (`https://<team>.cloudflareaccess.com/cdn-cgi/access/certs`), fetched when a
//! request needs them, never on a timer: at most once a day, or again when a token names a key mek
//! hasn't seen, at most once every 30 s. docs/access.md has the owner's steps.

use crate::error::ApiError;
use crate::state::AppState;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use mek_core::clock::SharedClock;
use serde::Deserialize;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

/// The header Cloudflare Access adds to every request it lets through.
pub const HEADER: &str = "cf-access-jwt-assertion";

/// The longest token read. Cloudflare's are about 1 KB.
const MAX_TOKEN: usize = 8 << 10;
/// The longest answer read from the certs URL. It holds two keys and their certificates, about 4 KB.
const MAX_CERTS: usize = 64 << 10;
/// How far the clocks of Cloudflare and mek may disagree.
const LEEWAY: u64 = 60;
/// How long fetched keys are used before they are fetched again. Cloudflare rotates them every six
/// weeks and keeps the old one valid for seven days after.
const KEYS_TTL: Duration = Duration::from_hours(24);
/// The least time between two fetches: a stranger's made-up `kid`, or a certs URL that is down, must
/// not make mek fetch on every request.
const REFETCH_AFTER: Duration = Duration::from_secs(30);

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Where Access's keys come from: the team's certs URL, or a test's keys.
pub trait KeySource: Send + Sync + 'static {
    /// The JWKS document (`{"keys": [...]}`), or why it couldn't be read. The reason is logged, so it
    /// never quotes the answer.
    fn fetch(&self) -> BoxFut<'_, Result<Bytes, String>>;
}

/// The team's certs URL, over mek's HTTP client.
pub struct CertsUrl {
    client: mek_client::HttpClient,
    url: String,
}

impl CertsUrl {
    pub fn new(team: &str) -> Result<CertsUrl, mek_client::Error> {
        let client = mek_client::HttpClient::new(mek_client::ClientOptions {
            timeout: Duration::from_secs(5),
            max_body: Some(MAX_CERTS),
            ..mek_client::ClientOptions::default()
        })?;
        Ok(CertsUrl { client, url: format!("{}/cdn-cgi/access/certs", issuer(team)) })
    }
}

impl KeySource for CertsUrl {
    fn fetch(&self) -> BoxFut<'_, Result<Bytes, String>> {
        Box::pin(async move {
            let answer = self.client.get(&self.url).await.map_err(|e| format!("{}: {e}", self.url))?;
            if !answer.status.is_success() {
                return Err(format!("{} answered {}", self.url, answer.status));
            }
            Ok(answer.body)
        })
    }
}

/// What mek needs to check a token: the team, the application and who is an admin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The team's name, the `<team>` of `<team>.cloudflareaccess.com`.
    pub team: String,
    /// The application's audience tag (AUD), from its overview in Zero Trust.
    pub aud: String,
    /// The emails that may see the pages, in lower case. Access decides who signs in; this is the
    /// second lock, so a policy that lets in too many still shows them nothing.
    pub admins: Vec<String>,
}

impl Settings {
    /// From `MEK_ACCESS_TEAM`, `MEK_ACCESS_AUD` and `MEK_ADMIN_EMAILS` (comma-separated). `Ok(None)`
    /// when none is set; an error names the variable that is missing or malformed.
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Result<Option<Settings>, &'static str> {
        let get = |name| var(name).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        let (team, aud, admins) = (get("MEK_ACCESS_TEAM"), get("MEK_ACCESS_AUD"), get("MEK_ADMIN_EMAILS"));
        if team.is_none() && aud.is_none() && admins.is_none() {
            return Ok(None);
        }
        let team = team.ok_or("MEK_ACCESS_TEAM")?;
        // A name, not a URL: it goes into one, and nothing else may.
        let team = team.strip_suffix(".cloudflareaccess.com").unwrap_or(&team).to_owned();
        if !team.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') || team.len() > 63 {
            return Err("MEK_ACCESS_TEAM");
        }
        let aud = aud.ok_or("MEK_ACCESS_AUD")?;
        if !aud.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("MEK_ACCESS_AUD");
        }
        let admins: Vec<String> =
            admins.ok_or("MEK_ADMIN_EMAILS")?.split(',').map(|e| e.trim().to_ascii_lowercase()).filter(|e| !e.is_empty()).collect();
        if admins.is_empty() || admins.iter().any(|e| !e.contains('@')) {
            return Err("MEK_ADMIN_EMAILS");
        }
        Ok(Some(Settings { team, aud, admins }))
    }
}

fn issuer(team: &str) -> String {
    format!("https://{team}.cloudflareaccess.com")
}

/// Who a token says is asking: an admin, the only kind there is yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Admin {
    pub email: String,
}

/// Why a token was refused. Only for the log and tests: the answer says no more than "forbidden".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    /// No `Cf-Access-Jwt-Assertion`: the request didn't come through Cloudflare Access.
    Missing,
    /// Not a JWT, too long, or not RS256.
    Malformed,
    /// Signed by no key of the team, or the keys couldn't be fetched.
    Signature,
    /// Another issuer or another application.
    Audience,
    Expired,
    /// A valid token, but not of an email in `MEK_ADMIN_EMAILS`.
    NotAdmin,
}

impl Denied {
    fn reason(self) -> &'static str {
        match self {
            Denied::Missing => "no Cloudflare Access token",
            Denied::Malformed => "malformed token",
            Denied::Signature => "token not signed by the team's keys",
            Denied::Audience => "token for another issuer or application",
            Denied::Expired => "expired token",
            Denied::NotAdmin => "not an admin",
        }
    }
}

struct Key {
    kid: String,
    n: Vec<u8>,
    e: Vec<u8>,
}

#[derive(Default)]
struct KeyCache {
    keys: Vec<Key>,
    /// The last fetch that worked.
    fetched: Option<Instant>,
    /// The last fetch, whether it worked or not.
    tried: Option<Instant>,
}

/// Checks Access tokens.
pub struct Access {
    settings: Settings,
    issuer: String,
    source: Box<dyn KeySource>,
    clock: SharedClock,
    keys: tokio::sync::Mutex<KeyCache>,
}

impl Access {
    pub fn new(settings: Settings, source: Box<dyn KeySource>, clock: SharedClock) -> Access {
        let issuer = issuer(&settings.team);
        Access { settings, issuer, source, clock, keys: tokio::sync::Mutex::default() }
    }

    /// The admin a token is for, or why it isn't one.
    pub async fn check(&self, token: Option<&str>) -> Result<Admin, Denied> {
        let token = token.ok_or(Denied::Missing)?;
        if token.len() > MAX_TOKEN {
            return Err(Denied::Malformed);
        }
        let mut parts = token.split('.');
        let (Some(head), Some(body), Some(sig), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            return Err(Denied::Malformed);
        };
        let header: Header = decode_json(head)?;
        if header.alg != "RS256" {
            return Err(Denied::Malformed);
        }
        let sig = URL_SAFE_NO_PAD.decode(sig).map_err(|_| Denied::Malformed)?;
        let signed = &token[..head.len() + 1 + body.len()];
        self.verify(&header.kid, signed.as_bytes(), &sig).await?;
        // Only what the team signed is read from here on.
        let claims: Claims = decode_json(body)?;
        if claims.iss != self.issuer || !claims.aud.contains(&self.settings.aud) {
            return Err(Denied::Audience);
        }
        let now = self.clock.unix().as_secs();
        let early = claims.nbf.or(claims.iat).is_some_and(|t| t > now.saturating_add(LEEWAY));
        if claims.exp.saturating_add(LEEWAY) <= now || early {
            return Err(Denied::Expired);
        }
        let email = claims.email.map(|e| e.to_ascii_lowercase()).ok_or(Denied::NotAdmin)?;
        if !self.settings.admins.contains(&email) {
            return Err(Denied::NotAdmin);
        }
        Ok(Admin { email })
    }

    async fn verify(&self, kid: &str, signed: &[u8], sig: &[u8]) -> Result<(), Denied> {
        let mut keys = self.keys.lock().await;
        let now = self.clock.now();
        let since = |at: Option<Instant>| at.map(|at| now.saturating_duration_since(at));
        let stale = since(keys.fetched).is_none_or(|a| a >= KEYS_TTL);
        let known = keys.keys.iter().any(|k| k.kid == kid);
        let may = since(keys.tried).is_none_or(|a| a >= REFETCH_AFTER);
        if (stale || !known) && may {
            keys.tried = Some(now);
            match self.source.fetch().await.and_then(|body| parse_keys(&body)) {
                Ok(fresh) => {
                    keys.keys = fresh;
                    keys.fetched = Some(now);
                }
                // Keep the keys mek has: Cloudflare keeps an old key valid for a week after rotating.
                Err(error) => tracing::warn!(%error, "Cloudflare Access keys couldn't be fetched"),
            }
        }
        let key = keys.keys.iter().find(|k| k.kid == kid).ok_or(Denied::Signature)?;
        ring::signature::RsaPublicKeyComponents { n: &key.n, e: &key.e }
            .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, signed, sig)
            .map_err(|_| Denied::Signature)
    }
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    #[serde(default)]
    kid: String,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: Audience,
    exp: u64,
    nbf: Option<u64>,
    iat: Option<u64>,
    email: Option<String>,
}

/// `aud` is a list in Cloudflare's tokens; RFC 7519 allows a single string too.
#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

impl Audience {
    fn contains(&self, aud: &str) -> bool {
        match self {
            Audience::One(a) => a == aud,
            Audience::Many(all) => all.iter().any(|a| a == aud),
        }
    }
}

fn decode_json<T: serde::de::DeserializeOwned>(part: &str) -> Result<T, Denied> {
    let bytes = URL_SAFE_NO_PAD.decode(part).map_err(|_| Denied::Malformed)?;
    serde_json::from_slice(&bytes).map_err(|_| Denied::Malformed)
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
    kid: Option<String>,
    kty: String,
    n: Option<String>,
    e: Option<String>,
}

fn parse_keys(body: &[u8]) -> Result<Vec<Key>, String> {
    let jwks: Jwks = serde_json::from_slice(body).map_err(|_| "the certs aren't a JWKS".to_owned())?;
    let keys: Vec<Key> = jwks
        .keys
        .into_iter()
        .filter(|k| k.kty == "RSA")
        .filter_map(|k| {
            let n = URL_SAFE_NO_PAD.decode(k.n?).ok()?;
            let e = URL_SAFE_NO_PAD.decode(k.e?).ok()?;
            Some(Key { kid: k.kid?, n, e })
        })
        .collect();
    if keys.is_empty() { Err("the certs hold no RSA key".to_owned()) } else { Ok(keys) }
}

/// The middleware on the pages: passes a request on with its [`Admin`] as an extension, or answers 403.
/// Without Access configured it passes everything: the pages are as public as they were.
pub(crate) async fn gate(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let Some(access) = state.0.access.as_ref() else {
        return next.run(req).await;
    };
    let token = req.headers().get(HEADER).and_then(|v| v.to_str().ok());
    match access.check(token).await {
        Ok(admin) => {
            req.extensions_mut().insert(admin);
            next.run(req).await
        }
        Err(denied) => {
            tracing::info!(reason = denied.reason(), "refused a page without a valid Cloudflare Access sign-in");
            let no_store = [(header::CACHE_CONTROL, "no-store")];
            (no_store, ApiError::new(StatusCode::FORBIDDEN, "forbidden", "sign in through mek's Cloudflare Access")).into_response()
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mek_core::clock::Fake;
    use ring::rand::SystemRandom;
    use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A 2048-bit RSA key made for these tests with `openssl genpkey`, PKCS#8 DER. It signs nothing
    /// outside them.
    const TEST_KEY: &[u8] = include_bytes!("access/test-key.pk8");
    pub(crate) const AUD: &str = "0123456789abcdef";
    pub(crate) const NOW: u64 = 1_800_000_000;

    pub(crate) fn settings() -> Settings {
        Settings { team: "tinkworks".to_owned(), aud: AUD.to_owned(), admins: vec!["owner@example.com".to_owned()] }
    }

    fn pair() -> RsaKeyPair {
        RsaKeyPair::from_pkcs8(TEST_KEY).expect("the test key")
    }

    /// The test key as a JWKS, and how many times it was fetched.
    pub(crate) struct TestKeys {
        pub fetches: Arc<AtomicUsize>,
        pub kid: &'static str,
    }

    impl KeySource for TestKeys {
        fn fetch(&self) -> BoxFut<'_, Result<Bytes, String>> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            let parts = ring::signature::RsaPublicKeyComponents::<Vec<u8>>::from(pair().public());
            let doc = json!({ "keys": [
                { "kid": "ec", "kty": "EC", "crv": "P-256" },
                { "kid": self.kid, "kty": "RSA", "alg": "RS256", "use": "sig",
                  "n": URL_SAFE_NO_PAD.encode(&parts.n), "e": URL_SAFE_NO_PAD.encode(&parts.e) },
            ]});
            Box::pin(async move { Ok(Bytes::from(doc.to_string())) })
        }
    }

    pub(crate) fn access(clock: Fake) -> (Access, Arc<AtomicUsize>) {
        let fetches = Arc::new(AtomicUsize::new(0));
        let source = TestKeys { fetches: fetches.clone(), kid: "k1" };
        (Access::new(settings(), Box::new(source), Arc::new(clock)), fetches)
    }

    pub(crate) fn sign(header: &serde_json::Value, claims: &serde_json::Value) -> String {
        let head = URL_SAFE_NO_PAD.encode(header.to_string());
        let body = URL_SAFE_NO_PAD.encode(claims.to_string());
        let signed = format!("{head}.{body}");
        let key = pair();
        let mut sig = vec![0; key.public().modulus_len()];
        key.sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), signed.as_bytes(), &mut sig).expect("signs");
        format!("{signed}.{}", URL_SAFE_NO_PAD.encode(sig))
    }

    pub(crate) fn claims(email: &str) -> serde_json::Value {
        json!({ "aud": [AUD], "iss": "https://tinkworks.cloudflareaccess.com", "email": email,
                "exp": NOW + 3600, "iat": NOW, "nbf": NOW, "type": "app", "sub": "x" })
    }

    pub(crate) fn token(email: &str) -> String {
        sign(&json!({ "alg": "RS256", "kid": "k1", "typ": "JWT" }), &claims(email))
    }

    #[tokio::test]
    async fn an_admins_token_from_the_team_passes() {
        let (access, _) = access(Fake::at_unix(NOW));
        let admin = access.check(Some(&token("Owner@Example.com"))).await;
        assert_eq!(admin, Ok(Admin { email: "owner@example.com".to_owned() }));
    }

    #[tokio::test]
    async fn every_other_token_is_refused_with_its_reason() {
        let (access, _) = access(Fake::at_unix(NOW));
        let header = json!({ "alg": "RS256", "kid": "k1" });
        let with = |key: &str, value: serde_json::Value| {
            let mut c = claims("owner@example.com");
            c[key] = value;
            sign(&header, &c)
        };
        let good = token("owner@example.com");
        let (head, rest) = good.split_once('.').expect("a JWT");
        let (_, sig) = rest.split_once('.').expect("a JWT");
        let forged_body = URL_SAFE_NO_PAD.encode(claims("stranger@example.com").to_string());
        let cases = [
            (None, Denied::Missing),
            (Some("not a token".to_owned()), Denied::Malformed),
            (Some("a.b.c.d".to_owned()), Denied::Malformed),
            (Some("x".repeat(MAX_TOKEN + 1)), Denied::Malformed),
            (Some(sign(&json!({ "alg": "none", "kid": "k1" }), &claims("owner@example.com"))), Denied::Malformed),
            (Some(sign(&json!({ "alg": "HS256", "kid": "k1" }), &claims("owner@example.com"))), Denied::Malformed),
            (Some(format!("{head}.{forged_body}.{sig}")), Denied::Signature),
            (Some(sign(&json!({ "alg": "RS256", "kid": "other" }), &claims("owner@example.com"))), Denied::Signature),
            (Some(with("aud", json!(["fedcba9876543210"]))), Denied::Audience),
            (Some(with("iss", json!("https://evil.cloudflareaccess.com"))), Denied::Audience),
            (Some(with("exp", json!(NOW - LEEWAY))), Denied::Expired),
            (Some(with("nbf", json!(NOW + LEEWAY + 1))), Denied::Expired),
            (Some(with("email", json!(null))), Denied::NotAdmin),
            (Some(token("stranger@example.com")), Denied::NotAdmin),
        ];
        for (i, (token, want)) in cases.into_iter().enumerate() {
            assert_eq!(access.check(token.as_deref()).await, Err(want), "case {i}");
        }
        assert!(access.check(Some(&with("aud", json!(AUD)))).await.is_ok(), "a single-string aud names the application too");
    }

    #[tokio::test]
    async fn keys_are_fetched_once_a_day_and_for_an_unknown_kid_at_most_every_30_s() {
        let clock = Fake::at_unix(NOW);
        let (access, fetches) = access(clock.clone());
        let unknown = sign(&json!({ "alg": "RS256", "kid": "new" }), &claims("owner@example.com"));
        assert!(access.check(Some(&token("owner@example.com"))).await.is_ok());
        assert!(access.check(Some(&token("owner@example.com"))).await.is_ok());
        assert_eq!(fetches.load(Ordering::SeqCst), 1, "fetched on the first request only");
        for _ in 0..5 {
            assert_eq!(access.check(Some(&unknown)).await, Err(Denied::Signature));
        }
        assert_eq!(fetches.load(Ordering::SeqCst), 1, "an unknown kid within 30 s fetches nothing");
        clock.advance(REFETCH_AFTER);
        assert_eq!(access.check(Some(&unknown)).await, Err(Denied::Signature));
        assert_eq!(fetches.load(Ordering::SeqCst), 2, "after 30 s it fetches again");
        clock.advance(KEYS_TTL);
        // The token expired long ago, but the keys are fetched before its claims are read.
        let _ = access.check(Some(&token("owner@example.com"))).await;
        assert_eq!(fetches.load(Ordering::SeqCst), 3, "a day later the keys are fetched again");
    }

    #[test]
    fn settings_come_from_three_variables_or_none() {
        fn env<'a>(pairs: &'a [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> + 'a {
            move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).to_owned())
        }
        assert_eq!(Settings::from_env(env(&[])), Ok(None));
        let full =
            [("MEK_ACCESS_TEAM", "tinkworks.cloudflareaccess.com"), ("MEK_ACCESS_AUD", AUD), ("MEK_ADMIN_EMAILS", " Owner@Example.com , ")];
        assert_eq!(Settings::from_env(env(&full)), Ok(Some(settings())));
        assert_eq!(Settings::from_env(env(&[("MEK_ACCESS_AUD", AUD)])), Err("MEK_ACCESS_TEAM"));
        assert_eq!(Settings::from_env(env(&[("MEK_ACCESS_TEAM", "evil.com/x?"), ("MEK_ACCESS_AUD", AUD)])), Err("MEK_ACCESS_TEAM"));
        assert_eq!(Settings::from_env(env(&[("MEK_ACCESS_TEAM", "t"), ("MEK_ACCESS_AUD", "not hex")])), Err("MEK_ACCESS_AUD"));
        assert_eq!(Settings::from_env(env(&[("MEK_ACCESS_TEAM", "t"), ("MEK_ACCESS_AUD", AUD)])), Err("MEK_ADMIN_EMAILS"));
        assert_eq!(
            Settings::from_env(env(&[("MEK_ACCESS_TEAM", "t"), ("MEK_ACCESS_AUD", AUD), ("MEK_ADMIN_EMAILS", "nobody")])),
            Err("MEK_ADMIN_EMAILS")
        );
    }

    #[test]
    fn certs_without_an_rsa_key_are_an_error() {
        assert!(parse_keys(b"not json").is_err());
        assert!(parse_keys(br#"{"keys":[]}"#).is_err());
        assert!(parse_keys(br#"{"keys":[{"kid":"a","kty":"RSA","n":"!!","e":"AQAB"}]}"#).is_err());
    }
}
