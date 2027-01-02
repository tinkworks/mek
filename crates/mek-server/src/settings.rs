//! Settings stored on mek's server (docs/settings.md): read and changed through the API, each change
//! in an audit log with who made it.
//!
//! Every route checks its bearer token first, against `MEK_API_TOKENS`, then as the session of an account that
//! `mek auth login` signed in (`grants`): without that secret the routes aren't registered and answer 404
//! like any unknown path. A token names its principal (a person, or an
//! agent acting for one), one tenant, and what it may do there ([`Grant`]). [`allows`] decides; it is
//! where Cedar goes once mek has it (docs/platform.md, decided 2026-12-15), and it says the same: a person
//! with any role may read settings, only `maintain` or `admin` may change them, and an agent may do what
//! its grant names.
//!
//! - `GET /api/owners/{owner}/settings`, `GET /api/repos/{owner}/{repo}/settings`: every setting, its
//!   value and the layer that decided it, without a CR's trailers.
//! - `GET`, `PUT` (`{"value": "..."}`) and `DELETE` `.../settings/{key}`: one setting; set or unset it.
//! - `GET .../settings/log`: the newest entries of the audit log (`?limit=`, at most 100).
#![deny(clippy::arithmetic_side_effects)]

use crate::error::ApiError;
use crate::grants;
use crate::state::AppState;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use mek_settings::store::{Actor, Entry, MAX_LOG, Scope, Store, StoreError, Write};
use mek_settings::{Change, Key, Layer, Settings, Source};
use serde_json::{Value as JsonValue, json};
use std::fmt;
use std::sync::Arc;
use subtle::ConstantTimeEq as _;

/// The largest `PUT` body read.
const MAX_BODY: usize = 1024;

/// The shortest token accepted: 32 bytes, as `openssl rand -hex 16` makes.
const MIN_TOKEN: usize = 32;

/// The longest principal name.
const MAX_NAME: usize = 64;

pub use mek_accounts::grants::Role;

/// What an agent may do with settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

/// What an agent's grant names: settings, and apart from them, checks, issues and what agents say. A grant is made when the
/// token is; a token made before `checks:read` existed has none, and an agent never gets one from another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct May {
    pub settings: Option<Access>,
    /// `checks:read`: read a commit's checks (docs/github-api.md). Read only, and no other grant implies it.
    pub checks: bool,
    /// `agents:read`, `agents:write`: read, or also post, claims, verdicts and reviews (`agent_api`). No other
    /// grant implies it.
    pub agents: Option<Access>,
    /// `issues:read`: read a repository's issues, but no word of one from outside that no maintainer accepted
    /// (docs/issues.md). Read only, and no other grant implies it.
    pub issues: bool,
}

/// What `mek` sends, with the token, when an agent or a program without a terminal asks: the request is an
/// agent's whoever's token it carries, `agent:mek for user:NAME` of the token's person. It can only lower
/// what the token may do, never raise it: the server never reads it as leave to do more.
pub const ACTING_AS: &str = "x-mek-acting-as";

/// What a principal may do in its tenant: a person's role, or the actions an agent's grant names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grant {
    Role(Role),
    Agent(May),
}

impl Grant {
    /// An agent may read settings (`settings:read`).
    pub const READ_SETTINGS: Grant = Grant::Agent(May { settings: Some(Access::Read), checks: false, agents: None, issues: false });
    /// An agent may read and change settings (`settings:write`).
    pub const WRITE_SETTINGS: Grant = Grant::Agent(May { settings: Some(Access::Write), checks: false, agents: None, issues: false });
    /// An agent may read checks and nothing else (`checks:read`).
    pub const READ_CHECKS: Grant = Grant::Agent(May { settings: None, checks: true, agents: None, issues: false });
    /// An agent may read what agents posted and nothing else (`agents:read`).
    pub const READ_AGENTS: Grant = Grant::Agent(May { settings: None, checks: false, agents: Some(Access::Read), issues: false });
    /// An agent may read and post claims, verdicts and reviews and nothing else (`agents:write`).
    pub const WRITE_AGENTS: Grant = Grant::Agent(May { settings: None, checks: false, agents: Some(Access::Write), issues: false });
    /// An agent may read issues and nothing else (`issues:read`).
    pub const READ_ISSUES: Grant = Grant::Agent(May { settings: None, checks: false, agents: None, issues: true });
}

impl fmt::Display for Grant {
    /// As `MEK_API_TOKENS` writes it: a role, or an agent's grants joined by `+`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Grant::Role(role) => role.fmt(f),
            Grant::Agent(may) => {
                let settings = may.settings.map(|a| if a == Access::Write { "settings:write" } else { "settings:read" });
                let checks = may.checks.then_some("checks:read");
                let agents = may.agents.map(|a| if a == Access::Write { "agents:write" } else { "agents:read" });
                f.write_str(
                    &settings
                        .into_iter()
                        .chain(checks)
                        .chain(agents)
                        .chain(may.issues.then_some("issues:read"))
                        .collect::<Vec<_>>()
                        .join("+"),
                )
            }
        }
    }
}

/// What a request asks to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    ReadSettings,
    WriteSettings,
    /// Read a repository's runs as GitHub's checks and statuses (docs/github-api.md).
    ReadChecks,
    /// Read a repository's code and pull requests in GitHub's shapes (docs/github-api.md). A person only: no
    /// agent's grant names it yet.
    ReadRepository,
    /// Read the requests strangers sent a repository (docs/requests.md). A person only: no agent's grant
    /// names it, ever.
    ReadRequests,
    /// Read what agents posted about a repository: claims, verdicts, reviews and events (`agent_api`).
    ReadAgents,
    /// Claim work on a repository, and post verdicts and reviews.
    WriteAgents,
    /// Read a repository's issues (`issues_api::by_token`).
    ReadIssues,
}

/// Who holds a token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Principal {
    User(String),
    /// An agent acting on behalf of a person.
    Agent {
        agent: String,
        user: String,
    },
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Principal::User(name) => write!(f, "user:{name}"),
            Principal::Agent { agent, user } => write!(f, "agent:{agent} for user:{user}"),
        }
    }
}

