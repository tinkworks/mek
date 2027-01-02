//! Acting on GitHub as yourself (docs/access.md, "Acting as yourself"): an admin signed in through Cloudflare Access
//! also signs in to GitHub, through a second GitHub App that only acts as people, and the dashboard then does what
//! they ask with their own token.
//!
//! The token is kept nowhere but in the person's browser, sealed (`seal`) in a `__Host-` cookie that is `HttpOnly`,
//! `Secure` and `SameSite=Strict`, bound to their Access email and to the token's own end. There is no refresh token:
//! signing in again is one redirect. The routes exist only with Cloudflare Access, `MEK_GITHUB_ACTIONS_CLIENT_ID`
//! and `MEK_GITHUB_ACTIONS_CLIENT_SECRET`, behind the same gate as every page, and each handler asks for the admin.
//!
//! Nothing here logs a token, a code, a cookie or a URL with a query.
#![deny(clippy::arithmetic_side_effects)]

mod seal;
pub(crate) mod write;

use crate::access::Admin;
use crate::error::ApiError;
use crate::read_api::no_store;
use crate::state::AppState;
use axum::Json;
use axum::extract::{FromRequestParts, RawQuery, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mek_core::clock::SharedClock;
use mek_github::person::{Person, PersonError, UserToken, WEB};
use mek_ux::wire;
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use seal::Sealer;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The cookie with the sealed token.
const SESSION: &str = "__Host-mek-github";
/// The cookie with what a sign-in under way must show again: its `state` and PKCE verifier.
const FLOW: &str = "__Host-mek-github-flow";
/// How long a person has to come back from GitHub.
const FLOW_LASTS: Duration = Duration::from_mins(10);
/// The longest a sign-in is kept, whatever GitHub says of its token.
const MOST: Duration = Duration::from_hours(8);
/// The longest `code` or `state` read from GitHub's redirect.
const MAX_PARAMETER: usize = 256;
/// Where a person lands once signed in. Fixed: no request says where to go.
const HOME: &str = "/app/";

/// What signing in needs.
pub struct ActApi {
    person: Person,
    /// `https://host`, as a browser sends it in `Origin`.
    origin: String,
    session: Sealer,
    flow: Sealer,
    clock: SharedClock,
    /// Where merges, closes and reopens are written down. `None`: they are only in mek's log.
    actions: Option<Arc<dyn mek_settings::action::Store>>,
    /// The repositories a stack is being landed in.
    landing: Mutex<HashSet<String>>,
}

#[derive(Serialize, Deserialize)]
struct Flow {
    state: String,
    verifier: String,
    until: u64,
}

#[derive(Serialize, Deserialize)]
struct Session {
    token: String,
    login: String,
    until: u64,
}

/// Who a request's cookie says is signed in to GitHub.
pub(crate) struct Signed {
    pub(crate) token: UserToken,
    pub(crate) login: String,
    pub(crate) until: u64,
}

impl ActApi {
    /// `public` is mek's address, `https://host`: GitHub sends people back to `/auth/github/callback` there, and a
    /// write is taken only from a page of it. `None` for an address that is not one, or an id that doesn't go in a URL.
    pub fn new(person: Person, client_secret: &str, public: &str, clock: SharedClock) -> Option<ActApi> {
        let public = public.trim_end_matches('/');
        let host = public.strip_prefix("https://")?;
        let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
        let ok = !host.is_empty() && host.bytes().all(|b| plain(b) || b == b':') && person.client_id().bytes().all(plain);
        if !ok || person.client_id().is_empty() || client_secret.is_empty() {
            return None;
        }
        Some(ActApi {
            session: Sealer::new(client_secret.as_bytes(), "session")?,
            flow: Sealer::new(client_secret.as_bytes(), "flow")?,
            person,
            origin: public.to_ascii_lowercase(),
            clock,
            actions: None,
            landing: Mutex::default(),
        })
    }

    /// Merges, closes and reopens go in `actions`, the action log.
    #[must_use]
    pub fn with_actions(mut self, actions: Arc<dyn mek_settings::action::Store>) -> ActApi {
        self.actions = Some(actions);
        self
    }

    /// Where GitHub sends a person back: what the GitHub App's callback URL has to be.
    pub fn callback(&self) -> String {
        format!("{}/auth/github/callback", self.origin)
    }

    fn now(&self) -> u64 {
        self.clock.unix().as_secs()
    }

    /// The sign-in `headers` carry for `email`, if it opens and hasn't ended.
    pub(crate) fn signed(&self, headers: &HeaderMap, email: &str) -> Option<Signed> {
        let session: Session = self.session.open(cookie(headers, SESSION)?, email)?;
        if self.now() >= session.until {
            return None;
        }
        Some(Signed { token: UserToken::new(session.token)?, login: session.login, until: session.until })
    }
}

/// The first cookie named `name`.
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(n, value)| (n == name).then_some(value))
}

