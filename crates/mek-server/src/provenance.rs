//! The provenance intake (docs/verification/provenance.md, steps 1 and 2): a hook's signed edit
//! records, appended to mek's log ([`mek_provenance::log`]), each answered with a receipt.
//!
//! Three routes, beside the daemon's and behind the same bearer token and rate limiter:
//!
//! - `POST /daemon/provenance/records` takes one signed record. It is scanned with erk like every
//!   daemon upload, checked (signature and shape), stored, appended, and answered with its index, whether
//!   its proof proved its tool call, and its receipt. erk scans every field that can hold text (the
//!   path, the ids, the decoded proof), never the hashes or signature.
//! - `GET /daemon/provenance/checkpoint` is the log's signed checkpoint.
//! - `GET /daemon/provenance/receipts/{index}` is an entry's receipt in the current checkpoint.
//!
//! Only the rows are stored ([`Records`]): `(index, arrival, record)`, append-only. The log is rebuilt
//! from them in order on the first request after a start, so its proof-once state and Merkle tree come
//! out the same. Nothing asks the store on a timer.
//!
//! The log's key is `MEK_PROVENANCE_KEY` (base64 PKCS#8), a secret: without it these routes are off.
//! No provider proof is trusted unless notary keys are configured, and none is by default, so every
//! record is logged as unproven until reseetz's proof exists.

use crate::daemon::{self, Daemon};
use crate::error::ApiError;
use crate::state::AppState;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use mek_core::cache::BoxFut;
use mek_provenance::key::{PublicKey, SigningKey};
use mek_provenance::log::Log;
use mek_provenance::proof::{NoProvider, Notarized, Verifier};
use mek_provenance::record::{MAX_SIGNED, RecordError, Signed};
use serde_json::json;
use std::fmt;
use std::sync::{Arc, Mutex};

#[cfg(feature = "postgres")]
mod pg;
#[cfg(feature = "postgres")]
pub use pg::PgRecords;

/// Why the record store failed.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The index isn't the next one: another writer appended first.
    #[error("index {0} isn't the next entry")]
    Conflict(u64),
    #[error("provenance store: {0}")]
    Store(String),
}

/// The append-only rows of the log.
pub trait Records: Send + Sync {
    /// Stores entry `index`, which must be the next one.
    fn append<'a>(&'a self, index: u64, arrived_ms: u64, signed: &'a str) -> BoxFut<'a, Result<(), StoreError>>;
    /// Every row, by index.
    fn all(&self) -> BoxFut<'_, Result<Vec<(u64, String)>, StoreError>>;
}

/// [`Records`] in memory, for tests and a server without a database.
#[derive(Default)]
pub struct MemRecords {
    rows: Mutex<Vec<(u64, String)>>,
}

impl MemRecords {
    pub fn new() -> Self {
        MemRecords::default()
    }
}

impl Records for MemRecords {
    fn append<'a>(&'a self, index: u64, arrived_ms: u64, signed: &'a str) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut rows = self.rows.lock().expect("records lock");
            if u64::try_from(rows.len()).ok() != Some(index) {
                return Err(StoreError::Conflict(index));
            }
            rows.push((arrived_ms, signed.to_owned()));
            Ok(())
        })
    }

    fn all(&self) -> BoxFut<'_, Result<Vec<(u64, String)>, StoreError>> {
        Box::pin(async move { Ok(self.rows.lock().expect("records lock").clone()) })
    }
}

/// How the log is made: its name, its key and the notaries whose proofs count.
pub struct LogConfig {
    pub origin: String,
    key: Vec<u8>,
    pub notaries: Vec<PublicKey>,
}

impl LogConfig {
    /// Reads the key (PKCS#8 bytes); `None` when it isn't an Ed25519 key.
    pub fn new(origin: String, key_pkcs8: Vec<u8>, notaries: Vec<PublicKey>) -> Option<LogConfig> {
        SigningKey::from_pkcs8(&key_pkcs8).ok()?;
        Some(LogConfig { origin, key: key_pkcs8, notaries })
    }

    pub fn public(&self) -> PublicKey {
        self.signing_key().public()
    }