/// Whether `grant` in `tenant` lets its holder do `action` at `scope`. A grant never reaches another
/// tenant.
pub fn allows(tenant: &Scope, grant: Grant, action: Action, scope: &Scope) -> bool {
    if scope.owner() != *tenant {
        return false;
    }
    match (grant, action) {
        (Grant::Role(role), Action::WriteSettings | Action::ReadRequests) => role >= Role::Maintain,
        // A person with any role reads settings, checks, issues, what agents say, and code and pull requests, as GitHub's
        // read role does. An agent reads checks only with `checks:read`, which reads nothing else, and settings only
        // with a settings grant. Strangers' requests never reach an agent, so no agent's grant reads them
        // (docs/platform.md), and none names a repository's code yet.
        (Grant::Role(_), Action::ReadSettings | Action::ReadChecks | Action::ReadAgents | Action::ReadRepository | Action::ReadIssues) => {
            true
        }
        (Grant::Agent(may), Action::ReadSettings) => may.settings.is_some(),
        (Grant::Agent(may), Action::WriteSettings) => may.settings == Some(Access::Write),
        (Grant::Agent(may), Action::ReadChecks) => may.checks,
        (Grant::Agent(_), Action::ReadRequests | Action::ReadRepository) => false,
        (Grant::Role(role), Action::WriteAgents) => role >= Role::Write,
        (Grant::Agent(may), Action::ReadIssues) => may.issues,
        (Grant::Agent(may), Action::ReadAgents) => may.agents.is_some(),
        (Grant::Agent(may), Action::WriteAgents) => may.agents == Some(Access::Write),
    }
}

struct Token {
    secret: String,
    principal: Principal,
    tenant: Scope,
    grant: Grant,
}

/// The API's tokens, from `MEK_API_TOKENS`. A token never appears in a log, error, `Debug` or response.
pub struct ApiTokens(Vec<Token>);

impl fmt::Debug for ApiTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ApiTokens({} tokens)", self.0.len())
    }
}

/// Why `MEK_API_TOKENS` was refused. It names the entry by its place, never by its text.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TokensError {
    #[error("MEK_API_TOKENS is empty")]
    Empty,
    #[error("MEK_API_TOKENS entry {0}: expected `PRINCIPAL TENANT GRANT TOKEN`")]
    Shape(usize),
    #[error(
        "MEK_API_TOKENS entry {0}: the principal is `user:NAME` or `agent:NAME@USER`, names up to {MAX_NAME} letters, digits, `.`, `-`, `_`"
    )]
    Principal(usize),
    #[error("MEK_API_TOKENS entry {0}: the tenant isn't a GitHub owner")]
    Tenant(usize),
    #[error(
        "MEK_API_TOKENS entry {0}: a user's grant is a role (read, triage, write, maintain, admin), an agent's one or more of `settings:read` or `settings:write`, `checks:read`, `agents:read` or `agents:write`, and `issues:read`, joined by `+`"
    )]
    Grant(usize),
    #[error("MEK_API_TOKENS entry {0}: the token is shorter than {MIN_TOKEN} characters")]
    Short(usize),
    #[error("MEK_API_TOKENS entry {0}: the token is also another entry's")]
    Repeated(usize),
}

fn name(text: &str) -> Option<String> {
    let ok =
        !text.is_empty() && text.len() <= MAX_NAME && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    ok.then(|| text.to_owned())
}

/// An agent's grants, joined by `+`: at most one of `settings:read` and `settings:write`, `checks:read`, at most one
/// of `agents:read` and `agents:write`, and `issues:read`, each once. None for anything else, an empty part included.
fn agent_grant(names: &str) -> Option<Grant> {
    let mut may = May::default();
    for part in names.split('+') {
        match part {
            "settings:read" | "settings:write" if may.settings.is_none() => {
                may.settings = Some(if part == "settings:write" { Access::Write } else { Access::Read });
            }
            "checks:read" if !may.checks => may.checks = true,
            "issues:read" if !may.issues => may.issues = true,
            "agents:read" | "agents:write" if may.agents.is_none() => {
                may.agents = Some(if part == "agents:write" { Access::Write } else { Access::Read });
            }
            _ => return None,
        }
    }
    Some(Grant::Agent(may))
}

impl ApiTokens {
    /// Reads `MEK_API_TOKENS`: entries separated by commas or newlines, each `PRINCIPAL TENANT GRANT
    /// TOKEN`, such as `user:alice acme maintain <token>` or `agent:waaagh@alice acme settings:write <token>`.
    pub fn parse(text: &str) -> Result<ApiTokens, TokensError> {
        let mut tokens: Vec<Token> = Vec::new();
        for (at, entry) in text.split([',', '\n']).map(str::trim).filter(|e| !e.is_empty()).enumerate() {
            let n = at.saturating_add(1);
            let fields: Vec<&str> = entry.split_whitespace().collect();
            let [principal, tenant, grant, secret] = fields[..] else { return Err(TokensError::Shape(n)) };
            let principal = if let Some(user) = principal.strip_prefix("user:") {
                Principal::User(name(user).ok_or(TokensError::Principal(n))?)
            } else if let Some((agent, user)) = principal.strip_prefix("agent:").and_then(|a| a.split_once('@')) {
                Principal::Agent {
                    agent: name(agent).ok_or(TokensError::Principal(n))?,
                    user: name(user).ok_or(TokensError::Principal(n))?,
                }
            } else {
                return Err(TokensError::Principal(n));
            };
            let tenant = Scope::tenant(tenant).map_err(|_| TokensError::Tenant(n))?;
            let grant = match (&principal, grant) {
                (Principal::User(_), "read") => Grant::Role(Role::Read),
                (Principal::User(_), "triage") => Grant::Role(Role::Triage),
                (Principal::User(_), "write") => Grant::Role(Role::Write),
                (Principal::User(_), "maintain") => Grant::Role(Role::Maintain),
                (Principal::User(_), "admin") => Grant::Role(Role::Admin),
                (Principal::Agent { .. }, names) => agent_grant(names).ok_or(TokensError::Grant(n))?,
                _ => return Err(TokensError::Grant(n)),
            };
            if secret.len() < MIN_TOKEN {
                return Err(TokensError::Short(n));
            }
            if tokens.iter().any(|t| t.secret == secret) {
                return Err(TokensError::Repeated(n));
            }
            tokens.push(Token { secret: secret.to_owned(), principal, tenant, grant });
        }
        if tokens.is_empty() { Err(TokensError::Empty) } else { Ok(ApiTokens(tokens)) }
    }

