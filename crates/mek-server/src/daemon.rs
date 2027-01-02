//! The daemon intake routes on the public router: three `POST` endpoints behind a bearer token, so a
//! local `mek daemon` can send the content hashes of its tracked changes, upload only the files the
//! server lacks, and record the change manifest (slice 1 of #44/#45; docs/design.md, "Work that isn't
//! pushed").
//!
//! Every route checks the token in constant time before it reads a byte of the body, is rate-limited
//! (one bounded token bucket for all three), and rejects oversized bodies early from `Content-Length`
//! and again on the read. The store is content-addressed and idempotent; quota and retention are
//! enforced there and pruned opportunistically on a recorded change, never on a timer.
//!
//! Every blob and manifest is scanned with erk (#68) before anything is stored. A finding quarantines
//! it by reference only (never the bytes, the manifest contents or the secret) and answers 422
//! `quarantined`; a scan that fails stores nothing and answers 503 `scan_failed`, so a client retries
//! instead of reading it as a quarantine. The owner alert is one rate-limited log line.

use crate::error::ApiError;
use crate::state::AppState;
use crate::unpushed::{self, MAX_BLOB, MAX_FILES, Manifest, Quarantine, RETENTION, Unpushed, valid_repository};
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use mek_core::ratelimit::Bucket;
use serde::Deserialize;
use serde_json::json;
use std::fmt;
use std::sync::Arc;

/// The longest `{"hashes": [...]}` body: 64 KiB, at most [`MAX_FILES`] hashes.
const MAX_MISSING_JSON: usize = 64 << 10;

/// The longest manifest body: 1 MiB.
const MAX_CHANGE_JSON: usize = 1 << 20;

/// How many requests a second the daemon routes allow, and how many at once (one bucket for all three).
const RATE: f64 = 10.0;
const BURST: u32 = 20;

/// How many owner alerts a second are logged, and how many at once: a noisy client gets a prompt
/// alert on its first hits, then the rest are suppressed until the bucket refills.
const ALERT_RATE: f64 = 1.0 / 60.0;
const ALERT_BURST: u32 = 5;

/// The bearer token the daemon routes ask for. It never appears in a log, error, `Debug` or response.
pub struct DaemonToken(String);

impl DaemonToken {
    pub fn new(token: String) -> Self {
        DaemonToken(token)
    }

    /// Whether `presented` is the token, compared in constant time.
    #[expect(deprecated, reason = "the brief requires ring's constant-time comparison; ring 0.17 has no replacement yet")]
    pub fn verify(&self, presented: &[u8]) -> bool {
        ring::constant_time::verify_slices_are_equal(self.0.as_bytes(), presented).is_ok()
    }
}

impl fmt::Debug for DaemonToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DaemonToken(..)")
    }
}

/// The state the daemon routes carry: the token, the store, and the shared rate limiter.
pub struct Daemon {
    pub(crate) token: DaemonToken,
    pub(crate) store: Arc<dyn Unpushed>,
    pub(crate) limiter: Bucket,
    /// The owner alert's own bucket, so a client that keeps sending secrets can't flood the log.
    pub(crate) alerts: Bucket,
    pub(crate) scan: Arc<dyn Scan>,
}

impl Daemon {
    /// Builds the routes' state from a token and a store, with a rate limiter on `clock`.
    pub fn new(token: DaemonToken, store: Arc<dyn Unpushed>, clock: mek_core::clock::SharedClock) -> Self {
        Daemon {
            token,
            store,
            limiter: Bucket::new(RATE, BURST, clock.clone()),
            alerts: Bucket::new(ALERT_RATE, ALERT_BURST, clock),
            scan: Arc::new(Erk),
        }
    }
}

/// What scans the daemon's intake. The real one is [`Erk`]; a test can put another in its place.
pub(crate) trait Scan: Send + Sync {
    /// The safe report of `input`, or why it couldn't be scanned (a message that never holds input bytes).
    fn scan(&self, input: &[u8]) -> Result<erk_scan::Report, String>;
}

/// erk's scanner, built fresh for every input: one scanner is one run or user, never shared across
/// the daemon's many senders.
pub(crate) struct Erk;