    fn signing_key(&self) -> SigningKey {
        SigningKey::from_pkcs8(&self.key).expect("checked in new")
    }

    fn build(&self) -> Log {
        let verifier: Box<dyn Verifier> =
            if self.notaries.is_empty() { Box::new(NoProvider) } else { Box::new(Notarized { notaries: self.notaries.clone() }) };
        // No witness runs yet (docs/verification/provenance.md, "Who witnesses"): receipts carry the
        // log's signature only.
        Log::new(self.origin.clone(), self.signing_key(), verifier, Vec::new(), 0)
    }
}

impl fmt::Debug for LogConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LogConfig({}, {}, {} notaries)", self.origin, self.public(), self.notaries.len())
    }
}

/// The intake's state: how to build the log, its rows, and the log once loaded.
pub struct Provenance {
    config: LogConfig,
    store: Arc<dyn Records>,
    log: tokio::sync::Mutex<Option<Log>>,
}

impl Provenance {
    pub fn new(config: LogConfig, store: Arc<dyn Records>) -> Self {
        Provenance { config, store, log: tokio::sync::Mutex::new(None) }
    }

    /// Drops the loaded log, so the next request reads the rows again: what the mek that held before appended since
    /// this one loaded it isn't in it (`mek_runs::handover`).
    pub async fn forget(&self) {
        *self.log.lock().await = None;
    }

    /// The log, rebuilt from the store when it isn't loaded.
    async fn loaded<'a>(&self, slot: &'a mut Option<Log>) -> Result<&'a mut Log, StoreError> {
        if slot.is_none() {
            let mut log = self.config.build();
            for (arrived_ms, signed) in self.store.all().await? {
                let signed = Signed::parse(signed.as_bytes()).map_err(|e| StoreError::Store(format!("a stored record: {e}")))?;
                log.append(signed, arrived_ms).map_err(|e| StoreError::Store(format!("a stored record: {e}")))?;
            }
            *slot = Some(log);
        }
        Ok(slot.as_mut().expect("just loaded"))
    }

    /// Stores and appends `signed`, received at `arrived_ms`; the entry's index and whether it is proven.
    pub async fn append(&self, signed: Signed, arrived_ms: u64) -> Result<(u64, bool), AppendError> {
        signed.open().map_err(AppendError::Refused)?;
        let mut slot = self.log.lock().await;
        for attempt in 0..2 {
            let log = self.loaded(&mut slot).await.map_err(AppendError::Store)?;
            let index = u64::try_from(log.entries().len()).expect("fewer than 2^64 entries");
            match self.store.append(index, arrived_ms, &String::from_utf8_lossy(&signed.to_json())).await {
                Ok(()) => {
                    let entry = log.append(signed, arrived_ms).map_err(AppendError::Refused)?;
                    return Ok((entry.index, entry.proven.is_some()));
                }
                // Another mek appended first: reload and try once more.
                Err(StoreError::Conflict(_)) if attempt == 0 => *slot = None,
                Err(e) => return Err(AppendError::Store(e)),
            }
        }
        Err(AppendError::Store(StoreError::Store("the log kept moving; try again".into())))
    }
}

impl mek_github::ProvenanceLog for Provenance {
    fn records<'a>(&'a self, repository: &'a str, path: &'a str) -> BoxFut<'a, Result<Vec<mek_github::Logged>, String>> {
        Box::pin(async move {
            let mut slot = self.log.lock().await;
            let log = self.loaded(&mut slot).await.map_err(|e| e.to_string())?;
            Ok(log
                .entries()
                .iter()
                .filter(|e| e.edit.repository == repository && e.edit.path == path)
                .map(|e| (e.edit.clone(), e.proven.clone()))
                .collect())
        })
    }
}

/// Why a record wasn't appended.
#[derive(Debug, thiserror::Error)]
pub enum AppendError {
    #[error("{0}")]
    Refused(RecordError),
    #[error("{0}")]
    Store(StoreError),
}

