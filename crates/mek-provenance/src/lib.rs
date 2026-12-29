//! Which lines of a push an agent wrote, as far as mek can prove it: the design that
//! `docs/verification/Provenance.tla` model-checks and `provenance-lean/Provenance.lean` proves
//! (docs/verification/provenance.md). Pure logic, no I/O: the server, the daemon and the check use it.
//!
//! - [`record`]: an agent's hook signs an [`record::Edit`] (repository, base commit, path, the file's
//!   hash before and after, the tool call, and an optional provider proof) with the user's key.
//! - [`log`]: mek appends each signed record to an append-only log (an RFC 9162 Merkle tree, [`merkle`]),
//!   stamps its arrival, checks its proof once, and gives back a [`log::Receipt`]: the record's place in
//!   a checkpoint the log signed and the witnesses cosigned.
//! - [`witness`]: a witness cosigns a checkpoint only when it extends the last one it cosigned, so a log
//!   that deletes or rewrites an entry it gave a receipt for can't get it cosigned again.
//! - [`proof`]: what makes a record count. A record proves an edit only when a [`proof::Verifier`]
//!   accepts its proof for that very tool call. [`proof::NoProvider`] accepts none: reseetz's provider
//!   proof isn't built, so until it is no line is labeled an agent's.
//! - [`label`]: at a push, replay the proven edits on the base commit's file; their lines are the
//!   agent's, the rest of the push is **unaccounted**, never assumed to be a person's.
//!
//! The user's machine holds the key and runs the hook: everything it says is a claim. What mek can
//! check is that a proof covers the tool call, that a proof is used once, and that the log isn't
//! rewritten behind a receipt.

pub mod key;
pub mod label;
pub mod log;
pub mod matching;
pub mod merkle;
pub mod proof;
pub mod record;
#[cfg(test)]
mod trace;
pub mod witness;

/// A SHA-256 digest.
pub type Hash = [u8; 32];

/// The SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> Hash {
    let digest = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Lowercase hex of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

/// Parses exactly `N` bytes of lowercase hex; anything else, uppercase included, is `None`, so one value
/// has one spelling.
pub fn parse_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let bytes = text.as_bytes();
    if bytes.len() != N.checked_mul(2)? {
        return None;
    }
    let mut out = [0u8; N];
    for (slot, [hi, lo]) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        *slot = (nibble(*hi)? << 4) | nibble(*lo)?;
    }
    Some(out)
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => c.checked_sub(b'0'),
        b'a'..=b'f' => c.checked_sub(b'a').and_then(|n| n.checked_add(10)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips_and_has_one_spelling() {
        let h = sha256(b"mek");
        assert_eq!(parse_hex::<32>(&hex(&h)), Some(h));
        assert_eq!(parse_hex::<2>("0aff"), Some([0x0a, 0xff]));
        assert_eq!(parse_hex::<2>("0AFF"), None);
        assert_eq!(parse_hex::<2>("0af"), None);
        assert_eq!(parse_hex::<2>("0afg"), None);
    }
}