impl Scan for Erk {
    fn scan(&self, input: &[u8]) -> Result<erk_scan::Report, String> {
        erk_scan::Scanner::default().scan(input).map(|scan| scan.report).map_err(|error| error.to_string())
    }
}

impl Daemon {
    /// Logs one owner alert about `source`, rate-limited: the first hits prompt, repeats are dropped
    /// until the bucket refills. The line names the repository, the source and the report's count and
    /// kinds: never a placeholder, an input byte or a secret.
    pub(crate) fn alert(&self, repository: &str, source: &str, found: &Alert) {
        if !self.alerts.allow() {
            return;
        }
        match found {
            Alert::Findings(report) => {
                let mut kinds: Vec<&str> = report.findings().iter().map(|finding| finding.kind().name()).collect();
                kinds.sort_unstable();
                kinds.dedup();
                tracing::warn!(
                    repository,
                    source,
                    count = report.findings().len(),
                    kinds = ?kinds,
                    "daemon: quarantined content with a possible secret; the owner should rotate it if it was real"
                );
            }
            Alert::Failed(reason) => {
                tracing::warn!(repository, source, reason, "daemon: scanning failed, so nothing was stored");
            }
        }
    }
}

/// What an alert says: the safe report of findings, or why the scan failed.
pub(crate) enum Alert<'a> {
    Findings(&'a erk_scan::Report),
    Failed(&'a str),
}

fn unauthorized() -> Response {
    ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "the bearer token is missing or wrong").into_response()
}

pub(crate) fn malformed(message: impl Into<String>) -> Response {
    ApiError::new(StatusCode::BAD_REQUEST, "malformed", message).into_response()
}

pub(crate) fn too_large(what: &'static str) -> Response {
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", format!("{what} is over the limit")).into_response()
}

pub(crate) fn unprocessable(message: impl Into<String>) -> Response {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "unprocessable", message).into_response()
}

pub(crate) fn rate_limited() -> Response {
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "too many daemon requests; wait a moment").into_response()
}

fn store_error(error: unpushed::Error) -> Response {
    match error {
        unpushed::Error::Refused(message) => malformed(message),
        unpushed::Error::Missing(hash) => unprocessable(format!("the manifest names blob {hash}, which isn't stored")),
        unpushed::Error::Quota(message) => unprocessable(message),
        unpushed::Error::Store(message) => {
            tracing::warn!(error = %message, "daemon: the unpushed store failed");
            ApiError::internal("the unpushed store failed; see the log").into_response()
        }
    }
}

/// A finding: nothing of the content is stored, and the answer says it is held, with no secret in it.
fn quarantined(source: &str) -> Response {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "quarantined",
        format!("the content was quarantined as {source}: a possible secret was found. Rotate it, redact it, and send it again"),
    )
    .into_response()
}

/// A scan that failed: distinct from a quarantine, so a client retries.
fn scan_failed() -> Response {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "scan_failed", "the content couldn't be scanned, so nothing was stored; try again")
        .into_response()
}

/// Scans `input` for `repository`, under the safe reference `source`. A finding or a failed scan is
/// quarantined by reference and answered; `Ok(())` is clean content, which the caller stores.
pub(crate) async fn guard(daemon: &Daemon, repository: &str, source: &str, input: &[u8], now: std::time::Duration) -> Result<(), Response> {
    let (report, reason) = match daemon.scan.scan(input) {
        Ok(report) if report.is_empty() => return Ok(()),
        Ok(report) => (Some(report), None),
        Err(reason) => (None, Some(reason)),
    };
    let alert = match (&report, &reason) {
        (Some(report), _) => Alert::Findings(report),
        (_, Some(reason)) => Alert::Failed(reason),
        (None, None) => unreachable!("a guard has a report or a reason"),
    };
    daemon.alert(repository, source, &alert);
    let row = Quarantine {
        repository: repository.to_owned(),
        source: source.to_owned(),
        report: report.as_ref().map(|report| report.to_json(Some(source))),
        reason,
        created_at: now,
    };
    let refused = if report.is_some() { quarantined(source) } else { scan_failed() };
    if let Err(error) = daemon.store.quarantine(&row).await {
        tracing::warn!(error = %error, "daemon: storing the quarantine failed");
    }
    Err(refused)
}

