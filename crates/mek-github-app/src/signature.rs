//! Who may send a webhook: a request whose body is signed with the webhook secret. Check it before
//! the body is parsed, so a stranger's request gets no further than [`WebhookSecret::verify`].

use ring::hmac;
use std::fmt;

/// Shorter webhook secrets are refused: the endpoint is public, and one can be guessed offline from a
/// single signed delivery. GitHub makes one of 40 characters.
pub const MIN_SECRET: usize = 20;

/// The signature a request claims to have. It proves nothing until [`WebhookSecret::verify`] checks it.
#[derive(Clone, Copy, Debug)]
pub struct Signature([u8; 32]);

impl Signature {
    /// Reads GitHub's `X-Hub-Signature-256` header: `sha256=` and 64 hex digits. Without one, a
    /// request can be refused before its body is read.
    #[must_use]
    pub fn parse(header: &[u8]) -> Option<Signature> {
        let hex = header.strip_prefix(b"sha256=")?;
        let digit = |c: u8| char::from(c).to_digit(16).and_then(|d| u8::try_from(d).ok());
        let pairs: &[[u8; 2]; 32] = hex.as_chunks().0.try_into().ok().filter(|_| hex.len() == 64)?;
        let mut bytes = [0; 32];
        for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
            *byte = digit(*high)? << 4 | digit(*low)?;
        }
        Some(Signature(bytes))
    }

    /// The HMAC the header names. Not secret: it travels in the request, and tells two deliveries apart.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// The webhook secret, as the key that checks signatures. It shows nothing in `Debug`, and has no
/// `Display` and no way to read it back.
pub struct WebhookSecret(hmac::Key);

impl fmt::Debug for WebhookSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WebhookSecret(..)")
    }
}

impl WebhookSecret {
    /// The key for `secret`; `None` when it is shorter than [`MIN_SECRET`], so that a missing or weak
    /// secret leaves the webhook off rather than open.
    #[must_use]
    pub fn new(secret: &str) -> Option<WebhookSecret> {
        (secret.len() >= MIN_SECRET).then(|| WebhookSecret(hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes())))
    }

    /// Whether `body`, the exact bytes received, is signed with this secret. ring compares in constant
    /// time, so how long this takes says nothing about how much of a forged signature was right.
    #[must_use]
    pub fn verify(&self, signature: &Signature, body: &[u8]) -> bool {
        hmac::verify(&self.0, body, &signature.0).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = "It's a Secret to Everybody";

    /// The example in GitHub's documentation ("Validating webhook deliveries").
    #[test]
    fn githubs_own_example_verifies() {
        let secret = WebhookSecret::new(EXAMPLE).expect("long enough");
        let signature = Signature::parse(b"sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17").expect("hex");
        assert!(secret.verify(&signature, b"Hello, World!"));
        assert!(!secret.verify(&signature, b"Hello, World?"));
        assert!(!WebhookSecret::new("It's a Secret to Everybody!").expect("long enough").verify(&signature, b"Hello, World!"));
        let upper = Signature::parse(b"sha256=757107EA0EB2509FC211221CCE984B8A37570B6D7586C22C46F4379C8B043E17").expect("hex");
        assert_eq!(upper.as_bytes(), signature.as_bytes());
    }

    /// A change of any one bit of the signature makes it fail.
    #[test]
    fn every_bit_of_the_signature_counts() {
        let secret = WebhookSecret::new(EXAMPLE).expect("long enough");
        let good = Signature::parse(b"sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17").expect("hex");
        for bit in 0..256 {
            let mut bytes = *good.as_bytes();
            bytes[bit / 8] ^= 1 << (bit % 8);
            assert!(!secret.verify(&Signature(bytes), b"Hello, World!"), "{bit}");
        }
    }

    #[test]
    fn a_header_that_isnt_githubs_is_no_signature() {
        let good = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        let wrong_digit = format!("sha256={}", "g".repeat(64));
        for header in
            ["", "sha256=", "sha1=0123", &good[1..], &good[..70], &format!("{good}0"), &wrong_digit, &good.replace("sha256", "SHA256")]
        {
            assert!(Signature::parse(header.as_bytes()).is_none(), "{header}");
        }
    }

    /// A missing or short secret leaves the webhook off; a long one never shows in `Debug`.
    #[test]
    fn a_short_secret_is_refused_and_none_is_shown() {
        for short in ["", " ", "too-short", &"x".repeat(MIN_SECRET - 1)] {
            assert!(WebhookSecret::new(short).is_none(), "{short:?}");
        }
        let secret = WebhookSecret::new(EXAMPLE).expect("long enough");
        assert_eq!(format!("{secret:?}"), "WebhookSecret(..)");
        assert_eq!(format!("{secret:#?}"), "WebhookSecret(..)");
    }
}