    /// The token `presented` is, compared in constant time with every one.
    fn find(&self, presented: &[u8]) -> Option<&Token> {
        let mut found = None;
        for token in &self.0 {
            if bool::from(token.secret.as_bytes().ct_eq(presented)) {
                found = Some(token);
            }
        }
        found
    }
}

/// The token a request presents: `Authorization: Bearer TOKEN`, or `token TOKEN` as `gh` sends it.
pub(crate) fn presented(headers: &HeaderMap, gh: bool) -> Option<&[u8]> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = value.strip_prefix("Bearer ").or_else(|| value.strip_prefix("token ").filter(|_| gh))?;
    Some(token.as_bytes())
}

impl ApiTokens {
    /// The tenant and grant of the token `presented`, if it is one.
    pub(crate) fn grant(&self, presented: &[u8]) -> Option<(&Scope, Grant)> {
        self.find(presented).map(|token| (&token.tenant, token.grant))
    }

    /// Who holds the token `presented`, its tenant and grant, if it is one.
    pub(crate) fn holder(&self, presented: &[u8]) -> Option<(&Principal, &Scope, Grant)> {
        self.find(presented).map(|token| (&token.principal, &token.tenant, token.grant))
    }

    /// How many agent tokens hold `checks:read`, for the boot log: a count, never a token or a name.
    pub fn checks_readers(&self) -> usize {
        self.0.iter().filter(|t| matches!(t.grant, Grant::Agent(May { checks: true, .. }))).count()
    }

    /// Whether some token names `tenant`: a tenant mek serves.
    pub(crate) fn serves(&self, tenant: &Scope) -> bool {
        self.0.iter().any(|token| token.tenant == *tenant)
    }
}

/// The settings routes' state: the tokens, the store, and the server's defaults.
pub struct SettingsApi {
    tokens: Arc<ApiTokens>,
    store: Arc<dyn Store>,
    server: Layer,
}

impl SettingsApi {
    /// `tokens` may be shared with the other routes that `MEK_API_TOKENS` authorizes.
    pub fn new(tokens: impl Into<Arc<ApiTokens>>, store: Arc<dyn Store>) -> Self {
        SettingsApi { tokens: tokens.into(), store, server: Settings::builtin_server() }
    }

    pub(crate) fn tokens(&self) -> &ApiTokens {
        &self.tokens
    }
}

fn refuse(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    ApiError::new(status, code, message).into_response()
}

fn store_failed(e: &dyn fmt::Display) -> Response {
    tracing::error!(error = %e, "the settings store failed");
    refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "the settings store failed; try again")
}

/// A request that passed its checks: who asks, and where.
struct Asked<'a> {
    api: &'a SettingsApi,
    actor: Actor,
    scope: Scope,
}

/// Checks, in order: the token (401), the names (400), the grant (403).
async fn ask<'a>(state: &'a AppState, headers: &HeaderMap, owner: &str, repo: Option<&str>, action: Action) -> Result<Asked<'a>, Response> {
    let Some(api) = &state.0.settings else { return Err(ApiError::not_found().into_response()) };
    let asker = grants::asker(state, &api.tokens, headers).await?;
    let scope = match repo {
        Some(repo) => Scope::repository(owner, repo),
        None => Scope::tenant(owner),
    }
    .map_err(|e| refuse(StatusCode::BAD_REQUEST, "bad_name", e.to_string()))?;
    let tenant = scope.owner();
    let standing = asker.standing(state, &tenant, grants::by_agent(headers)).await?;
    let Some((_, principal)) = standing.filter(|(grant, _)| allows(&tenant, *grant, action, &scope)) else {
        let what = if action == Action::WriteSettings { "change" } else { "read" };
        return Err(refuse(StatusCode::FORBIDDEN, "forbidden", format!("this token may not {what} the settings of {scope}")));
    };
    let actor = Actor::new(&principal).map_err(|e| ApiError::internal(e.to_string()).into_response())?;
    Ok(Asked { api, actor, scope })
}

fn key(name: &str) -> Result<Key, Response> {
    Key::named(name).ok_or_else(|| {
        let known: Vec<&str> = Key::ALL.iter().map(|k| k.name()).collect();
        refuse(StatusCode::NOT_FOUND, "unknown_setting", format!("no setting `{name}` (known: {})", known.join(", ")))
    })
}

fn source(source: Source) -> &'static str {
    match source {
        Source::Server => "server",
        Source::Tenant => "tenant",
        Source::Repository => "repository",
        Source::Cr => "cr",
    }
}

/// What the stored layers resolve to at `scope`, without a CR.
async fn resolve(asked: &Asked<'_>) -> Result<Settings, Response> {
    let stored = asked.api.store.stored(&asked.scope).await.map_err(|e| store_failed(&e))?;
    Settings::read(asked.api.server.clone(), stored, Change { message: "", fork: false })
        .map_err(|e| ApiError::internal(e.to_string()).into_response())
}

fn setting(settings: &Settings, key: Key) -> JsonValue {
    let r = settings.get(key);
    json!({
        "key": key.name(),
        "value": r.value.as_str(),
        "source": source(r.source),
        "choices": key.choices(),
        "layers": key.scope().iter().map(|s| source(*s)).collect::<Vec<_>>(),
    })
}

fn entry(e: &Entry) -> JsonValue {
    json!({ "id": e.id, "at_ms": e.at_ms, "actor": e.actor, "scope": e.scope.to_string(), "key": e.key, "old": e.old, "new": e.new })
}