/// Checks the token before anything else, returning the daemon state. The route isn't registered without
/// one, so `None` here is a 404, not a 401.
pub(crate) fn authorize<'a>(state: &'a AppState, headers: &HeaderMap) -> Result<&'a Daemon, Response> {
    let Some(daemon) = &state.0.daemon else { return Err(ApiError::not_found().into_response()) };
    let presented = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    if presented.is_some_and(|p| daemon.token.verify(p.as_bytes())) { Ok(daemon) } else { Err(unauthorized()) }
}

/// The `Content-Length` header, if it parses.
pub(crate) fn content_length(headers: &HeaderMap) -> Option<usize> {
    headers.get(header::CONTENT_LENGTH).and_then(|v| std::str::from_utf8(v.as_bytes()).ok()).and_then(|s| s.parse::<usize>().ok())
}

/// Whether `text` is exactly 64 lowercase hex digits.
fn is_hex64(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Lowercase hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Body of `POST /daemon/blobs/missing`.
#[derive(Deserialize)]
struct MissingRequest {
    hashes: Vec<String>,
}

/// [`authorize`], or a developer's box token (`mek box login`, #284): what uploads a box run's files. A developer's
/// token opens the blob routes and the box routes, never the daemon's changes, provenance or local answers.
pub(crate) fn authorize_blobs<'a>(state: &'a AppState, headers: &HeaderMap) -> Result<&'a Daemon, Response> {
    match authorize(state, headers) {
        Ok(daemon) => Ok(daemon),
        Err(refused) => match (&state.0.daemon, crate::boxes::developer(state, headers)) {
            (Some(_), Some(developer)) if developer.id.is_none() => Err(crate::boxes::sign_in_again()),
            (Some(daemon), Some(_)) => Ok(daemon),
            _ => Err(refused),
        },
    }
}

/// `POST /daemon/blobs/missing`: which of the asked hashes the store doesn't have.
pub(crate) async fn missing(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let daemon = match authorize_blobs(&state, &headers) {
        Ok(daemon) => daemon,
        Err(response) => return response,
    };
    if !daemon.limiter.allow() {
        return rate_limited();
    }
    if content_length(&headers).is_some_and(|length| length > MAX_MISSING_JSON) {
        return too_large("the hashes JSON");
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_MISSING_JSON).await else {
        return too_large("the hashes JSON");
    };
    let request: MissingRequest = match serde_json::from_slice(&bytes) {
        Ok(request) => request,
        Err(_) => return malformed("the body isn't {\"hashes\": [...]}"),
    };
    if request.hashes.len() > MAX_FILES {
        return malformed(format!("at most {MAX_FILES} hashes"));
    }
    if let Some(hash) = request.hashes.iter().find(|hash| !is_hex64(hash)) {
        return malformed(format!("a hash isn't 64 lowercase hex digits: {hash:?}"));
    }
    match daemon.store.missing(&request.hashes).await {
        Ok(missing) => Json(json!({"missing": missing})).into_response(),
        Err(error) => store_error(error),
    }
}

/// `POST /daemon/blobs/{hash}?repository=OWNER/NAME`: stores the raw bytes, addressed by their SHA-256,
/// idempotently. The repository is only for attributing a quarantine; it isn't stored with the blob.
pub(crate) async fn put_blob(
    State(state): State<AppState>,
    Path(hash): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let daemon = match authorize_blobs(&state, &headers) {
        Ok(daemon) => daemon,
        Err(response) => return response,
    };
    if !daemon.limiter.allow() {
        return rate_limited();
    }
    if !is_hex64(&hash) {
        return malformed("the blob hash in the path isn't 64 lowercase hex digits");
    }
    let repository = match repository_query(query.as_deref()) {
        Ok(repository) => repository,
        Err(response) => return response,
    };
    if content_length(&headers).is_some_and(|length| length > MAX_BLOB) {
        return too_large("the blob");
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BLOB).await else {
        return too_large("the blob");
    };
    if hex(&unpushed::sha256(&bytes)) != hash {
        return unprocessable("the bytes' SHA-256 isn't the hash");
    }
    let now = state.0.clock.unix();
    let source = format!("blob sha256:{hash}");
    if let Err(response) = guard(daemon, &repository, &source, &bytes, now).await {
        return response;
    }
    match daemon.store.put_blob(&hash, &bytes, now).await {
        Ok(()) => Json(json!({"stored": true})).into_response(),
        Err(error) => store_error(error),
    }
}

