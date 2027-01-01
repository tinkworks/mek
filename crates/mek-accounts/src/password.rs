//! Passwords: the rule a new one meets, and how one is kept.
//!
//! - **The rule** is GitHub's: at least 15 characters, or at least 8 with a digit and a lowercase
//!   letter; at most [`MAX_CHARS`]. No other composition rule, as NIST SP 800-63B advises, and never
//!   the account's own address.
//! - **Kept** as Argon2id with OWASP's minimum ([`PARAMS`]: 19 MiB, 2 passes, 1 lane), a 16-byte salt
//!   from the system's generator and a 32-byte output, written as a PHC string. A string keeps its own
//!   parameters, so [`Hash::outdated`] tells when a sign-in should write a new one.
//! - A sign-in costs the same whether or not the account exists: a [`dummy`] is checked when it doesn't.
#![deny(clippy::arithmetic_side_effects)]

use crate::address::Email;
use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};

/// The fewest characters of a password with no other rule.
pub const MIN_CHARS: usize = 15;
/// The fewest characters of a password with a digit and a lowercase letter.
pub const MIN_CHARS_MIXED: usize = 8;
/// The most characters, as GitHub allows. Argon2's cost doesn't grow with it; this keeps bodies small.
pub const MAX_CHARS: usize = 128;

/// Memory in KiB, passes and lanes: OWASP's minimum for Argon2id.
pub const PARAMS: Cost = Cost { memory_kib: 19_456, passes: 2, lanes: 1 };

const SALT_BYTES: usize = 16;
const OUTPUT_BYTES: usize = 32;

/// The most a stored hash may ask for, so a corrupt row can't make one check take minutes.
const MAX_COST: Cost = Cost { memory_kib: 262_144, passes: 16, lanes: 8 };

/// Why a new password is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Weak {
    #[error("a password has at least 15 characters, or at least 8 with a number and a lowercase letter")]
    TooShort,
    #[error("a password has at most 128 characters")]
    TooLong,
    #[error("a password can't be the account's own email address")]
    IsTheAddress,
    /// [`crate::breach`] found it.
    #[error("this password is in a known data breach: choose another one")]
    Breached,
}

/// Checks a new password against the rule. Characters are Unicode scalar values.
pub fn check(password: &str, email: &Email) -> Result<(), Weak> {
    let chars = password.chars().count();
    if chars > MAX_CHARS {
        return Err(Weak::TooLong);
    }
    let mixed = password.chars().any(|c| c.is_ascii_digit()) && password.chars().any(char::is_lowercase);
    if chars < MIN_CHARS && !(mixed && chars >= MIN_CHARS_MIXED) {
        return Err(Weak::TooShort);
    }
    let folded = password.to_lowercase();
    if folded == email.as_str() || folded == email.local() {
        return Err(Weak::IsTheAddress);
    }
    Ok(())
}

/// Argon2id's cost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cost {
    pub memory_kib: u32,
    pub passes: u32,
    pub lanes: u32,
}

/// A kept password: a PHC string, `$argon2id$v=19$m=…,t=…,p=…$<salt>$<hash>`.
#[derive(Clone, PartialEq, Eq)]
pub struct Hash(String);

/// A hash's text, never shown: it is offline-guessable.
impl std::fmt::Debug for Hash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hash(..)")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HashError {
    #[error("the system's random generator failed")]
    Random,
    #[error("argon2: {0}")]
    Argon2(String),
    #[error("not a PHC string mek writes")]
    Malformed,
}