fn intake<'a>(state: &'a AppState, headers: &HeaderMap) -> Result<(&'a Daemon, &'a Provenance), Response> {
    let Some(provenance) = &state.0.provenance else { return Err(ApiError::not_found().into_response()) };
    let daemon = daemon::authorize(state, headers)?;
    if !daemon.limiter.allow() {
        return Err(daemon::rate_limited());
    }
    Ok((daemon, provenance))
}

fn store_failed(error: &StoreError) -> Response {
    tracing::warn!(error = %error, "provenance: the record store failed");
    ApiError::internal("the provenance store failed; see the log").into_response()
}

/// What erk scans of a record: every field that can hold text, the proof decoded (a notarization's
/// statement). Not the hashes, the
/// key or the signature, which are high-entropy by design and hold nothing of the user's.
fn scanned(edit: &mek_provenance::record::Edit) -> Vec<u8> {
    let mut text = [edit.repository.as_str(), edit.path.as_str(), edit.tool.as_str(), edit.tool_use_id.as_str()].join("\n").into_bytes();
    if let Some(proof) = edit.proof_bytes() {
        text.push(b'\n');
        // A notarization's statement is base64 beside a key and a signature: scan what it says.
        match mek_provenance::proof::Notarization::statement_bytes(&proof) {
            Some(statement) => text.extend_from_slice(&statement),
            None => text.extend_from_slice(&proof),
        }
    }
    text
}

/// `POST /daemon/provenance/records`: one signed record in, its index and receipt out.
pub(crate) async fn record(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let (daemon, provenance) = match intake(&state, &headers) {
        Ok(found) => found,
        Err(response) => return response,
    };
    if daemon::content_length(&headers).is_some_and(|length| length > MAX_SIGNED) {
        return daemon::too_large("the signed record");
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_SIGNED).await else {
        return daemon::too_large("the signed record");
    };
    let signed = match Signed::parse(&bytes) {
        Ok(signed) => signed,
        Err(e) => return daemon::malformed(e.to_string()),
    };
    let edit = match signed.open() {
        Ok(edit) => edit,
        Err(RecordError::BadSignature) => return daemon::unprocessable("the signature doesn't verify with the record's key"),
        Err(e) => return daemon::malformed(e.to_string()),
    };
    let now = state.0.clock.unix();
    let source = format!("provenance record sha256:{}", mek_provenance::hex(&mek_provenance::sha256(&bytes)));
    if let Err(response) = daemon::guard(daemon, &edit.repository, &source, &scanned(&edit), now).await {
        return response;
    }
    let arrived_ms = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
    let (index, proven) = match provenance.append(signed, arrived_ms).await {
        Ok(found) => found,
        Err(AppendError::Refused(e)) => return daemon::malformed(e.to_string()),
        Err(AppendError::Store(e)) => return store_failed(&e),
    };
    let slot = provenance.log.lock().await;
    let receipt = slot.as_ref().and_then(|log| log.receipt(index).ok());
    Json(json!({"index": index, "proven": proven, "receipt": receipt})).into_response()
}

/// `GET /daemon/provenance/checkpoint`: the log's signed checkpoint.
pub(crate) async fn checkpoint(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (_, provenance) = match intake(&state, &headers) {
        Ok(found) => found,
        Err(response) => return response,
    };
    let mut slot = provenance.log.lock().await;
    match provenance.loaded(&mut slot).await {
        Ok(log) => Json(json!({"checkpoint": log.checkpoint(), "key": log.public()})).into_response(),
        Err(e) => store_failed(&e),
    }
}

/// `GET /daemon/provenance/receipts/{index}`: an entry's receipt in the current checkpoint.
pub(crate) async fn receipt(State(state): State<AppState>, Path(index): Path<u64>, headers: HeaderMap) -> Response {
    let (_, provenance) = match intake(&state, &headers) {
        Ok(found) => found,
        Err(response) => return response,
    };
    let mut slot = provenance.log.lock().await;
    let log = match provenance.loaded(&mut slot).await {
        Ok(log) => log,
        Err(e) => return store_failed(&e),
    };
    match log.receipt(index) {
        Ok(receipt) => Json(json!({"receipt": receipt})).into_response(),
        Err(e) => ApiError::new(StatusCode::NOT_FOUND, "not_found", e.to_string()).into_response(),
    }
}