/// The `?repository=OWNER/NAME` of a blob upload, or the 400 to answer.
fn repository_query(query: Option<&str>) -> Result<String, Response> {
    let found = query.unwrap_or_default().split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == "repository").then(|| value.to_owned())
    });
    let Some(repository) = found else {
        return Err(malformed("a blob upload needs ?repository=OWNER/NAME"));
    };
    if !valid_repository(&repository) {
        return Err(malformed("repository isn't owner/name"));
    }
    Ok(repository)
}

/// `POST /daemon/changes`: validates and records a versioned manifest, idempotently.
pub(crate) async fn change(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let daemon = match authorize(&state, &headers) {
        Ok(daemon) => daemon,
        Err(response) => return response,
    };
    if !daemon.limiter.allow() {
        return rate_limited();
    }
    if content_length(&headers).is_some_and(|length| length > MAX_CHANGE_JSON) {
        return too_large("the manifest");
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_CHANGE_JSON).await else {
        return too_large("the manifest");
    };
    match record(&state, daemon, &bytes).await {
        Ok((manifest, id)) => {
            let checking = state.0.github.as_ref().is_some_and(|github| check(github, daemon, &manifest));
            Json(json!({"accepted": true, "id": id, "checking": checking})).into_response()
        }
        Err(response) => response,
    }
}

/// Asks mek's worker to run the pipeline on a recorded change (#45), so that its push finds the answers; whether it
/// will. A change that left a file out isn't what the push will have, and one with no files is pushed already.
fn check(github: &mek_github::Receiver, daemon: &Daemon, manifest: &Manifest) -> bool {
    if manifest.files.is_empty() || !manifest.skipped.is_empty() {
        return false;
    }
    let files = manifest.files.iter().map(|file| (file.path.clone(), file.mode.zip(file.sha256.clone()))).collect();
    github.check_unpushed(mek_github::unpushed::Unpushed {
        repository: manifest.repository.clone(),
        base: manifest.base.clone(),
        branch: manifest.reference.clone(),
        worktree: manifest.worktree.clone(),
        files,
        blobs: Arc::new(Stored(daemon.store.clone())),
    })
}

/// The daemon's stored blobs, for the worker.
struct Stored(Arc<dyn Unpushed>);

impl mek_github::unpushed::Blobs for Stored {
    fn blob<'a>(&'a self, sha256: &'a str) -> mek_core::cache::BoxFut<'a, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move { self.0.blob(sha256).await.map_err(|error| error.to_string()) })
    }
}

