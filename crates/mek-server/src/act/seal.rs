//! What mek keeps in a person's browser and nowhere else: a value sealed with AES-256-GCM, so the browser can neither
//! read nor change it. The keys come from the GitHub App's client secret by HKDF-SHA256 with a fixed context, one key
//! for each purpose, so changing the secret ends every sign-in. The Access email is the associated data: a cookie
//! opens only for the admin it was made for.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, Salt};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// The fixed context of the keys. A new version ends every sign-in.
const CONTEXT: &[u8] = b"mek github sign-in v1";

/// The longest sealed value read: a cookie holds about 4 KB.
const MAX_SEALED: usize = 4096;

pub(super) struct Sealer {
    key: LessSafeKey,
    purpose: &'static str,
}

impl Sealer {
    /// The key for `purpose`, from `secret`. `None` only if ring can't derive it, which it always can for 32 bytes.
    pub(super) fn new(secret: &[u8], purpose: &'static str) -> Option<Sealer> {
        let extracted = Salt::new(HKDF_SHA256, CONTEXT).extract(secret);
        let info = [purpose.as_bytes()];
        let okm = extracted.expand(&info, &AES_256_GCM).ok()?;
        Some(Sealer { key: LessSafeKey::new(UnboundKey::from(okm)), purpose })
    }

    fn aad(&self, email: &str) -> Vec<u8> {
        [self.purpose.as_bytes(), b"\n", email.as_bytes()].concat()
    }

    /// `value` sealed for `email`, in base64url: the nonce, then the ciphertext and its tag.
    pub(super) fn seal(&self, value: &impl Serialize, email: &str) -> Option<String> {
        let mut nonce = [0u8; NONCE_LEN];
        SystemRandom::new().fill(&mut nonce).ok()?;
        let mut body = serde_json::to_vec(value).ok()?;
        self.key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(self.aad(email)), &mut body).ok()?;
        let mut out = nonce.to_vec();
        out.append(&mut body);
        Some(URL_SAFE_NO_PAD.encode(out))
    }

    /// `None` for a value that was altered, sealed with another key, for another purpose or for another email.
    pub(super) fn open<T: DeserializeOwned>(&self, sealed: &str, email: &str) -> Option<T> {
        if sealed.len() > MAX_SEALED {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(sealed).ok()?;
        let (nonce, body) = bytes.split_at_checked(NONCE_LEN)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut body = body.to_vec();
        let plain = self.key.open_in_place(nonce, Aad::from(self.aad(email)), &mut body).ok()?;
        serde_json::from_slice(plain).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_opens_only_with_its_secret_purpose_and_email_and_unaltered() {
        let sealer = Sealer::new(b"secret", "session").expect("a key");
        let sealed = sealer.seal(&"value", "a@example.com").expect("sealed");
        assert_eq!(sealer.open::<String>(&sealed, "a@example.com").as_deref(), Some("value"));
        assert_eq!(sealer.open::<String>(&sealed, "b@example.com"), None);
        assert_eq!(Sealer::new(b"other", "session").expect("a key").open::<String>(&sealed, "a@example.com"), None);
        assert_eq!(Sealer::new(b"secret", "flow").expect("a key").open::<String>(&sealed, "a@example.com"), None);
        for at in 0..sealed.len() {
            let mut altered = sealed.clone().into_bytes();
            altered[at] = if altered[at] == b'A' { b'B' } else { b'A' };
            let altered = String::from_utf8(altered).expect("ascii");
            // The last base64 character can carry bits that decode to nothing: then the bytes are the same.
            if URL_SAFE_NO_PAD.decode(&altered).ok() != URL_SAFE_NO_PAD.decode(&sealed).ok() {
                assert_eq!(sealer.open::<String>(&altered, "a@example.com"), None, "{at}");
            }
            assert_eq!(sealer.open::<String>(&sealed[..at], "a@example.com"), None, "cut at {at}");
        }
    }
}
