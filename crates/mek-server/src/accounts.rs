//! People's accounts (owner, 2026-12-18; docs/accounts.md): sign-up and sign-in with an email address
//! and a password, and a session in a cookie.
//!
//! - `POST /api/account/signup` with `{"email": "...", "password": "..."}`: 202, the same whether or not
//!   the address had an account.
//! - `POST /api/account/signin`, the same body: 200 with the account and a session cookie, or 401 that
//!   says only that the address or the password is wrong.
//! - `POST /api/account/signout`: 204, and the cookie is cleared.
//! - `GET /api/account`: the signed-in account, or 401.
//! - `POST /api/account/verify`, `/verify/resend`, `/reset/start` and `/reset`: the links mek mails, to
//!   verify the address and to reset the password (docs/accounts.md).
//! - `GET /api/account/sessions`, `POST /api/account/sessions/end` and `/sessions/end-others`: where the
//!   account is signed in, and ending those sessions; `GET /api/account/events`: its security log;
//!   `POST /api/account/delete`: deleting it (docs/accounts.md).
//! - `GET /api/account/passkeys`, `POST /api/account/passkeys/options`, `/add` and `/remove`, and
//!   `POST /api/account/passkey/challenge` and `/signin`: passkeys; `/signin/code` and `/sudo` take one's
//!   answer too.
//! - `GET /api/account/app-sessions` and `POST /api/account/app-sessions/{id}`: the app's windows, kept for the
//!   account (`sessions`, docs/sessions.md).
//!
//! The session is the cookie [`COOKIE`]: `__Host-`, `Secure`, `HttpOnly`, `SameSite=Lax`, so no script
//! reads it and no other site sends it with a change. Every `POST` needs `Content-Type:
//! application/json` and an `Origin` that is this server's own; nothing here answers another site's
//! preflight, so the browser stops a cross-site one first. Every answer is `Cache-Control: no-store`.
//! The routes and the pages over them are there only with `MEK_ACCOUNTS` set (apps/mek `serve`): `on` for
//! admins signed in through Cloudflare Access (`access`), and not at all without Access; `open` for anyone.
#![deny(clippy::arithmetic_side_effects)]

use crate::error::ApiError;
use crate::requests::client_ip;
use crate::sessions::{self, Owner, Sessions};
use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, Request as HttpRequest, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use mek_accounts::passkeys::{Asker, CreationOptions, RequestOptions};
use mek_accounts::service::network;
use mek_accounts::store::Passkey;
use mek_accounts::webauthn::{Assertion, Registration};
use mek_accounts::{Account, Accounts, Refused, SignIn, SignedIn};
use mek_ux::term::Term;
use serde_json::json;
use std::sync::Arc;

/// The session cookie's name. `__Host-`: the browser keeps it only from HTTPS, for this host alone and
/// the whole path.
pub const COOKIE: &str = "__Host-mek_session";

/// The longest body: a passkey's answer, which may carry an attestation statement mek doesn't ask for.
const MAX_JSON: usize = 16 * 1024;

/// The routes' state.
pub struct AccountsApi {
    accounts: Arc<Accounts>,
    /// Where the app's windows are kept. `None`: their routes answer 404.
    windows: Option<Arc<dyn Sessions>>,
    behind_proxy: bool,
    open: bool,
}

impl AccountsApi {
    /// Accounts only for admins signed in through Cloudflare Access; without Access they are not served.
    pub fn new(accounts: Arc<Accounts>) -> Self {
        AccountsApi { accounts, windows: None, behind_proxy: false, open: false }
    }

    /// Serves accounts to anyone, whether Access is configured or not (`MEK_ACCOUNTS=open`).
    #[must_use]
    pub fn open(mut self) -> Self {
        self.open = true;
        self
    }

    /// Keeps the app's windows for the signed-in account in `store`, the one `/api/sessions` reads.
    #[must_use]
    pub fn with_sessions(mut self, store: Arc<dyn Sessions>) -> Self {
        self.windows = Some(store);
        self
    }

    pub(crate) fn accounts(&self) -> &Accounts {
        &self.accounts
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    /// Tells networks apart by Fly's `X-Forwarded-For`, as strangers' requests do
    /// (`RequestsApi::behind_proxy`).
    #[must_use]
    pub fn behind_proxy(mut self) -> Self {
        self.behind_proxy = true;
        self
    }
}

fn refuse(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    private(ApiError::new(status, code, message).into_response())
}

/// An answer no cache keeps.
fn private(mut r: Response) -> Response {
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn refused(r: &Refused) -> Response {
    match r {
        Refused::Address(e) => refuse(StatusCode::BAD_REQUEST, "bad_email", e.to_string()),
        Refused::Weak(e) => refuse(StatusCode::BAD_REQUEST, "weak_password", e.to_string()),
        Refused::Wrong => refuse(StatusCode::UNAUTHORIZED, "wrong", r.to_string()),
        Refused::Confirm => refuse(StatusCode::BAD_REQUEST, "confirm", r.to_string()),
        Refused::Code => refuse(StatusCode::UNAUTHORIZED, "wrong_code", r.to_string()),
        Refused::Expired => refuse(StatusCode::UNAUTHORIZED, "expired", r.to_string()),
        Refused::SignedOut => refuse(StatusCode::UNAUTHORIZED, "signed_out", r.to_string()),
        Refused::Sudo => refuse(StatusCode::FORBIDDEN, "sudo", r.to_string()),
        Refused::NotOn => refuse(StatusCode::CONFLICT, "two_factor_off", r.to_string()),
        Refused::NoKey => refuse(StatusCode::NOT_IMPLEMENTED, "no_key", r.to_string()),
        Refused::Link => refuse(StatusCode::BAD_REQUEST, "bad_link", r.to_string()),
        Refused::Passkey => refuse(StatusCode::UNAUTHORIZED, "passkey", r.to_string()),
        Refused::NoPasskeys => refuse(StatusCode::NOT_IMPLEMENTED, "no_passkeys", r.to_string()),
        Refused::TooManyPasskeys(_) => refuse(StatusCode::CONFLICT, "too_many_passkeys", r.to_string()),
        Refused::Slow(wait) => {
            let mut resp = refuse(StatusCode::TOO_MANY_REQUESTS, "slow_down", r.to_string());
            resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(wait.as_secs().max(1)));
            resp
        }
        Refused::Failed(e) => {
            tracing::error!(error = %e, "accounts failed");
            refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "accounts are unavailable; try again")
        }
    }
}

/// The account as the API shows it.
fn shown(a: &Account) -> serde_json::Value {
    json!({ "id": a.id, "email": a.email.as_str(), "verified": a.verified_ms.is_some(), "createdAt": a.created_ms })
}

/// The value of the cookie `name`, if the request has it.
fn presented(headers: &HeaderMap, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(prefix.as_str()).map(str::to_owned))
}

fn set_cookie(r: &mut Response, name: &str, value: &str, max_age: u64) {
    let cookie = format!("{name}={value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age}");
    if let Ok(v) = HeaderValue::try_from(cookie) {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
}

/// Whether `Origin` is this server: the same host and port as the request was sent to.
fn same_origin(headers: &HeaderMap, uri: &http::Uri) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else { return false };
    let Some(authority) = origin.strip_prefix("https://").or_else(|| origin.strip_prefix("http://")) else { return false };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).or_else(|| uri.authority().map(http::uri::Authority::as_str));
    host.is_some_and(|h| h.eq_ignore_ascii_case(authority))
}

/// The checks every `POST` passes first: same origin (403), JSON (415), its size (413). Then the body,
/// as `T` (400); an empty body is `T`'s default.
async fn form<T: serde::de::DeserializeOwned + Default>(request: HttpRequest) -> Result<(http::request::Parts, T), Response> {
    if !same_origin(request.headers(), request.uri()) {
        return Err(refuse(StatusCode::FORBIDDEN, "cross_origin", "send this from mek's own pages"));
    }
    json_body(request).await
}