async fn list(state: &AppState, headers: &HeaderMap, owner: &str, repo: Option<&str>) -> Response {
    let asked = match ask(state, headers, owner, repo, Action::ReadSettings).await {
        Ok(asked) => asked,
        Err(r) => return r,
    };
    let settings = match resolve(&asked).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let values: Vec<JsonValue> = Key::ALL.iter().map(|k| setting(&settings, *k)).collect();
    let warnings: Vec<String> = settings.warnings().map(ToString::to_string).collect();
    Json(json!({ "scope": asked.scope.to_string(), "settings": values, "warnings": warnings })).into_response()
}

async fn one(state: &AppState, headers: &HeaderMap, owner: &str, repo: Option<&str>, name: &str) -> Response {
    let asked = match ask(state, headers, owner, repo, Action::ReadSettings).await {
        Ok(asked) => asked,
        Err(r) => return r,
    };
    let key = match key(name) {
        Ok(k) => k,
        Err(r) => return r,
    };
    match resolve(&asked).await {
        Ok(settings) => Json(setting(&settings, key)).into_response(),
        Err(r) => r,
    }
}

/// The body of a `PUT`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Put {
    value: String,
}

/// `PUT` with a value, `DELETE` without. The token is checked before a byte of the body is read, and again after it:
/// whoever asks may hold the body back until they may no longer change settings.
async fn change(state: &AppState, headers: &HeaderMap, owner: &str, repo: Option<&str>, name: &str, body: Option<Body>) -> Response {
    let mut asked = match ask(state, headers, owner, repo, Action::WriteSettings).await {
        Ok(asked) => asked,
        Err(r) => return r,
    };
    let key = match key(name) {
        Ok(k) => k,
        Err(r) => return r,
    };
    let at_ms = u64::try_from(state.0.clock.unix().as_millis()).unwrap_or(u64::MAX);
    let write = match body {
        None => Write::unset(asked.scope.clone(), key, asked.actor.clone(), at_ms),
        Some(body) => {
            let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY).await else {
                return refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", format!("the body is over {MAX_BODY} bytes"));
            };
            let Ok(put) = serde_json::from_slice::<Put>(&bytes) else {
                return refuse(StatusCode::BAD_REQUEST, "malformed", "the body is `{\"value\": \"...\"}`");
            };
            asked = match ask(state, headers, owner, repo, Action::WriteSettings).await {
                Ok(asked) => asked,
                Err(r) => return r,
            };
            match Write::set(asked.scope.clone(), key, &put.value, asked.actor.clone(), at_ms) {
                Ok(w) => w,
                Err(e) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, "bad_value", e.to_string()),
            }
        }
    };
    let logged = match asked.api.store.write(&write).await {
        Ok(logged) => logged,
        Err(StoreError::Taken) => {
            return refuse(StatusCode::CONFLICT, "taken", format!("that value of `{}` can't be used: choose another", key.name()));
        }
        // The same for the shared grotz's name, which is a secret: the answer doesn't say what the name is of.
        Err(StoreError::NotClaimed) => {
            let why = format!(
                "that value of `{}` isn't this owner's: mek claims it once it makes the app, or its operator assigns it",
                key.name()
            );
            return refuse(StatusCode::CONFLICT, "not_claimed", why);
        }
        Err(e) => return store_failed(&e),
    };
    if let Some(e) = &logged {
        tracing::info!(id = e.id, actor = %e.actor, scope = %e.scope, key = %e.key, "setting changed");
    }
    match resolve(&asked).await {
        Ok(settings) => Json(json!({ "setting": setting(&settings, key), "entry": logged.as_ref().map(entry) })).into_response(),
        Err(r) => r,
    }
}

async fn log(state: &AppState, headers: &HeaderMap, owner: &str, repo: Option<&str>, query: Option<&str>) -> Response {
    let asked = match ask(state, headers, owner, repo, Action::ReadSettings).await {
        Ok(asked) => asked,
        Err(r) => return r,
    };
    let mut limit = MAX_LOG;
    for pair in query.unwrap_or_default().split('&').filter(|p| !p.is_empty()) {
        match pair.split_once('=') {
            Some(("limit", n)) => match n.parse::<usize>() {
                Ok(n) if (1..=MAX_LOG).contains(&n) => limit = n,
                _ => return refuse(StatusCode::BAD_REQUEST, "bad_limit", format!("`limit` is 1 to {MAX_LOG}")),
            },
            _ => return refuse(StatusCode::BAD_REQUEST, "bad_query", "the only parameter is `limit`"),
        }
    }
    match asked.api.store.log(&asked.scope, limit).await {
        Ok(entries) => {
            Json(json!({ "scope": asked.scope.to_string(), "entries": entries.iter().map(entry).collect::<Vec<_>>() })).into_response()
        }
        Err(e) => store_failed(&e),
    }
}

pub(crate) async fn owner_list(State(s): State<AppState>, headers: HeaderMap, Path(owner): Path<String>) -> Response {
    list(&s, &headers, &owner, None).await
}

pub(crate) async fn repo_list(State(s): State<AppState>, headers: HeaderMap, Path((owner, repo)): Path<(String, String)>) -> Response {
    list(&s, &headers, &owner, Some(&repo)).await
}

pub(crate) async fn owner_get(State(s): State<AppState>, headers: HeaderMap, Path((owner, name)): Path<(String, String)>) -> Response {
    one(&s, &headers, &owner, None, &name).await
}

pub(crate) async fn repo_get(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, name)): Path<(String, String, String)>,
) -> Response {
    one(&s, &headers, &owner, Some(&repo), &name).await
}

pub(crate) async fn owner_put(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    body: Body,
) -> Response {
    change(&s, &headers, &owner, None, &name, Some(body)).await
}

pub(crate) async fn repo_put(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, name)): Path<(String, String, String)>,
    body: Body,
) -> Response {
    change(&s, &headers, &owner, Some(&repo), &name, Some(body)).await
}