/// The [`Records`] contract, for the e2e suite to run on memory and on Postgres.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{Records, StoreError};

    /// Appends go in order only; a stale or repeated index is a conflict and changes nothing.
    pub async fn run(store: &dyn Records) {
        assert_eq!(store.all().await, Ok(vec![]));
        store.append(0, 10, "{\"a\":1}").await.expect("first");
        store.append(1, 11, "{\"b\":2}").await.expect("second");
        assert_eq!(store.append(1, 12, "{\"c\":3}").await, Err(StoreError::Conflict(1)));
        assert_eq!(store.append(5, 12, "{\"c\":3}").await, Err(StoreError::Conflict(5)));
        assert_eq!(store.all().await, Ok(vec![(10, "{\"a\":1}".to_owned()), (11, "{\"b\":2}".to_owned())]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_provenance::record::Edit;

    fn record(user: &SigningKey, id: &str) -> Signed {
        let edit = Edit {
            repository: "tinkworks/mek".into(),
            base: "a".repeat(40),
            path: "src/lib.rs".into(),
            before: None,
            after: Some("b".repeat(64)),
            tool: "Write".into(),
            tool_use_id: id.into(),
            proof: None,
        };
        Signed::sign(&edit, user)
    }

    fn config() -> LogConfig {
        let (_, pkcs8) = SigningKey::generate().expect("key");
        LogConfig::new("mek.test".into(), pkcs8, vec![]).expect("a key")
    }

    #[tokio::test]
    async fn mem_records_keep_the_contract() {
        conformance::run(&MemRecords::new()).await;
    }

    #[tokio::test]
    async fn a_restarted_intake_rebuilds_the_same_log() {
        let store: Arc<dyn Records> = Arc::new(MemRecords::new());
        let config = config();
        let key = config.key.clone();
        let user = SigningKey::generate().expect("key").0;
        let first = Provenance::new(config, store.clone());
        assert_eq!(first.append(record(&user, "t1"), 5).await.expect("appended"), (0, false));
        assert_eq!(first.append(record(&user, "t2"), 6).await.expect("appended"), (1, false));
        let before = first.log.lock().await.as_ref().expect("loaded").checkpoint();

        let again = Provenance::new(LogConfig::new("mek.test".into(), key, vec![]).expect("key"), store);
        let mut slot = again.log.lock().await;
        assert_eq!(again.loaded(&mut slot).await.expect("rebuilt").checkpoint(), before);
    }

    #[tokio::test]
    async fn a_second_writer_is_caught_up_before_appending() {
        let store: Arc<dyn Records> = Arc::new(MemRecords::new());
        let user = SigningKey::generate().expect("key").0;
        let (a, b) = (Provenance::new(config(), store.clone()), Provenance::new(config(), store.clone()));
        a.append(record(&user, "t1"), 1).await.expect("a");
        b.append(record(&user, "t0"), 0).await.expect("b loads first");
        assert_eq!(a.append(record(&user, "t2"), 2).await.expect("a reloads").0, 2);
        assert_eq!(store.all().await.expect("rows").len(), 3);
    }

    /// Loaded while the old mek still appended: after the handover what is read has its last entries too.
    #[tokio::test]
    async fn a_log_loaded_before_the_handover_is_read_again_after_it() {
        use mek_github::ProvenanceLog as _;
        let store: Arc<dyn Records> = Arc::new(MemRecords::new());
        let user = SigningKey::generate().expect("key").0;
        let (old, new) = (Provenance::new(config(), store.clone()), Provenance::new(config(), store));
        let read = async || new.records("tinkworks/mek", "src/lib.rs").await.expect("read").len();
        assert_eq!(read().await, 0);
        old.append(record(&user, "t1"), 1).await.expect("appended");
        assert_eq!(read().await, 0, "the loaded log is stale");
        new.forget().await;
        assert_eq!(read().await, 1);
    }

    #[test]
    fn a_config_needs_an_ed25519_key() {
        assert!(LogConfig::new("x".into(), b"not a key".to_vec(), vec![]).is_none());
        assert!(!format!("{:?}", config()).contains("key: ["));
    }
}