impl Hash {
    /// Reads a stored hash, strictly: only what [`hash`] writes, at a cost of at most 256 MiB, 16 passes
    /// and 8 lanes.
    pub fn parse(text: &str) -> Result<Hash, HashError> {
        Parsed::read(text)?;
        Ok(Hash(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether it was made with another cost than `cost`, so a sign-in should keep a new one.
    pub fn outdated(&self, cost: Cost) -> bool {
        Parsed::read(&self.0).map_or(true, |p| p.cost != cost)
    }
}

struct Parsed {
    cost: Cost,
    salt: Vec<u8>,
    output: Vec<u8>,
}

impl Parsed {
    fn read(text: &str) -> Result<Parsed, HashError> {
        let mut parts = text.split('$');
        let (Some(""), Some("argon2id"), Some("v=19"), Some(cost), Some(salt), Some(output), None) =
            (parts.next(), parts.next(), parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(HashError::Malformed);
        };
        let mut fields = cost.split(',');
        let mut field =
            |name: &str| fields.next().and_then(|f| f.strip_prefix(name)).and_then(|v| v.parse::<u32>().ok()).ok_or(HashError::Malformed);
        let cost = Cost { memory_kib: field("m=")?, passes: field("t=")?, lanes: field("p=")? };
        if fields.next().is_some() || cost.memory_kib > MAX_COST.memory_kib || cost.passes > MAX_COST.passes || cost.lanes > MAX_COST.lanes
        {
            return Err(HashError::Malformed);
        }
        let salt = STANDARD_NO_PAD.decode(salt).map_err(|_| HashError::Malformed)?;
        let output = STANDARD_NO_PAD.decode(output).map_err(|_| HashError::Malformed)?;
        if salt.len() < 8 || output.len() < 16 {
            return Err(HashError::Malformed);
        }
        Ok(Parsed { cost, salt, output })
    }
}

fn argon2(cost: Cost, output: usize) -> Result<Argon2<'static>, HashError> {
    let params = Params::new(cost.memory_kib, cost.passes, cost.lanes, Some(output)).map_err(|e| HashError::Argon2(e.to_string()))?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

fn derive(cost: Cost, password: &str, salt: &[u8], output: usize) -> Result<Vec<u8>, HashError> {
    let mut out = vec![0u8; output];
    argon2(cost, output)?.hash_password_into(password.as_bytes(), salt, &mut out).map_err(|e| HashError::Argon2(e.to_string()))?;
    Ok(out)
}

fn write(cost: Cost, salt: &[u8], output: &[u8]) -> Hash {
    Hash(format!(
        "$argon2id$v=19$m={},t={},p={}${}${}",
        cost.memory_kib,
        cost.passes,
        cost.lanes,
        STANDARD_NO_PAD.encode(salt),
        STANDARD_NO_PAD.encode(output)
    ))
}

/// Hashes a password with [`PARAMS`] and a fresh salt. Takes tens of milliseconds of one core: call it
/// off the async workers.
pub fn hash(password: &str) -> Result<Hash, HashError> {
    hash_with(PARAMS, password)
}

pub fn hash_with(cost: Cost, password: &str) -> Result<Hash, HashError> {
    let mut salt = [0u8; SALT_BYTES];
    SystemRandom::new().fill(&mut salt).map_err(|_| HashError::Random)?;
    Ok(write(cost, &salt, &derive(cost, password, &salt, OUTPUT_BYTES)?))
}

/// Whether `password` is the one `hash` was made from, compared in constant time.
pub fn verify(hash: &Hash, password: &str) -> bool {
    let Ok(parsed) = Parsed::read(&hash.0) else { return false };
    let Ok(output) = derive(parsed.cost, password, &parsed.salt, parsed.output.len()) else { return false };
    same(&output, &parsed.output)
}

/// A hash no password is known to match, checked when an address has no account, so the answer takes
/// as long as for one that does. Made with `cost`, as the real ones are.
pub fn dummy(cost: Cost) -> Result<Hash, HashError> {
    let salt = [0x6du8; SALT_BYTES];
    Ok(write(cost, &salt, &derive(cost, "mek has no account for this address", &salt, OUTPUT_BYTES)?))
}

/// Equal lengths and bytes, without returning early on the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cheap parameters, so the tests don't spend 19 MiB and two passes each time.
    const CHEAP: Cost = Cost { memory_kib: 64, passes: 1, lanes: 1 };

    fn email() -> Email {
        Email::parse("Ada@Example.com").expect("an address")
    }

    #[test]
    fn the_rule_is_githubs() {
        let e = email();
        assert_eq!(check("correct horse b", &e), Ok(()), "15 characters of anything");
        assert_eq!(check("correct horse ", &e), Err(Weak::TooShort), "14 without a digit");
        assert_eq!(check("abcdefg1", &e), Ok(()), "8 with a digit and a lowercase letter");
        assert_eq!(check("ABCDEFG1", &e), Err(Weak::TooShort), "no lowercase letter");
        assert_eq!(check("abcdefgh", &e), Err(Weak::TooShort), "no digit");
        assert_eq!(check("abcdef1", &e), Err(Weak::TooShort), "7");
        assert_eq!(check(&"é".repeat(MAX_CHARS), &e), Ok(()), "characters, not bytes");
        assert_eq!(check(&"a".repeat(MAX_CHARS.saturating_add(1)), &e), Err(Weak::TooLong));
        assert_eq!(check("ADA@example.com", &e), Err(Weak::IsTheAddress));
        let long = Email::parse("adalovelace1815@example.com").expect("an address");
        assert_eq!(check("adalovelace1815", &long), Err(Weak::IsTheAddress), "its local part");
    }

    #[test]
    fn a_hash_verifies_its_password_and_no_other() {
        let h = hash_with(CHEAP, "correct horse battery").expect("hash");
        assert!(h.as_str().starts_with("$argon2id$v=19$m=64,t=1,p=1$"), "{}", h.as_str());
        assert!(verify(&h, "correct horse battery"));
        assert!(!verify(&h, "correct horse batterY"));
        assert!(!verify(&h, ""));
        assert_ne!(hash_with(CHEAP, "correct horse battery").expect("hash"), h, "a fresh salt each time");
        assert!(h.outdated(PARAMS), "cheaper than PARAMS");
        assert!(!h.outdated(CHEAP));
        assert_eq!(Hash::parse(h.as_str()), Ok(h.clone()));
        assert_eq!(format!("{h:?}"), "Hash(..)", "Debug shows nothing of it");
    }

    #[test]
    fn the_real_parameters_and_the_dummy() {
        let h = hash("correct horse battery").expect("hash");
        assert!(!h.outdated(PARAMS));
        assert!(verify(&h, "correct horse battery"));
        let dummy = dummy(PARAMS).expect("dummy");
        assert!(!dummy.outdated(PARAMS));
        assert!(!verify(&dummy, "correct horse battery"));
    }

    /// RFC 9106's Argon2id test vector has a secret and associated data, which mek doesn't use; this
    /// is the reference implementation's (`phc-winner-argon2`, `argon2 password -id -t 2 -m 16 -p 1
    /// -l 32` with salt `somesalt`), so the PHC string is the one other tools read.
    #[test]
    fn the_reference_implementations_vector() {
        let cost = Cost { memory_kib: 65_536, passes: 2, lanes: 1 };
        let out = derive(cost, "password", b"somesalt", 32).expect("derive");
        let h = write(cost, b"somesalt", &out);
        assert_eq!(h.as_str(), "$argon2id$v=19$m=65536,t=2,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc");
        assert!(verify(&h, "password"));
    }

    #[test]
    fn only_what_mek_writes_parses() {
        let good = "$argon2id$v=19$m=64,t=1,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc";
        assert!(Hash::parse(good).is_ok());
        for bad in [
            "",
            "$argon2i$v=19$m=64,t=1,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc",
            "$argon2id$v=16$m=64,t=1,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc",
            "$argon2id$v=19$m=999999999,t=1,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc",
            "$argon2id$v=19$t=1,m=64,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc",
            "$argon2id$v=19$m=64,t=1,p=1,x=2$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc",
            "$argon2id$v=19$m=64,t=1,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc$",
            "$argon2id$v=19$m=64,t=1,p=1$!!$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc",
            "$argon2id$v=19$m=64,t=1,p=1$c29tZXNhbHQ$c2hvcnQ",
        ] {
            assert_eq!(Hash::parse(bad), Err(HashError::Malformed), "{bad}");
            assert!(!verify(&Hash(bad.to_owned()), "password"), "{bad}");
        }
    }

    #[test]
    fn same_compares_every_byte() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abx"));
        assert!(!same(b"abc", b"ab"));
    }
}