/// A `Set-Cookie`. `lasting` zero takes the cookie away.
fn set_cookie(name: &str, value: &str, same_site: &str, lasting: u64) -> Option<HeaderValue> {
    let mut cookie =
        HeaderValue::from_str(&format!("{name}={value}; Path=/; Max-Age={lasting}; Secure; HttpOnly; SameSite={same_site}")).ok()?;
    cookie.set_sensitive(true);
    Some(cookie)
}

fn with_cookie(mut response: Response, cookie: Option<HeaderValue>) -> Response {
    if let Some(cookie) = cookie {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

/// `response`, which also takes the sign-in out of the browser.
pub(crate) fn forget(response: Response) -> Response {
    with_cookie(response, set_cookie(SESSION, "", "Strict", 0))
}

pub(crate) fn refuse(status: StatusCode, code: &'static str, message: &str) -> Response {
    no_store(ApiError::new(status, code, message))
}

/// The admin the gate found.
pub(crate) struct AdminEmail(pub(crate) String);

impl<S: Send + Sync> FromRequestParts<S> for AdminEmail {
    type Rejection = Response;

    fn from_request_parts(parts: &mut Parts, _: &S) -> impl Future<Output = Result<Self, Response>> + Send {
        std::future::ready(match parts.extensions.get::<Admin>() {
            Some(admin) => Ok(AdminEmail(admin.email.clone())),
            None => Err(refuse(StatusCode::FORBIDDEN, "forbidden", "sign in through mek's Cloudflare Access")),
        })
    }
}

pub(crate) fn api(state: &AppState) -> Result<Arc<ActApi>, Response> {
    state.0.act.clone().ok_or_else(|| refuse(StatusCode::NOT_FOUND, "not_found", "signing in to GitHub is off"))
}

/// What keeps another site's page from using a person's sign-in, asked of every request that changes something: a
/// `POST` (its route's method) that says `application/json`, carries the header [`wire::ACTION_HEADER`], and has
/// mek's own `Origin`. A page elsewhere can send none of the first two without a preflight mek never grants, and
/// can't forge the last.
pub(crate) struct SameOrigin;

impl FromRequestParts<AppState> for SameOrigin {
    type Rejection = Response;

    fn from_request_parts(parts: &mut Parts, state: &AppState) -> impl Future<Output = Result<Self, Response>> + Send {
        std::future::ready(api(state).and_then(|api| {
            let only = |name| {
                let mut all = parts.headers.get_all(name).iter();
                let first = all.next().and_then(|v: &HeaderValue| v.to_str().ok());
                first.filter(|_| all.next().is_none())
            };
            let kind = only(header::CONTENT_TYPE.as_str()).and_then(|t| t.split(';').next()).map(str::trim);
            let json = kind.is_some_and(|t| t.eq_ignore_ascii_case("application/json"));
            let ours = only(header::ORIGIN.as_str()) == Some(api.origin.as_str());
            let marked = only(wire::ACTION_HEADER) == Some(wire::ACTION_HEADER_VALUE);
            if json && ours && marked {
                Ok(SameOrigin)
            } else {
                tracing::info!(json, ours, marked, "refused a write that isn't the dashboard's own");
                Err(refuse(StatusCode::FORBIDDEN, "cross_site", "only mek's own pages may do this"))
            }
        }))
    }
}

/// 32 random bytes in base64url, 43 characters: a `state` or a PKCE verifier.
fn random() -> Option<String> {
    let mut bytes = [0u8; 32];
    SystemRandom::new().fill(&mut bytes).ok()?;
    Some(URL_SAFE_NO_PAD.encode(bytes))
}

fn internal() -> Response {
    no_store(ApiError::internal("mek couldn't make the sign-in"))
}

fn redirect(to: &str) -> Response {
    match HeaderValue::from_str(to) {
        Ok(to) => no_store((StatusCode::SEE_OTHER, [(header::LOCATION, to)])),
        Err(_) => internal(),
    }
}

/// `GET /auth/github/start`: off to GitHub, with a `state` and a PKCE challenge that the browser's cookie answers.
pub(crate) async fn start(AdminEmail(email): AdminEmail, State(state): State<AppState>) -> Response {
    let api = match api(&state) {
        Ok(api) => api,
        Err(response) => return response,
    };
    let (Some(csrf), Some(verifier)) = (random(), random()) else { return internal() };
    let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
    let to = format!(
        "{WEB}/login/oauth/authorize?client_id={}&redirect_uri={}&state={csrf}&code_challenge={challenge}&code_challenge_method=S256",
        api.person.client_id(),
        wire::encoded(&api.callback()),
    );
    let flow = Flow { state: csrf, verifier, until: api.now().saturating_add(FLOW_LASTS.as_secs()) };
    let Some(sealed) = api.flow.seal(&flow, &email) else { return internal() };
    // `Lax`: GitHub sends the person back from its own site, and the cookie has to come with them.
    with_cookie(redirect(&to), set_cookie(FLOW, &sealed, "Lax", FLOW_LASTS.as_secs()))
}

/// The value of `name` in the query, if it is made of what GitHub's codes and mek's states are made of.
fn parameter<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    let value = query.split('&').filter_map(|pair| pair.split_once('=')).find_map(|(n, v)| (n == name).then_some(v))?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    (!value.is_empty() && value.len() <= MAX_PARAMETER && value.bytes().all(plain)).then_some(value)
}

/// `GET /auth/github/callback?code=&state=`: GitHub sent the person back. The code is traded for their token only
/// for the browser and the admin that started.
pub(crate) async fn callback(
    AdminEmail(email): AdminEmail,
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let api = match api(&state) {
        Ok(api) => api,
        Err(response) => return response,
    };
    let answer = sign_in(&api, &email, query.as_deref().unwrap_or_default(), &headers).await;
    // Whatever came of it, the sign-in that was under way is over.
    with_cookie(answer, set_cookie(FLOW, "", "Lax", 0))
}

async fn sign_in(api: &ActApi, email: &str, query: &str, headers: &HeaderMap) -> Response {
    let stale = || refuse(StatusCode::BAD_REQUEST, "bad_sign_in", "this sign-in didn't start here, or is over: start again");
    let flow: Option<Flow> = cookie(headers, FLOW).and_then(|sealed| api.flow.open(sealed, email));
    let (Some(flow), Some(csrf)) = (flow, parameter(query, "state")) else { return stale() };
    if flow.state != csrf || api.now() >= flow.until {
        return stale();
    }
    let Some(code) = parameter(query, "code") else {
        return refuse(StatusCode::BAD_REQUEST, "bad_sign_in", "GitHub didn't sign you in");
    };
    let grant = match api.person.exchange(code, &flow.verifier, &api.callback()).await {
        Ok(grant) => grant,
        Err(error) => return not_signed_in(&error),
    };
    let login = match api.person.login(&grant.token).await {
        Ok(login) => login,
        Err(error) => return not_signed_in(&error),
    };
    let lasts = grant.lasts.min(MOST).as_secs();
    let session = Session { token: grant.token.expose().to_owned(), login, until: api.now().saturating_add(lasts) };
    let Some(sealed) = api.session.seal(&session, email) else { return internal() };
    tracing::info!(login = %session.login, "an admin signed in to GitHub");
    with_cookie(redirect(HOME), set_cookie(SESSION, &sealed, "Strict", lasts))
}

fn not_signed_in(error: &PersonError) -> Response {
    // `PersonError` holds no token and no code.
    tracing::warn!(%error, "a sign-in to GitHub failed");
    match error {
        PersonError::NoExpiry => refuse(StatusCode::BAD_GATEWAY, "github_no_expiry", &error.to_string()),
        _ => refuse(StatusCode::BAD_GATEWAY, "github_sign_in_failed", "GitHub didn't sign you in: start again"),
    }
}

/// `GET /api/app/github`: whether the admin is signed in to GitHub, and as whom. It asks GitHub nothing.
pub(crate) async fn session(AdminEmail(email): AdminEmail, State(state): State<AppState>, headers: HeaderMap) -> Response {
    let api = match api(&state) {
        Ok(api) => api,
        Err(response) => return response,
    };
    let Some(signed) = api.signed(&headers, &email) else {
        let answer = no_store(Json(wire::GithubSession::default()));
        // A cookie that doesn't open is of no use: take it away.
        return if cookie(&headers, SESSION).is_some() { forget(answer) } else { answer };
    };
    let expires_ms = i64::try_from(signed.until).ok().and_then(|s| s.checked_mul(1000));
    no_store(Json(wire::GithubSession { signed_in: true, login: Some(signed.login), expires_ms }))
}

/// `POST /api/app/github/signout`: ends the token at GitHub, once, and takes the cookie away.
pub(crate) async fn sign_out(AdminEmail(email): AdminEmail, _: SameOrigin, State(state): State<AppState>, headers: HeaderMap) -> Response {
    let api = match api(&state) {
        Ok(api) => api,
        Err(response) => return response,
    };
    let ended = match api.signed(&headers, &email) {
        Some(signed) => match api.person.revoke(&signed.token).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, "a token couldn't be ended at GitHub: it works until it expires");
                false
            }
        },
        None => false,
    };
    forget(no_store(Json(wire::SignedOut { ended_at_github: ended })))
}

#[cfg(test)]
pub(crate) mod tests;
