//! A witness: it cosigns a log's checkpoint only when the checkpoint extends the last one it cosigned
//! (a consistency proof, RFC 9162). A log that deletes or rewrites an entry can sign a new checkpoint,
//! but no honest witness cosigns it, and a receipt that asks for cosignatures shows the rewrite. This is
//! `Cosign` in `docs/verification/Provenance.tla`; turning it off there lets tlala find a rewrite nobody
//! sees.

use crate::Hash;
use crate::key::{Context, PublicKey, SigningKey};
use crate::log::{Cosignature, SignedCheckpoint};
use crate::merkle::verify_consistency;

/// Why a witness refused to cosign.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum WitnessError {
    #[error("the checkpoint isn't signed by the log this witness follows")]
    NotTheLog,
    #[error("the checkpoint doesn't extend the last one this witness cosigned")]
    NotAnExtension,
}

/// One witness of one log.
#[derive(Debug)]
pub struct Witness {
    key: SigningKey,
    origin: String,
    log_key: PublicKey,
    last: Option<(u64, Hash)>,
}

impl Witness {
    /// A witness of the log `origin` signed by `log_key`, which has cosigned nothing yet (or, from
    /// storage, last cosigned `last`).
    pub fn new(key: SigningKey, origin: impl Into<String>, log_key: PublicKey, last: Option<(u64, Hash)>) -> Witness {
        Witness { key, origin: origin.into(), log_key, last }
    }

    pub fn public(&self) -> PublicKey {
        self.key.public()
    }

    /// The size and root it last cosigned: what it must keep, durably, between cosignatures.
    pub fn last(&self) -> Option<(u64, Hash)> {
        self.last
    }

    /// Cosigns `checkpoint` if the log signed it and `proof` shows it extends the last one cosigned.
    pub fn cosign(&mut self, checkpoint: &SignedCheckpoint, proof: &[Hash]) -> Result<Cosignature, WitnessError> {
        if checkpoint.origin != self.origin || !checkpoint.verify(&self.log_key) {
            return Err(WitnessError::NotTheLog);
        }
        let root = checkpoint.root_hash().ok_or(WitnessError::NotTheLog)?;
        if let Some((size, last_root)) = self.last
            && !verify_consistency(size, checkpoint.size, &last_root, &root, proof)
        {
            return Err(WitnessError::NotAnExtension);
        }
        self.last = Some((checkpoint.size, root));
        Ok(Cosignature { witness: self.key.public(), sig: self.key.sign(Context::Cosign, &checkpoint.text()) })
    }
}
