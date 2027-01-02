//! `POST /daemon/local/{owner}/{repo}/pulls/{number}`: a job's answer from the owner's own machine, as a reseetz
//! check receipt (mek#46; docs/design.md, "Answers from the owner's machine"). The body is the receipt's bytes.
//!
//! In order, before anything is stored: the daemon's token, the rate limit, the size, the receipt's own checks
//! (its strict format and its signature, `reseetz_receipt::check`), a signer the server lists
//! (`MEK_LOCAL_SIGNERS`), the same key's signature over the pull request ([`PULL_SIGNATURE`], [`pull_message`]: the
//! receipt doesn't name it, so without this a receipt could be replayed to another one, mek#432), and the repository
//! in the path being the one the receipt names. The answer is kept for that pull request only (`mek_runs::Store::report_local`), and a job takes it only where the change trusts local
//! answers. Nothing in a receipt is free text but the check's name, a short printable word, so it isn't scanned.

use crate::daemon;
use crate::error::ApiError;
use crate::state::AppState;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use mek_github::packages::SettingsPackages;
use mek_github::trust::Trust;
use reseetz_receipt::check::{CheckReceipt, MAX_CHECK_RECEIPT_BYTES};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;

/// The header with the signature of the receipt's key over [`pull_message`], as 128 hex digits.
pub const PULL_SIGNATURE: &str = "mek-pull-signature";

/// What [`PULL_SIGNATURE`] signs: a domain of its own, so it is never read as a receipt's signature, the pull request's
/// number as 8 bytes, the highest first, and the SHA-256 of the receipt's bytes, which name the repository.
pub fn pull_message(number: u64, receipt: &[u8]) -> Vec<u8> {
    let mut message = b"mek-local-pull/1\0".to_vec();
    message.extend(number.to_be_bytes());
    message.extend(ring::digest::digest(&ring::digest::SHA256, receipt).as_ref());
    message
}

/// Exactly `N` bytes as hex digits: no sign, no odd digit read as a byte of its own.
fn from_hex<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) || !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> =
        hex.as_bytes().chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()).collect();
    bytes?.try_into().ok()
}

/// A key whose check receipts count, and whose it is: the owner (`owner`) or one of their agents (owner,
/// 2026-12-19). The name is shown in the job's check, so it is a short word: `a-z`, `0-9` and `-`, at most 32.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signer {
    pub name: String,
    pub key: [u8; 32],
}

/// The keys whose check receipts count, and where answers are kept.
pub struct LocalIntake {
    signers: Vec<Signer>,
    runs: Arc<dyn mek_runs::Store>,
    settings: Option<(Arc<dyn Trust>, SettingsPackages)>,
}

impl LocalIntake {
    /// With no signer, nothing would ever count: that is `None` at the caller.
    pub fn new(signers: Vec<Signer>, runs: Arc<dyn mek_runs::Store>) -> Self {
        LocalIntake { signers, runs, settings: None }
    }

    /// Reads what a repository's jobs take from the settings that the worker reads. Without them no answer is said to count.
    #[must_use]
    pub fn with_settings(mut self, trust: Arc<dyn Trust>, packages: SettingsPackages) -> Self {
        self.settings = Some((trust, packages));
        self
    }

    /// Entries separated by commas or white space, each `name=key` or a bare key (named `owner`); a key is an
    /// Ed25519 public key as exactly 64 hex digits. `None` if any entry isn't one, or a name or key comes twice.
    pub fn parse_signers(text: &str) -> Option<Vec<Signer>> {
        let good_name =
            |name: &str| (1..=32).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        let one = |entry: &str| -> Option<Signer> {
            let (name, hex) = entry.split_once('=').unwrap_or(("owner", entry));
            good_name(name).then_some(())?;
            Some(Signer { name: name.to_owned(), key: from_hex(hex)? })
        };
        let signers: Vec<Signer> =
            text.split(|c: char| c == ',' || c.is_whitespace()).filter(|part| !part.is_empty()).map(one).collect::<Option<_>>()?;
        let names: std::collections::BTreeSet<&str> = signers.iter().map(|s| s.name.as_str()).collect();
        let keys: std::collections::BTreeSet<[u8; 32]> = signers.iter().map(|s| s.key).collect();
        (names.len() == signers.len() && keys.len() == signers.len()).then_some(signers)
    }
}