/// [`form`] without the origin: for the command line, which sends no cookie, so no other site can act
/// for it.
async fn json_body<T: serde::de::DeserializeOwned + Default>(request: HttpRequest) -> Result<(http::request::Parts, T), Response> {
    let (parts, body) = request.into_parts();
    let json = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(';').next().is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json")));
    if !json {
        return Err(refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "not_json", "send `Content-Type: application/json`"));
    }
    let too_large = || refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", format!("the body is over {MAX_JSON} bytes"));
    if crate::daemon::content_length(&parts.headers).is_some_and(|length| length > MAX_JSON) {
        return Err(too_large());
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_JSON).await else { return Err(too_large()) };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok((parts, T::default()));
    }
    match serde_json::from_slice::<T>(&bytes) {
        Ok(sent) => Ok((parts, sent)),
        Err(_) => Err(refuse(StatusCode::BAD_REQUEST, "malformed", "the body isn't what this route takes (docs/accounts.md)")),
    }
}

/// An address and a password.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Credentials {
    email: String,
    password: String,
}

/// A sign-up: an address, a password, and the answer to its question, what the person calls a
/// proposed change (`change-request` or `pull-request`), which they may leave for later.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct SignUp {
    email: String,
    password: String,
    term: Option<String>,
}

/// What the person calls a proposed change.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Pick {
    term: String,
}

fn no_term() -> Response {
    refuse(StatusCode::BAD_REQUEST, "malformed", "`term` is `change-request` or `pull-request`")
}

/// A code, an app's or a recovery code.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Code {
    code: Option<String>,
    /// A passkey's answer instead of a code (`/api/account/passkey/challenge` with `"for": "code"`).
    passkey: Option<Assertion>,
}

/// The proof sudo mode takes: a password, a code, or a passkey's answer.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Proof {
    password: Option<String>,
    code: Option<String>,
    passkey: Option<Assertion>,
}

/// A new passkey, as the browser made it, and its name.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct NewPasskey {
    credential: Registration,
    #[serde(default)]
    name: String,
}

/// A passkey's answer.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Answered {
    credential: Assertion,
}

/// One of the account's passkeys, by its id.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct PasskeyId {
    id: String,
}

/// What a passkey challenge is for.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ChallengeFor {
    #[serde(rename = "for")]
    purpose: String,
}

/// A mailed link's token, and for a reset the new password.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Link {
    token: String,
    password: Option<String>,
}

/// An address.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Address {
    email: String,
}

/// Nothing.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Empty {}

fn network_of(api: &AccountsApi, parts: &http::request::Parts) -> String {
    client_ip(parts, api.behind_proxy).map_or_else(|| "unknown".to_owned(), network)
}

fn malformed() -> Response {
    refuse(StatusCode::BAD_REQUEST, "malformed", "the body is `{\"email\": \"...\", \"password\": \"...\"}`")
}

/// Credentials with both parts given.
fn credentials(sent: Credentials) -> Option<Credentials> {
    (!sent.email.is_empty() || !sent.password.is_empty()).then_some(sent)
}

/// The cookie that holds a sign-in waiting for its code: as the session's, for five minutes.
pub const CHALLENGE: &str = "__Host-mek_challenge";

