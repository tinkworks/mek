//! The other end of [`crate::local`]: what `mek check` signs on a developer's machine, with the user's reseetz key, so
//! that the two can't drift apart.

use crate::local::pull_message;
use reseetz_receipt::check::{CheckBody, CheckReceipt, OUTCOME_PASSED};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use std::fmt;

/// A user's signing key, as `reseetz key new` makes it. Its private bytes are in no `Debug` and no error.
pub struct LocalKey(Ed25519KeyPair);

/// What a receipt says of a job that passed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Passed {
    /// `owner/name`, in any case.
    pub repository: String,
    pub function: String,
    /// The digest of the job's inputs.
    pub inputs: [u8; 32],
    /// In nanoseconds since the Unix epoch.
    pub started_ns: u64,
    pub elapsed_ns: u64,
    /// The SHA-256 of what the job printed.
    pub log: [u8; 32],
}

impl LocalKey {
    /// The key in a PKCS#8 file's bytes; `None` when they aren't an Ed25519 key.
    #[must_use]
    pub fn from_pkcs8(bytes: &[u8]) -> Option<LocalKey> {
        Ed25519KeyPair::from_pkcs8_maybe_unchecked(bytes).ok().map(LocalKey)
    }

    /// The public key, as `MEK_LOCAL_SIGNERS` lists it.
    #[must_use]
    pub fn public_hex(&self) -> String {
        hex(&self.public())
    }

    fn public(&self) -> [u8; 32] {
        let mut out = [0; 32];
        out.copy_from_slice(self.0.public_key().as_ref());
        out
    }

    fn sign(&self, message: &[u8]) -> [u8; 64] {
        let mut out = [0; 64];
        out.copy_from_slice(self.0.sign(message).as_ref());
        out
    }

    /// The signed receipt of a job that passed.
    ///
    /// # Errors
    /// Says what no receipt can hold, such as a repository's name that GitHub doesn't give.
    pub fn receipt(&self, passed: &Passed) -> Result<Vec<u8>, String> {
        let body = CheckBody {
            repository: passed.repository.to_ascii_lowercase(),
            subject: passed.inputs,
            check: passed.function.clone(),
            outcome: OUTCOME_PASSED,
            started_ns: passed.started_ns,
            elapsed_ns: passed.elapsed_ns,
            log: passed.log,
        };
        let signed = CheckReceipt::build(&body, self.public(), |message| self.sign(message)).map_err(|e| e.to_string())?;
        Ok(signed.encode())
    }

    /// What `receipt` says, if this key signed it for a pass of `function` on `inputs` in `repository`.
    #[must_use]
    pub fn read(&self, receipt: &[u8], repository: &str, function: &str, inputs: [u8; 32]) -> Option<Passed> {
        let CheckReceipt { body, signer, .. } = CheckReceipt::parse(receipt).ok()?;
        let same = signer == self.public()
            && body.passed()
            && body.subject == inputs
            && body.check == function
            && body.repository == repository.to_ascii_lowercase();
        same.then_some(Passed {
            repository: body.repository,
            function: body.check,
            inputs: body.subject,
            started_ns: body.started_ns,
            elapsed_ns: body.elapsed_ns,
            log: body.log,
        })
    }

    /// The value of the header [`crate::local::PULL_SIGNATURE`] that sends `receipt` for pull request `number`.
    #[must_use]
    pub fn pull_signature(&self, number: u64, receipt: &[u8]) -> String {
        hex(&self.sign(&pull_message(number, receipt)))
    }
}

/// The public key alone.
impl fmt::Debug for LocalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LocalKey({})", self.public_hex())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> LocalKey {
        LocalKey(Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).expect("a key"))
    }

    fn passed() -> Passed {
        Passed {
            repository: "Tinkworks/Simee".to_owned(),
            function: "format".to_owned(),
            inputs: [9; 32],
            started_ns: 1,
            elapsed_ns: 2,
            log: [5; 32],
        }
    }

    #[test]
    fn a_receipt_is_read_back_only_for_what_it_says_and_by_its_own_key() {
        let receipt = key(1).receipt(&passed()).expect("a receipt");
        let read = key(1).read(&receipt, "tinkworks/simee", "format", [9; 32]).expect("its own");
        assert_eq!(read, Passed { repository: "tinkworks/simee".to_owned(), ..passed() });
        assert_eq!(key(2).read(&receipt, "tinkworks/simee", "format", [9; 32]), None, "another key");
        assert_eq!(key(1).read(&receipt, "tinkworks/other", "format", [9; 32]), None, "another repository");
        assert_eq!(key(1).read(&receipt, "tinkworks/simee", "textLint", [9; 32]), None, "another function");
        assert_eq!(key(1).read(&receipt, "tinkworks/simee", "format", [8; 32]), None, "other inputs");
        let mut forged = receipt.clone();
        *forged.last_mut().expect("bytes") ^= 1;
        assert_eq!(key(1).read(&forged, "tinkworks/simee", "format", [9; 32]), None, "a changed signature");
    }

    #[test]
    fn a_key_shows_its_public_half_alone() {
        let key = key(7);
        assert_eq!(format!("{key:?}"), format!("LocalKey({})", key.public_hex()));
        assert!(LocalKey::from_pkcs8(b"not a key").is_none());
    }
}