/// What has to hold for an answer to count, as `mek check` asks before it runs a job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Terms {
    /// The name of the key asked about, if it is listed.
    pub signer: Option<String>,
    /// Whether mek has a run of the repository, without which it takes no receipt.
    pub known: bool,
    /// Whether the repository's `trust` setting is `local`.
    pub trust: bool,
    /// [`mek_github::local::tools`] of this mek.
    pub tools: String,
    /// The `packages` setting, a fact of each job's inputs; `None` when it isn't set.
    pub packages: Option<String>,
}

/// `GET /daemon/local/{owner}/{repo}/keys/{key}`: the [`Terms`] for answers signed with the public key `key`.
pub(crate) async fn terms(
    State(state): State<AppState>,
    Path((owner, repo, key)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(intake) = &state.0.local else { return ApiError::not_found().into_response() };
    let daemon = match daemon::authorize(&state, &headers) {
        Ok(daemon) => daemon,
        Err(response) => return response,
    };
    if !daemon.limiter.allow() {
        return daemon::rate_limited();
    }
    let Some(key) = from_hex::<32>(&key) else {
        return daemon::malformed("the key is an Ed25519 public key as 64 hex digits");
    };
    let name = format!("{owner}/{repo}").to_ascii_lowercase();
    let known = match intake.runs.history(Some(&name), None, 1).await {
        Ok(runs) => !runs.is_empty(),
        Err(error) => return store_failed(&error),
    };
    let (mut trust, mut packages) = (false, None);
    // Of a repository that mek has run nothing for, nothing more is said.
    if let Some((reads_trust, reads_packages)) = intake.settings.as_ref().filter(|_| known) {
        match tokio::try_join!(reads_trust.local(&name), reads_packages.named(&name)) {
            Ok((local, named)) => (trust, packages) = (local, named.map(|named| mek_core::packages::text(&named))),
            Err(error) => {
                tracing::warn!(%error, "local answers: the settings store failed");
                return ApiError::internal("the settings store failed; see the log").into_response();
            }
        }
    }
    let signer = intake.signers.iter().find(|signer| signer.key == key).map(|signer| signer.name.clone());
    Json(Terms { signer, known, trust, tools: mek_github::local::tools(), packages }).into_response()
}

/// `POST /daemon/local/{owner}/{repo}/pulls/{number}`.
pub(crate) async fn report(
    State(state): State<AppState>,
    Path((owner, repo, pull)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(intake) = &state.0.local else { return ApiError::not_found().into_response() };
    let daemon = match daemon::authorize(&state, &headers) {
        Ok(daemon) => daemon,
        Err(response) => return response,
    };
    if !daemon.limiter.allow() {
        return daemon::rate_limited();
    }
    let Some(number) = mek_ux::wire::github_number(&pull) else {
        return daemon::malformed("a pull request is `gh-N`, from 1");
    };
    if daemon::content_length(&headers).is_some_and(|length| length > MAX_CHECK_RECEIPT_BYTES) {
        return daemon::too_large("the check receipt");
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_CHECK_RECEIPT_BYTES).await else {
        return daemon::too_large("the check receipt");
    };
    let receipt = match CheckReceipt::parse(&bytes) {
        Ok(receipt) => receipt,
        Err(reseetz_receipt::Error::BadSignature) => return daemon::unprocessable("the signature doesn't verify with the receipt's key"),
        Err(error) => return daemon::malformed(format!("not a check receipt: {error}")),
    };
    let Some(signer) = intake.signers.iter().find(|signer| signer.key == receipt.signer) else {
        return ApiError::new(StatusCode::FORBIDDEN, "unknown_signer", "the receipt's key isn't one whose answers count here")
            .into_response();
    };
    let signature = headers.get(PULL_SIGNATURE).and_then(|value| from_hex::<64>(value.to_str().ok()?));
    let Some(pull_signature) = signature
        .filter(|signature| UnparsedPublicKey::new(&ED25519, receipt.signer).verify(&pull_message(number, &bytes), signature).is_ok())
    else {
        return daemon::unprocessable(format!("{PULL_SIGNATURE} isn't the receipt's key's signature over this pull request"));
    };
    let name = format!("{owner}/{repo}").to_ascii_lowercase();
    if receipt.body.repository != name {
        return daemon::unprocessable(format!("the receipt is for {}, not {name}", receipt.body.repository));
    }
    let known = match intake.runs.history(Some(&name), None, 1).await {
        Ok(runs) => runs.into_iter().next().map(|(run, _)| run.about.repository),
        Err(error) => return store_failed(&error),
    };
    let Some(repository) = known else {
        return daemon::unprocessable(format!("mek has no run of {name} yet, so it doesn't know the repository"));
    };
    let (outcome, said) = if receipt.body.passed() { (mek_runs::Outcome::Passed, "passed") } else { (mek_runs::Outcome::Failed, "failed") };
    let seconds = receipt.body.elapsed_ns / 1_000_000_000;
    let summary = format!("`{}` {said} on a machine of {}'s in {seconds} s.", receipt.body.check, signer.name);
    let value = json!({"local": true, "check": receipt.body.check, "signer": signer.name});
    let answer = match mek_runs::Answer::new(outcome, value, &summary) {
        Ok(answer) => answer,
        Err(error) => return daemon::malformed(error.to_string()),
    };
    let local = mek_runs::LocalAnswer {
        repository,
        scope: mek_runs::Scope::Pull(number),
        inputs: mek_runs::Inputs::from_digest(receipt.body.subject),
        signer: receipt.signer,
        receipt: bytes.to_vec(),
        pull_signature,
        answer,
    };
    match intake.runs.report_local(&local).await {
        Ok(id) => Json(json!({"id": id})).into_response(),
        Err(mek_runs::Error::Refused(why)) => daemon::unprocessable(why),
        Err(error) => store_failed(&error),
    }
}

fn store_failed(error: &mek_runs::Error) -> Response {
    tracing::warn!(error = %error, "local answers: the run store failed");
    ApiError::internal("the run store failed; see the log").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use crate::daemon::{Daemon, DaemonToken};
    use mek_runs::{Call, Commit, Inputs, NewRun, Opened, Repository, Scope, Source};
    use reseetz_receipt::check::{CheckBody, OUTCOME_FAILED, OUTCOME_PASSED};
    use ring::signature::{Ed25519KeyPair, KeyPair as _};
    use serde_json::Value;
    use tower::ServiceExt as _;

    const NAME: &str = "Tinkworks/Simee";

    fn key(seed: u8) -> (Ed25519KeyPair, [u8; 32]) {
        let pair = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).expect("a key");
        let public = pair.public_key().as_ref().try_into().expect("32 bytes");
        (pair, public)
    }

    fn format_inputs() -> Inputs {
        Inputs::new("format", &Value::Null, [("mek", "local-test")], [])
    }

    fn format_call() -> Call {
        Call::new("format", Value::Null, true, Some(format_inputs())).expect("a call")
    }

    fn receipt(seed: u8, repository: &str, subject: [u8; 32], outcome: u64) -> Vec<u8> {
        let (pair, public) = key(seed);
        let body = CheckBody {
            repository: repository.to_owned(),
            subject,
            check: "format".to_owned(),
            outcome,
            started_ns: 1,
            elapsed_ns: 3_000_000_000,
            log: [5; 32],
        };
        let signed = CheckReceipt::build(&body, public, |message| pair.sign(message).as_ref().try_into().expect("64 bytes"));
        signed.expect("a receipt").encode()
    }

    /// A router with the owner's key `1` listed, and a store that has one open run of pull request 1.
    async fn app() -> (axum::Router, Arc<dyn mek_runs::Store>, mek_runs::Held) {
        let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::Fake::default());
        let runs: Arc<dyn mek_runs::Store> = Arc::new(mek_runs::MemStore::with_clock(clock.clone()));
        let boot = runs.boot().await.expect("boot");
        let about = NewRun {
            repository: Repository { id: 42, name: NAME.to_owned() },
            scope: Scope::Pull(1),
            files: Commit::new(&"ab".repeat(20)).expect("a commit"),
            head: None,
            round: 1,
        };
        let Opened::New(held) = runs.open(boot, &about).await.expect("open") else { panic!("a new run") };
        let store = Arc::new(crate::unpushed::MemUnpushed::new());
        let daemon = Daemon::new(DaemonToken::new("secret".into()), store, clock.clone());
        let local = LocalIntake::new(vec![Signer { name: "owner".into(), key: key(1).1 }], runs.clone());
        let state = AppState::new(Config { daemon: Some(daemon), local: Some(local), clock, ..Config::default() });
        (crate::router(state), runs, held)
    }

    /// The key `seed`'s signature over pull request `number` and `receipt`, as the header has it.
    fn pull_signature(seed: u8, number: u64, receipt: &[u8]) -> String {
        key(seed).0.sign(&pull_message(number, receipt)).as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Posts `body`, signed by the key `1` for the pull request in `path`.
    async fn post(app: &axum::Router, path: &str, body: Vec<u8>, token: Option<&str>) -> (StatusCode, Value) {
        let number = mek_ux::wire::github_number(path.rsplit('/').next().expect("a number")).unwrap_or(0);
        let signature = pull_signature(1, number, &body);
        post_signed(app, path, body, token, Some(&signature)).await
    }

    async fn post_signed(
        app: &axum::Router,
        path: &str,
        body: Vec<u8>,
        token: Option<&str>,
        signature: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = axum::http::Request::builder().method("POST").uri(path);
        if let Some(signature) = signature {
            request = request.header(PULL_SIGNATURE, signature);
        }
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = app.clone().oneshot(request.body(Body::from(body)).expect("request")).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 16).await.expect("body");
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    const PATH: &str = "/daemon/local/tinkworks/simee/pulls/gh-1";

    #[tokio::test]
    async fn a_listed_signers_receipt_answers_a_trusting_job_of_its_pull_request() {
        let (app, runs, held) = app().await;
        let subject = format_inputs().digest();
        let (status, body) = post(&app, PATH, receipt(1, "tinkworks/simee", subject, OUTCOME_PASSED), Some("secret")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let id = body["id"].clone();
        let again = post(&app, PATH, receipt(1, "tinkworks/simee", subject, OUTCOME_PASSED), Some("secret")).await;
        assert_eq!(again, (StatusCode::OK, json!({"id": id})), "the same receipt again is the same answer");

        let job = runs.call(held, &format_call().trusting_local()).await.expect("call");
        assert_eq!(job.source(), Source::Local);
        let answer = job.answer.expect("an answer");
        assert_eq!(answer.outcome, mek_runs::Outcome::Passed);
        assert_eq!(answer.summary, "`format` passed on a machine of owner's in 3 s.");
    }

    #[tokio::test]
    async fn the_token_comes_before_the_body() {
        let (app, _, _) = app().await;
        for token in [None, Some("wrong")] {
            let (status, _) = post(&app, PATH, b"not a receipt".to_vec(), token).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?}");
        }
    }

    #[tokio::test]
    async fn what_isnt_a_listed_signers_receipt_for_this_repository_is_refused() {
        let (app, _, _) = app().await;
        let subject = [9; 32];
        let mut forged = receipt(1, "tinkworks/simee", subject, OUTCOME_PASSED);
        let last = forged.len() - 1;
        forged[last] ^= 1;
        let cases = [
            ("not a receipt", PATH, b"not a receipt".to_vec(), StatusCode::BAD_REQUEST),
            ("a bad signature", PATH, forged, StatusCode::UNPROCESSABLE_ENTITY),
            ("a key not listed", PATH, receipt(2, "tinkworks/simee", subject, OUTCOME_PASSED), StatusCode::FORBIDDEN),
            ("another repository", PATH, receipt(1, "tinkworks/other", subject, OUTCOME_PASSED), StatusCode::UNPROCESSABLE_ENTITY),
            (
                "a repository with no run",
                "/daemon/local/tinkworks/other/pulls/1",
                receipt(1, "tinkworks/other", subject, OUTCOME_PASSED),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "pull request 0",
                "/daemon/local/tinkworks/simee/pulls/0",
                receipt(1, "tinkworks/simee", subject, OUTCOME_PASSED),
                StatusCode::BAD_REQUEST,
            ),
            ("too large", PATH, vec![0; MAX_CHECK_RECEIPT_BYTES + 1], StatusCode::PAYLOAD_TOO_LARGE),
        ];
        for (case, path, body, want) in cases {
            let (status, body) = post(&app, path, body, Some("secret")).await;
            assert_eq!(status, want, "{case}: {body}");
        }
    }

    /// A `mek check` from before `gh-` sends the bare number.
    #[tokio::test]
    async fn the_bare_number_of_before_still_takes_an_answer() {
        let (app, _, _) = app().await;
        let body = receipt(1, "tinkworks/simee", format_inputs().digest(), OUTCOME_PASSED);
        let (status, said) = post(&app, "/daemon/local/tinkworks/simee/pulls/1", body, Some("secret")).await;
        assert_eq!(status, StatusCode::OK, "{said}");
    }

    /// The receipt is the same for every pull request (mek#432): only its key says which one it is for.
    #[tokio::test]
    async fn a_receipt_counts_only_for_the_pull_request_its_key_signed() {
        let (app, _, _) = app().await;
        let body = receipt(1, "tinkworks/simee", format_inputs().digest(), OUTCOME_PASSED);
        let good = pull_signature(1, 1, &body);
        let other = receipt(1, "tinkworks/simee", [9; 32], OUTCOME_PASSED);
        for (case, signature) in [
            ("none", None),
            ("another pull request's", Some(pull_signature(1, 2, &body))),
            ("another key's", Some(pull_signature(2, 1, &body))),
            ("another receipt's", Some(pull_signature(1, 1, &other))),
            ("cut short", Some(good[..126].to_owned())),
            ("no hex", Some("zz".repeat(64))),
        ] {
            let (status, said) = post_signed(&app, PATH, body.clone(), Some("secret"), signature.as_deref()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{case}: {said}");
            assert!(said.to_string().contains(PULL_SIGNATURE), "{case}: {said}");
        }
        // What was refused kept no one from sending it where it belongs.
        let (status, said) = post_signed(&app, PATH, body, Some("secret"), Some(&good)).await;
        assert_eq!(status, StatusCode::OK, "{said}");
    }

    /// What a client has to sign, byte for byte.
    #[test]
    fn the_message_over_a_pull_request_stays_as_it_is() {
        let message = pull_message(258, b"abc");
        let sha256_of_abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(message[..17], *b"mek-local-pull/1\0");
        assert_eq!(message[17..25], [0, 0, 0, 0, 0, 0, 1, 2]);
        assert_eq!(Some(&message[25..]), from_hex::<32>(sha256_of_abc).as_ref().map(<[u8; 32]>::as_slice));
    }

    #[tokio::test]
    async fn a_failed_check_is_kept_but_never_answers_a_job() {
        let (app, runs, held) = app().await;
        let subject = format_inputs().digest();
        let (status, body) = post(&app, PATH, receipt(1, "tinkworks/simee", subject, OUTCOME_FAILED), Some("secret")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let job = runs.call(held, &format_call().trusting_local()).await.expect("call");
        assert_eq!(job.answer, None);
    }

    #[tokio::test]
    async fn the_terms_are_those_the_worker_goes_by() {
        use mek_settings::store::{Actor, MemStore, Scope as On, Store as _, Write};
        let (_, runs, _) = app().await;
        let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::Fake::default());
        let settings = Arc::new(MemStore::new());
        let daemon = Daemon::new(DaemonToken::new("secret".into()), Arc::new(crate::unpushed::MemUnpushed::new()), clock.clone());
        let local = LocalIntake::new(vec![Signer { name: "owner".into(), key: key(1).1 }], runs)
            .with_settings(Arc::new(mek_github::trust::SettingsTrust::new(settings.clone())), SettingsPackages::new(settings.clone()));
        let app = crate::router(AppState::new(Config { daemon: Some(daemon), local: Some(local), clock, ..Config::default() }));
        let hex = |seed| key(seed).1.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let ask = async |repository: &str, key: &str, token: &str| {
            let request = axum::http::Request::builder()
                .uri(format!("/daemon/local/{repository}/keys/{key}"))
                .header("authorization", format!("Bearer {token}"));
            let response = app.clone().oneshot(request.body(Body::empty()).expect("request")).await.expect("response");
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 16).await.expect("body");
            (status, serde_json::from_slice::<Terms>(&bytes).ok())
        };
        let want = Terms { signer: Some("owner".into()), known: true, trust: false, tools: mek_github::local::tools(), packages: None };
        assert_eq!(ask("Tinkworks/simee", &hex(1), "secret").await, (StatusCode::OK, Some(want.clone())));
        for (setting, value) in [(mek_settings::Key::Trust, "local"), (mek_settings::Key::Packages, "nasm")] {
            let on = On::repository("tinkworks", "simee").expect("a repository");
            settings
                .write(&Write::set(on, setting, value, Actor::new("owner").expect("an actor"), 1).expect("a write"))
                .await
                .expect("stored");
        }
        let trusted = Terms { signer: None, trust: true, packages: Some("nasm".into()), ..want.clone() };
        assert_eq!(ask("tinkworks/simee", &hex(2), "secret").await, (StatusCode::OK, Some(trusted)));
        let unknown = Terms { known: false, ..want };
        assert_eq!(ask("tinkworks/other", &hex(1), "secret").await, (StatusCode::OK, Some(unknown)));
        assert_eq!(ask("tinkworks/simee", "zz", "secret").await.0, StatusCode::BAD_REQUEST);
        assert_eq!(ask("tinkworks/simee", &hex(1), "wrong").await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn without_an_intake_the_route_is_not_there() {
        let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::Fake::default());
        let daemon = Daemon::new(DaemonToken::new("secret".into()), Arc::new(crate::unpushed::MemUnpushed::new()), clock);
        let app = crate::router(AppState::new(Config { daemon: Some(daemon), ..Config::default() }));
        let (status, _) = post(&app, PATH, receipt(1, "tinkworks/simee", [9; 32], OUTCOME_PASSED), Some("secret")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn signers_are_named_hex_keys_separated_by_commas_or_space() {
        let (a, b) = (key(1).1, key(2).1);
        let hex = |k: [u8; 32]| k.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let signer = |name: &str, key| Signer { name: name.to_owned(), key };
        let both = LocalIntake::parse_signers(&format!("{}, agent-1={}\n", hex(a), hex(b)));
        assert_eq!(both, Some(vec![signer("owner", a), signer("agent-1", b)]));
        assert_eq!(LocalIntake::parse_signers(""), Some(vec![]));
        let odd = &hex(a)[1..];
        let signed = format!("+{}", &hex(a)[1..]);
        let twice = format!("{} x={}", hex(a), hex(a));
        let same_name = format!("x={} x={}", hex(a), hex(b));
        let upper = format!("Agent={}", hex(a));
        let empty = format!("={}", hex(a));
        let long = format!("{}={}", "a".repeat(33), hex(a));
        for bad in ["zz", "abc", &hex(a)[2..], odd, &signed, &format!("{}00", hex(a)), "é", &twice, &same_name, &upper, &empty, &long] {
            assert_eq!(LocalIntake::parse_signers(bad), None, "{bad}");
        }
    }
}