/// `POST /api/account/signup`.
pub(crate) async fn sign_up(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<SignUp>(request).await {
        Ok((parts, sent)) => (parts, sent),
        Err(r) => return r,
    };
    let term = sent.term;
    let Some(sent) = credentials(Credentials { email: sent.email, password: sent.password }) else { return malformed() };
    let term = match term.as_deref().map(Term::parse) {
        None => None,
        Some(Some(t)) => Some(t),
        Some(None) => return no_term(),
    };
    match api.accounts.sign_up_with(&sent.email, &sent.password, &network_of(api, &parts), term).await {
        Ok(()) => private(
            (
                StatusCode::ACCEPTED,
                Json(json!({ "status": "accepted", "message": "if the address can have an account, it has one now: sign in" })),
            )
                .into_response(),
        ),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/signin`: a session, or with two-factor on 202 and a challenge cookie for
/// `/api/account/signin/code`.
pub(crate) async fn sign_in(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<Credentials>(request).await {
        Ok((parts, sent)) => match credentials(sent) {
            Some(sent) => (parts, sent),
            None => return malformed(),
        },
        Err(r) => return r,
    };
    match api.accounts.sign_in(&sent.email, &sent.password, &network_of(api, &parts)).await {
        Ok(SignIn::Done(signed)) => signed_in(api, &parts, &signed).await,
        Ok(SignIn::Code { challenge }) => {
            let mut r = private((StatusCode::ACCEPTED, Json(json!({ "next": "code" }))).into_response());
            set_cookie(&mut r, CHALLENGE, challenge.reveal(), api.accounts.policy().challenge_life.as_secs());
            r
        }
        Err(r) => refused(&r),
    }
}

/// A new session: the account and its cookie. A challenge cookie goes. Where it signed in from is noted
/// and logged, and the owner mailed for a new browser; a failure there doesn't undo the sign-in.
async fn signed_in(api: &AccountsApi, parts: &http::request::Parts, signed: &SignedIn) -> Response {
    tracing::info!(account = %signed.account.id, "signed in");
    let agent = parts.headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or_default();
    if let Err(error) = api.accounts.signed_in_from(signed, agent, &network_of(api, parts)).await {
        tracing::warn!(%error, account = %signed.account.id, "where a session signed in from wasn't noted");
    }
    let mut r = private(Json(shown(&signed.account)).into_response());
    set_cookie(&mut r, COOKIE, signed.token.reveal(), api.accounts.policy().lifetime.as_secs());
    set_cookie(&mut r, CHALLENGE, "", 0);
    r
}

/// `POST /api/account/signin/code` with `{"code": "..."}`: the second step, with the challenge cookie.
pub(crate) async fn sign_in_code(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<Code>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let challenge = presented(&parts.headers, CHALLENGE).unwrap_or_default();
    let done = match (sent.code, sent.passkey) {
        (Some(code), None) => api.accounts.sign_in_code(&challenge, &code).await,
        (None, Some(passkey)) => api.accounts.sign_in_passkey(&challenge, &passkey).await,
        _ => return refuse(StatusCode::BAD_REQUEST, "malformed", "the body is `{\"code\": \"...\"}` or `{\"passkey\": {...}}`"),
    };
    match done {
        Ok(signed) => signed_in(api, &parts, &signed).await,
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/sudo` with `{"password": "..."}` or `{"code": "..."}`: sudo mode for this session.
pub(crate) async fn sudo(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<Proof>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    let done = match sent.passkey {
        Some(passkey) if sent.password.is_none() && sent.code.is_none() => api.accounts.sudo_passkey(&token, &passkey).await,
        Some(_) => return refuse(StatusCode::BAD_REQUEST, "malformed", "send a password, a code or a passkey: one"),
        None => api.accounts.sudo(&token, sent.password.as_deref(), sent.code.as_deref()).await,
    };
    match done {
        Ok(()) => private(StatusCode::NO_CONTENT.into_response()),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/2fa/totp`: a new secret for an authenticator app, in sudo mode.
pub(crate) async fn totp_start(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, Empty {}) = match form::<Empty>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.totp_start(&token).await {
        Ok(setup) => {
            // The link as a QR code's rows, for the page to draw; an address too long for one leaves it out.
            let qr = mek_accounts::qr::encode(setup.uri.as_bytes()).ok().map(|q| q.rows());
            private(Json(json!({ "secret": setup.secret, "uri": setup.uri, "qr": qr })).into_response())
        }
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/2fa/totp/confirm` with `{"code": "..."}`: two-factor on, and the recovery codes.
pub(crate) async fn totp_confirm(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<Code>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    let Some(code) = sent.code.filter(|_| sent.passkey.is_none()) else {
        return refuse(StatusCode::BAD_REQUEST, "malformed", "the body is `{\"code\": \"...\"}`");
    };
    match api.accounts.totp_confirm(&token, &code).await {
        Ok(codes) => private(Json(json!({ "recoveryCodes": codes })).into_response()),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/2fa/off`: two-factor off, in sudo mode.
pub(crate) async fn two_factor_off(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, Empty {}) = match form::<Empty>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.two_factor_off(&token).await {
        Ok(()) => private(StatusCode::NO_CONTENT.into_response()),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/2fa/recovery`: ten new recovery codes in place of the old, in sudo mode.
pub(crate) async fn recovery_codes(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, Empty {}) = match form::<Empty>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.new_recovery_codes(&token).await {
        Ok(codes) => private(Json(json!({ "recoveryCodes": codes })).into_response()),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/verify` with `{"token": "..."}`, the token after `#` in the mailed link: the
/// address is verified. No session needed: the link is the proof.
pub(crate) async fn verify(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let sent = match form::<Link>(request).await {
        Ok((_, sent)) if sent.password.is_none() => sent,
        Ok(_) => return refuse(StatusCode::BAD_REQUEST, "malformed", "the body is `{\"token\": \"...\"}`"),
        Err(r) => return r,
    };
    match api.accounts.verify(&sent.token).await {
        Ok(()) => private(StatusCode::NO_CONTENT.into_response()),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/verify/resend`: a new link to the signed-in account's address, unless verified.
pub(crate) async fn verify_resend(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, Empty {}) = match form::<Empty>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.resend_verification(&token).await {
        Ok(()) => private(StatusCode::ACCEPTED.into_response()),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/reset/start` with `{"email": "..."}`: 202 whether or not the address has an
/// account; if it has, a reset link is mailed to it.
pub(crate) async fn reset_start(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<Address>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    match api.accounts.reset_start(&sent.email, &network_of(api, &parts)) {
        Ok(()) => private(
            (StatusCode::ACCEPTED, Json(json!({ "status": "accepted", "message": "if the address has an account, a link is on its way" })))
                .into_response(),
        ),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/reset` with `{"token": "...", "password": "..."}`: the new password, and every
/// device signed out. It signs no one in.
pub(crate) async fn reset(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (token, password) = match form::<Link>(request).await {
        Ok((_, Link { token, password: Some(password) })) => (token, password),
        Ok(_) => return refuse(StatusCode::BAD_REQUEST, "malformed", "the body is `{\"token\": \"...\", \"password\": \"...\"}`"),
        Err(r) => return r,
    };
    match api.accounts.reset(&token, &password).await {
        Ok(()) => private(StatusCode::NO_CONTENT.into_response()),
        Err(r) => refused(&r),
    }
}

/// A passkey as the API shows it.
fn shown_passkey(p: &Passkey) -> serde_json::Value {
    json!({ "id": p.id, "name": p.name, "createdAt": p.created_ms, "usedAt": p.used_ms })
}

/// `PublicKeyCredentialCreationOptionsJSON`, for `navigator.credentials.create()`.
fn creation(o: &CreationOptions) -> serde_json::Value {
    json!({ "publicKey": {
        "challenge": o.challenge,
        "rp": { "id": o.rp_id, "name": "mek" },
        "user": { "id": o.user_id, "name": o.user_name, "displayName": o.user_name },
        "pubKeyCredParams": o.algorithms.iter().map(|alg| json!({ "type": "public-key", "alg": alg })).collect::<Vec<_>>(),
        "timeout": o.timeout_ms,
        "excludeCredentials": o.exclude.iter().map(|id| json!({ "type": "public-key", "id": id })).collect::<Vec<_>>(),
        "authenticatorSelection": { "residentKey": "required", "requireResidentKey": true, "userVerification": "required" },
        "attestation": "none",
    }})
}

/// `PublicKeyCredentialRequestOptionsJSON`, for `navigator.credentials.get()`.
fn request_options(o: &RequestOptions) -> serde_json::Value {
    json!({ "publicKey": {
        "challenge": o.challenge,
        "rpId": o.rp_id,
        "allowCredentials": o.allow.iter().map(|id| json!({ "type": "public-key", "id": id })).collect::<Vec<_>>(),
        "userVerification": if o.verify { "required" } else { "preferred" },
        "timeout": o.timeout_ms,
    }})
}

/// `GET /api/account/passkeys`: the signed-in account's passkeys.
pub(crate) async fn passkeys(State(s): State<AppState>, headers: HeaderMap) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let token = presented(&headers, COOKIE).unwrap_or_default();
    match api.accounts.passkeys(&token).await {
        Ok(list) => private(Json(json!({ "passkeys": list.iter().map(shown_passkey).collect::<Vec<_>>() })).into_response()),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/passkeys/options`: what the browser makes a passkey with, in sudo mode.
pub(crate) async fn passkey_options(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, Empty {}) = match form::<Empty>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.passkey_options(&token).await {
        Ok(options) => private(Json(creation(&options)).into_response()),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/passkeys/add` with `{"credential": {...}, "name": "..."}`: the new passkey, in sudo mode.
pub(crate) async fn passkey_add(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<NewPasskey>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.passkey_add(&token, &sent.credential, &sent.name).await {
        Ok(p) => private((StatusCode::CREATED, Json(shown_passkey(&p))).into_response()),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/passkeys/remove` with `{"id": "..."}`, in sudo mode: 204, or 404 for no such passkey.
pub(crate) async fn passkey_remove(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<PasskeyId>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.passkey_remove(&token, &sent.id).await {
        Ok(true) => private(StatusCode::NO_CONTENT.into_response()),
        Ok(false) => refuse(StatusCode::NOT_FOUND, "no_passkey", "the account has no such passkey"),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/passkey/challenge` with `{"for": "signin" | "code" | "sudo"}`: what the browser asks
/// a passkey with: a sign-in without a password, the second step of one with (its challenge cookie), or
/// sudo mode (the session).
pub(crate) async fn passkey_challenge(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<ChallengeFor>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let session = presented(&parts.headers, COOKIE).unwrap_or_default();
    let waiting = presented(&parts.headers, CHALLENGE).unwrap_or_default();
    let network = network_of(api, &parts);
    let asker = match sent.purpose.as_str() {
        "signin" => Asker::Network(&network),
        "code" => Asker::SignIn(&waiting),
        "sudo" => Asker::Session(&session),
        _ => return refuse(StatusCode::BAD_REQUEST, "malformed", "`for` is `signin`, `code` or `sudo`"),
    };
    match api.accounts.passkey_challenge(asker).await {
        Ok(options) => private(Json(request_options(&options)).into_response()),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/passkey/signin` with `{"credential": {...}}`: a session, from a passkey alone.
pub(crate) async fn passkey_sign_in(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<Answered>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    match api.accounts.passkey_sign_in(&sent.credential).await {
        Ok(signed) => signed_in(api, &parts, &signed).await,
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/signout`: ends the cookie's session, if it holds one, and clears the cookie.
pub(crate) async fn sign_out(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let parts = match form::<Empty>(request).await {
        Ok((parts, Empty {})) => parts,
        Err(r) => return r,
    };
    if let Some(token) = presented(&parts.headers, COOKIE)
        && let Err(r) = api.accounts.sign_out(&token).await
    {
        return refused(&r);
    }
    let mut r = private(StatusCode::NO_CONTENT.into_response());
    set_cookie(&mut r, COOKIE, "", 0);
    r
}

/// One of the account's sessions, by the id `/api/account/sessions` shows.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct SessionId {
    id: String,
}

/// The account's address, typed again to delete it.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Confirm {
    confirm: String,
}

/// `GET /api/account/sessions`: the account's sessions, where each signed in from, the asking one marked.
pub(crate) async fn sessions(State(s): State<AppState>, headers: HeaderMap) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let token = presented(&headers, COOKIE).unwrap_or_default();
    match api.accounts.devices(&token).await {
        Ok(list) => {
            let shown: Vec<_> = list
                .iter()
                .map(|d| {
                    json!({
                        "id": d.id,
                        "device": d.agent,
                        "network": d.network,
                        "createdAt": d.created_ms,
                        "seenAt": d.seen_ms,
                        "current": d.current,
                    })
                })
                .collect();
            private(Json(json!({ "sessions": shown })).into_response())
        }
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/sessions/end` with `{"id": "..."}`: 204, or 404 for no such session. Ending the
/// asking one signs it out.
pub(crate) async fn end_session(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<SessionId>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.end_device(&token, &sent.id).await {
        Ok(true) => private(StatusCode::NO_CONTENT.into_response()),
        Ok(false) => refuse(StatusCode::NOT_FOUND, "no_session", "the account has no such session"),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/sessions/end-others`: every session but the asking one ends; how many did.
pub(crate) async fn end_other_sessions(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, Empty {}) = match form::<Empty>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.end_other_devices(&token).await {
        Ok(ended) => private(Json(json!({ "ended": ended })).into_response()),
        Err(r) => refused(&r),
    }
}

/// `GET /api/account/events`: the account's security log, newest first.
pub(crate) async fn events(State(s): State<AppState>, headers: HeaderMap) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let token = presented(&headers, COOKIE).unwrap_or_default();
    match api.accounts.security_log(&token).await {
        Ok(list) => {
            let shown: Vec<_> = list
                .iter()
                .map(|e| {
                    let (kind, network) = (e.kind.as_str(), &e.network);
                    json!({ "at": e.at_ms, "kind": kind, "network": network, "device": e.agent, "count": e.count, "first": e.first_ms })
                })
                .collect();
            private(Json(json!({ "events": shown })).into_response())
        }
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/delete` with `{"confirm": "<the account's address>"}`, in sudo mode: the account
/// and everything kept for it go, and the cookie is cleared.
pub(crate) async fn delete(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<Confirm>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.delete_account(&token, &sent.confirm).await {
        Ok(()) => {
            let mut r = private(StatusCode::NO_CONTENT.into_response());
            set_cookie(&mut r, COOKIE, "", 0);
            r
        }
        Err(r) => refused(&r),
    }
}

/// The command line's token, from `Authorization: Bearer`.
fn bearer(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim().to_owned())
}

/// A user code, as its person typed it.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct UserCode {
    user_code: String,
}

/// A decision on a command line's sign-in.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Decision {
    user_code: String,
    approve: bool,
}

/// What the command line asks with.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct DeviceCode {
    device_code: String,
}

/// RFC 8628's error answer, which the command line reads.
fn device_error(code: &'static str, status: StatusCode) -> Response {
    private((status, Json(json!({ "error": code }))).into_response())
}

/// `POST /api/account/device/code`: starts a command line's sign-in (RFC 8628): a device code to ask
/// with, and a user code for its person to type at `/account/device`. Rate-limited per network.
pub(crate) async fn device_code(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, Empty {}) = match json_body::<Empty>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let agent = parts.headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or_default();
    match api.accounts.device_start(&network_of(api, &parts), agent).await {
        Ok(start) => private(
            Json(json!({
                "device_code": start.device_code.reveal(),
                "user_code": start.user_code,
                "verification_path": "/account/device",
                "expires_in": start.expires_in.as_secs(),
                "interval": start.interval.as_secs(),
            }))
            .into_response(),
        ),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/device/token` with `{"device_code": "..."}`: the command line's session once its
/// person approved, else RFC 8628's `authorization_pending`, `slow_down`, `access_denied` or `expired_token`.
pub(crate) async fn device_token(State(s): State<AppState>, request: HttpRequest) -> Response {
    use mek_accounts::cli_login::Poll;
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (_, sent) = match json_body::<DeviceCode>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    match api.accounts.device_poll(&sent.device_code).await {
        Ok(Poll::Done(signed)) => {
            tracing::info!(account = %signed.account.id, "the command line signed in");
            private(Json(json!({ "access_token": signed.token.reveal(), "token_type": "bearer" })).into_response())
        }
        Ok(Poll::Pending) => device_error("authorization_pending", StatusCode::BAD_REQUEST),
        Ok(Poll::SlowDown) => device_error("slow_down", StatusCode::BAD_REQUEST),
        Ok(Poll::Denied) => device_error("access_denied", StatusCode::BAD_REQUEST),
        Ok(Poll::Expired) => device_error("expired_token", StatusCode::BAD_REQUEST),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/device/lookup` with `{"user_code": "..."}`: the waiting sign-in, for the signed-in
/// person to decide on, or 404.
pub(crate) async fn device_lookup(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<UserCode>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.device_ask(&token, &sent.user_code).await {
        Ok(Some(ask)) => private(
            Json(json!({ "userCode": ask.user_code, "network": ask.network, "device": ask.agent, "createdAt": ask.created_ms }))
                .into_response(),
        ),
        Ok(None) => refuse(StatusCode::NOT_FOUND, "no_code", "no sign-in is waiting with that code; it lasts 15 minutes"),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/device/decide` with `{"user_code": "...", "approve": true}`: approves the sign-in
/// for this account, in sudo mode, or denies it (204), or 404.
pub(crate) async fn device_decide(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<Decision>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let token = presented(&parts.headers, COOKIE).unwrap_or_default();
    match api.accounts.device_decide(&token, &sent.user_code, sent.approve).await {
        Ok(true) => private(StatusCode::NO_CONTENT.into_response()),
        Ok(false) => refuse(StatusCode::NOT_FOUND, "no_code", "no sign-in is waiting with that code; it lasts 15 minutes"),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/device/signout` with the command line's bearer token: its session ends (204).
pub(crate) async fn device_sign_out(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, Empty {}) = match json_body::<Empty>(request).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let Some(token) = bearer(&parts.headers) else { return refuse(StatusCode::UNAUTHORIZED, "signed_out", "send the token as a bearer") };
    match api.accounts.cli_sign_out(&token).await {
        Ok(()) => private(StatusCode::NO_CONTENT.into_response()),
        Err(r) => refused(&r),
    }
}

/// `POST /api/account/term`: what the signed-in person calls a proposed change, from their settings
/// or the question after sign-up.
pub(crate) async fn set_term(State(s): State<AppState>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    let (parts, sent) = match form::<Pick>(request).await {
        Ok(got) => got,
        Err(r) => return r,
    };
    let Some(term) = Term::parse(&sent.term) else { return no_term() };
    let Some(token) = presented(&parts.headers, COOKIE) else { return refuse(StatusCode::UNAUTHORIZED, "signed_out", "sign in first") };
    match api.accounts.set_term(&token, term).await {
        Ok(()) => private(StatusCode::NO_CONTENT.into_response()),
        Err(r) => refused(&r),
    }
}

/// The account of the browser's cookie. A command line's token is for `/api/sessions`.
async fn browser_account(api: &AccountsApi, headers: &HeaderMap) -> Result<Account, Response> {
    let token = presented(headers, COOKIE).unwrap_or_default();
    match api.accounts.current(&token).await {
        Ok(Some((account, _))) => Ok(account),
        Ok(None) => Err(refuse(StatusCode::UNAUTHORIZED, "signed_out", "sign in first")),
        Err(r) => Err(refused(&r)),
    }
}

/// `GET /api/account/app-sessions`: the account's kept windows, newest first.
pub(crate) async fn app_sessions(State(s): State<AppState>, headers: HeaderMap) -> Response {
    let Some((api, windows)) = s.0.accounts.as_ref().and_then(|api| Some((api, api.windows.as_deref()?))) else {
        return ApiError::not_found().into_response();
    };
    match browser_account(api, &headers).await {
        Ok(account) => private(sessions::listed(windows, &Owner::account(&account.id)).await),
        Err(r) => r,
    }
}

/// `POST /api/account/app-sessions/{id}` with `{"client": "web", "session": "..."}`: keeps a window as it is now.
/// It needs no role in a tenant: a window says only where its person was, and an account keeps at most
/// [`sessions::MAX_KEPT`].
pub(crate) async fn keep_app_session(State(s): State<AppState>, Path(id): Path<String>, request: HttpRequest) -> Response {
    let Some((api, windows)) = s.0.accounts.as_ref().and_then(|api| Some((api, api.windows.as_deref()?))) else {
        return ApiError::not_found().into_response();
    };
    let (parts, sent) = match form::<sessions::Sent>(request).await {
        Ok(got) => got,
        Err(r) => return r,
    };
    match browser_account(api, &parts.headers).await {
        Ok(account) => private(sessions::keep(&s, windows, &Owner::account(&account.id), id, &sent).await),
        Err(r) => r,
    }
}

/// `GET /api/account`: the account, and its security as its person sees it.
pub(crate) async fn current(State(s): State<AppState>, headers: HeaderMap) -> Response {
    let Some(api) = &s.0.accounts else { return ApiError::not_found().into_response() };
    // The command line's token, if it sent one; else the browser's cookie. Never one for the other.
    let found = match bearer(&headers) {
        Some(token) => api.accounts.cli_current(&token).await,
        None => match presented(&headers, COOKIE) {
            Some(token) => api.accounts.current(&token).await,
            None => Ok(None),
        },
    };
    let (account, session) = match found {
        Ok(Some(found)) => found,
        Ok(None) => return refuse(StatusCode::UNAUTHORIZED, "signed_out", "sign in first"),
        Err(r) => return refused(&r),
    };
    let term = match api.accounts.term(&account).await {
        Ok(term) => term,
        Err(r) => return refused(&r),
    };
    match api.accounts.security(&account, &session).await {
        Ok(sec) => {
            let mut body = shown(&account);
            body["twoFactor"] = sec.two_factor.into();
            body["recoveryCodesLeft"] = sec.recovery_left.into();
            body["sudo"] = sec.sudo.into();
            // `null` until its person picks: the app asks then.
            body["term"] = term.map(Term::id).into();
            private(Json(body).into_response())
        }
        Err(r) => refused(&r),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Config;
    use axum::body::Body;
    use mek_accounts::password::Cost;
    use mek_accounts::{MemStore, Policy};
    use mek_core::clock::Fake;
    use tower::ServiceExt as _;

    const HOST: &str = "mek.example";
    const ORIGIN: &str = "https://mek.example";

    fn app() -> axum::Router {
        app_with(|a| a)
    }

    fn app_with(edit: impl FnOnce(Accounts) -> Accounts) -> axum::Router {
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, ..Policy::default() };
        let accounts = edit(Accounts::new(Arc::new(MemStore::new()), Arc::new(Fake::default()), policy).expect("accounts"));
        let state = AppState::new(Config { accounts: Some(AccountsApi::new(Arc::new(accounts)).open()), ..Config::default() });
        crate::router(state)
    }

    struct Answer {
        status: StatusCode,
        headers: HeaderMap,
        body: serde_json::Value,
    }

    async fn send(
        app: &axum::Router,
        path: &str,
        body: Option<&str>,
        edit: impl FnOnce(http::request::Builder) -> http::request::Builder,
    ) -> Answer {
        let method = if body.is_some() || path.ends_with("signout") { "POST" } else { "GET" };
        let req = edit(HttpRequest::builder().method(method).uri(path).header(header::HOST, HOST));
        let resp = app.clone().oneshot(req.body(Body::from(body.unwrap_or("").to_owned())).expect("request")).await.expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16).await.expect("body");
        Answer { status, headers, body: serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null) }
    }

    fn browser(b: http::request::Builder) -> http::request::Builder {
        b.header(header::ORIGIN, ORIGIN).header(header::CONTENT_TYPE, "application/json")
    }

    const ADA: &str = r#"{"email": "ada@example.com", "password": "correct horse battery"}"#;

    fn cookie_of(a: &Answer) -> String {
        let set = a.headers.get(header::SET_COOKIE).and_then(|v| v.to_str().ok()).expect("a cookie").to_owned();
        set.split(';').next().expect("name=value").to_owned()
    }

    #[tokio::test]
    async fn sign_up_sign_in_read_and_sign_out() {
        let app = app();
        let up = send(&app, "/api/account/signup", Some(ADA), browser).await;
        assert_eq!(up.status, StatusCode::ACCEPTED);
        assert_eq!(up.headers.get(header::CACHE_CONTROL).map(HeaderValue::as_bytes), Some(&b"no-store"[..]));
        let again = send(&app, "/api/account/signup", Some(ADA), browser).await;
        assert_eq!((again.status, &again.body), (up.status, &up.body), "a taken address answers alike");

        let signed = send(&app, "/api/account/signin", Some(ADA), browser).await;
        assert_eq!(signed.status, StatusCode::OK);
        assert_eq!((signed.body["email"].as_str(), signed.body["verified"].as_bool()), (Some("ada@example.com"), Some(false)));
        let set = signed.headers.get(header::SET_COOKIE).and_then(|v| v.to_str().ok()).expect("a cookie");
        assert!(set.starts_with("__Host-mek_session="), "{set}");
        assert!(set.ends_with("; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=7776000"), "{set}");
        let cookie = cookie_of(&signed);

        let me = send(&app, "/api/account", None, |b| b.header(header::COOKIE, format!("theme=dark; {cookie}"))).await;
        assert_eq!((me.status, me.body["email"].as_str()), (StatusCode::OK, Some("ada@example.com")));
        assert_eq!(send(&app, "/api/account", None, |b| b).await.status, StatusCode::UNAUTHORIZED);

        let out = send(&app, "/api/account/signout", None, |b| browser(b).header(header::COOKIE, cookie.clone())).await;
        assert_eq!(out.status, StatusCode::NO_CONTENT);
        assert_eq!(cookie_of(&out), "__Host-mek_session=");
        let after = send(&app, "/api/account", None, |b| b.header(header::COOKIE, cookie.clone())).await;
        assert_eq!(after.status, StatusCode::UNAUTHORIZED, "the session ended on the server, not only in the browser");
    }

    /// The sign-up's question, answered with the sign-up or after it, then changed in settings.
    #[tokio::test]
    async fn the_term_is_picked_at_sign_up_and_changed() {
        let app = app();
        let bad = r#"{"email": "ada@example.com", "password": "correct horse battery", "term": "merge request"}"#;
        assert_eq!(send(&app, "/api/account/signup", Some(bad), browser).await.status, StatusCode::BAD_REQUEST);
        let pr = r#"{"email": "ada@example.com", "password": "correct horse battery", "term": "pull-request"}"#;
        assert_eq!(send(&app, "/api/account/signup", Some(pr), browser).await.status, StatusCode::ACCEPTED);
        let cookie = cookie_of(&send(&app, "/api/account/signin", Some(ADA), browser).await);
        let me = |app: axum::Router, cookie: String| async move {
            send(&app, "/api/account", None, |b| b.header(header::COOKIE, cookie)).await.body["term"].clone()
        };
        assert_eq!(me(app.clone(), cookie.clone()).await, "pull-request");
        let with = |cookie: String| move |b| browser(b).header(header::COOKIE, cookie);
        let set = send(&app, "/api/account/term", Some(r#"{"term": "change-request"}"#), with(cookie.clone())).await;
        assert_eq!(set.status, StatusCode::NO_CONTENT);
        assert_eq!(me(app.clone(), cookie.clone()).await, "change-request");
        let wrong = send(&app, "/api/account/term", Some(r#"{"term": "pr"}"#), with(cookie.clone())).await;
        assert_eq!(wrong.status, StatusCode::BAD_REQUEST);
        let signed_out = send(&app, "/api/account/term", Some(r#"{"term": "pull-request"}"#), browser).await;
        assert_eq!(signed_out.status, StatusCode::UNAUTHORIZED);

        let grace = r#"{"email": "grace@example.com", "password": "correct horse battery"}"#;
        assert_eq!(send(&app, "/api/account/signup", Some(grace), browser).await.status, StatusCode::ACCEPTED);
        let cookie = cookie_of(&send(&app, "/api/account/signin", Some(grace), browser).await);
        assert_eq!(me(app.clone(), cookie).await, serde_json::Value::Null, "not asked yet: the app asks");
    }

    /// The app's windows are the account's: kept and listed with its cookie alone, and nobody else's.
    #[tokio::test]
    async fn the_apps_windows_are_kept_for_the_account() {
        const WINDOWS: &str = "/api/account/app-sessions";
        const WINDOW: &str = "/api/account/app-sessions/w-1";
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, ..Policy::default() };
        let accounts = Accounts::new(Arc::new(MemStore::new()), Arc::new(Fake::default()), policy).expect("accounts");
        let api = AccountsApi::new(Arc::new(accounts)).open().with_sessions(Arc::new(sessions::MemSessions::new()));
        let app = crate::router(AppState::new(Config { accounts: Some(api), ..Config::default() }));
        let grace = ADA.replace("ada@", "grace@");
        let mut cookies = Vec::new();
        for who in [ADA, grace.as_str()] {
            send(&app, "/api/account/signup", Some(who), browser).await;
            cookies.push(cookie_of(&send(&app, "/api/account/signin", Some(who), browser).await));
        }
        let text = mek_ux::session::Session::single("/acme/widgets").encode();
        let window = json!({ "client": "web", "session": text }).to_string();
        let with = |who: usize| {
            let cookie = cookies[who].clone();
            move |b| browser(b).header(header::COOKIE, cookie)
        };

        let kept = send(&app, WINDOW, Some(&window), with(0)).await;
        assert_eq!((kept.status, kept.body["session"].as_str()), (StatusCode::OK, Some(text.as_str())), "{}", kept.body);
        let mine = send(&app, WINDOWS, None, with(0)).await;
        assert_eq!((mine.status, mine.body["sessions"][0]["id"].as_str()), (StatusCode::OK, Some("w-1")), "{}", mine.body);
        assert_eq!(mine.headers.get(header::CACHE_CONTROL).map(HeaderValue::as_bytes), Some(&b"no-store"[..]));
        assert_eq!(send(&app, WINDOWS, None, with(1)).await.body, json!({ "sessions": [] }), "another account's stay its own");

        assert_eq!(send(&app, WINDOWS, None, |b| b).await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(send(&app, WINDOW, Some(&window), browser).await.status, StatusCode::UNAUTHORIZED);
        let cookie = cookies[0].clone();
        let elsewhere = send(&app, WINDOW, Some(&window), |b| {
            b.header(header::ORIGIN, "https://evil.example").header(header::CONTENT_TYPE, "application/json").header(header::COOKIE, cookie)
        })
        .await;
        assert_eq!(elsewhere.status, StatusCode::FORBIDDEN, "another site's page");
        let token = cookies[0].split_once('=').expect("name=value").1.to_owned();
        let bearer = send(&app, WINDOWS, None, |b| b.header(header::AUTHORIZATION, format!("Bearer {token}"))).await;
        assert_eq!(bearer.status, StatusCode::UNAUTHORIZED, "the cookie alone");
        for bad in ["{}", r#"{"client": "web", "session": "nonsense"}"#, r#"{"client": "phone", "session": ""}"#] {
            assert_eq!(send(&app, WINDOW, Some(bad), with(0)).await.status, StatusCode::BAD_REQUEST, "{bad}");
        }
        assert_eq!(send(&app, "/api/account/app-sessions/W_1", Some(&window), with(0)).await.status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_wrong_password_and_no_account_answer_alike() {
        let app = app();
        send(&app, "/api/account/signup", Some(ADA), browser).await;
        let wrong =
            send(&app, "/api/account/signin", Some(r#"{"email": "ada@example.com", "password": "wrong horse battery"}"#), browser).await;
        let none =
            send(&app, "/api/account/signin", Some(r#"{"email": "bob@example.com", "password": "correct horse battery"}"#), browser).await;
        assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
        assert_eq!((wrong.status, &wrong.body), (none.status, &none.body));
        assert!(wrong.headers.get(header::SET_COOKIE).is_none());
    }

    #[tokio::test]
    async fn another_sites_post_is_refused() {
        let app = app();
        for (origin, ok) in [
            (None, false),
            (Some("https://evil.example"), false),
            (Some("https://mek.example.evil.example"), false),
            (Some("null"), false),
            (Some("https://MEK.example"), true),
        ] {
            let a = send(&app, "/api/account/signin", Some(ADA), |b| {
                let b = b.header(header::CONTENT_TYPE, "application/json");
                match origin {
                    Some(o) => b.header(header::ORIGIN, o),
                    None => b,
                }
            })
            .await;
            assert_eq!(a.status == StatusCode::FORBIDDEN, !ok, "{origin:?}: {}", a.status);
        }
    }

    #[tokio::test]
    async fn the_form_is_checked_before_anything_is_done() {
        let app = app();
        let form =
            send(&app, "/api/account/signup", Some(ADA), |b| b.header(header::ORIGIN, ORIGIN).header(header::CONTENT_TYPE, "text/plain"))
                .await;
        assert_eq!(form.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "a form post another site could make without a preflight");
        let big = format!(r#"{{"email": "a@example.com", "password": "{}"}}"#, "x".repeat(MAX_JSON));
        assert_eq!(send(&app, "/api/account/signup", Some(&big), browser).await.status, StatusCode::PAYLOAD_TOO_LARGE);
        let extra = r#"{"email": "a@example.com", "password": "correct horse battery", "admin": true}"#;
        assert_eq!(send(&app, "/api/account/signup", Some(extra), browser).await.status, StatusCode::BAD_REQUEST);
        let weak = send(&app, "/api/account/signup", Some(r#"{"email": "a@example.com", "password": "short"}"#), browser).await;
        assert_eq!((weak.status, weak.body["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("weak_password")));
        let bad = send(&app, "/api/account/signup", Some(r#"{"email": "nope", "password": "correct horse battery"}"#), browser).await;
        assert_eq!(bad.body["error"]["code"].as_str(), Some("bad_email"));
    }

    #[tokio::test]
    async fn too_many_tries_answer_429_with_retry_after() {
        let app = app();
        let mut last = None;
        for _ in 0..21 {
            last = Some(send(&app, "/api/account/signin", Some(ADA), browser).await);
        }
        let last = last.expect("an answer");
        assert_eq!(last.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(last.headers.get(header::RETRY_AFTER).is_some());
    }

    /// Two-factor through the routes: turned on with a code from the secret shown, then sign-in takes a
    /// challenge cookie and a code; turning it off needs sudo mode.
    #[tokio::test]
    async fn two_factor_through_the_routes() {
        use mek_accounts::seal::SealKey;
        use mek_accounts::totp::{STEP, Totp};
        let app = app_with(|a| a.with_seal(SealKey::from_base64(&SealKey::generate().expect("key")).expect("key")));
        let now = mek_core::clock::Clock::unix(&Fake::default()).as_secs() / STEP;
        send(&app, "/api/account/signup", Some(ADA), browser).await;
        let cookie = cookie_of(&send(&app, "/api/account/signin", Some(ADA), browser).await);
        let with = |c: &str| {
            let c = c.to_owned();
            move |b: http::request::Builder| browser(b).header(header::COOKIE, c)
        };
        let setup = send(&app, "/api/account/2fa/totp", Some("{}"), with(&cookie)).await;
        assert_eq!(setup.status, StatusCode::OK);
        let totp = Totp::from_base32(setup.body["secret"].as_str().expect("secret")).expect("base32");
        let confirm = format!(r#"{{"code": "{}"}}"#, totp.code(now));
        let on = send(&app, "/api/account/2fa/totp/confirm", Some(&confirm), with(&cookie)).await;
        assert_eq!(on.body["recoveryCodes"].as_array().map(Vec::len), Some(10), "{}", on.body);
        let me = send(&app, "/api/account", None, |b| b.header(header::COOKIE, cookie.clone())).await;
        assert_eq!((me.body["twoFactor"].as_bool(), me.body["recoveryCodesLeft"].as_u64()), (Some(true), Some(10)));

        let first = send(&app, "/api/account/signin", Some(ADA), browser).await;
        assert_eq!((first.status, first.body["next"].as_str()), (StatusCode::ACCEPTED, Some("code")));
        let challenge = cookie_of(&first);
        assert!(challenge.starts_with("__Host-mek_challenge="), "{challenge}");
        let wrong = send(&app, "/api/account/signin/code", Some(r#"{"code": "not-a-code"}"#), with(&challenge)).await;
        assert_eq!((wrong.status, wrong.body["error"]["code"].as_str()), (StatusCode::UNAUTHORIZED, Some("wrong_code")));
        let code = format!(r#"{{"code": "{}"}}"#, totp.code(now + 1));
        let second = send(&app, "/api/account/signin/code", Some(&code), with(&challenge)).await;
        assert_eq!(second.status, StatusCode::OK, "{}", second.body);
        assert!(cookie_of(&second).starts_with("__Host-mek_session="));
        let none = send(&app, "/api/account/signin/code", Some(&code), browser).await;
        assert_eq!(none.body["error"]["code"].as_str(), Some("expired"), "no challenge cookie");

        let off = send(&app, "/api/account/2fa/off", Some("{}"), with(&cookie)).await;
        assert_eq!(off.status, StatusCode::NO_CONTENT, "sudo from the sign-in a moment ago");
        let off_again = send(&app, "/api/account/2fa/recovery", Some("{}"), with(&cookie)).await;
        assert_eq!(off_again.status, StatusCode::CONFLICT);
        let sudo = send(&app, "/api/account/sudo", Some(r#"{"password": "wrong horse battery"}"#), with(&cookie)).await;
        assert_eq!(sudo.status, StatusCode::UNAUTHORIZED);
        let sudo = send(&app, "/api/account/sudo", Some(r#"{"password": "correct horse battery"}"#), with(&cookie)).await;
        assert_eq!(sudo.status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn without_a_key_two_factor_answers_501_and_signed_out_401() {
        let app = app();
        send(&app, "/api/account/signup", Some(ADA), browser).await;
        let cookie = cookie_of(&send(&app, "/api/account/signin", Some(ADA), browser).await);
        let start = send(&app, "/api/account/2fa/totp", Some("{}"), |b| browser(b).header(header::COOKIE, cookie.clone())).await;
        assert_eq!(start.status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(send(&app, "/api/account/2fa/totp", Some("{}"), browser).await.status, StatusCode::UNAUTHORIZED);
    }

    /// The token in the newest mail's link, once what was sent in the background has run.
    async fn mailed_link(outbox: &mek_accounts::Outbox) -> String {
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        let mail = outbox.take().pop().expect("a mail");
        let (_, after) = mail.text.split_once('#').expect("a link");
        after.split_whitespace().next().expect("a token").to_owned()
    }

    #[tokio::test]
    async fn the_mailed_links_verify_and_reset() {
        let outbox = Arc::new(mek_accounts::Outbox::new());
        let mailer = outbox.clone();
        let app = app_with(move |a| a.with_mail(mailer, ORIGIN));
        send(&app, "/api/account/signup", Some(ADA), browser).await;
        let link = mailed_link(&outbox).await;
        let bad = send(&app, "/api/account/verify", Some(r#"{"token": "nope"}"#), browser).await;
        assert_eq!((bad.status, bad.body["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_link")), "{}", bad.body);
        let body = format!(r#"{{"token": "{link}"}}"#);
        assert_eq!(send(&app, "/api/account/verify", Some(&body), browser).await.status, StatusCode::NO_CONTENT);
        let cookie = cookie_of(&send(&app, "/api/account/signin", Some(ADA), browser).await);
        let me = send(&app, "/api/account", None, |b| b.header(header::COOKIE, cookie.clone())).await;
        assert_eq!(me.body["verified"], true, "{}", me.body);

        let asked = send(&app, "/api/account/reset/start", Some(r#"{"email": "ada@example.com"}"#), browser).await;
        let nobody = send(&app, "/api/account/reset/start", Some(r#"{"email": "nobody@example.com"}"#), browser).await;
        assert_eq!((asked.status, &asked.body), (nobody.status, &nobody.body), "an address with no account answers alike");
        assert_eq!(asked.status, StatusCode::ACCEPTED);
        let link = mailed_link(&outbox).await;
        let no_password = send(&app, "/api/account/reset", Some(&format!(r#"{{"token": "{link}"}}"#)), browser).await;
        assert_eq!(no_password.status, StatusCode::BAD_REQUEST);
        let body = format!(r#"{{"token": "{link}", "password": "a new and longer password"}}"#);
        assert_eq!(send(&app, "/api/account/reset", Some(&body), browser).await.status, StatusCode::NO_CONTENT);
        let me = send(&app, "/api/account", None, |b| b.header(header::COOKIE, cookie.clone())).await;
        assert_eq!(me.status, StatusCode::UNAUTHORIZED, "every device is signed out");
        let new = r#"{"email": "ada@example.com", "password": "a new and longer password"}"#;
        assert_eq!(send(&app, "/api/account/signin", Some(new), browser).await.status, StatusCode::OK);
        let resend = send(&app, "/api/account/verify/resend", Some("{}"), browser).await;
        assert_eq!(resend.status, StatusCode::UNAUTHORIZED, "signed out");
    }

    #[tokio::test]
    async fn sessions_the_log_and_deletion_through_the_routes() {
        let app = app();
        send(&app, "/api/account/signup", Some(ADA), browser).await;
        let firefox = "Mozilla/5.0 (Macintosh; Intel Mac OS X 14.6; rv:133.0) Gecko/20100101 Firefox/133.0";
        let laptop = cookie_of(&send(&app, "/api/account/signin", Some(ADA), |b| browser(b).header(header::USER_AGENT, firefox)).await);
        let phone = cookie_of(&send(&app, "/api/account/signin", Some(ADA), browser).await);
        let third = cookie_of(&send(&app, "/api/account/signin", Some(ADA), browser).await);
        let with = |c: &str| {
            let c = c.to_owned();
            move |b: http::request::Builder| browser(b).header(header::COOKIE, c)
        };

        let list = send(&app, "/api/account/sessions", None, with(&laptop)).await;
        assert_eq!(list.status, StatusCode::OK, "{}", list.body);
        let sessions = list.body["sessions"].as_array().expect("a list");
        assert_eq!(sessions.len(), 3);
        let mine = sessions.iter().find(|s| s["current"] == true).expect("the asking one");
        assert_eq!(mine["device"], "Firefox on macOS");
        let other = sessions.iter().find(|s| s["current"] == false).expect("another")["id"].as_str().expect("an id").to_owned();
        let none = send(&app, "/api/account/sessions/end", Some(r#"{"id": "0000000000000000"}"#), with(&laptop)).await;
        assert_eq!(none.status, StatusCode::NOT_FOUND);
        let body = format!(r#"{{"id": "{other}"}}"#);
        assert_eq!(send(&app, "/api/account/sessions/end", Some(&body), with(&laptop)).await.status, StatusCode::NO_CONTENT);
        let ended = send(&app, "/api/account/sessions/end-others", Some("{}"), with(&laptop)).await;
        assert_eq!(ended.body["ended"], 1, "{}", ended.body);
        for gone in [&phone, &third] {
            assert_eq!(send(&app, "/api/account", None, with(gone)).await.status, StatusCode::UNAUTHORIZED);
        }

        let log = send(&app, "/api/account/events", None, with(&laptop)).await;
        let kinds: Vec<_> = log.body["events"].as_array().expect("a list").iter().map(|e| e["kind"].as_str().unwrap_or("")).collect();
        assert_eq!(kinds, ["session_ended", "session_ended", "signin", "signin", "signin"], "{}", log.body);
        assert_eq!(send(&app, "/api/account/events", None, |b| b).await.status, StatusCode::UNAUTHORIZED);

        let wrong = send(&app, "/api/account/delete", Some(r#"{"confirm": "someone@example.com"}"#), with(&laptop)).await;
        assert_eq!((wrong.status, wrong.body["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("confirm")));
        let gone = send(&app, "/api/account/delete", Some(r#"{"confirm": "ada@example.com"}"#), with(&laptop)).await;
        assert_eq!(gone.status, StatusCode::NO_CONTENT, "sudo mode from the sign-in");
        assert_eq!(cookie_of(&gone), "__Host-mek_session=");
        assert_eq!(send(&app, "/api/account/signin", Some(ADA), browser).await.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_command_line_signs_in_by_a_code_approved_on_the_pages() {
        // No wait between asks: the clock here doesn't move.
        let policy =
            Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, device_interval: std::time::Duration::ZERO, ..Policy::default() };
        let accounts = Accounts::new(Arc::new(MemStore::new()), Arc::new(Fake::default()), policy).expect("accounts");
        let app = crate::router(AppState::new(Config { accounts: Some(AccountsApi::new(Arc::new(accounts)).open()), ..Config::default() }));
        send(&app, "/api/account/signup", Some(ADA), browser).await;
        let cookie = cookie_of(&send(&app, "/api/account/signin", Some(ADA), browser).await);
        let cli =
            |b: http::request::Builder| b.header(header::CONTENT_TYPE, "application/json").header(header::USER_AGENT, "mek/0.1.0 (Linux)");
        let start = send(&app, "/api/account/device/code", Some("{}"), cli).await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        assert_eq!(start.body["verification_path"], "/account/device");
        let (device, code) =
            (start.body["device_code"].as_str().expect("a device code"), start.body["user_code"].as_str().expect("a user code"));
        let poll = format!(r#"{{"device_code": "{device}"}}"#);
        let waiting = send(&app, "/api/account/device/token", Some(&poll), cli).await;
        assert_eq!((waiting.status, waiting.body["error"].as_str()), (StatusCode::BAD_REQUEST, Some("authorization_pending")));

        let with = |b: http::request::Builder| browser(b).header(header::COOKIE, cookie.clone());
        let ask = send(&app, "/api/account/device/lookup", Some(&format!(r#"{{"user_code": "{code}"}}"#)), with).await;
        assert_eq!((ask.status, ask.body["device"].as_str()), (StatusCode::OK, Some("mek on Linux")), "{}", ask.body);
        let cross = send(&app, "/api/account/device/decide", Some(&format!(r#"{{"user_code": "{code}", "approve": true}}"#)), cli).await;
        assert_eq!(cross.status, StatusCode::FORBIDDEN, "a decision comes from mek's own pages");
        let yes = send(&app, "/api/account/device/decide", Some(&format!(r#"{{"user_code": "{code}", "approve": true}}"#)), with).await;
        assert_eq!(yes.status, StatusCode::NO_CONTENT, "{}", yes.body);

        let done = send(&app, "/api/account/device/token", Some(&poll), cli).await;
        assert_eq!((done.status, done.body["token_type"].as_str()), (StatusCode::OK, Some("bearer")), "{}", done.body);
        let token = done.body["access_token"].as_str().expect("a token").to_owned();
        let bearer = |b: http::request::Builder| cli(b).header(header::AUTHORIZATION, format!("Bearer {token}"));
        let me = send(&app, "/api/account", None, bearer).await;
        assert_eq!((me.status, me.body["email"].as_str()), (StatusCode::OK, Some("ada@example.com")));
        let as_cookie = send(&app, "/api/account", None, |b| b.header(header::COOKIE, format!("{COOKIE}={token}"))).await;
        assert_eq!(as_cookie.status, StatusCode::UNAUTHORIZED, "the command line's token is no browser's session");
        let change = send(&app, "/api/account/term", Some(r#"{"term": "pull-request"}"#), |b| {
            browser(b).header(header::COOKIE, format!("{COOKIE}={token}"))
        })
        .await;
        assert_eq!(change.status, StatusCode::UNAUTHORIZED, "nor can it change the account");
        let again = send(&app, "/api/account/device/token", Some(&poll), cli).await;
        assert_eq!(again.body["error"], "expired_token", "taken once");

        assert_eq!(send(&app, "/api/account/device/signout", Some("{}"), bearer).await.status, StatusCode::NO_CONTENT);
        assert_eq!(send(&app, "/api/account", None, bearer).await.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_passkey_through_the_routes() {
        use mek_accounts::webauthn::RelyingParty;
        use mek_accounts::webauthn::soft::Authenticator;
        let rp = RelyingParty::from_url(ORIGIN).expect("rp");
        let app = app_with({
            let rp = rp.clone();
            move |a| a.with_relying_party(rp)
        });
        send(&app, "/api/account/signup", Some(ADA), browser).await;
        let cookie = cookie_of(&send(&app, "/api/account/signin", Some(ADA), browser).await);
        let with_cookie = |b| browser(b).header(header::COOKIE, cookie.clone());
        let options = send(&app, "/api/account/passkeys/options", Some("{}"), with_cookie).await;
        assert_eq!(options.status, StatusCode::OK, "{}", options.body);
        let public = &options.body["publicKey"];
        assert_eq!((public["rp"]["id"].as_str(), public["attestation"].as_str()), (Some("mek.example"), Some("none")));
        let mut auth = Authenticator::new(true, &rp);
        let made = auth.create(public["challenge"].as_str().expect("a challenge"));
        // As the browser's `toJSON()` makes it, with the members mek doesn't read.
        let body = json!({ "credential": {
            "id": made.id, "rawId": made.id, "type": "public-key", "authenticatorAttachment": "platform", "clientExtensionResults": {},
            "response": { "clientDataJSON": made.response.client_data_json, "attestationObject": made.response.attestation_object, "transports": ["internal"] },
        }, "name": "laptop" });
        let added = send(&app, "/api/account/passkeys/add", Some(&body.to_string()), with_cookie).await;
        assert_eq!((added.status, added.body["name"].as_str()), (StatusCode::CREATED, Some("laptop")), "{}", added.body);
        let listed = send(&app, "/api/account/passkeys", None, |b| b.header(header::COOKIE, cookie.clone())).await;
        assert_eq!(listed.body["passkeys"].as_array().map(Vec::len), Some(1), "{}", listed.body);

        let challenge = send(&app, "/api/account/passkey/challenge", Some(r#"{"for": "signin"}"#), browser).await;
        assert_eq!(challenge.body["publicKey"]["userVerification"], "required", "{}", challenge.body);
        let a = auth.get(challenge.body["publicKey"]["challenge"].as_str().expect("a challenge"), None);
        let body = json!({ "credential": { "id": a.id, "type": "public-key", "response": {
            "clientDataJSON": a.response.client_data_json, "authenticatorData": a.response.authenticator_data, "signature": a.response.signature, "userHandle": null,
        } } });
        let signed = send(&app, "/api/account/passkey/signin", Some(&body.to_string()), browser).await;
        assert_eq!((signed.status, signed.body["email"].as_str()), (StatusCode::OK, Some("ada@example.com")), "{}", signed.body);
        assert!(cookie_of(&signed).starts_with(COOKIE), "a session cookie");
        let again = send(&app, "/api/account/passkey/signin", Some(&body.to_string()), browser).await;
        assert_eq!((again.status, again.body["error"]["code"].as_str()), (StatusCode::UNAUTHORIZED, Some("passkey")));

        let id = added.body["id"].as_str().expect("an id");
        let removed = send(&app, "/api/account/passkeys/remove", Some(&json!({ "id": id }).to_string()), with_cookie).await;
        assert_eq!(removed.status, StatusCode::NO_CONTENT);
        let gone = send(&app, "/api/account/passkeys/remove", Some(&json!({ "id": id }).to_string()), with_cookie).await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn without_a_public_address_passkeys_answer_501() {
        let app = app();
        let challenge = send(&app, "/api/account/passkey/challenge", Some(r#"{"for": "signin"}"#), browser).await;
        assert_eq!(challenge.status, StatusCode::NOT_IMPLEMENTED);
        let bad = send(&app, "/api/account/passkey/challenge", Some(r#"{"for": "other"}"#), browser).await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn without_accounts_the_routes_are_a_404() {
        let app = crate::router(AppState::new(Config::default()));
        assert_eq!(send(&app, "/api/account", None, |b| b).await.status, StatusCode::NOT_FOUND);
        assert_eq!(send(&app, "/api/account/signin", Some(ADA), browser).await.status, StatusCode::NOT_FOUND);
        assert_eq!(send(&app, "/api/account/app-sessions", None, |b| b).await.status, StatusCode::NOT_FOUND);
    }
}
