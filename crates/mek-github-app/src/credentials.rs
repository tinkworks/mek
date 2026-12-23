//! What must never be printed: no type here shows its content in `Debug`, and none has a `Display`.

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use rustls_pki_types::PrivateKeyDer;
use rustls_pki_types::pem::PemObject as _;
use std::fmt;
use std::time::Duration;

/// A token: the App's own, or one GitHub made for an installation.
pub struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Secret {
    /// Keeps `text` out of every `Debug` from here on.
    #[must_use]
    pub fn new(text: String) -> Secret {
        Secret(text)
    }

    /// The token itself, for the one header or URL that carries it. Each call is a place it can leak from.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// The App's private key. It only signs.
pub struct AppKey(RsaKeyPair);

impl fmt::Debug for AppKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AppKey(..)")
    }
}

impl AppKey {
    /// Reads the key as GitHub gives it, an RSA key in PEM (PKCS#1), or the same in base64, which fits
    /// on one line.
    #[must_use]
    pub fn parse(text: &str) -> Option<AppKey> {
        let text = text.trim();
        let pem = if text.starts_with("-----BEGIN") { text.as_bytes().to_vec() } else { STANDARD.decode(text).ok()? };
        let PrivateKeyDer::Pkcs1(der) = PrivateKeyDer::from_pem_slice(&pem).ok()? else { return None };
        RsaKeyPair::from_der(der.secret_pkcs1_der()).ok().map(AppKey)
    }

    /// The token (JWT) with which mek says it is the App. GitHub allows one to last ten minutes; this
    /// one starts a minute ago, for clocks that differ.
    #[must_use]
    pub fn token(&self, app_id: u64, now: Duration) -> Option<Secret> {
        let now = now.as_secs();
        let claims = serde_json::json!({
            "iat": now.saturating_sub(60),
            "exp": now.saturating_add(540),
            "iss": app_id.to_string(),
        });
        let mut token = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        token.push('.');
        token.push_str(&URL_SAFE_NO_PAD.encode(claims.to_string()));
        let mut signature = vec![0; self.0.public().modulus_len()];
        self.0.sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), token.as_bytes(), &mut signature).ok()?;
        token.push('.');
        token.push_str(&URL_SAFE_NO_PAD.encode(signature));
        Some(Secret(token))
    }

    /// The public half, for a fake GitHub to check a token with. It is no secret.
    #[must_use]
    pub fn public(&self) -> Vec<u8> {
        self.0.public().as_ref().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_read_from_pem_and_from_its_base64() {
        let pem = mek_testkit::rsa_key();
        let direct = AppKey::parse(&pem).expect("PEM");
        let encoded = AppKey::parse(&STANDARD.encode(&pem)).expect("base64 of PEM");
        assert_eq!(direct.public(), encoded.public());
        assert_eq!(format!("{direct:?} {:?}", Secret(pem.clone())), "AppKey(..) Secret(..)");
        for bad in ["", "x", "-----BEGIN RSA PRIVATE KEY-----", &pem[..pem.len() / 2], &STANDARD.encode("hello")] {
            assert!(AppKey::parse(bad).is_none(), "{bad:?}");
        }
    }

    /// The token says what GitHub asks for (RS256, `iat` a minute back, `exp` within ten minutes, `iss` the App),
    /// and neither it nor the key that made it shows in `Debug`, however it is formatted.
    #[test]
    fn a_token_is_what_github_asks_for_and_never_shown() {
        let pem = mek_testkit::rsa_key();
        let key = AppKey::parse(&pem).expect("PEM");
        let token = key.token(7, Duration::from_secs(1_700_000_000)).expect("signed");
        let parts: Vec<&str> = token.expose().split('.').collect();
        let decode =
            |part: &str| serde_json::from_slice::<serde_json::Value>(&URL_SAFE_NO_PAD.decode(part).expect("base64")).expect("json");
        assert_eq!(decode(parts[0]), serde_json::json!({"alg": "RS256", "typ": "JWT"}));
        assert_eq!(decode(parts[1]), serde_json::json!({"iat": 1_699_999_940u64, "exp": 1_700_000_540u64, "iss": "7"}));
        assert_eq!(parts.len(), 3);
        let body = pem.lines().nth(1).expect("a line of the key");
        for shown in [format!("{token:?} {key:?}"), format!("{token:#?} {key:#?}")] {
            assert!(!shown.contains(token.expose()) && !shown.contains(parts[2]) && !shown.contains(body), "{shown}");
        }
        assert_eq!(format!("{:?}", Secret::new("ghs_x".to_owned())), "Secret(..)");
    }
}