pub(crate) async fn owner_delete(State(s): State<AppState>, headers: HeaderMap, Path((owner, name)): Path<(String, String)>) -> Response {
    change(&s, &headers, &owner, None, &name, None).await
}

pub(crate) async fn repo_delete(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, name)): Path<(String, String, String)>,
) -> Response {
    change(&s, &headers, &owner, Some(&repo), &name, None).await
}

pub(crate) async fn owner_log(State(s): State<AppState>, headers: HeaderMap, Path(owner): Path<String>, RawQuery(q): RawQuery) -> Response {
    log(&s, &headers, &owner, None, q.as_deref()).await
}

pub(crate) async fn repo_log(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    RawQuery(q): RawQuery,
) -> Response {
    log(&s, &headers, &owner, Some(&repo), q.as_deref()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Config;
    use axum::Router;
    use mek_settings::store::MemStore;
    use std::time::Duration;
    use tower::ServiceExt as _;

    const ALICE: &str = "alice-token-aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BOB: &str = "bob-token-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const BOT: &str = "bot-token-cccccccccccccccccccccccccccccccc";
    const READER: &str = "reader-token-dddddddddddddddddddddddddddd";
    const OTHER: &str = "other-token-eeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

    fn tokens() -> ApiTokens {
        ApiTokens::parse(&format!(
            "user:alice acme maintain {ALICE}\nuser:bob acme write {BOB}, agent:waaagh@alice acme settings:write {BOT}\n\
             agent:scout@alice acme settings:read {READER}\nuser:carol other admin {OTHER}"
        ))
        .expect("tokens")
    }

    fn app() -> (Router, Arc<mek_core::clock::Fake>) {
        let clock = Arc::new(mek_core::clock::Fake::at_unix(1_000));
        let api = SettingsApi::new(tokens(), Arc::new(MemStore::new()));
        let state = AppState::new(Config { settings: Some(api), clock: clock.clone(), ..Config::default() });
        (crate::router(state), clock)
    }

    #[test]
    fn a_token_is_found_by_all_of_its_bytes_only() {
        let tokens = tokens();
        for token in [ALICE, BOB, BOT, READER, OTHER] {
            let found = tokens.find(token.as_bytes()).expect("a token of the list");
            assert_eq!(found.secret, token);
            let (first, last) = (&token.as_bytes()[1..], &token.as_bytes()[..token.len() - 1]);
            let longer = format!("{token}a");
            let other = format!("{}!", &token[..token.len() - 1]);
            for wrong in [first, last, longer.as_bytes(), other.as_bytes(), b""] {
                assert!(tokens.find(wrong).is_none(), "{wrong:?}");
            }
        }
    }

    async fn call(app: &Router, method: &str, path: &str, token: Option<&str>, body: &str) -> (StatusCode, JsonValue) {
        let mut builder = axum::http::Request::builder().method(method).uri(path);
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let resp = app.clone().oneshot(builder.body(Body::from(body.to_owned())).expect("request")).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, serde_json::from_slice(&bytes).unwrap_or(JsonValue::Null))
    }

    #[tokio::test]
    async fn a_tenants_grotz_is_an_app_claimed_for_it_that_no_other_tenant_holds() {
        let store = Arc::new(MemStore::new());
        let api = SettingsApi::new(tokens(), store.clone());
        let app = crate::router(AppState::new(Config { settings: Some(api), ..Config::default() }));
        let put = |owner: &'static str, token: &'static str, value: &'static str| {
            let app = app.clone();
            async move {
                call(&app, "PUT", &format!("/api/owners/{owner}/settings/grotz"), Some(token), &json!({ "value": value }).to_string()).await
            }
        };
        // Writing a name doesn't make it the tenant's.
        let (status, body) = put("acme", ALICE, "grotz-acme").await;
        assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("not_claimed")));
        let claim = mek_settings::store::Claim::grotz(&Scope::tenant("acme").expect("a tenant"), "grotz-acme").expect("a claim");
        store.claim(&claim, 1).await.expect("claimed");
        let (status, body) = put("acme", ALICE, "grotz-acme").await;
        assert_eq!(
            (status, body["setting"]["value"].as_str(), body["setting"]["source"].as_str()),
            (StatusCode::OK, Some("grotz-acme"), Some("tenant"))
        );
        for bad in ["other-app", "grotz", "grotz-a.b", "GROTZ-a", ""] {
            let (status, body) = put("acme", ALICE, bad).await;
            assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("bad_value")), "{bad:?}");
        }
        // Not another tenant's, and not for a repository.
        let (status, body) = put("other", OTHER, "grotz-acme").await;
        assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("taken")));
        let (status, _) =
            call(&app, "PUT", "/api/repos/acme/widgets/settings/grotz", Some(ALICE), &json!({ "value": "grotz-w" }).to_string()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        // Only who may change the tenant's settings: not a person who writes code, nor a reader.
        for token in [BOB, READER] {
            let (status, _) = put("acme", token, "grotz-acme-2").await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        let (status, _) = put("acme", OTHER, "grotz-acme-2").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "another tenant's admin");
        let (status, body) = call(&app, "GET", "/api/owners/acme/settings/grotz", Some(READER), "").await;
        assert_eq!(
            (status, body["value"].as_str(), body["choices"].as_array().map(Vec::len)),
            (StatusCode::OK, Some("grotz-acme"), Some(0))
        );
    }

    /// `mek` says an agent asks, with its person's token: the change is the agent's, recorded as such and
    /// never as the person; it may do no more than the token does, and what it says can't raise it.
    #[tokio::test]
    async fn an_agent_with_its_persons_token_is_recorded_as_the_agent() {
        let (app, _) = app();
        let acting = |method: &'static str, token: &'static str, body: &'static str| {
            let app = app.clone();
            async move {
                let request = axum::http::Request::builder()
                    .method(method)
                    .uri("/api/owners/acme/settings/trust")
                    .header("authorization", format!("Bearer {token}"))
                    .header(ACTING_AS, "agent")
                    .body(Body::from(body))
                    .expect("request");
                let resp = app.oneshot(request).await.expect("response");
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                (status, serde_json::from_slice::<JsonValue>(&bytes).unwrap_or(JsonValue::Null))
            }
        };
        let (status, body) = acting("PUT", ALICE, r#"{"value":"local"}"#).await;
        assert_eq!((status, body["entry"]["actor"].as_str()), (StatusCode::OK, Some("agent:mek for user:alice")), "{body}");
        // Bob may read and not change; as an agent no more.
        assert_eq!(acting("GET", BOB, "").await.0, StatusCode::OK);
        assert_eq!(acting("PUT", BOB, r#"{"value":"remote"}"#).await.0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn without_tokens_the_routes_are_not_there() {
        let state = AppState::new(Config::default());
        let app = crate::router(state);
        let (status, _) = call(&app, "GET", "/api/owners/acme/settings", Some(ALICE), "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn every_route_asks_for_the_token_before_anything_else() {
        let (app, _) = app();
        let routes = [
            ("GET", "/api/owners/acme/settings"),
            ("GET", "/api/owners/acme/settings/log"),
            ("GET", "/api/owners/acme/settings/trust"),
            ("PUT", "/api/owners/acme/settings/trust"),
            ("DELETE", "/api/owners/acme/settings/trust"),
            ("GET", "/api/repos/acme/widgets/settings"),
            ("GET", "/api/repos/acme/widgets/settings/log"),
            ("GET", "/api/repos/acme/widgets/settings/nope"),
            ("PUT", "/api/repos/bad%20name/widgets/settings/trust"),
            ("DELETE", "/api/repos/acme/widgets/settings/trust"),
        ];
        for (method, path) in routes {
            for token in [None, Some("wrong"), Some(&ALICE[1..])] {
                let (status, body) = call(&app, method, path, token, "not json").await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path} {token:?}");
                assert_eq!(body["error"]["code"], "unauthorized");
            }
        }
    }

    #[tokio::test]
    async fn a_maintainer_sets_and_unsets_and_the_log_says_who() {
        let (app, clock) = app();
        let (status, body) = call(&app, "GET", "/api/repos/acme/widgets/settings/trust", Some(BOB), "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((body["value"].as_str(), body["source"].as_str()), (Some("remote"), Some("server")));

        let (status, body) = call(&app, "PUT", "/api/owners/acme/settings/trust", Some(ALICE), r#"{"value":"local"}"#).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["setting"]["source"], "tenant");
        assert_eq!(body["entry"]["actor"], "user:alice");
        assert_eq!(body["entry"]["at_ms"], 1_000_000);
        // The same value again changes nothing and logs nothing.
        let (_, body) = call(&app, "PUT", "/api/owners/acme/settings/trust", Some(ALICE), r#"{"value":"local"}"#).await;
        assert_eq!(body["entry"], JsonValue::Null);

        clock.advance(Duration::from_secs(5));
        let (status, body) = call(&app, "PUT", "/api/repos/Acme/Widgets/settings/trust", Some(BOT), r#"{"value":"remote"}"#).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["setting"]["source"], "repository");
        assert_eq!(body["entry"]["actor"], "agent:waaagh for user:alice");
        assert_eq!(body["entry"]["scope"], "acme/widgets");

        let (_, body) = call(&app, "GET", "/api/repos/acme/widgets/settings", Some(READER), "").await;
        assert_eq!(body["scope"], "acme/widgets");
        assert_eq!(body["settings"][1]["key"], "trust");
        assert_eq!(body["settings"][1]["value"], "remote");
        let (_, body) = call(&app, "GET", "/api/repos/acme/gadgets/settings/trust", Some(READER), "").await;
        assert_eq!((body["value"].as_str(), body["source"].as_str()), (Some("local"), Some("tenant")));

        let (status, body) = call(&app, "DELETE", "/api/repos/acme/widgets/settings/trust", Some(ALICE), "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((body["entry"]["old"].as_str(), &body["entry"]["new"]), (Some("remote"), &JsonValue::Null));
        assert_eq!(body["setting"]["source"], "tenant");

        let (status, body) = call(&app, "GET", "/api/owners/acme/settings/log", Some(BOB), "").await;
        assert_eq!(status, StatusCode::OK);
        let actors: Vec<&str> = body["entries"].as_array().expect("entries").iter().filter_map(|e| e["actor"].as_str()).collect();
        assert_eq!(actors, ["user:alice", "agent:waaagh for user:alice", "user:alice"]);
        let (_, body) = call(&app, "GET", "/api/repos/acme/widgets/settings/log?limit=1", Some(BOB), "").await;
        assert_eq!(body["entries"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["entries"][0]["at_ms"], 1_005_000);
    }

    #[tokio::test]
    async fn only_maintain_admin_or_a_write_grant_changes_settings() {
        let (app, _) = app();
        for token in [BOB, READER] {
            let (status, body) = call(&app, "PUT", "/api/owners/acme/settings/trust", Some(token), r#"{"value":"local"}"#).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            let (status, _) = call(&app, "DELETE", "/api/repos/acme/w/settings/trust", Some(token), "").await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        // A grant never reaches another tenant, for reading either.
        let (status, _) = call(&app, "GET", "/api/owners/other/settings", Some(ALICE), "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(&app, "PUT", "/api/repos/acme/w/settings/trust", Some(OTHER), r#"{"value":"local"}"#).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (_, body) = call(&app, "GET", "/api/owners/acme/settings/log", Some(ALICE), "").await;
        assert_eq!(body["entries"], json!([]));
    }

    #[tokio::test]
    async fn bad_input_is_refused_and_says_why() {
        let (app, _) = app();
        let put = |path: &'static str, body: &'static str| {
            let app = app.clone();
            async move { call(&app, "PUT", path, Some(ALICE), body).await }
        };
        let (status, body) = put("/api/owners/acme/settings/trust", r#"{"value":"maybe"}"#).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["message"], "tenant: `trust` can't be `maybe` (allowed: remote, local)");
        let (status, body) = put("/api/owners/acme/settings/trsut", r#"{"value":"local"}"#).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body["error"]["message"].as_str().is_some_and(|m| m.contains("known: boxes, trust")), "{body}");
        let (status, _) = put("/api/owners/acme/settings/trust", r#"{"value":"local","x":1}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = put("/api/owners/acme/settings/trust", "local").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(&app, "PUT", "/api/owners/acme/settings/trust", Some(ALICE), &"x".repeat(MAX_BODY + 1)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let (status, _) = call(&app, "GET", "/api/repos/acme/a%20b/settings", Some(ALICE), "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        for query in ["limit=0", "limit=101", "limit=x", "other=1"] {
            let (status, _) = call(&app, "GET", &format!("/api/owners/acme/settings/log?{query}"), Some(ALICE), "").await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        }
        let (_, body) = call(&app, "GET", "/api/owners/acme/settings/log", Some(ALICE), "").await;
        assert_eq!(body["entries"], json!([]), "nothing refused was written");
    }

    #[test]
    fn the_tokens_variable_is_read_strictly_and_never_echoed() {
        let long = "t".repeat(MIN_TOKEN);
        let parse = |text: &str| ApiTokens::parse(text).map(|t| t.0.len());
        assert_eq!(parse(&format!("user:alice acme admin {long}")), Ok(1));
        assert_eq!(parse(""), Err(TokensError::Empty));
        assert_eq!(parse(" , \n"), Err(TokensError::Empty));
        assert_eq!(parse(&format!("user:alice acme {long}")), Err(TokensError::Shape(1)));
        assert_eq!(parse(&format!("alice acme admin {long}")), Err(TokensError::Principal(1)));
        assert_eq!(parse(&format!("agent:bot acme settings:read {long}")), Err(TokensError::Principal(1)));
        assert_eq!(parse(&format!("user:alice -acme admin {long}")), Err(TokensError::Tenant(1)));
        assert_eq!(parse(&format!("user:alice acme settings:write {long}")), Err(TokensError::Grant(1)));
        assert_eq!(parse(&format!("agent:bot@alice acme admin {long}")), Err(TokensError::Grant(1)));
        assert_eq!(parse("user:alice acme admin short"), Err(TokensError::Short(1)));
        assert_eq!(parse(&format!("user:alice acme admin {long}\nuser:bob acme read {long}")), Err(TokensError::Repeated(2)));
        let e = ApiTokens::parse(&format!("user:alice acme nope {long}")).map(drop).expect_err("an error");
        assert!(!e.to_string().contains(&long), "{e}");
        assert_eq!(format!("{:?}", tokens()), "ApiTokens(5 tokens)");
    }

    #[test]
    fn a_role_below_maintain_reads_only() {
        let acme = Scope::tenant("acme").expect("ok");
        let widgets = Scope::repository("acme", "widgets").expect("ok");
        for role in [Role::Read, Role::Triage, Role::Write, Role::Maintain, Role::Admin] {
            assert!(allows(&acme, Grant::Role(role), Action::ReadSettings, &widgets));
            assert_eq!(allows(&acme, Grant::Role(role), Action::WriteSettings, &widgets), role >= Role::Maintain, "{role:?}");
        }
        assert!(!allows(&acme, Grant::READ_SETTINGS, Action::WriteSettings, &acme));
        assert!(allows(&acme, Grant::WRITE_SETTINGS, Action::WriteSettings, &acme));
        assert!(!allows(&acme, Grant::Role(Role::Admin), Action::ReadSettings, &Scope::tenant("other").expect("ok")));
    }

    /// Any role reads a repository's checks in its own tenant only; an agent's settings grants don't
    /// name checks, and `checks:read` names nothing else.
    #[test]
    fn a_person_with_a_role_reads_the_checks() {
        let acme = Scope::tenant("acme").expect("ok");
        let widgets = Scope::repository("acme", "widgets").expect("ok");
        for role in [Role::Read, Role::Triage, Role::Write, Role::Maintain, Role::Admin] {
            assert!(allows(&acme, Grant::Role(role), Action::ReadChecks, &widgets), "{role:?}");
        }
        for grant in [Grant::READ_SETTINGS, Grant::WRITE_SETTINGS] {
            assert!(!allows(&acme, grant, Action::ReadChecks, &widgets), "{grant:?}");
        }
        let other = Scope::repository("other", "widgets").expect("ok");
        assert!(!allows(&acme, Grant::Role(Role::Admin), Action::ReadChecks, &other));
    }

    /// `checks:read` is its own grant: it reads checks in its tenant, and changes and reads nothing else;
    /// the settings grants never read checks, with or without it beside them.
    #[test]
    fn checks_read_is_a_separate_read_only_grant() {
        let acme = Scope::tenant("acme").expect("ok");
        let widgets = Scope::repository("acme", "widgets").expect("ok");
        let other = Scope::repository("other", "widgets").expect("ok");
        let both = agent_grant("settings:write+checks:read").expect("a grant");
        assert!(allows(&acme, Grant::READ_CHECKS, Action::ReadChecks, &widgets));
        assert!(allows(&acme, both, Action::ReadChecks, &widgets));
        assert!(!allows(&acme, Grant::READ_CHECKS, Action::ReadChecks, &other), "never another tenant");
        for action in [Action::ReadSettings, Action::WriteSettings, Action::ReadRequests, Action::ReadRepository] {
            assert!(!allows(&acme, Grant::READ_CHECKS, action, &widgets), "{action:?}");
        }
        assert!(allows(&acme, both, Action::WriteSettings, &widgets), "settings:write still writes");
        assert!(!allows(&acme, Grant::READ_SETTINGS, Action::ReadChecks, &widgets));
        assert!(!allows(&acme, Grant::WRITE_SETTINGS, Action::ReadChecks, &widgets));
    }

    /// The grant is off unless the entry names it: the entries that worked before read as they did.
    #[test]
    fn an_entry_has_checks_read_only_when_it_names_it() {
        let long = "t".repeat(40);
        let grant = |g: &str| {
            let tokens = ApiTokens::parse(&format!("agent:bot@alice acme {g} {long}")).expect("parsed");
            tokens.grant(long.as_bytes()).map(|(_, grant)| grant)
        };
        assert_eq!(grant("settings:read"), Some(Grant::READ_SETTINGS));
        assert_eq!(grant("settings:write"), Some(Grant::WRITE_SETTINGS));
        assert_eq!(grant("checks:read"), Some(Grant::READ_CHECKS));
        let both = Grant::Agent(May { settings: Some(Access::Read), checks: true, ..May::default() });
        assert_eq!(grant("settings:read+checks:read"), Some(both));
        assert_eq!(grant("checks:read+settings:read"), Some(both), "in either order");
        assert_eq!(both.to_string(), "settings:read+checks:read");
        assert_eq!(Grant::READ_CHECKS.to_string(), "checks:read");
        assert_eq!(Grant::Role(Role::Maintain).to_string(), "maintain");
        for bad in ["checks:write", "checks", "checks:read+checks:read", "settings:read+settings:write", "+", "checks:read+", "Checks:read"]
        {
            let entry = format!("agent:bot@alice acme {bad} {long}");
            assert_eq!(ApiTokens::parse(&entry).err(), Some(TokensError::Grant(1)), "{bad}");
        }
        let person = ApiTokens::parse(&format!("user:alice acme checks:read {long}"));
        assert_eq!(person.err(), Some(TokensError::Grant(1)), "a person has a role");
    }

    /// `issues:read` reads issues and nothing else, and no other grant of an agent does; a person reads with any role.
    #[test]
    fn issues_read_is_its_own_grant() {
        let acme = Scope::tenant("acme").expect("ok");
        let widgets = Scope::repository("acme", "widgets").expect("ok");
        let other = Scope::repository("other", "widgets").expect("ok");
        assert_eq!(agent_grant("issues:read"), Some(Grant::READ_ISSUES));
        assert!(allows(&acme, Grant::READ_ISSUES, Action::ReadIssues, &widgets));
        assert!(!allows(&acme, Grant::READ_ISSUES, Action::ReadIssues, &other), "never another tenant");
        for action in [Action::ReadSettings, Action::WriteSettings, Action::ReadChecks, Action::ReadAgents, Action::ReadRequests] {
            assert!(!allows(&acme, Grant::READ_ISSUES, action, &widgets), "{action:?}");
        }
        let all = agent_grant("issues:read+settings:write+checks:read+agents:write").expect("a grant");
        assert_eq!(all.to_string(), "settings:write+checks:read+agents:write+issues:read");
        let others = agent_grant("settings:write+checks:read+agents:write").expect("a grant");
        assert!(!allows(&acme, others, Action::ReadIssues, &widgets), "a token from before gains nothing");
        for role in [Role::Read, Role::Triage, Role::Write, Role::Maintain, Role::Admin] {
            assert!(allows(&acme, Grant::Role(role), Action::ReadIssues, &widgets), "{role:?}");
        }
        for bad in ["issues", "issues:write", "issues:read+issues:read"] {
            assert_eq!(agent_grant(bad), None, "{bad}");
        }
    }

    /// The agents grants read and post what agents say, in their tenant, and nothing else; no other grant does,
    /// and a person posts with `write` or more.
    #[test]
    fn agents_grants_are_their_own() {
        let acme = Scope::tenant("acme").expect("ok");
        let widgets = Scope::repository("acme", "widgets").expect("ok");
        let other = Scope::repository("other", "widgets").expect("ok");
        assert_eq!(agent_grant("agents:read"), Some(Grant::READ_AGENTS));
        assert_eq!(agent_grant("agents:write"), Some(Grant::WRITE_AGENTS));
        assert_eq!(Grant::WRITE_AGENTS.to_string(), "agents:write");
        let all = agent_grant("agents:read+settings:read+checks:read").expect("a grant");
        assert_eq!(all.to_string(), "settings:read+checks:read+agents:read");
        for bad in ["agents", "agents:read+agents:write", "agents:write+agents:write"] {
            assert_eq!(agent_grant(bad), None, "{bad}");
        }
        for (grant, reads, posts) in [
            (Grant::READ_AGENTS, true, false),
            (Grant::WRITE_AGENTS, true, true),
            (Grant::WRITE_SETTINGS, false, false),
            (Grant::READ_CHECKS, false, false),
            (Grant::Role(Role::Read), true, false),
            (Grant::Role(Role::Triage), true, false),
            (Grant::Role(Role::Write), true, true),
        ] {
            assert_eq!(allows(&acme, grant, Action::ReadAgents, &widgets), reads, "{grant}");
            assert_eq!(allows(&acme, grant, Action::WriteAgents, &widgets), posts, "{grant}");
            assert!(!allows(&acme, grant, Action::ReadAgents, &other), "{grant}: never another tenant");
        }
        for action in [Action::ReadSettings, Action::WriteSettings, Action::ReadChecks] {
            assert!(!allows(&acme, Grant::WRITE_AGENTS, action, &widgets), "{action:?}");
        }
    }

    /// Strangers' requests: a person with `maintain` or `admin`, in their own tenant; never an agent's
    /// grant, whatever it names. A new grant has to be placed here, or this doesn't compile.
    #[test]
    fn no_agent_grant_reads_strangers_requests() {
        let acme = Scope::tenant("acme").expect("ok");
        let widgets = Scope::repository("acme", "widgets").expect("ok");
        let roles = [Role::Read, Role::Triage, Role::Write, Role::Maintain, Role::Admin].map(Grant::Role);
        for grant in roles.into_iter().chain([
            Grant::READ_SETTINGS,
            Grant::WRITE_SETTINGS,
            Grant::READ_CHECKS,
            Grant::READ_AGENTS,
            Grant::WRITE_AGENTS,
        ]) {
            let person = match grant {
                Grant::Role(role) => role >= Role::Maintain,
                Grant::Agent(_) => false,
            };
            assert_eq!(allows(&acme, grant, Action::ReadRequests, &widgets), person, "{grant:?}");
        }
        let other = Scope::repository("other", "widgets").expect("ok");
        assert!(!allows(&acme, Grant::Role(Role::Admin), Action::ReadRequests, &other));
    }
}