/// Parses, scans and records a manifest's bytes: the change and its id, or the answer to give. What
/// `POST /daemon/changes` and a box run (`crate::boxes`) both do with one.
pub(crate) async fn record(state: &AppState, daemon: &Daemon, bytes: &[u8]) -> Result<(Manifest, unpushed::ChangeId), Response> {
    let manifest = Manifest::parse(bytes).map_err(|error| malformed(error.to_string()))?;
    let now = state.0.clock.unix();
    // The raw manifest, as parsed: its path strings, ref and every other field, not only the bytes
    // it names.
    let source = format!("change sha256:{}", hex(&manifest.hash));
    guard(daemon, &manifest.repository, &source, bytes, now).await?;
    let id = daemon.store.record(&manifest, now).await.map_err(store_error)?;
    // Prune old changes and their orphaned blobs on a write, never on a timer.
    if let Err(error) = daemon.store.prune(now, RETENTION).await {
        tracing::warn!(error = %error, "daemon: pruning the unpushed store failed");
    }
    Ok((manifest, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use crate::unpushed::MemUnpushed;
    use axum::Router;
    use serde_json::Value;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tower::ServiceExt as _;

    /// A store that counts `record` calls and returns the change id from a counter.
    struct Counting {
        calls: AtomicU64,
    }

    impl Unpushed for Counting {
        fn missing<'a>(&'a self, hashes: &'a [String]) -> mek_core::cache::BoxFut<'a, Result<Vec<String>, unpushed::Error>> {
            Box::pin(async move { Ok(hashes.to_vec()) })
        }

        fn blob<'a>(&'a self, _hash: &'a str) -> mek_core::cache::BoxFut<'a, Result<Option<Vec<u8>>, unpushed::Error>> {
            Box::pin(async move { Ok(None) })
        }

        fn put_blob<'a>(
            &'a self,
            _hash: &'a str,
            _bytes: &'a [u8],
            _now: Duration,
        ) -> mek_core::cache::BoxFut<'a, Result<(), unpushed::Error>> {
            Box::pin(async move { Ok(()) })
        }

        fn record<'a>(
            &'a self,
            _manifest: &'a Manifest,
            _now: Duration,
        ) -> mek_core::cache::BoxFut<'a, Result<unpushed::ChangeId, unpushed::Error>> {
            Box::pin(async move { Ok(i64::try_from(self.calls.fetch_add(1, Ordering::SeqCst)).expect("a test's id") + 1) })
        }

        fn quarantine(&self, _quarantine: &Quarantine) -> mek_core::cache::BoxFut<'_, Result<bool, unpushed::Error>> {
            Box::pin(async move { Ok(true) })
        }

        fn quarantined(&self) -> mek_core::cache::BoxFut<'_, Result<Vec<Quarantine>, unpushed::Error>> {
            Box::pin(async move { Ok(Vec::new()) })
        }

        fn prune(&self, _now: Duration, _older_than: Duration) -> mek_core::cache::BoxFut<'_, Result<usize, unpushed::Error>> {
            Box::pin(async move { Ok(0) })
        }
    }

    fn app() -> Router {
        let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::Fake::default());
        let store: Arc<dyn Unpushed> = Arc::new(Counting { calls: AtomicU64::new(0) });
        let daemon = Daemon::new(DaemonToken::new("secret".into()), store, clock.clone());
        let state = AppState::new(Config { daemon: Some(daemon), ..Config::default() });
        crate::router(state)
    }

    /// A router with a real in-memory store, and the clock it was built with.
    fn store_app() -> (Router, mek_core::clock::SharedClock) {
        let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::Fake::default());
        let store: Arc<dyn Unpushed> = Arc::new(MemUnpushed::new());
        let daemon = Daemon::new(DaemonToken::new("secret".into()), store, clock.clone());
        let state = AppState::new(Config { daemon: Some(daemon), clock: clock.clone(), ..Config::default() });
        (crate::router(state), clock)
    }

    /// A router over a real in-memory store, with `scan` as the scanner, so a test can inspect what
    /// was stored and inject a failing scan.
    fn scanned_app(scan: Arc<dyn Scan>) -> (Router, Arc<MemUnpushed>, mek_core::clock::SharedClock) {
        let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::Fake::default());
        let store = Arc::new(MemUnpushed::new());
        let daemon = Daemon { scan, ..Daemon::new(DaemonToken::new("secret".into()), store.clone(), clock.clone()) };
        let state = AppState::new(Config { daemon: Some(daemon), clock: clock.clone(), ..Config::default() });
        (crate::router(state), store, clock)
    }

    /// A scanner that always fails, as an unreadable input or an over-limit one would.
    struct Failing;

    impl Scan for Failing {
        fn scan(&self, _input: &[u8]) -> Result<erk_scan::Report, String> {
            Err("injected scan failure".into())
        }
    }

    /// A fake provider key, made at run time so no key of any shape is written in the source.
    fn fake_key() -> String {
        const BODY: &str = "aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dF3hJ5kL7";
        format!("ghp_{}", &BODY[..36])
    }

    /// The report JSON v1 contract: exactly these keys, version 1, and a count that matches.
    fn assert_report_v1(report: &str) {
        let report: Value = serde_json::from_str(report).expect("report JSON");
        let mut keys: Vec<&String> = report.as_object().expect("an object").keys().collect();
        keys.sort();
        assert_eq!(keys, ["count", "findings", "source", "version"], "the v1 keys: {report}");
        assert_eq!(report["version"], 1);
        assert_eq!(report["count"], report["findings"].as_array().expect("findings").len());
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn manifest_body(repository: &str, files: Value) -> String {
        json!({
            "version": 1,
            "repository": repository,
            "base": "a".repeat(40),
            "ref": "main",
            "worktree": "b".repeat(64),
            "files": files,
            "skipped": [],
        })
        .to_string()
    }

    /// A recorded change is checked when it is all there is to push, in a repository mek acts on.
    #[tokio::test]
    async fn a_whole_change_is_queued_for_a_check() {
        use mek_github::fake::{FakeGithub, REPOSITORY};
        let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::Fake::default());
        let pem = mek_testkit::rsa_key();
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        let (receiver, _worker) = mek_github::start(settings, github, clock.clone(), mek_core::retry::Instant::default());
        let daemon = Daemon::new(DaemonToken::new("secret".into()), Arc::new(MemUnpushed::new()), clock);
        let app = crate::router(AppState::new(Config { daemon: Some(daemon), github: Some(receiver), ..Config::default() }));
        let files = json!([{"path": "a", "action": "delete", "mode": null, "sha256": null}]);
        let skipped =
            manifest_body(REPOSITORY, files.clone()).replace(r#""skipped":[]"#, r#""skipped":[{"path":"b","reason":"over 4 MiB"}]"#);
        for (body, checking) in [
            (manifest_body(REPOSITORY, files.clone()), true),
            (manifest_body(REPOSITORY, json!([])), false),
            (skipped, false),
            (manifest_body("o/other", files), false),
        ] {
            let answer = app.clone().oneshot(request("POST", "/daemon/changes", &body, Some("secret"))).await.expect("answer");
            let bytes = axum::body::to_bytes(answer.into_body(), 1 << 10).await.expect("body");
            let answer: Value = serde_json::from_slice(&bytes).expect("JSON");
            assert_eq!((&answer["accepted"], &answer["checking"]), (&json!(true), &json!(checking)), "{body}");
        }
    }

    fn request(method: &str, path: &str, body: &str, token: Option<&str>) -> axum::http::Request<Body> {
        let mut builder = axum::http::Request::builder().method(method).uri(path);
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        builder.header("content-type", "application/json").body(Body::from(body.to_owned())).expect("request")
    }

    #[tokio::test]
    async fn every_route_asks_for_the_token_before_the_body() {
        let app = app();
        for path in ["/daemon/blobs/missing", "/daemon/changes"] {
            for token in [None, Some("wrong")] {
                let resp = app.clone().oneshot(request("POST", path, "not json", token)).await.expect("response");
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path} token {token:?}");
            }
        }
        let resp = app
            .clone()
            .oneshot(request("POST", "/daemon/blobs/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "body", None))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_good_token_reaches_the_handlers() {
        let app = app();
        let body = json!({"hashes": ["a".repeat(64)]}).to_string();
        let resp = app.clone().oneshot(request("POST", "/daemon/blobs/missing", &body, Some("secret"))).await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_bad_hash_is_refused_and_an_oversized_body_is_413() {
        let app = app();
        let bad = json!({"hashes": ["not-a-hash"]}).to_string();
        let resp = app.clone().oneshot(request("POST", "/daemon/blobs/missing", &bad, Some("secret"))).await.expect("response");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // A body over 64 KiB is refused as too large before it is parsed.
        let long = format!("{{\"hashes\":[\"{}\"]}}", "a".repeat(MAX_MISSING_JSON));
        let resp = app.clone().oneshot(request("POST", "/daemon/blobs/missing", &long, Some("secret"))).await.expect("response");
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE, "a body over the cap is 413");
    }

    #[tokio::test]
    async fn the_daemon_token_has_no_readable_debug() {
        assert_eq!(format!("{:?}", DaemonToken::new("secret".into())), "DaemonToken(..)");
        assert!(DaemonToken::new("secret".into()).verify(b"secret"));
        assert!(!DaemonToken::new("secret".into()).verify(b"secre"));
    }

    #[tokio::test]
    async fn a_change_naming_a_missing_blob_is_422_and_replay_is_idempotent() {
        let (app, _clock) = store_app();
        let hash = "c".repeat(64);
        let body = manifest_body("o/r", json!([{"path": "f", "action": "upsert", "mode": "100644", "sha256": hash}]));
        // The blob isn't stored, so the change is refused.
        let resp = app.clone().oneshot(request("POST", "/daemon/changes", &body, Some("secret"))).await.expect("response");
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "a missing blob is 422");

        // Upload the blob, then the change records and replays as the same id.
        let bytes = vec![b'x'; 4];
        let real_hash = hex(&crate::unpushed::sha256(&bytes));
        let put_path = format!("/daemon/blobs/{real_hash}?repository=o/r");
        let resp =
            app.clone().oneshot(request("POST", &put_path, &String::from_utf8_lossy(&bytes), Some("secret"))).await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);

        let body = manifest_body("o/r", json!([{"path": "f", "action": "upsert", "mode": "100644", "sha256": real_hash}]));
        let first = app.clone().oneshot(request("POST", "/daemon/changes", &body, Some("secret"))).await.expect("response");
        assert_eq!(first.status(), StatusCode::OK);
        let first_id = axum::body::to_bytes(first.into_body(), usize::MAX).await.expect("body");
        let again = app.clone().oneshot(request("POST", "/daemon/changes", &body, Some("secret"))).await.expect("response");
        let again_id = axum::body::to_bytes(again.into_body(), usize::MAX).await.expect("body");
        assert_eq!(first_id, again_id, "the same manifest replays as the same id");
    }

    #[tokio::test]
    async fn a_wrong_path_hash_is_400_and_a_mismatched_blob_is_422() {
        let (app, _clock) = store_app();
        let resp = app.clone().oneshot(request("POST", "/daemon/blobs/not-hex", "bytes", Some("secret"))).await.expect("response");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "a bad path hash is 400");
        let resp = app
            .clone()
            .oneshot(request("POST", &format!("/daemon/blobs/{}?repository=o/r", "a".repeat(64)), "bytes", Some("secret")))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "bytes whose SHA-256 isn't the hash are 422");
    }

    #[tokio::test]
    async fn the_daemon_routes_are_rate_limited() {
        let (app, _clock) = store_app();
        let body = json!({"hashes": []}).to_string();
        // The bucket holds a burst of 20 and never refills on a fake clock.
        let mut limited = None;
        for n in 0..=BURST {
            let resp = app.clone().oneshot(request("POST", "/daemon/blobs/missing", &body, Some("secret"))).await.expect("response");
            if resp.status() == StatusCode::TOO_MANY_REQUESTS {
                limited = Some(n);
                break;
            }
        }
        assert!(limited.is_some(), "after the burst, a request is 429");
    }

    #[tokio::test]
    async fn a_blob_with_a_secret_is_quarantined_by_reference_and_never_stored() {
        let (app, store, _clock) = scanned_app(Arc::new(Erk));
        let key = fake_key();
        let bytes = format!("key = {key}\n").into_bytes();
        let hash = hex(&crate::unpushed::sha256(&bytes));
        let path = format!("/daemon/blobs/{hash}?repository=o/r");
        let resp = app.clone().oneshot(request("POST", &path, &String::from_utf8_lossy(&bytes), Some("secret"))).await.expect("response");
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let answer = body_text(resp).await;
        assert!(answer.contains("\"quarantined\""), "{answer}");
        assert!(!answer.contains(&key), "the answer holds no key: {answer}");

        assert_eq!(store.missing(std::slice::from_ref(&hash)).await.expect("missing"), vec![hash.clone()], "the blob isn't stored");
        let rows = store.quarantined().await.expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].repository, "o/r");
        assert_eq!(rows[0].source, format!("blob sha256:{hash}"), "the source is a reference, not the content");
        let report = rows[0].report.as_deref().expect("a report");
        assert_report_v1(report);
        assert!(!report.contains(&key), "the report holds no key: {report}");
        assert_eq!(rows[0].reason, None);

        // The same bytes again: one quarantine row, not two.
        let resp = app.clone().oneshot(request("POST", &path, &String::from_utf8_lossy(&bytes), Some("secret"))).await.expect("response");
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(store.quarantined().await.expect("rows").len(), 1);
    }

    #[tokio::test]
    async fn a_manifest_with_a_secret_in_a_path_is_quarantined_without_the_path() {
        let (app, store, _clock) = scanned_app(Arc::new(Erk));
        let key = fake_key();
        let path = format!("{key}.jsonl");
        let body = manifest_body("o/r", json!([{"path": path, "action": "upsert", "mode": "100644", "sha256": "c".repeat(64)}]));
        let resp = app.clone().oneshot(request("POST", "/daemon/changes", &body, Some("secret"))).await.expect("response");
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "the path names a secret");
        assert!(body_text(resp).await.contains("\"quarantined\""));

        let rows = store.quarantined().await.expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].repository, "o/r");
        assert!(rows[0].source.starts_with("change sha256:"), "{}", rows[0].source);
        let report = rows[0].report.as_deref().expect("a report");
        assert_report_v1(report);
        assert!(!report.contains(&key) && !report.contains(&path), "no path text, no key: {report}");
    }

    #[tokio::test]
    async fn a_scan_that_fails_is_503_and_stores_nothing() {
        let (app, store, _clock) = scanned_app(Arc::new(Failing));
        let bytes = b"harmless".to_vec();
        let hash = hex(&crate::unpushed::sha256(&bytes));
        let path = format!("/daemon/blobs/{hash}?repository=o/r");
        let resp = app.clone().oneshot(request("POST", &path, &String::from_utf8_lossy(&bytes), Some("secret"))).await.expect("response");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "a failed scan is retried, not quarantined");
        assert!(body_text(resp).await.contains("\"scan_failed\""));
        assert_eq!(store.missing(std::slice::from_ref(&hash)).await.expect("missing"), vec![hash], "nothing is stored");
        let rows = store.quarantined().await.expect("rows");
        assert_eq!(rows.len(), 1, "the failure is kept by reference too");
        assert_eq!(rows[0].report, None, "no report for a failed scan");
        assert_eq!(rows[0].reason.as_deref(), Some("injected scan failure"));

        let body = manifest_body("o/r", json!([]));
        let resp = app.clone().oneshot(request("POST", "/daemon/changes", &body, Some("secret"))).await.expect("response");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn a_blob_upload_needs_its_repository() {
        let (app, _store, _clock) = scanned_app(Arc::new(Erk));
        let hash = hex(&crate::unpushed::sha256(b"bytes"));
        for path in [format!("/daemon/blobs/{hash}"), format!("/daemon/blobs/{hash}?repository=not-a-repo")] {
            let resp = app.clone().oneshot(request("POST", &path, "bytes", Some("secret"))).await.expect("response");
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
        }
    }

    thread_local! {
        static LOG: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    struct ThisThread;

    impl std::io::Write for ThisThread {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            LOG.with_borrow_mut(|log| log.extend_from_slice(bytes));
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Keeps what this thread logs, for that thread: the subscriber is the whole process's.
    fn keep_logs() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let subscriber = tracing_subscriber::fmt().with_max_level(tracing::Level::TRACE).with_writer(|| ThisThread).finish();
            tracing::subscriber::set_global_default(subscriber).expect("the only one");
            tracing::callsite::rebuild_interest_cache();
        });
    }

    #[test]
    fn the_owner_alert_is_rate_limited_and_holds_no_secret() {
        keep_logs();
        let fake = mek_core::clock::Fake::default();
        let clock: mek_core::clock::SharedClock = Arc::new(fake.clone());
        let daemon = Daemon::new(DaemonToken::new("secret".into()), Arc::new(MemUnpushed::new()), clock);
        let key = fake_key();
        let report = erk_scan::Scanner::default().scan(format!("x {key}").as_bytes()).expect("scans").report;
        let placeholder = report.findings()[0].placeholder().as_str().to_owned();

        for _ in 0..=ALERT_BURST {
            daemon.alert("o/r", "blob sha256:aa", &Alert::Findings(&report));
        }
        let log = String::from_utf8(LOG.take()).expect("text");
        assert_eq!(
            log.matches("quarantined content").count(),
            usize::try_from(ALERT_BURST).expect("burst"),
            "the burst logs, repeats don't: {log}"
        );
        assert!(!log.contains(&key), "no key in the alert: {log}");
        assert!(!log.contains(&placeholder), "no placeholder in the alert: {log}");
        assert!(log.contains("o/r") && log.contains("blob sha256:aa"), "it names the repo and the source: {log}");

        fake.advance(Duration::from_secs(60));
        daemon.alert("o/r", "blob sha256:aa", &Alert::Findings(&report));
        assert_eq!(String::from_utf8(LOG.take()).expect("text").matches("quarantined content").count(), 1, "one refills after a minute");
    }
}
