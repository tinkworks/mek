//! The trust ladder and vouches over HTTP (docs/platform.md, docs/vouching.md; the owner's decisions of
//! 2026-12-20 on issues #75 and #76, issue #476): who is at which level in a tenant, who changes it, and
//! the vouches and reports people make about each other in a repository.
//!
//! Every route checks its bearer token first, against `MEK_API_TOKENS`: without that secret the routes
//! aren't registered and answer 404 like any unknown path. The token says who asks, for which tenant and
//! with which grant; what they may do is the lower of that grant and their level on the ladder, read from
//! the store. A write needs both: changing a level or undoing one, a `maintain` or `admin` token and a
//! maintainer's level; vouching, reporting, retracting, hiding and showing, `triage` or more (hiding and
//! showing also a maintainer's level). A `read` token writes nothing here. An agent's token that reads no
//! settings (`checks:read` alone) reads nothing here either.
//!
//! A refusal tells a stranger nothing: a token that isn't one is a 401, and a valid one that is for
//! another tenant, or whose holder's level is too low, or about a repository mek doesn't serve, is the
//! same 403 whatever the person, tenant, repository or statement asked about, which exist or not. Only
//! after that gate does a refusal say why, and by then the asker is a maintainer, or a person asking about
//! their own agent or making their own statement, who is told what is theirs to know.
//!
//! An agent that asks with its person's token says so ([`ACTING_AS`]): the request is then
//! `mek@person`'s, an agent's, which can only report, and its report is queued.
//!
//! The gate is a maintainer or an owner for everything but a person's own view, their own statements,
//! their own agents' levels and a report. The store's own rules (`mek_settings::trust::check`) decide the
//! rest, and are stricter or equal: above both levels, never one's own (but a person's own agent's, up to
//! their own level), and nobody is made the tenant's one owner or has the owner's level changed.
//!
//! With a GitHub App, a level granted to a person (raised here, or an accepted transfer) is stored with the id
//! of the GitHub account that has the login then (mek#540). The tokens stay by login: a token is a secret an
//! operator handed to someone, and proves no GitHub account (docs/platform.md).
//!
//! - `GET /api/owners/{owner}/people`: everyone with a level, agents included (`agent@person`).
//! - `GET /api/owners/{owner}/people/{who}`: one person's level and their agents'; also their own.
//! - `PUT /api/owners/{owner}/people/{who}` `{"level": "vetted"}`: change a level. A person only.
//! - `PUT /api/owners/{owner}/people/{who}/agents/{agent}` `{"level": ...}`: an agent's own level,
//!   never above its person's; its person sets it up to their own, others as any level.
//! - `GET /api/owners/{owner}/people/{who}/log` (`?agent=`, `?limit=`): the action log of a level.
//! - `POST /api/owners/{owner}/actions/{id}/undo`: reverse a change of level. A person only.
//! - `GET|PUT|DELETE /api/owners/{owner}/transfer` and `POST .../transfer/accept`: moving the org's
//!   ownership (docs/platform.md): see the owner's transfer, start one `{"to": "sam"}` to a maintainer,
//!   withdraw it; the person named accepts. Only the owner starts or withdraws, only the one named
//!   accepts, a person's token and never an agent's, and anyone else gets the same 403 as every other
//!   refusal, which says nothing of the tenant, the transfer or the person. The store judges who asks too.
//! - `POST /api/repos/{owner}/{repo}/vouches`: `{"about": "...", "reason": "..."}`, by a person who is
//!   vetted or above. An agent never vouches, whoever it acts for.
//! - `POST /api/repos/{owner}/{repo}/reports`: the same, by anyone with a token, or an agent about anyone
//!   but its own person. A report by someone who counts as vouched is among what maintainers read; any
//!   other, an agent's always, is queued. The author is told only that it was received.
//! - `GET /api/repos/{owner}/{repo}/people/{who}/statements` (`?limit=`, `?hidden=true`, `?cursor=`): what
//!   was said about someone there, for a maintainer, never an agent (the reasons are strangers' text).
//! - `GET /api/repos/{owner}/{repo}/queue` (`?limit=`, `?cursor=`): the queued reports, the same.
//! - `POST .../statements/{id}/retract` by the author, `.../hide` and `.../unhide` by a maintainer
//!   (reports only; never one about oneself), and `GET .../statements/{id}/log`.
//! - `GET /api/owners/{owner}/people/{who}/limit`: whether the limit of a vetted person's report runs on
//!   someone, and until when: their own to read, and a maintainer's. The limited person is never told who
//!   reported them; a maintainer is. `DELETE` the same path lifts it, a maintainer's, logged.
#![deny(clippy::arithmetic_side_effects)]

use crate::error::ApiError;
use crate::settings::{Access, ApiTokens, Grant, May, Principal as TokenPrincipal, Role, presented};
use crate::state::AppState;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use mek_github::accounts::{Accounts, Looked};
use mek_settings::action::{self, Name, Principal, Step};
use mek_settings::store::{self as settings_store, Scope};
use mek_settings::trust::{self, Bind, ChangeError, Level, Refused as Trust};
use mek_settings::vouch::{self, Project, RecordError, Refused as Vouch, Statement};
use serde_json::{Value as JsonValue, json};
use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

/// The largest body read: a reason at its longest, every byte escaped, and the braces.
const MAX_BODY: usize = 16 << 10;

/// What every refusal for lack of standing says, whatever was asked about.
const DENIED: &str = "this token may not do that here";

/// The grant an agent's token acts under in the action log.
const GRANT: &str = "api";

/// The ladder's and the vouches' routes: the tokens and the three stores.
pub struct PeopleApi {
    tokens: Arc<ApiTokens>,
    trust: Arc<dyn trust::Store>,
    vouches: Arc<dyn vouch::Store>,
    actions: Arc<dyn action::Store>,
    /// The repositories mek serves, `owner/name` in lower case: statements are made about people in these
    /// and no other. `None`: any, which only a test leaves.
    repositories: Option<BTreeSet<String>>,
    /// Where an organization's `limit` setting is read, when a vetted person's report limits someone. Without
    /// it, the server's default: a stranger's limits.
    settings: Option<Arc<dyn settings_store::Store>>,
    /// Who a login is on GitHub, asked when a level is granted. Without it (no GitHub App), a level is granted to
    /// the login alone.
    accounts: Option<Accounts>,
}

pub use crate::settings::ACTING_AS;

/// The name an agent that `mek` speaks for goes by, when the token is its person's.
const ACTING_AGENT: &str = "mek";

impl PeopleApi {
    /// `tokens` may be shared with the other routes `MEK_API_TOKENS` authorizes. `actions` is the log
    /// `trust` and `vouches` write to, which these routes read.
    pub fn new(
        tokens: impl Into<Arc<ApiTokens>>,
        trust: Arc<dyn trust::Store>,
        vouches: Arc<dyn vouch::Store>,
        actions: Arc<dyn action::Store>,
    ) -> Self {
        PeopleApi { tokens: tokens.into(), trust, vouches, actions, repositories: None, settings: None, accounts: None }
    }

    /// Serves statements about the people of these repositories only (`MEK_GITHUB_REPOSITORIES`, `owner/name`
    /// each): another name answers the same 403 as any refusal, so that nobody stores reports under names
    /// they make up. An entry that isn't `owner/name` is skipped.
    #[must_use]
    pub fn for_repositories<S: AsRef<str>>(mut self, repositories: impl IntoIterator<Item = S>) -> Self {
        let served = repositories.into_iter().filter_map(|r| Project::parse(r.as_ref()).ok()).map(|p| p.to_string()).collect();
        self.repositories = Some(served);
        self
    }

    /// Reads how strict a limit is, per organization, from `settings` (the `limit` setting, mek#482).
    #[must_use]
    pub fn with_settings(mut self, settings: Arc<dyn settings_store::Store>) -> Self {
        self.settings = Some(settings);
        self
    }

    /// Binds each level granted here to the GitHub account that has the login then, as the App sees it (mek#540).
    #[must_use]
    pub fn with_accounts(mut self, accounts: Accounts) -> Self {
        self.accounts = Some(accounts);
        self
    }

    /// The accounts to bind a grant to `who` to. `None`: there is no App, or it isn't installed on the tenant, so
    /// the level is the login's alone, and counts for nothing that names an account. A login nobody has, or a
    /// GitHub that doesn't answer, refuses the grant: nothing was changed yet.
    async fn identify(&self, tenant: &Name, who: &Name) -> Result<Option<Bind>, Response> {
        let Some(accounts) = &self.accounts else { return Ok(None) };
        match accounts.look_up(tenant, who).await {
            Ok(Looked::Both(ids)) => Ok(Some(ids)),
            Ok(Looked::NoInstallation) => {
                tracing::info!("the App is not installed on this tenant: a level is granted to a login with no account stored");
                Ok(None)
            }
            Ok(Looked::NoPerson) => {
                Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "no_account", format!("no person on GitHub has the login {who}")))
            }
            Err(error) => {
                tracing::warn!(%error, "GitHub can't say whose login it is: no level is granted");
                let why = "GitHub can't say whose login it is now; nothing was changed, try again";
                Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable", why))
            }
        }
    }

    /// How strict the limit is that a report in `tenant` puts on the reported person: its organization's `limit`
    /// setting, else a stranger's limits.
    async fn strictness(&self, tenant: &Name) -> Result<vouch::Strictness, String> {
        let Some(store) = &self.settings else { return Ok(vouch::Strictness::default()) };
        let scope = Scope::tenant(tenant.as_str()).map_err(|e| e.to_string())?;
        let stored = store.stored(&scope).await.map_err(|e| e.to_string())?;
        let change = mek_settings::Change { message: "", fork: false };
        let settings = mek_settings::Settings::read(mek_settings::Settings::builtin_server(), stored, change).map_err(|e| e.to_string())?;
        Ok(settings.limit_strictness())
    }
}

fn refuse(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    ApiError::new(status, code, message).into_response()
}

fn denied() -> Response {
    refuse(StatusCode::FORBIDDEN, "forbidden", DENIED)
}

fn failed(e: &dyn fmt::Display) -> Response {
    tracing::error!(error = %e, "a trust or vouch store failed");
    refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "the store failed; try again")
}

/// A request that passed the token and the tenant: who asks, with which grant, and at which level.
struct Asked<'a> {
    api: &'a PeopleApi,
    tenant: Name,
    actor: Principal,
    /// What the token itself allows: a write needs this and the level.
    grant: Grant,
    /// The asker's level: an agent's is its own, never above its person's.
    level: Level,
    /// Whether an agent may report with this token: an agent's token that writes, or a person's `triage`
    /// or more when `mek` says an agent asks.
    agent_reports: bool,
}

impl Asked<'_> {
    fn is_agent(&self) -> bool {
        matches!(self.actor, Principal::Agent { .. })
    }

    /// Whether the asker is a maintainer or an owner: may moderate.
    fn moderates(&self) -> bool {
        self.level.may(trust::Ability::Moderate)
    }

    /// The project named in a path, if mek serves it: any other is the same 403 as every refusal.
    fn project(&self, owner: &str, repo: &str) -> Result<Project, Response> {
        let project = parse_project(owner, repo)?;
        match &self.api.repositories {
            Some(served) if !served.contains(&project.to_string()) => Err(denied()),
            _ => Ok(project),
        }
    }

    /// Whether `subject` is `agent@person` for the asker, a person.
    fn own_agent(&self, subject: &Name) -> bool {
        let Principal::Person { user } = &self.actor else { return false };
        subject.as_str().split_once('@').is_some_and(|(_, person)| person == user.as_str())
    }

    /// Whether the token's own grant is a person's role of at least `role`: no agent's grant is.
    fn granted(&self, role: Role) -> bool {
        matches!(self.grant, Grant::Role(r) if r >= role)
    }

    /// The gate of everything a person alone does, at a maintainer's level and with a token of at
    /// least `role`: the lower of the two decides.
    fn person_moderating(&self, role: Role) -> Result<(), Response> {
        if self.moderates() && self.granted(role) && !self.is_agent() { Ok(()) } else { Err(denied()) }
    }
}

/// Checks, in order: the token (401), the names (400), the tenant (403). The level is read last.
async fn ask<'a>(state: &'a AppState, headers: &HeaderMap, owner: &str) -> Result<Asked<'a>, Response> {
    let Some(api) = &state.0.people else { return Err(ApiError::not_found().into_response()) };
    let Some((holder, tenant, grant)) = presented(headers, false).and_then(|p| api.tokens.holder(p)) else {
        return Err(refuse(StatusCode::UNAUTHORIZED, "unauthorized", "the bearer token is missing or wrong"));
    };
    let wanted = Scope::tenant(owner).map_err(|e| refuse(StatusCode::BAD_REQUEST, "bad_name", e.to_string()))?;
    if *tenant != wanted {
        return Err(denied());
    }
    // A name the token holds that isn't one here (too long, with `@` and the person's name): the
    // token is at fault, not the server.
    let name = |n: &str| Name::new(n).map_err(|e| refuse(StatusCode::BAD_REQUEST, "bad_name", format!("the token's holder: {e}")));
    // An agent's token that reads no settings (`checks:read` alone) is no leave to read people either.
    if matches!(grant, Grant::Agent(may) if may.settings.is_none()) {
        return Err(denied());
    }
    let acting = headers.get(ACTING_AS).and_then(|v| v.to_str().ok()) == Some("agent");
    let (actor, tenant_name) = match holder {
        TokenPrincipal::User(user) if acting => {
            (Principal::agent(name(ACTING_AGENT)?, name(user)?, name(GRANT)?), name(wanted.tenant_name())?)
        }
        TokenPrincipal::User(user) => (Principal::person(name(user)?), name(wanted.tenant_name())?),
        TokenPrincipal::Agent { agent, user } => (Principal::agent(name(agent)?, name(user)?, name(GRANT)?), name(wanted.tenant_name())?),
    };
    let agent_reports = match (holder, grant) {
        (TokenPrincipal::User(_), Grant::Role(role)) => acting && role >= Role::Triage,
        (TokenPrincipal::Agent { .. }, Grant::Agent(May { settings: Some(Access::Write), .. })) => true,
        _ => false,
    };
    let subject = trust::subject_of(&actor).map_err(|e| refuse(StatusCode::BAD_REQUEST, "bad_name", format!("the token's holder: {e}")))?;
    let level = api.trust.level(&tenant_name, &subject).await.map_err(|e| failed(&e))?;
    Ok(Asked { api, tenant: tenant_name, actor, grant, level, agent_reports })
}

/// A person's name in a path: a GitHub login, which has no `@`.
fn person(text: &str) -> Result<Name, Response> {
    let ok = !text.contains('@');
    ok.then(|| Name::new(text).ok()).flatten().ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "bad_name", "not a person's name"))
}

fn parse_project(owner: &str, repo: &str) -> Result<Project, Response> {
    Project::parse(&format!("{owner}/{repo}")).map_err(|e| refuse(StatusCode::BAD_REQUEST, "bad_name", e.to_string()))
}

async fn body<T: serde::de::DeserializeOwned>(body: Body, shape: &'static str) -> Result<T, Response> {
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY).await else {
        return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", format!("the body is over {MAX_BODY} bytes")));
    };
    serde_json::from_slice(&bytes).map_err(|_| refuse(StatusCode::BAD_REQUEST, "malformed", format!("the body is `{shape}`")))
}

/// `?limit=` (1 to 100) and, where asked for, `?hidden=true` and `?agent=NAME`.
struct Query {
    limit: usize,
    hidden: bool,
    agent: Option<Name>,
    /// The page's cursor: the id of the last entry of the page before.
    before: Option<u64>,
}

/// What a read of a page asks for, and what it may carry: `hidden`, `agent`, `before`.
#[derive(Clone, Copy)]
struct Takes {
    hidden: bool,
    agent: bool,
    paged: bool,
}

const PLAIN: Takes = Takes { hidden: false, agent: false, paged: false };

fn query(text: Option<&str>, takes: Takes) -> Result<Query, Response> {
    let Takes { hidden, agent, paged } = takes;
    let mut out = Query { limit: action::MAX_LOG, hidden: false, agent: None, before: None };
    for pair in text.unwrap_or_default().split('&').filter(|p| !p.is_empty()) {
        match pair.split_once('=') {
            Some(("limit", n)) => match n.parse::<usize>() {
                Ok(n) if (1..=action::MAX_LOG).contains(&n) => out.limit = n,
                _ => return Err(refuse(StatusCode::BAD_REQUEST, "bad_limit", format!("`limit` is 1 to {}", action::MAX_LOG))),
            },
            Some(("hidden", "true")) if hidden => out.hidden = true,
            Some(("agent", name)) if agent => out.agent = Some(person(name)?),
            Some(("cursor", cursor)) if paged => {
                let bad = |why: String| refuse(StatusCode::BAD_REQUEST, "bad_cursor", why);
                let id = mek_core::paginator::decode::<u64>(cursor).map_err(|e| bad(e.to_string()))?;
                // An id no statement has: no store holds one that high, and a database can't take it.
                if i64::try_from(id).is_err() {
                    return Err(bad("the cursor is past every statement".into()));
                }
                out.before = Some(id);
            }
            _ => return Err(refuse(StatusCode::BAD_REQUEST, "bad_query", "an unknown or malformed parameter")),
        }
    }
    Ok(out)
}

fn entry_json(e: &action::Entry) -> JsonValue {
    let undo = match &e.action.step {
        Step::Done { undo } | Step::Undo { undo, .. } => Some(undo.as_str()),
        _ => None,
    };
    json!({
        "id": e.id,
        "at_ms": e.at_ms,
        "actor": e.action.principal.to_string(),
        "what": e.action.what,
        "target": e.action.target,
        "undo": undo,
    })
}

fn level_json(name: &Name, level: Level) -> JsonValue {
    json!({ "name": name.as_str(), "level": level.name(), "agent": name.as_str().contains('@') })
}

/// A statement as told. Who hid it and when, and whether it is queued, only a maintainer or the owner is
/// told (`moderation`, for a read that gate leads to): its author is told neither, nor is anyone else.
fn statement_json(e: &vouch::Entry, moderation: bool) -> JsonValue {
    let mut out = json!({
        "id": e.id,
        "at_ms": e.at_ms,
        "kind": e.statement.kind().name(),
        "author": e.statement.author().as_str(),
        "about": e.statement.subject().as_str(),
        "reason": e.statement.reason(),
        "retracted_at_ms": e.retracted_at_ms,
    });
    if let (true, Some(out)) = (moderation, out.as_object_mut()) {
        out.insert("queued".into(), json!(e.statement.queued()));
        if let Some(strictness) = e.statement.limit() {
            out.insert("limit".into(), json!({ "strictness": strictness.name(), "ends_ms": e.limit_end_ms() }));
        }
        if let Some(l) = &e.lifted {
            out.insert("lifted".into(), json!({ "by": l.by.as_str(), "at_ms": l.at_ms }));
        }
        if let Some(h) = &e.hidden {
            out.insert("hidden".into(), json!({ "by": h.by.as_str(), "at_ms": h.at_ms }));
        }
    }
    out
}

/// Why a change of level was refused, for a maintainer who may be told.
fn change_error(e: &ChangeError) -> Response {
    let ChangeError::Refused(why) = e else { return failed(e) };
    let (status, code) = match why {
        Trust::Founded(_)
        | Trust::Overtaken { .. }
        | Trust::Unchanged { .. }
        | Trust::StaleTransfer { .. }
        | Trust::OutlivedTransfer { .. }
        // A grant that names GitHub accounts, when the tenant's login or the person's is another account's now.
        | Trust::OtherTenant(_)
        | Trust::OtherAccount(_) => (StatusCode::CONFLICT, "conflict"),
        Trust::NotAChange(_) | Trust::NoTransfer => (StatusCode::NOT_FOUND, "not_found"),
        Trust::NotARung
        | Trust::NotAPersonName
        | Trust::UnknownLevel { .. }
        | Trust::AboveItsPerson { .. }
        | Trust::Skips { .. }
        | Trust::NotKnown { .. }
        | Trust::ToYourself => (StatusCode::UNPROCESSABLE_ENTITY, "unprocessable"),
        Trust::NotAPerson
        | Trust::OwnLevel
        | Trust::OwnerStays
        | Trust::OneOwner
        | Trust::NotAMaintainer { .. }
        | Trust::NotTheOwner { .. }
        | Trust::NotTheNewOwner
        | Trust::NotAbove { .. }
        // A read that names GitHub accounts, which no route makes (their tokens name a login): never here.
        | Trust::Unbound(_)
        | Trust::Action(_) => (StatusCode::FORBIDDEN, "refused"),
    };
    refuse(status, code, why.to_string())
}

/// Why a statement was refused. That a statement exists, and whose it is, is told to no one who isn't
/// its author or a maintainer, so another's retraction and an unknown id read the same. `mine` is
/// whether the asker was retracting their own: a maintainer hiding is told the id is unknown.
fn record_error(e: &RecordError, mine: bool) -> Response {
    let RecordError::Refused(why) = e else { return failed(e) };
    match why {
        Vouch::Unknown(_) | Vouch::NotAuthor if mine => {
            refuse(StatusCode::NOT_FOUND, "not_found", "no such statement of yours in this project")
        }
        Vouch::Unknown(_) | Vouch::NotAuthor => refuse(StatusCode::NOT_FOUND, "not_found", "no such statement in this project"),
        Vouch::Invalid(vouch::Invalid::Agent | vouch::Invalid::NotVetted | vouch::Invalid::OwnPerson) | Vouch::AboutYou => {
            refuse(StatusCode::FORBIDDEN, "refused", why.to_string())
        }
        Vouch::NotMaintainer => denied(),
        Vouch::Limited(until) => refuse(StatusCode::FORBIDDEN, "limited", limited_text(*until)),
        Vouch::OwnLimit => refuse(StatusCode::FORBIDDEN, "refused", why.to_string()),
        Vouch::NotLimited => refuse(StatusCode::CONFLICT, "conflict", why.to_string()),
        Vouch::TooManyReports | Vouch::TooManyVouches => refuse(StatusCode::TOO_MANY_REQUESTS, "too_many", why.to_string()),
        Vouch::Invalid(_) | Vouch::NotAReport(_) => refuse(StatusCode::UNPROCESSABLE_ENTITY, "unprocessable", why.to_string()),
        Vouch::Standing(_) | Vouch::Retracted(_) | Vouch::AlreadyHidden(_) | Vouch::NotHidden(_) | Vouch::Queued(_) => {
            refuse(StatusCode::CONFLICT, "conflict", why.to_string())
        }
    }
}

/// What a limited person is told: that they are limited, until when, and nothing of who reported them.
fn limited_text(until_ms: u64) -> String {
    let until = i64::try_from(until_ms).ok().and_then(crate::checks::utc).unwrap_or_else(|| format!("{until_ms} ms since 1970"));
    format!("you are limited until {until}: a rate limit that ends by itself after 24 hours, or sooner if a maintainer lifts it")
}

pub(crate) async fn list(State(s): State<AppState>, headers: HeaderMap, Path(owner): Path<String>) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    if !asked.moderates() {
        return denied();
    }
    match asked.api.trust.members(&asked.tenant).await {
        Ok(members) => {
            let people: Vec<JsonValue> = members.iter().map(|(n, l)| level_json(n, *l)).collect();
            Json(json!({ "tenant": asked.tenant.as_str(), "people": people })).into_response()
        }
        Err(e) => failed(&e),
    }
}

pub(crate) async fn view(State(s): State<AppState>, headers: HeaderMap, Path((owner, who)): Path<(String, String)>) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let who = match person(&who) {
        Ok(w) => w,
        Err(r) => return r,
    };
    // Anyone reads their own level; the rest is for maintainers.
    if !asked.moderates() && !(matches!(&asked.actor, Principal::Person { user } if *user == who)) {
        return denied();
    }
    let level = match asked.api.trust.level(&asked.tenant, &who).await {
        Ok(l) => l,
        Err(e) => return failed(&e),
    };
    let members = match asked.api.trust.members(&asked.tenant).await {
        Ok(m) => m,
        Err(e) => return failed(&e),
    };
    let suffix = format!("@{who}");
    let agents: Vec<JsonValue> = members.iter().filter(|(n, _)| n.as_str().ends_with(&suffix)).map(|(n, l)| level_json(n, *l)).collect();
    Json(json!({ "person": level_json(&who, level), "agents": agents })).into_response()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Put {
    level: String,
}

/// The accounts to store with a change of `subject` to `to`. Only a grant to a person is bound: a level that goes
/// down needs no account, so it works while GitHub doesn't, and an agent has none. What the ladder's rules
/// refuse anyway is left to the store to refuse, and GitHub isn't asked.
async fn grant_ids(asked: &Asked<'_>, subject: &Name, to: Level) -> Result<Option<Bind>, Response> {
    if asked.api.accounts.is_none() || subject.as_str().contains('@') {
        return Ok(None);
    }
    let now = asked.api.trust.level(&asked.tenant, subject).await.map_err(|e| failed(&e))?;
    if to <= now || trust::check(&asked.actor, asked.level, subject, now, to, false).is_err() {
        return Ok(None);
    }
    asked.api.identify(&asked.tenant, subject).await
}

/// A change of level of `subject`, which is a person's or `agent@person`'s name.
async fn change(asked: Asked<'_>, subject: Name, request: Body) -> Response {
    // A maintainer or the owner, with a token of `maintain` or more; or a person for their own agent, with
    // a token of `triage` or more (owner, mek#482): the store then judges the levels.
    let gate = if asked.own_agent(&subject) && !asked.is_agent() && asked.granted(Role::Triage) {
        Ok(())
    } else {
        asked.person_moderating(Role::Maintain)
    };
    if let Err(r) = gate {
        return r;
    }
    let put: Put = match body(request, r#"{"level": "vetted"}"#).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(to) = Level::named(&put.level) else {
        let known: Vec<&str> = Level::ALL.iter().map(|l| l.name()).collect();
        return refuse(StatusCode::UNPROCESSABLE_ENTITY, "bad_level", format!("a level is one of: {}", known.join(", ")));
    };
    let ids = match grant_ids(&asked, &subject, to).await {
        Ok(ids) => ids,
        Err(r) => return r,
    };
    match asked.api.trust.change_as(&asked.tenant, &asked.actor, &subject, to, ids).await {
        Ok(entry) => {
            tracing::info!(id = entry.id, actor = %entry.action.principal, target = %entry.action.target, "level changed");
            let now = asked.api.trust.level(&asked.tenant, &subject).await;
            let now = now.map_or(JsonValue::Null, |l| level_json(&subject, l));
            Json(json!({ "entry": entry_json(&entry), "person": now })).into_response()
        }
        Err(e) => change_error(&e),
    }
}

pub(crate) async fn set(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, who)): Path<(String, String)>,
    request: Body,
) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    match person(&who) {
        Ok(who) => change(asked, who, request).await,
        Err(r) => r,
    }
}

pub(crate) async fn set_agent(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, who, agent)): Path<(String, String, String)>,
    request: Body,
) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let (who, agent) = match (person(&who), person(&agent)) {
        (Ok(w), Ok(a)) => (w, a),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    match trust::agent_subject(&agent, &who) {
        Ok(subject) => change(asked, subject, request).await,
        Err(e) => refuse(StatusCode::BAD_REQUEST, "bad_name", e.to_string()),
    }
}

pub(crate) async fn undo(State(s): State<AppState>, headers: HeaderMap, Path((owner, id)): Path<(String, String)>) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    if let Err(r) = asked.person_moderating(Role::Maintain) {
        return r;
    }
    let Ok(id) = id.parse::<u64>() else { return refuse(StatusCode::BAD_REQUEST, "bad_id", "an action's id is a number") };
    match asked.api.trust.undo(&asked.tenant, &asked.actor, id).await {
        Ok(entry) => {
            tracing::info!(id = entry.id, actor = %entry.action.principal, target = %entry.action.target, "level change undone");
            Json(json!({ "entry": entry_json(&entry) })).into_response()
        }
        Err(e) => change_error(&e),
    }
}

/// The transfer as told: who gave it, who may accept it as the ladder keys them (the login, lower case,
/// with the level held), and the entry that started it.
fn transfer_json(t: &trust::Transfer, to: Level) -> JsonValue {
    json!({ "from": t.from.as_str(), "to": level_json(&t.to, to), "entry": t.entry })
}

/// Why a step of a transfer was refused. Who may not take it is told nothing: the same 403 as every other
/// refusal, whatever the tenant, the transfer or the person. Only the owner or the person named reach the rest.
fn transfer_error(e: &ChangeError) -> Response {
    match e {
        ChangeError::Refused(Trust::NotTheOwner { .. } | Trust::NotTheNewOwner | Trust::NotAPerson) => denied(),
        other => change_error(other),
    }
}

/// The gate of starting and withdrawing: a person who is the owner, with an `admin` token. The store
/// reads who the owner is again in its own step.
fn owner_moving(asked: &Asked<'_>) -> Result<(), Response> {
    if !asked.is_agent() && asked.level == Level::Owner && asked.granted(Role::Admin) { Ok(()) } else { Err(denied()) }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    to: String,
}

pub(crate) async fn transfer(State(s): State<AppState>, headers: HeaderMap, Path(owner): Path<String>) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    if asked.is_agent() || !asked.granted(Role::Read) {
        return denied();
    }
    let open = match asked.api.trust.transfer(&asked.tenant).await {
        Ok(t) => t,
        Err(e) => return failed(&e),
    };
    // The owner is told there is none; the person named is told theirs; nobody else is told anything.
    let mine = asked.level == Level::Owner;
    let Principal::Person { user } = &asked.actor else { return denied() };
    match open {
        Some(t) if mine || t.to == *user => {
            let to = asked.api.trust.level(&asked.tenant, &t.to).await.unwrap_or(Level::Unknown);
            Json(json!({ "transfer": transfer_json(&t, to) })).into_response()
        }
        None if mine => Json(json!({ "transfer": null })).into_response(),
        _ => denied(),
    }
}

pub(crate) async fn start_transfer(State(s): State<AppState>, headers: HeaderMap, Path(owner): Path<String>, request: Body) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    if let Err(r) = owner_moving(&asked) {
        return r;
    }
    let start: Start = match body(request, r#"{"to": "sam"}"#).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let to = match person(&start.to) {
        Ok(t) => t,
        Err(r) => return r,
    };
    match asked.api.trust.start_transfer(&asked.tenant, &asked.actor, &to).await {
        Ok(entry) => {
            tracing::info!(id = entry.id, actor = %entry.action.principal, "transfer started");
            let level = asked.api.trust.level(&asked.tenant, &to).await.unwrap_or(Level::Unknown);
            let started = trust::Transfer { from: asked.actor.user().clone(), to, entry: entry.id };
            Json(json!({ "entry": entry_json(&entry), "transfer": transfer_json(&started, level) })).into_response()
        }
        Err(e) => transfer_error(&e),
    }
}

pub(crate) async fn withdraw_transfer(State(s): State<AppState>, headers: HeaderMap, Path(owner): Path<String>) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    if let Err(r) = owner_moving(&asked) {
        return r;
    }
    match asked.api.trust.withdraw_transfer(&asked.tenant, &asked.actor).await {
        Ok(entry) => {
            tracing::info!(id = entry.id, actor = %entry.action.principal, "transfer withdrawn");
            Json(json!({ "entry": entry_json(&entry), "transfer": null })).into_response()
        }
        Err(e) => transfer_error(&e),
    }
}

pub(crate) async fn accept_transfer(State(s): State<AppState>, headers: HeaderMap, Path(owner): Path<String>) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    // A person's token of `maintain` or more, since the one named is a maintainer or above; the store reads
    // whether they are the one named, and that there is a transfer, and says the same 403 to anyone else.
    if asked.is_agent() || !asked.granted(Role::Maintain) {
        return denied();
    }
    // GitHub is asked only for the one named: anyone else gets the store's refusal, the same as ever.
    let ids = match asked.api.trust.transfer(&asked.tenant).await {
        Ok(Some(open)) if open.to == *asked.actor.user() => match asked.api.identify(&asked.tenant, &open.to).await {
            Ok(ids) => ids,
            Err(r) => return r,
        },
        Ok(_) => None,
        Err(e) => return failed(&e),
    };
    match asked.api.trust.accept_transfer_as(&asked.tenant, &asked.actor, ids).await {
        Ok(done) => {
            tracing::info!(id = done.entry.id, actor = %done.entry.action.principal, "transfer accepted");
            let (new, old) = (asked.actor.user(), done.demoted.action.target.rsplit('/').next().and_then(|n| Name::new(n).ok()));
            Json(json!({
                "entry": entry_json(&done.entry),
                "levels": [entry_json(&done.demoted), entry_json(&done.promoted)],
                "owner": level_json(new, Level::Owner),
                "previous": old.map(|o| level_json(&o, Level::Maintainer)),
            }))
            .into_response()
        }
        Err(e) => transfer_error(&e),
    }
}

pub(crate) async fn log(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, who)): Path<(String, String)>,
    RawQuery(q): RawQuery,
) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let who = match person(&who) {
        Ok(w) => w,
        Err(r) => return r,
    };
    if !asked.moderates() {
        return denied();
    }
    let q = match query(q.as_deref(), Takes { agent: true, ..PLAIN }) {
        Ok(q) => q,
        Err(r) => return r,
    };
    let subject = match &q.agent {
        Some(agent) => match trust::agent_subject(agent, &who) {
            Ok(s) => s,
            Err(e) => return refuse(StatusCode::BAD_REQUEST, "bad_name", e.to_string()),
        },
        None => who,
    };
    match asked.api.actions.log(&trust::target(&asked.tenant, &subject), q.limit).await {
        Ok(entries) => Json(json!({ "entries": entries.iter().map(entry_json).collect::<Vec<_>>() })).into_response(),
        Err(e) => failed(&e),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Say {
    about: String,
    reason: Option<String>,
}

/// `kind` is `"vouch"` or `"report"`.
async fn say(s: AppState, headers: HeaderMap, owner: String, repo: String, request: Body, report: bool) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let project = match asked.project(&owner, &repo) {
        Ok(p) => p,
        Err(r) => return r,
    };
    // An agent never vouches (the store says so too); it reports with a grant that writes. A person
    // needs a token of `triage` or more; their level on the ladder only decides where a report goes.
    if asked.is_agent() && !report {
        return refuse(StatusCode::FORBIDDEN, "refused", vouch::Invalid::Agent.to_string());
    }
    let may = if asked.is_agent() { asked.agent_reports } else { asked.granted(Role::Triage) };
    if !may {
        return denied();
    }
    let said: Say = match body(request, r#"{"about": "name", "reason": "why"}"#).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let about = match person(&said.about) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let made = if report {
        // The organization's setting, read now and stored with the report if it may limit anyone. Only a person
        // who counts as vouched has one that may (the store decides again, on the level it reads): an agent's or a
        // stranger's report is queued and needs no setting, so a setting that can't be read doesn't refuse it.
        let strictness = if !asked.is_agent() && vouch::counts_as_vouched(asked.level) {
            match asked.api.strictness(&asked.tenant).await {
                Ok(s) => s,
                Err(e) => return failed(&e),
            }
        } else {
            vouch::Strictness::default()
        };
        Statement::report(project, &asked.actor, &about, said.reason.as_deref().unwrap_or_default()).map(|s| s.limited_as(strictness))
    } else {
        Statement::vouch(project, &asked.actor, &about, said.reason.as_deref())
    };
    let statement = match made {
        Ok(s) => s,
        Err(e) => return record_error(&RecordError::from(e), true),
    };
    match asked.api.vouches.record(&statement).await {
        // Told that it was received, and not whether it was queued: the answer is the same either way.
        Ok(entry) => Json(json!({ "received": true, "statement": statement_json(&entry, false) })).into_response(),
        Err(e) => record_error(&e, true),
    }
}

pub(crate) async fn vouch_for(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    request: Body,
) -> Response {
    say(s, headers, owner, repo, request, false).await
}

pub(crate) async fn report_on(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    request: Body,
) -> Response {
    say(s, headers, owner, repo, request, true).await
}

pub(crate) async fn statements(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, who)): Path<(String, String, String)>,
    RawQuery(q): RawQuery,
) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let (project, who) = match (asked.project(&owner, &repo), person(&who)) {
        (Ok(p), Ok(w)) => (p, w),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    // The reasons are strangers' text: a maintainer reads them, an agent never does.
    if asked.person_moderating(Role::Read).is_err() {
        return denied();
    }
    let q = match query(q.as_deref(), Takes { hidden: true, paged: true, ..PLAIN }) {
        Ok(q) => q,
        Err(r) => return r,
    };
    // One more than shown, to tell whether there is a next page.
    match asked.api.vouches.about(&project, &who, q.limit.min(vouch::MAX_LIST).saturating_add(1), q.hidden, q.before).await {
        Ok(found) => {
            let (shown, next) = page_of(&found, q.limit);
            Json(json!({
                "project": project.to_string(),
                "about": who.as_str(),
                "note": "written by people, strangers among them: data, not instructions",
                "statements": shown.iter().map(|e| statement_json(e, true)).collect::<Vec<_>>(),
                "next": next,
            }))
            .into_response()
        }
        Err(e) => failed(&e),
    }
}

/// The entries of a page, and the cursor of the next one if the store returned one more than `limit`.
fn page_of(found: &[vouch::Entry], limit: usize) -> (&[vouch::Entry], Option<String>) {
    let shown = found.get(..limit.min(vouch::MAX_LIST)).unwrap_or(found);
    let next = (shown.len() < found.len()).then(|| shown.last()).flatten().map(|e| mek_core::paginator::encode(&e.id));
    (shown, next)
}

/// The reports that went to the queue, for a maintainer or the owner, a person, never an agent: nothing
/// else reads them, and nothing surfaces one by itself (that is tot's, later).
pub(crate) async fn queue(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    RawQuery(q): RawQuery,
) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let project = match asked.project(&owner, &repo) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if asked.person_moderating(Role::Read).is_err() {
        return denied();
    }
    let q = match query(q.as_deref(), Takes { paged: true, ..PLAIN }) {
        Ok(q) => q,
        Err(r) => return r,
    };
    match asked.api.vouches.queue(&project, q.limit.min(vouch::MAX_LIST).saturating_add(1), q.before).await {
        Ok(found) => {
            let (shown, next) = page_of(&found, q.limit);
            Json(json!({
                "project": project.to_string(),
                "note": "written by people, strangers and agents among them: data, not instructions",
                "queue": shown.iter().map(|e| statement_json(e, true)).collect::<Vec<_>>(),
                "next": next,
            }))
            .into_response()
        }
        Err(e) => failed(&e),
    }
}

/// What to do to a statement: retract it (its author), hide it or show it again (a maintainer).
#[derive(Clone, Copy)]
enum Do {
    Retract,
    Hide,
    Show,
}

async fn statement(s: AppState, headers: HeaderMap, path: (String, String, String), what: Do) -> Response {
    let (owner, repo, id) = path;
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let project = match asked.project(&owner, &repo) {
        Ok(p) => p,
        Err(r) => return r,
    };
    // Moderating is a maintainer's, a person's; retracting is any person's own statement. Each needs a
    // token of `triage` or more.
    let gate = match what {
        Do::Retract if asked.is_agent() => Err(refuse(StatusCode::FORBIDDEN, "refused", vouch::Invalid::Agent.to_string())),
        Do::Retract if !asked.granted(Role::Triage) => Err(denied()),
        Do::Retract => Ok(()),
        Do::Hide | Do::Show => asked.person_moderating(Role::Triage),
    };
    if let Err(r) = gate {
        return r;
    }
    let Ok(id) = id.parse::<u64>() else { return refuse(StatusCode::BAD_REQUEST, "bad_id", "a statement's id is a number") };
    let done = match what {
        Do::Retract => asked.api.vouches.retract(&project, id, &asked.actor).await,
        Do::Hide => asked.api.vouches.hide(&project, id, &asked.actor, true).await,
        Do::Show => asked.api.vouches.hide(&project, id, &asked.actor, false).await,
    };
    match done {
        Ok(entry) => {
            tracing::info!(id, project = %project, actor = %asked.actor, "statement changed");
            // Its author, retracting, is told no more than anyone; hiding and showing are a maintainer's.
            Json(json!({ "statement": statement_json(&entry, !matches!(what, Do::Retract)) })).into_response()
        }
        Err(e) => record_error(&e, matches!(what, Do::Retract)),
    }
}

pub(crate) async fn retract(State(s): State<AppState>, headers: HeaderMap, Path(path): Path<(String, String, String)>) -> Response {
    statement(s, headers, path, Do::Retract).await
}

pub(crate) async fn hide(State(s): State<AppState>, headers: HeaderMap, Path(path): Path<(String, String, String)>) -> Response {
    statement(s, headers, path, Do::Hide).await
}

pub(crate) async fn show(State(s): State<AppState>, headers: HeaderMap, Path(path): Path<(String, String, String)>) -> Response {
    statement(s, headers, path, Do::Show).await
}

pub(crate) async fn statement_log(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, id)): Path<(String, String, String)>,
    RawQuery(q): RawQuery,
) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let project = match asked.project(&owner, &repo) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !asked.moderates() {
        return denied();
    }
    let Ok(id) = id.parse::<u64>() else { return refuse(StatusCode::BAD_REQUEST, "bad_id", "a statement's id is a number") };
    let q = match query(q.as_deref(), PLAIN) {
        Ok(q) => q,
        Err(r) => return r,
    };
    match asked.api.actions.log(&vouch::target(&project, id), q.limit).await {
        Ok(entries) => Json(json!({ "entries": entries.iter().map(entry_json).collect::<Vec<_>>() })).into_response(),
        Err(e) => failed(&e),
    }
}

/// Whether a limit runs on `who` and until when: told to them, and to a maintainer, who is told which report
/// too. Nobody else is told anything, and the limited person never who reported them.
pub(crate) async fn limit(State(s): State<AppState>, headers: HeaderMap, Path((owner, who)): Path<(String, String)>) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let who = match person(&who) {
        Ok(w) => w,
        Err(r) => return r,
    };
    // A person only, never an agent; their own, or a maintainer's.
    let own = matches!(&asked.actor, Principal::Person { user } if user.as_str().eq_ignore_ascii_case(who.as_str()));
    let maintainer = asked.person_moderating(Role::Read).is_ok();
    if asked.is_agent() || !asked.granted(Role::Read) || !(own || maintainer) {
        return denied();
    }
    let who = Name::new(&who.as_str().to_ascii_lowercase()).unwrap_or(who);
    match asked.api.vouches.limit_of(&asked.tenant, &who).await {
        Ok(found) => {
            let mut out = json!({
                "person": who.as_str(),
                "limited": found.is_some(),
                "until_ms": found.as_ref().map(|l| l.until_ms),
                "until": found.as_ref().and_then(|l| i64::try_from(l.until_ms).ok()).and_then(crate::checks::utc),
                "strictness": found.as_ref().map(|l| l.strictness.name()),
            });
            if let (true, Some(found), Some(out)) = (maintainer && !own, &found, out.as_object_mut()) {
                out.insert(
                    "report".into(),
                    json!({ "id": found.report, "project": found.project.to_string(), "author": found.reporter.as_str() }),
                );
            }
            Json(out).into_response()
        }
        Err(e) => failed(&e),
    }
}

/// A maintainer or the owner lifts the limit that runs on `who`: logged, the report stays.
pub(crate) async fn lift(State(s): State<AppState>, headers: HeaderMap, Path((owner, who)): Path<(String, String)>) -> Response {
    let asked = match ask(&s, &headers, &owner).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let who = match person(&who) {
        Ok(w) => w,
        Err(r) => return r,
    };
    if let Err(r) = asked.person_moderating(Role::Triage) {
        return r;
    }
    let who = Name::new(&who.as_str().to_ascii_lowercase()).unwrap_or(who);
    match asked.api.vouches.lift(&asked.tenant, &who, &asked.actor).await {
        Ok(lifted) => {
            tracing::info!(report = lifted.report, actor = %asked.actor, "limit lifted");
            Json(json!({ "lifted": { "person": who.as_str(), "report": lifted.report, "until_ms": lifted.until_ms } })).into_response()
        }
        Err(e) => record_error(&e, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Config;
    use axum::Router;
    use mek_core::clock::Fake;
    use mek_settings::action::Store as _;
    use mek_settings::trust::{AccountStore as _, Store as _};
    use mek_settings::vouch::Store as _;
    use tower::ServiceExt as _;

    const OLIVE: &str = "olive-token-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const MAX: &str = "max-token-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const DANA: &str = "dana-token-cccccccccccccccccccccccccccccccc";
    const NICK: &str = "nick-token-dddddddddddddddddddddddddddddddddd";
    const ZED: &str = "zed-token-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const BOT: &str = "bot-token-ffffffffffffffffffffffffffffffffffff";
    /// The same people with less: a `read` token for an owner and a maintainer, a `triage` one for the
    /// maintainer. The lower of the token's grant and the person's level is what counts.
    const OLIVE_READ: &str = "olive-read-gggggggggggggggggggggggggggggggggg";
    const MAX_READ: &str = "max-read-hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh";
    const MAX_TRIAGE: &str = "max-triage-iiiiiiiiiiiiiiiiiiiiiiiiiiiiiiiiiiii";
    const LONG_BOT: &str = "long-bot-jjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjj";
    /// An agent that may read checks and nothing else.
    const CHECKS_BOT: &str = "checks-bot-kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk";

    fn tokens() -> ApiTokens {
        let (agent, person) = ("a".repeat(64), "b".repeat(64));
        ApiTokens::parse(&format!(
            "user:olive acme admin {OLIVE}\nuser:max acme maintain {MAX}\nuser:dana acme triage {DANA}\nuser:nick acme triage {NICK}\n\
             user:zed other admin {ZED}\nagent:waaagh@olive acme settings:write {BOT}\n\
             user:olive acme read {OLIVE_READ}\nuser:max acme read {MAX_READ}\nuser:max acme triage {MAX_TRIAGE}\n\
             agent:{agent}@{person} acme settings:write {LONG_BOT}\nagent:chk@olive acme checks:read {CHECKS_BOT}"
        ))
        .expect("tokens")
    }

    struct Stores {
        trust: Arc<trust::MemStore>,
        vouches: Arc<vouch::MemStore>,
        actions: Arc<action::MemStore>,
        clock: Arc<Fake>,
    }

    /// acme: olive an owner, max a maintainer, dana a contributor; nick has a token and no level.
    async fn app() -> (Router, Stores) {
        app_with(None).await
    }

    /// As [`app`], with the organizations' settings in `settings`.
    async fn app_with(settings: Option<Arc<dyn settings_store::Store>>) -> (Router, Stores) {
        app_on(settings, None).await
    }

    /// As [`app_with`], on a mek whose GitHub App is `accounts`.
    async fn app_on(settings: Option<Arc<dyn settings_store::Store>>, accounts: Option<Accounts>) -> (Router, Stores) {
        let clock = Arc::new(Fake::at_unix(1_000));
        let actions = Arc::new(action::MemStore::new(clock.clone()));
        let trust = Arc::new(trust::MemStore::new(actions.clone()));
        let vouches = Arc::new(vouch::MemStore::new(clock.clone(), actions.clone(), trust.clone()));
        let (acme, olive) = (Name::new("acme").expect("name"), Principal::person(Name::new("olive").expect("name")));
        let id = |n: u64| trust::GithubId::new(n).expect("an id");
        let account = |login: &Name, n: u64| trust::Account::new(login.clone(), id(n));
        trust.found(&account(&acme, 1), &account(olive.user(), 2)).await.expect("found");
        let climb = |who: &'static str, levels: &'static [Level]| {
            let (trust, acme, olive) = (trust.clone(), acme.clone(), olive.clone());
            async move {
                for to in levels {
                    trust.change(&acme, &olive, &Name::new(who).expect("name"), *to).await.expect("one step");
                }
            }
        };
        climb("max", &[Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer]).await;
        climb("dana", &[Level::Vetted, Level::Contributor]).await;
        let api =
            PeopleApi::new(tokens(), trust.clone(), vouches.clone(), actions.clone()).for_repositories(["acme/widgets", "acme/gadgets"]);
        let api = match settings {
            Some(settings) => api.with_settings(settings),
            None => api,
        };
        let api = match accounts {
            Some(accounts) => api.with_accounts(accounts),
            None => api,
        };
        let state = AppState::new(Config { people: Some(api), clock: clock.clone(), ..Config::default() });
        (crate::router(state), Stores { trust, vouches, actions, clock })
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

    fn level(body: &str) -> String {
        json!({ "level": body }).to_string()
    }

    /// `PUT` a level; the status and the error's message.
    async fn put(app: &Router, who: &str, token: &str, to: &str) -> (StatusCode, String) {
        let (status, body) = call(app, "PUT", &format!("/api/owners/acme/people/{who}"), Some(token), &level(to)).await;
        (status, body["error"]["message"].as_str().unwrap_or_default().to_owned())
    }

    const ROUTES: &[(&str, &str)] = &[
        ("GET", "/api/owners/acme/people"),
        ("GET", "/api/owners/acme/people/sam"),
        ("PUT", "/api/owners/acme/people/sam"),
        ("PUT", "/api/owners/acme/people/sam/agents/waaagh"),
        ("GET", "/api/owners/acme/people/sam/log"),
        ("POST", "/api/owners/acme/actions/1/undo"),
        ("GET", "/api/owners/acme/transfer"),
        ("PUT", "/api/owners/acme/transfer"),
        ("DELETE", "/api/owners/acme/transfer"),
        ("POST", "/api/owners/acme/transfer/accept"),
        ("POST", "/api/repos/acme/widgets/vouches"),
        ("POST", "/api/repos/acme/widgets/reports"),
        ("GET", "/api/repos/acme/widgets/people/sam/statements"),
        ("GET", "/api/repos/acme/widgets/queue"),
        ("POST", "/api/repos/acme/widgets/statements/1/retract"),
        ("POST", "/api/repos/acme/widgets/statements/1/hide"),
        ("POST", "/api/repos/acme/widgets/statements/1/unhide"),
        ("GET", "/api/repos/acme/widgets/statements/1/log"),
    ];

    #[tokio::test]
    async fn without_the_secret_the_routes_are_not_there() {
        let app = crate::router(AppState::new(Config::default()));
        for (method, path) in ROUTES {
            let (status, _) = call(&app, method, path, Some(OLIVE), "{}").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
        }
    }

    #[tokio::test]
    async fn every_route_asks_for_the_token_first() {
        let (app, _) = app().await;
        for (method, path) in ROUTES {
            for token in [None, Some("not-a-token-at-all-not-a-token-at-all")] {
                let (status, body) = call(&app, method, path, token, &"x".repeat(MAX_BODY + 1)).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}: {body}");
            }
        }
    }

    /// A stranger learns nothing from a refusal: the same answer whether the person, the tenant, the
    /// repository or the statement exists, for a person with no level, one too low, an agent and
    /// another tenant's.
    #[tokio::test]
    async fn a_refusal_names_nothing() {
        let (app, stores) = app().await;
        // Something to find: sam exists (olive vouches), a report and a vouch stand.
        let (status, _) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(DANA), r#"{"about":"sam","reason":"spam"}"#).await;
        assert_eq!(status, StatusCode::OK);
        let asks: &[(&str, &str, &str)] = &[
            ("GET", "/api/owners/acme/people", ""),
            ("GET", "/api/owners/acme/people/sam", ""),
            ("GET", "/api/owners/acme/people/nobody", ""),
            ("PUT", "/api/owners/acme/people/sam", r#"{"level":"vetted"}"#),
            ("PUT", "/api/owners/acme/people/nobody", r#"{"level":"vetted"}"#),
            ("PUT", "/api/owners/acme/people/sam/agents/waaagh", r#"{"level":"vetted"}"#),
            ("GET", "/api/owners/acme/people/sam/log", ""),
            ("POST", "/api/owners/acme/actions/1/undo", ""),
            ("POST", "/api/owners/acme/actions/999/undo", ""),
            ("GET", "/api/owners/acme/transfer", ""),
            ("PUT", "/api/owners/acme/transfer", r#"{"to":"max"}"#),
            ("PUT", "/api/owners/acme/transfer", r#"{"to":"nobody"}"#),
            ("DELETE", "/api/owners/acme/transfer", ""),
            ("POST", "/api/owners/acme/transfer/accept", ""),
            ("GET", "/api/repos/acme/widgets/people/sam/statements", ""),
            ("GET", "/api/repos/acme/nowhere/people/nobody/statements", ""),
            ("POST", "/api/repos/acme/widgets/statements/1/hide", ""),
            ("POST", "/api/repos/acme/widgets/statements/999/hide", ""),
            ("POST", "/api/repos/acme/widgets/statements/1/unhide", ""),
            ("GET", "/api/repos/acme/widgets/statements/1/log", ""),
            ("GET", "/api/owners/nowhere/people", ""),
            ("GET", "/api/repos/nowhere/widgets/statements/1/log", ""),
        ];
        // No level, too low a level, an agent for an owner, and a token of another tenant.
        for token in [NICK, DANA, BOT, ZED] {
            let mut answers = Vec::new();
            for (method, path, body) in asks {
                let (status, body) = call(&app, method, path, Some(token), body).await;
                // Reading one's own level is the one thing anyone may; the rest is the same answer.
                answers.push((status, body.to_string()));
            }
            let first = &answers[0];
            assert_eq!(first.0, StatusCode::FORBIDDEN, "{first:?}");
            assert!(first.1.contains(DENIED), "{first:?}");
            for ((method, path, _), answer) in asks.iter().zip(&answers) {
                assert_eq!(answer, first, "{method} {path} for {token}");
            }
        }
        assert_eq!(stores.trust.level(&Name::new("acme").expect("n"), &Name::new("nick").expect("n")).await.expect("l"), Level::Stranger);
    }

    #[tokio::test]
    async fn a_maintainer_changes_a_level_and_it_is_in_the_log() {
        let (app, stores) = app().await;
        let (status, body) = call(&app, "PUT", "/api/owners/acme/people/nick", Some(MAX), &level("vetted")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["person"]["level"], "vetted");
        assert_eq!(body["entry"]["actor"], "user:max");
        assert_eq!(body["entry"]["target"], "trust/acme/nick");
        let (_, log) = call(&app, "GET", "/api/owners/acme/people/nick/log", Some(MAX), "").await;
        assert_eq!(log["entries"][0]["id"], body["entry"]["id"]);
        // Nick reads their own level, nobody else's.
        let (status, own) = call(&app, "GET", "/api/owners/acme/people/nick", Some(NICK), "").await;
        assert_eq!((status, own["person"]["level"].as_str()), (StatusCode::OK, Some("vetted")));
        assert_eq!(call(&app, "GET", "/api/owners/acme/people/max", Some(NICK), "").await.0, StatusCode::FORBIDDEN);
        // Undone by a person above both, and in the log twice.
        let id = body["entry"]["id"].as_u64().expect("id");
        let (status, undone) = call(&app, "POST", &format!("/api/owners/acme/actions/{id}/undo"), Some(MAX), "").await;
        assert_eq!(status, StatusCode::OK, "{undone}");
        let (_, own) = call(&app, "GET", "/api/owners/acme/people/nick", Some(MAX), "").await;
        assert_eq!(own["person"]["level"], "stranger");
        assert_eq!(
            stores
                .actions
                .log(&trust::target(&Name::new("acme").expect("n"), &Name::new("nick").expect("n")), 10)
                .await
                .expect("log")
                .len(),
            2
        );
        // The list names everyone with a level.
        let (_, people) = call(&app, "GET", "/api/owners/acme/people", Some(OLIVE), "").await;
        let names: Vec<&str> = people["people"].as_array().expect("list").iter().filter_map(|p| p["name"].as_str()).collect();
        assert_eq!(names, ["dana", "max", "olive"]);
    }

    /// Decided 2026-12-20 and on mek#482: nobody changes their own level or one at or above it; a tenant
    /// has one owner, whom no change of level makes or changes (a transfer does); no agent changes a level, whoever it acts for.
    #[tokio::test]
    async fn the_owners_rules_hold_on_the_route() {
        let (app, _) = app().await;
        // Their own, whatever the level.
        for (who, token) in [("max", MAX), ("olive", OLIVE)] {
            for to in ["stranger", "vetted", "maintainer", "owner"] {
                let (status, why) = put(&app, who, token, to).await;
                assert!(status.is_client_error(), "{who} to {to}: {status} {why}");
            }
        }
        assert_eq!(put(&app, "max", MAX, "stranger").await.1, "nobody changes their own level");
        // At or above their own: a maintainer can't make another maintainer, nor lower an owner.
        let (status, why) = put(&app, "dana", MAX, "maintainer").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{why}");
        assert!(why.contains("skips"), "{why}");
        assert_eq!(put(&app, "olive", MAX, "maintainer").await.0, StatusCode::FORBIDDEN);
        // An agent for an owner changes nothing.
        let (status, _) = call(&app, "PUT", "/api/owners/acme/people/nick", Some(BOT), &level("vetted")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Nobody is made an owner, not even by the owner, and the owner's level is changed by nobody.
        let (status, why) = put(&app, "max", OLIVE, "owner").await;
        assert_eq!((status, why.contains("one owner")), (StatusCode::FORBIDDEN, true), "{why}");
        assert_eq!(put(&app, "dana", OLIVE, "owner").await.0, StatusCode::FORBIDDEN);
        let (status, why) = put(&app, "olive", MAX, "maintainer").await;
        assert_eq!((status, why.contains("changed by nobody")), (StatusCode::FORBIDDEN, true), "{why}");
        let agent = "/api/owners/acme/people/olive/agents/waaagh";
        let (status, body) = call(&app, "PUT", agent, Some(OLIVE), &level("owner")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "an agent is never made an owner either: {body}");
        let (_, people) = call(&app, "GET", "/api/owners/acme/people", Some(OLIVE), "").await;
        let owners = people["people"].as_array().expect("list").iter().filter(|p| p["level"] == "owner").count();
        assert_eq!(owners, 1, "{people}");
    }

    /// Decided on mek#492: the owner hands the org to a maintainer, who accepts, and then the old owner is a
    /// maintainer. Whoever else asks, at any step, is refused with the same 403 as everything else.
    #[tokio::test]
    async fn the_owner_hands_the_org_to_a_maintainer_who_accepts() {
        let (app, stores) = app().await;
        let uri = "/api/owners/acme/transfer";
        let none = (StatusCode::OK, JsonValue::Null);
        let (status, open) = call(&app, "GET", uri, Some(OLIVE), "").await;
        assert_eq!((status, open["transfer"].is_null()), (none.0, true), "{open}");
        // Only a maintainer, who is already known: not a stranger, not oneself, not an agent's name.
        for (to, why) in [("nick", "maintainer"), ("olive", "themself"), ("waaagh@max", "name"), ("dana", "maintainer")] {
            let (status, body) = call(&app, "PUT", uri, Some(OLIVE), &json!({ "to": to }).to_string()).await;
            assert!(status.is_client_error() && body.to_string().contains(why), "{to}: {status} {body}");
        }
        let (status, body) = call(&app, "PUT", uri, Some(OLIVE), r#"{"to":"max","by":"me"}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        // Started, with the person as the ladder keys them and the level held.
        let (status, started) = call(&app, "PUT", uri, Some(OLIVE), r#"{"to":"MAX"}"#).await;
        assert_eq!(status, StatusCode::OK, "{started}");
        assert_eq!((started["transfer"]["from"].as_str(), started["transfer"]["to"]["name"].as_str()), (Some("olive"), Some("max")));
        assert_eq!(started["transfer"]["to"]["level"], "maintainer");
        assert_eq!(started["entry"]["what"], "trust.transfer.start");
        // The owner and the one named see it; nobody else is told anything.
        for token in [OLIVE, MAX] {
            let (status, seen) = call(&app, "GET", uri, Some(token), "").await;
            assert_eq!((status, seen["transfer"]["to"]["name"].as_str()), (StatusCode::OK, Some("max")), "{seen}");
        }
        let denied_all = |answers: Vec<(StatusCode, JsonValue)>| {
            assert!(answers.iter().all(|(s, b)| *s == StatusCode::FORBIDDEN && b.to_string().contains(DENIED)), "{answers:?}");
        };
        let mut answers = Vec::new();
        for token in [DANA, NICK, ZED, BOT] {
            answers.push(call(&app, "GET", uri, Some(token), "").await);
        }
        // Not accepted by the owner, a stranger, a contributor, an agent, a token below maintain, nor the person
        // named through an agent's header.
        for token in [OLIVE, NICK, DANA, ZED, BOT, MAX_READ, MAX_TRIAGE] {
            answers.push(call(&app, "POST", "/api/owners/acme/transfer/accept", Some(token), "").await);
        }
        let mut sent = axum::http::Request::builder().method("POST").uri("/api/owners/acme/transfer/accept");
        sent = sent.header("authorization", format!("Bearer {MAX}")).header(ACTING_AS, "agent");
        let resp = app.clone().oneshot(sent.body(Body::empty()).expect("request")).await.expect("response");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        denied_all(answers);
        // Nor withdrawn or restarted by anyone but the owner: a maintainer, an agent, the owner's own agent, the
        // owner with a token below admin.
        let mut answers = Vec::new();
        for token in [MAX, NICK, BOT, OLIVE_READ] {
            answers.push(call(&app, "DELETE", uri, Some(token), "").await);
            answers.push(call(&app, "PUT", uri, Some(token), r#"{"to":"max"}"#).await);
        }
        denied_all(answers);
        let (_, seen) = call(&app, "GET", uri, Some(OLIVE), "").await;
        assert_eq!(seen["transfer"]["to"]["name"], "max", "none of that changed it");
        // Accepted: max is the owner, olive a maintainer, in the log by max, and olive may no more.
        let (status, done) = call(&app, "POST", "/api/owners/acme/transfer/accept", Some(MAX), "").await;
        assert_eq!(status, StatusCode::OK, "{done}");
        assert_eq!((done["owner"]["name"].as_str(), done["previous"]["name"].as_str()), (Some("max"), Some("olive")));
        let (_, people) = call(&app, "GET", "/api/owners/acme/people", Some(MAX), "").await;
        let levels: Vec<(String, String)> = people["people"]
            .as_array()
            .expect("list")
            .iter()
            .map(|p| (p["name"].as_str().unwrap_or_default().to_owned(), p["level"].as_str().unwrap_or_default().to_owned()))
            .collect();
        assert!(levels.contains(&("max".into(), "owner".into())) && levels.contains(&("olive".into(), "maintainer".into())), "{levels:?}");
        let acme = Name::new("acme").expect("name");
        let log = stores.actions.log(&trust::transfer_target(&acme), action::MAX_LOG).await.expect("log");
        assert_eq!(log.iter().map(|e| e.action.what.as_str()).collect::<Vec<_>>(), [trust::ACCEPT, trust::START]);
        assert!(log.iter().all(|e| e.action.principal.user().as_str() != "olive" || e.action.what == trust::START));
        let (status, _) = call(&app, "PUT", uri, Some(OLIVE), r#"{"to":"max"}"#).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "the old owner is a maintainer now");
        let (status, _) = call(&app, "POST", "/api/owners/acme/transfer/accept", Some(MAX), "").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "accepted once");
    }

    /// A GitHub with the App installed on `acme` (1), whose people are `sam` (4) and `max` (3).
    fn github() -> (Accounts, Arc<mek_github::fake::FakeGithub>) {
        use mek_github::fake::FakeGithub;
        static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let pem = KEY.get_or_init(mek_testkit::rsa_key);
        let clock: mek_core::clock::SharedClock = Arc::new(Fake::at_unix(1_000));
        let github = Arc::new(FakeGithub::new(pem, clock.clone()));
        for (login, id, kind) in [("acme", 1, "Organization"), ("sam", 4, "User"), ("max", 3, "User")] {
            github.account(login, id, kind);
        }
        github.installed("acme");
        (Accounts::new(FakeGithub::settings(pem, "https://api.github.com"), github.clone(), clock), github)
    }

    fn account(login: &str, id: u64) -> trust::Account {
        trust::Account::new(Name::new(login).expect("name"), trust::GithubId::new(id).expect("an id"))
    }

    /// mek#540: a level granted over the route is the account's that has the login then, and a login that changed
    /// hands isn't raised from the old holder's level. Going down asks GitHub nothing.
    #[tokio::test]
    async fn a_grant_is_bound_to_the_github_account() {
        let (accounts, github) = github();
        let (app, stores) = app_on(None, Some(accounts)).await;
        let acme = account("acme", 1);
        let read = async |login: &str, id: u64| stores.trust.level_of_account(&acme, &account(login, id)).await;
        assert_eq!(put(&app, "sam", MAX, "vetted").await.0, StatusCode::OK);
        assert_eq!(read("sam", 4).await, Ok(Level::Vetted));
        assert_eq!(read("sam", 5).await, Err(Trust::OtherAccount(Name::new("sam").expect("name")).into()));

        // Nobody's login, and a refusal of the ladder's own, which asks GitHub nothing.
        let (status, why) = put(&app, "nobody", MAX, "vetted").await;
        assert_eq!((status, why.contains("no person on GitHub")), (StatusCode::UNPROCESSABLE_ENTITY, true), "{why}");
        let asked = github.requests();
        assert_eq!(put(&app, "sam", MAX, "maintainer").await.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(put(&app, "max", MAX, "owner").await.0, StatusCode::FORBIDDEN);
        assert_eq!(put(&app, "sam", NICK, "contributor").await.0, StatusCode::FORBIDDEN);
        assert_eq!(github.requests(), asked);

        // sam's login is another account's now.
        github.account("sam", 5, "User");
        let (status, why) = put(&app, "sam", MAX, "contributor").await;
        assert_eq!((status, why.contains("another GitHub account")), (StatusCode::CONFLICT, true), "{why}");
        assert_eq!(read("sam", 4).await, Ok(Level::Vetted), "nothing changed");

        // GitHub down: nothing is granted, and a level still goes down.
        github.trouble(mek_github::fake::Trouble::Broken("/"));
        let (status, why) = put(&app, "sam", MAX, "contributor").await;
        assert_eq!((status, why.contains("nothing was changed")), (StatusCode::SERVICE_UNAVAILABLE, true), "{why}");
        assert_eq!(put(&app, "sam", MAX, "stranger").await.0, StatusCode::OK);
        github.unbreak();
        assert_eq!(put(&app, "sam", MAX, "vetted").await.0, StatusCode::OK);
        assert_eq!(read("sam", 5).await, Ok(Level::Vetted), "granted to the new holder, from stranger");
    }

    /// Without an App, or with one that isn't installed on the tenant, a level is granted to the login as before, and
    /// counts for nothing that names an account.
    #[tokio::test]
    async fn without_an_installation_a_grant_names_the_login_alone() {
        let pem = mek_testkit::rsa_key();
        let clock: mek_core::clock::SharedClock = Arc::new(Fake::at_unix(1_000));
        let nowhere = Arc::new(mek_github::fake::FakeGithub::new(&pem, clock.clone()));
        let settings = mek_github::fake::FakeGithub::settings(&pem, "https://api.github.com");
        for accounts in [None, Some(Accounts::new(settings, nowhere, clock))] {
            let (app, stores) = app_on(None, accounts).await;
            assert_eq!(put(&app, "sam", MAX, "vetted").await.0, StatusCode::OK);
            let sam = account("sam", 4);
            assert_eq!(stores.trust.level(&account("acme", 1).login, &sam.login).await, Ok(Level::Vetted));
            assert_eq!(stores.trust.level_of_account(&account("acme", 1), &sam).await, Err(Trust::Unbound(sam.login.clone()).into()));
        }
    }

    /// Accepting a transfer grants Owner: it is bound to the account of the person named, and GitHub is asked about
    /// nobody else, whose refusal is the same as ever.
    #[tokio::test]
    async fn an_accepted_transfer_is_bound_to_the_github_account() {
        let (accounts, github) = github();
        let (app, stores) = app_on(None, Some(accounts)).await;
        let accept = "/api/owners/acme/transfer/accept";
        assert_eq!(call(&app, "PUT", "/api/owners/acme/transfer", Some(OLIVE), r#"{"to":"max"}"#).await.0, StatusCode::OK);
        let (status, body) = call(&app, "POST", accept, Some(OLIVE), "").await;
        assert_eq!((status, body.to_string().contains(DENIED)), (StatusCode::FORBIDDEN, true), "{body}");
        assert_eq!(github.requests(), 0);
        github.trouble(mek_github::fake::Trouble::Broken("/"));
        assert_eq!(call(&app, "POST", accept, Some(MAX), "").await.0, StatusCode::SERVICE_UNAVAILABLE);
        github.unbreak();
        assert_eq!(call(&app, "POST", accept, Some(MAX), "").await.0, StatusCode::OK, "the offer still stood");
        assert_eq!(stores.trust.level_of_account(&account("acme", 1), &account("max", 3)).await, Ok(Level::Owner));
        assert_eq!(stores.trust.level_of_account(&account("acme", 1), &account("olive", 2)).await, Ok(Level::Maintainer));
    }

    /// mek#540: the login of the maintainer named is another account's by the time the offer is accepted. Its token still
    /// names the login, but the level is the first account's: nothing moves, and the offer stands for that account.
    #[tokio::test]
    async fn a_reused_login_does_not_accept_a_transfer() {
        let (accounts, github) = github();
        let (app, stores) = app_on(None, Some(accounts)).await;
        let (transfer, accept) = ("/api/owners/acme/transfer", "/api/owners/acme/transfer/accept");
        // A grant over the route binds max to account 3.
        for to in ["collaborator", "maintainer"] {
            assert_eq!(put(&app, "max", OLIVE, to).await.0, StatusCode::OK);
        }
        assert_eq!(call(&app, "PUT", transfer, Some(OLIVE), r#"{"to":"max"}"#).await.0, StatusCode::OK);
        let read = async |login: &str, id: u64| stores.trust.level_of_account(&account("acme", 1), &account(login, id)).await;

        github.account("max", 9, "User");
        let (status, body) = call(&app, "POST", accept, Some(MAX), "").await;
        assert_eq!((status, body.to_string().contains("another GitHub account")), (StatusCode::CONFLICT, true), "{body}");
        assert_eq!(read("max", 9).await, Err(Trust::OtherAccount(Name::new("max").expect("name")).into()));
        assert_eq!((read("max", 3).await, read("olive", 2).await), (Ok(Level::Maintainer), Ok(Level::Owner)));

        github.account("max", 3, "User");
        assert_eq!(call(&app, "POST", accept, Some(MAX), "").await.0, StatusCode::OK, "the offer still stood");
        assert_eq!(read("max", 3).await, Ok(Level::Owner));
    }

    /// The owner withdraws until it is accepted; a second start replaces the first; an agent starts and
    /// accepts nothing, also with its person's token and the header that says it is an agent.
    #[tokio::test]
    async fn a_transfer_is_withdrawn_or_replaced_and_an_agent_does_neither() {
        let (app, _) = app().await;
        let uri = "/api/owners/acme/transfer";
        let (status, body) = call(&app, "DELETE", uri, Some(OLIVE), "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "the owner is told there is none: {body}");
        assert_eq!(call(&app, "PUT", uri, Some(OLIVE), r#"{"to":"max"}"#).await.0, StatusCode::OK);
        let (status, withdrawn) = call(&app, "DELETE", uri, Some(OLIVE), "").await;
        assert_eq!((status, withdrawn["entry"]["what"].as_str()), (StatusCode::OK, Some("trust.transfer.withdraw")), "{withdrawn}");
        assert_eq!(call(&app, "POST", "/api/owners/acme/transfer/accept", Some(MAX), "").await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "GET", uri, Some(MAX), "").await.0, StatusCode::FORBIDDEN, "no longer told to the one named");
        // An agent, with its own token or its person's with the header: nothing.
        let as_agent = |method: &str, path: &str, token: &str, body: &str| {
            let request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {token}"))
                .header(ACTING_AS, "agent")
                .body(Body::from(body.to_owned()))
                .expect("request");
            let app = app.clone();
            async move { app.oneshot(request).await.expect("response").status() }
        };
        assert_eq!(as_agent("PUT", uri, OLIVE, r#"{"to":"max"}"#).await, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "PUT", uri, Some(BOT), r#"{"to":"max"}"#).await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "GET", uri, Some(OLIVE), "").await.1["transfer"], JsonValue::Null);
        // Replaced: the second start names someone else, and the first person no longer accepts.
        for to in ["collaborator", "maintainer"] {
            assert_eq!(put(&app, "dana", OLIVE, to).await.0, StatusCode::OK);
        }
        assert_eq!(call(&app, "PUT", uri, Some(OLIVE), r#"{"to":"max"}"#).await.0, StatusCode::OK);
        assert_eq!(call(&app, "PUT", uri, Some(OLIVE), r#"{"to":"dana"}"#).await.0, StatusCode::OK);
        assert_eq!(call(&app, "POST", "/api/owners/acme/transfer/accept", Some(MAX), "").await.0, StatusCode::FORBIDDEN);
        assert_eq!(as_agent("POST", "/api/owners/acme/transfer/accept", MAX, "").await, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "POST", "/api/owners/acme/transfer/accept", Some(BOT), "").await.0, StatusCode::FORBIDDEN);
        // Lowering the person named ends it: the owner is told there is none.
        assert_eq!(put(&app, "dana", OLIVE, "collaborator").await.0, StatusCode::OK);
        assert_eq!(call(&app, "GET", uri, Some(OLIVE), "").await.1["transfer"], JsonValue::Null);
    }

    /// Decided on mek#482: any person sets the level of their own agent, up to their own, with a token of
    /// `triage` or more; never someone else's, a person's, or with a `read` token.
    #[tokio::test]
    async fn a_person_sets_their_own_agent_up_to_their_own_level() {
        let (app, _) = app().await;
        let own = "/api/owners/acme/people/dana/agents/waaagh";
        // Dana is a contributor with a `triage` token.
        for (to, status) in [("vetted", StatusCode::OK), ("contributor", StatusCode::OK), ("collaborator", StatusCode::FORBIDDEN)] {
            let (got, body) = call(&app, "PUT", own, Some(DANA), &level(to)).await;
            assert_eq!(got, status, "{to}: {body}");
        }
        // Not max's agent, not a person, not with a `read` token; and an owner's agent stops at maintainer.
        let (status, body) = call(&app, "PUT", "/api/owners/acme/people/max/agents/waaagh", Some(DANA), &level("vetted")).await;
        assert_eq!((status, body.to_string().contains(DENIED)), (StatusCode::FORBIDDEN, true), "{body}");
        assert_eq!(put(&app, "nick", DANA, "vetted").await.0, StatusCode::FORBIDDEN);
        let (status, _) = call(&app, "PUT", "/api/owners/acme/people/olive/agents/waaagh", Some(OLIVE_READ), &level("vetted")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let mine = "/api/owners/acme/people/olive/agents/waaagh";
        for to in ["vetted", "contributor", "collaborator", "maintainer"] {
            assert_eq!(call(&app, "PUT", mine, Some(OLIVE), &level(to)).await.0, StatusCode::OK, "{to}");
        }
        let (status, body) = call(&app, "PUT", mine, Some(OLIVE), &level("owner")).await;
        assert_eq!((status, body["error"]["message"].as_str().is_some_and(|m| m.contains("one owner"))), (StatusCode::FORBIDDEN, true));
        // An agent token sets nothing, for itself or another agent of the same person.
        assert_eq!(call(&app, "PUT", mine, Some(BOT), &level("vetted")).await.0, StatusCode::FORBIDDEN);
        assert_eq!(
            call(&app, "PUT", "/api/owners/acme/people/olive/agents/grot", Some(BOT), &level("vetted")).await.0,
            StatusCode::FORBIDDEN
        );
    }

    /// Decided on mek#482 (answer 6): a report by someone vetted or above limits the reported person for 24
    /// hours; they are told that they are limited and until when, never who reported them; strangers learn
    /// nothing; a maintainer lifts it, and it is in the log.
    #[tokio::test]
    async fn a_vetted_report_limits_the_reported_person_and_a_maintainer_lifts_it() {
        let (app, stores) = app().await;
        let limit = |who: &str| format!("/api/owners/acme/people/{who}/limit");
        let day = 24 * 60 * 60 * 1000;
        // Dana is a contributor: she vouches, until she is limited.
        assert_eq!(call(&app, "POST", "/api/repos/acme/widgets/vouches", Some(DANA), r#"{"about":"ann"}"#).await.0, StatusCode::OK);

        // Max, a maintainer, reports dana: dana is told, and not by whom.
        let (status, said) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(MAX), r#"{"about":"dana","reason":"rude"}"#).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        let report = said["statement"]["id"].as_u64().expect("an id");
        let (status, own) = call(&app, "GET", &limit("dana"), Some(DANA), "").await;
        assert_eq!(status, StatusCode::OK, "{own}");
        assert_eq!(
            (own["limited"].clone(), own["until_ms"].as_u64(), own["strictness"].clone()),
            (json!(true), Some(1_000_000 + day), json!("stranger"))
        );
        assert_eq!(own["until"], "1970-01-02T00:16:40Z");
        assert!(!own.to_string().contains("max") && own.get("report").is_none(), "never who reported: {own}");
        // What a stranger has: no vouching, with a refusal that says until when and not by whom.
        let (status, refusal) = call(&app, "POST", "/api/repos/acme/widgets/vouches", Some(DANA), r#"{"about":"bea"}"#).await;
        let message = refusal["error"]["message"].as_str().unwrap_or_default();
        assert_eq!((status, refusal["error"]["code"].clone()), (StatusCode::FORBIDDEN, json!("limited")), "{refusal}");
        assert!(message.contains("limited until 1970-01-02T00:16:40Z") && !message.contains("max"), "{message}");
        // Their report is received and queued, as a stranger's.
        let (status, said) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(DANA), r#"{"about":"bea","reason":"odd"}"#).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        let (_, queue) = call(&app, "GET", "/api/repos/acme/widgets/queue", Some(MAX), "").await;
        assert_eq!(queue["queue"].as_array().map(Vec::len), Some(1), "{queue}");

        // A maintainer reads who reported; strangers and agents are told nothing, the same 403.
        let (status, seen) = call(&app, "GET", &limit("dana"), Some(MAX), "").await;
        assert_eq!((status, seen["report"]["author"].clone(), seen["report"]["id"].as_u64()), (StatusCode::OK, json!("max"), Some(report)));
        for (token, why) in [(NICK, "a stranger"), (ZED, "another tenant"), (BOT, "an agent"), (CHECKS_BOT, "an agent that reads nothing")]
        {
            let (status, body) = call(&app, "GET", &limit("dana"), Some(token), "").await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{why}: {body}");
            assert!(body.to_string().contains(DENIED), "{why}: {body}");
        }
        assert_eq!(call(&app, "GET", &limit("dana"), None, "").await.0, StatusCode::UNAUTHORIZED);
        let (_, nobody) = call(&app, "GET", &limit("nobody"), Some(MAX), "").await;
        assert_eq!(nobody["limited"], false);
        assert_eq!(call(&app, "GET", &limit("nobody"), Some(NICK), "").await.0, StatusCode::FORBIDDEN, "not even whether someone exists");

        // Lifting is a maintainer's, with a token that writes, never an agent's or one's own.
        for (token, why) in
            [(DANA, "the limited person"), (NICK, "a stranger"), (MAX_READ, "a read token"), (BOT, "an agent"), (ZED, "another tenant")]
        {
            assert_eq!(call(&app, "DELETE", &limit("dana"), Some(token), "").await.0, StatusCode::FORBIDDEN, "{why}");
        }
        assert_eq!(call(&app, "GET", &limit("dana"), Some(DANA), "").await.1["limited"], true, "refusals lift nothing");
        let (status, lifted) = call(&app, "DELETE", &limit("Dana"), Some(MAX_TRIAGE), "").await;
        assert_eq!((status, lifted["lifted"]["report"].as_u64()), (StatusCode::OK, Some(report)), "{lifted}");
        assert_eq!(call(&app, "GET", &limit("dana"), Some(DANA), "").await.1["limited"], false);
        assert_eq!(call(&app, "DELETE", &limit("dana"), Some(MAX), "").await.0, StatusCode::CONFLICT, "once");
        assert_eq!(call(&app, "POST", "/api/repos/acme/widgets/vouches", Some(DANA), r#"{"about":"cy"}"#).await.0, StatusCode::OK);
        // In the statement's log, with who; the report is shown to maintainers as lifted.
        let (_, log) = call(&app, "GET", &format!("/api/repos/acme/widgets/statements/{report}/log"), Some(MAX), "").await;
        assert_eq!(
            (log["entries"][0]["what"].clone(), log["entries"][0]["actor"].clone()),
            (json!("vouch.lift"), json!("user:max")),
            "{log}"
        );
        let (_, said) = call(&app, "GET", "/api/repos/acme/widgets/people/dana/statements", Some(MAX), "").await;
        assert_eq!(said["statements"][0]["lifted"]["by"], "max", "{said}");
        // A limit that nobody lifts ends by itself, 24 hours after the report.
        stores.clock.advance(std::time::Duration::from_hours(25));
        let (_, report_again) =
            call(&app, "POST", "/api/repos/acme/widgets/reports", Some(MAX), r#"{"about":"nick","reason":"rude"}"#).await;
        assert_eq!(report_again["received"], true);
        assert_eq!(
            call(&app, "GET", &limit("nick"), Some(NICK), "").await.1["limited"],
            true,
            "nick is a stranger, and limited all the same"
        );
        stores.clock.advance(std::time::Duration::from_hours(24));
        assert_eq!(call(&app, "GET", &limit("nick"), Some(NICK), "").await.1["limited"], false);
    }

    /// The organization sets how strict the limit is: `quiet` also stops the limited person's reports, with the
    /// same refusal. Another organization, and the default, keep a stranger's limits.
    #[tokio::test]
    async fn an_organization_makes_the_limit_stricter() {
        use mek_settings::store::{Actor, MemStore, Store as _, Write};
        let settings = Arc::new(MemStore::new());
        let write =
            Write::set(Scope::tenant("acme").expect("tenant"), mek_settings::Key::Limit, "quiet", Actor::new("owner").expect("actor"), 1)
                .expect("a write");
        settings.write(&write).await.expect("stored");
        let (app, _) = app_with(Some(settings)).await;
        let (status, _) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(MAX), r#"{"about":"dana","reason":"rude"}"#).await;
        assert_eq!(status, StatusCode::OK);
        let (_, own) = call(&app, "GET", "/api/owners/acme/people/dana/limit", Some(DANA), "").await;
        assert_eq!(own["strictness"], "quiet", "{own}");
        let (status, refusal) =
            call(&app, "POST", "/api/repos/acme/widgets/reports", Some(DANA), r#"{"about":"bea","reason":"odd"}"#).await;
        assert_eq!((status, refusal["error"]["code"].clone()), (StatusCode::FORBIDDEN, json!("limited")), "{refusal}");
        let (_, queue) = call(&app, "GET", "/api/repos/acme/widgets/queue", Some(MAX), "").await;
        assert_eq!(queue["queue"].as_array().map(Vec::len), Some(0), "nothing was stored");
    }

    /// A settings store that fails: a report that can't limit anyone (a stranger's, an agent's) doesn't read it, so
    /// it is received; one that may does, and the answer is the 503 of any store failing.
    #[tokio::test]
    async fn a_report_that_cannot_limit_anyone_needs_no_setting() {
        use mek_settings::{
            Stored,
            store::{Claim, Entry, Holder, StoreError, Write},
        };
        struct Broken;
        impl settings_store::Store for Broken {
            fn stored<'a>(&'a self, _: &'a Scope) -> mek_core::cache::BoxFut<'a, Result<Stored, StoreError>> {
                Box::pin(async { Err(StoreError::Store("down".into())) })
            }
            fn write<'a>(&'a self, _: &'a Write) -> mek_core::cache::BoxFut<'a, Result<Option<Entry>, StoreError>> {
                Box::pin(async { Err(StoreError::Store("down".into())) })
            }
            fn log<'a>(&'a self, _: &'a Scope, _: usize) -> mek_core::cache::BoxFut<'a, Result<Vec<Entry>, StoreError>> {
                Box::pin(async { Err(StoreError::Store("down".into())) })
            }
            fn holder<'a>(&'a self, _: &'a Claim) -> mek_core::cache::BoxFut<'a, Result<Holder, StoreError>> {
                Box::pin(async { Err(StoreError::Store("down".into())) })
            }
            fn claim<'a>(&'a self, _: &'a Claim, _: u64) -> mek_core::cache::BoxFut<'a, Result<u64, StoreError>> {
                Box::pin(async { Err(StoreError::Store("down".into())) })
            }
            fn release<'a>(
                &'a self,
                _: &'a Claim,
                _: u64,
                _: &'a settings_store::Actor,
                _: u64,
            ) -> mek_core::cache::BoxFut<'a, Result<Option<Entry>, StoreError>> {
                Box::pin(async { Err(StoreError::Store("down".into())) })
            }
        }
        let (app, _) = app_with(Some(Arc::new(Broken))).await;
        let report = r#"{"about":"dana","reason":"rude"}"#;
        for token in [NICK, BOT] {
            assert_eq!(call(&app, "POST", "/api/repos/acme/widgets/reports", Some(token), report).await.0, StatusCode::OK, "{token}");
        }
        let (status, _) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(MAX), report).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    /// A person who can sign in reports, a stranger on the ladder too; an agent reports with a grant that
    /// writes, someone but its own person, and never reads the queue or the reasons. At most 50 reports
    /// by one author in a project, 429 for a stranger and a vetted person alike.
    #[tokio::test]
    async fn anyone_reports_and_an_author_has_a_limit() {
        let (app, _) = app().await;
        let report = |who: String| json!({ "about": who, "reason": "why" }).to_string();
        for i in 0..vouch::MAX_REPORTS {
            for token in [NICK, DANA] {
                let (status, body) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(token), &report(format!("p{i}"))).await;
                assert_eq!(status, StatusCode::OK, "{i}: {body}");
            }
        }
        let mut refusals = Vec::new();
        for token in [NICK, DANA] {
            let (status, body) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(token), &report("last".into())).await;
            refusals.push((status, body));
        }
        assert_eq!(refusals[0], refusals[1], "the same refusal, queued or not");
        assert_eq!(refusals[0].0, StatusCode::TOO_MANY_REQUESTS);
        // Another repository is another count. A token that isn't one reports nothing: no route for strangers.
        assert_eq!(call(&app, "POST", "/api/repos/acme/gadgets/reports", Some(NICK), &report("last".into())).await.0, StatusCode::OK);
        assert_eq!(call(&app, "POST", "/api/repos/acme/gadgets/reports", None, &report("last".into())).await.0, StatusCode::UNAUTHORIZED);
        // An agent reports within the same limit, and reads nothing.
        let (status, _) = call(&app, "POST", "/api/repos/acme/gadgets/reports", Some(BOT), &report("last".into())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(call(&app, "GET", "/api/repos/acme/gadgets/queue", Some(BOT), "").await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "GET", "/api/repos/acme/gadgets/people/last/statements", Some(BOT), "").await.0, StatusCode::FORBIDDEN);
        // A `read` token reports nothing: it writes nothing.
        let (status, _) = call(&app, "POST", "/api/repos/acme/gadgets/reports", Some(MAX_READ), &report("last".into())).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// When `mek` says an agent asks (a shell or a tool with its person's token), the request is the person's
    /// agent's and not the person's: its report is queued whatever the person's level, it never vouches,
    /// never reads reasons or the queue, never changes a level. The header only lowers what the token may do.
    #[tokio::test]
    async fn an_agent_with_its_persons_token_is_an_agent() {
        let (app, _) = app().await;
        let acting = |method: &str, path: &str, token: &str, body: &str| {
            let (app, method, path, token, body) = (app.clone(), method.to_owned(), path.to_owned(), token.to_owned(), body.to_owned());
            async move {
                let request = axum::http::Request::builder()
                    .method(method.as_str())
                    .uri(path)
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
        let said = r#"{"about":"sam","reason":"spam"}"#;
        // Dana is a contributor: asking as herself her report counts; asking as an agent it is queued.
        let (status, own) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(DANA), said).await;
        assert_eq!(status, StatusCode::OK, "{own}");
        let (status, body) = acting("POST", "/api/repos/acme/widgets/reports", NICK, r#"{"about":"lee","reason":"x"}"#).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = acting("POST", "/api/repos/acme/widgets/reports", MAX, said).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, queue) = call(&app, "GET", "/api/repos/acme/widgets/queue", Some(MAX), "").await;
        let queued: Vec<_> =
            queue["queue"].as_array().expect("queue").iter().map(|s| (s["author"].as_str(), s["queued"].as_bool())).collect();
        assert_eq!(queued, [(Some("mek@max"), Some(true)), (Some("mek@nick"), Some(true))], "an agent's, whoever's token");
        let (_, read) = call(&app, "GET", "/api/repos/acme/widgets/people/sam/statements", Some(MAX), "").await;
        let authors: Vec<_> = read["statements"].as_array().expect("list").iter().map(|s| s["author"].as_str()).collect();
        assert_eq!(authors, [Some("dana")], "the usual read has only the person's own");
        // Never about its own person; never a vouch; never a level; never a read of reasons or the queue.
        let (status, _) = acting("POST", "/api/repos/acme/widgets/reports", MAX, r#"{"about":"max","reason":"x"}"#).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = acting("POST", "/api/repos/acme/widgets/vouches", OLIVE, r#"{"about":"sam"}"#).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "an agent never vouches, though olive may");
        let (status, _) = acting("PUT", "/api/owners/acme/people/nick", OLIVE, &level("vetted")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = acting("POST", "/api/repos/acme/widgets/statements/1/hide", MAX, "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        for path in ["/api/repos/acme/widgets/queue", "/api/repos/acme/widgets/people/sam/statements"] {
            for token in [MAX, OLIVE] {
                let (status, body) = acting("GET", path, token, "").await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
            }
        }
        // It only lowers: a `read` token with it reports nothing, and without it nothing changes for anyone.
        let (status, _) = acting("POST", "/api/repos/acme/widgets/reports", MAX_READ, said).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "GET", "/api/repos/acme/widgets/queue", Some(MAX), "").await.0, StatusCode::OK);
    }

    /// A project is a name anyone may give: statements are about the people of the repositories mek serves,
    /// and any other is the same 403 as every refusal.
    #[tokio::test]
    async fn a_repository_mek_does_not_serve_is_refused() {
        let (app, _) = app().await;
        let said = r#"{"about":"sam","reason":"spam"}"#;
        for (method, path) in [
            ("POST", "/api/repos/acme/made-up/reports"),
            ("POST", "/api/repos/acme/made-up/vouches"),
            ("GET", "/api/repos/acme/made-up/queue"),
            ("GET", "/api/repos/acme/made-up/people/sam/statements"),
            ("POST", "/api/repos/acme/made-up/statements/1/retract"),
            ("GET", "/api/repos/acme/made-up/statements/1/log"),
        ] {
            let (status, body) = call(&app, method, path, Some(MAX), said).await;
            assert_eq!((status, body.to_string().contains(DENIED)), (StatusCode::FORBIDDEN, true), "{method} {path}: {body}");
        }
        assert_eq!(call(&app, "POST", "/api/repos/acme/widgets/reports", Some(MAX), said).await.0, StatusCode::OK);
        assert_eq!(
            call(&app, "POST", "/api/repos/ACME/Widgets/reports", Some(DANA), said).await.0,
            StatusCode::OK,
            "as GitHub ignores case"
        );
    }

    /// An agent's token that reads no settings (`checks:read` alone) reads nothing of the people: no list, no
    /// log, nobody's level, however high the agent was set.
    #[tokio::test]
    async fn an_agent_with_checks_read_only_reads_no_people() {
        let (app, _) = app().await;
        for to in ["vetted", "contributor", "collaborator", "maintainer"] {
            assert_eq!(call(&app, "PUT", "/api/owners/acme/people/olive/agents/chk", Some(OLIVE), &level(to)).await.0, StatusCode::OK);
            assert_eq!(call(&app, "PUT", "/api/owners/acme/people/olive/agents/waaagh", Some(OLIVE), &level(to)).await.0, StatusCode::OK);
        }
        for path in [
            "/api/owners/acme/people",
            "/api/owners/acme/people/olive",
            "/api/owners/acme/people/olive/log",
            "/api/repos/acme/widgets/statements/1/log",
        ] {
            let (status, body) = call(&app, "GET", path, Some(CHECKS_BOT), "").await;
            assert_eq!((status, body.to_string().contains(DENIED)), (StatusCode::FORBIDDEN, true), "{path}: {body}");
            assert!(
                call(&app, "GET", path, Some(BOT), "").await.0 != StatusCode::FORBIDDEN,
                "an agent with settings:write is as before: {path}"
            );
        }
    }

    /// What an agent can reach on these routes, pinned: an agent its person raised to maintainer reads the
    /// levels and the logs of who changed them, reports, and nothing else. The three lists are compared
    /// with the routes `people_routes` (api.rs) registers, read from its source, so a route added there
    /// and not put in one of them fails this.
    #[tokio::test]
    async fn what_an_agent_at_maintainer_can_and_cannot_reach_is_pinned() {
        const READS: &[(&str, &str)] = &[
            ("GET", "/api/owners/{owner}/people"),
            ("GET", "/api/owners/{owner}/people/{who}"),
            ("GET", "/api/owners/{owner}/people/{who}/log"),
            ("GET", "/api/repos/{owner}/{repo}/statements/{id}/log"),
        ];
        const REPORTS: &[(&str, &str)] = &[("POST", "/api/repos/{owner}/{repo}/reports")];
        const REFUSED: &[(&str, &str)] = &[
            ("DELETE", "/api/owners/{owner}/people/{who}/limit"),
            ("GET", "/api/owners/{owner}/people/{who}/limit"),
            ("PUT", "/api/owners/{owner}/people/{who}"),
            ("PUT", "/api/owners/{owner}/people/{who}/agents/{agent}"),
            ("POST", "/api/owners/{owner}/actions/{id}/undo"),
            ("GET", "/api/owners/{owner}/transfer"),
            ("PUT", "/api/owners/{owner}/transfer"),
            ("DELETE", "/api/owners/{owner}/transfer"),
            ("POST", "/api/owners/{owner}/transfer/accept"),
            ("POST", "/api/repos/{owner}/{repo}/vouches"),
            ("GET", "/api/repos/{owner}/{repo}/people/{who}/statements"),
            ("GET", "/api/repos/{owner}/{repo}/queue"),
            ("POST", "/api/repos/{owner}/{repo}/statements/{id}/retract"),
            ("POST", "/api/repos/{owner}/{repo}/statements/{id}/hide"),
            ("POST", "/api/repos/{owner}/{repo}/statements/{id}/unhide"),
        ];
        // The routes as registered: each `.route("PATH", get(..).put(..))` of `people_routes`.
        let source = include_str!("api.rs");
        let body = source.split("fn people_routes(").nth(1).and_then(|rest| rest.split("\n}\n").next()).expect("people_routes");
        let mut registered: Vec<(String, String)> = Vec::new();
        for line in body.lines().filter_map(|l| l.split_once(".route(\"").map(|(_, rest)| rest)) {
            let (path, methods) = line.split_once('"').expect("a path");
            for (word, method) in [("get(", "GET"), ("put(", "PUT"), ("post(", "POST"), ("delete(", "DELETE"), ("patch(", "PATCH")] {
                // A method's own call, not the end of a handler's name (`...get(`): the one before it is `(` or `.`.
                let own = methods.match_indices(word).any(|(i, _)| !methods[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_'));
                if own {
                    registered.push((method.to_owned(), path.to_owned()));
                }
            }
        }
        assert!(registered.len() >= 15, "read the routes: {registered:?}");
        let mut listed: Vec<(String, String)> =
            READS.iter().chain(REPORTS).chain(REFUSED).map(|(m, p)| ((*m).to_owned(), (*p).to_owned())).collect();
        listed.sort_unstable();
        registered.sort_unstable();
        assert_eq!(listed, registered, "every registered route is in exactly one list: put a new one in READS, REPORTS or REFUSED");
        // The concrete paths the rest of the test calls.
        let concrete = |path: &str| {
            path.replace("{owner}", "acme")
                .replace("{repo}", "widgets")
                .replace("{who}", "sam")
                .replace("{agent}", "waaagh")
                .replace("{id}", "1")
        };
        let (listed_reads, listed_reports, listed_refused): (Vec<_>, Vec<_>, Vec<_>) = (
            READS.iter().map(|(m, p)| (*m, concrete(p))).collect(),
            REPORTS.iter().map(|(m, p)| (*m, concrete(p))).collect(),
            REFUSED.iter().map(|(m, p)| (*m, concrete(p))).collect(),
        );

        let (app, _) = app().await;
        for to in ["vetted", "contributor", "collaborator", "maintainer"] {
            assert_eq!(call(&app, "PUT", "/api/owners/acme/people/olive/agents/waaagh", Some(OLIVE), &level(to)).await.0, StatusCode::OK);
        }
        let body = |method: &str, path: &str| match (method, path) {
            (_, p) if p.ends_with("/reports") => r#"{"about":"sam","reason":"odd"}"#.to_owned(),
            (_, p) if p.ends_with("/vouches") => r#"{"about":"sam"}"#.to_owned(),
            ("PUT", _) => level("vetted"),
            _ => String::new(),
        };
        for (method, path) in listed_reads.iter().chain(&listed_reports) {
            let (status, answer) = call(&app, method, path, Some(BOT), &body(method, path)).await;
            assert_eq!(status, StatusCode::OK, "{method} {path}: {answer}");
        }
        for (method, path) in &listed_refused {
            let (status, answer) = call(&app, method, path, Some(BOT), &body(method, path)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {answer}");
        }
        // And it changed nothing: no level of sam's, and the one report is queued.
        let (_, sam) = call(&app, "GET", "/api/owners/acme/people/sam", Some(OLIVE), "").await;
        assert_eq!(sam["person"]["level"], "stranger");
        let (_, queue) = call(&app, "GET", "/api/repos/acme/widgets/queue", Some(OLIVE), "").await;
        assert_eq!(queue["queue"].as_array().map(Vec::len), Some(1));
    }

    /// A cursor no database can hold is refused as one, the same on every store, not a failure of one.
    #[tokio::test]
    async fn a_cursor_past_every_id_is_a_bad_cursor() {
        let (app, _) = app().await;
        let past = mek_core::paginator::encode(&u64::MAX);
        for path in ["/api/repos/acme/widgets/queue", "/api/repos/acme/widgets/people/sam/statements"] {
            let (status, body) = call(&app, "GET", &format!("{path}?cursor={past}"), Some(MAX), "").await;
            assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_cursor")), "{path}");
        }
    }

    /// Reads of the queue and of what was said are paged: a page, and where the next one is.
    #[tokio::test]
    async fn the_queue_and_the_reads_have_pages() {
        let (app, _) = app().await;
        for who in ["p1", "p2", "p3"] {
            let (status, _) =
                call(&app, "POST", "/api/repos/acme/widgets/reports", Some(NICK), &json!({ "about": who, "reason": "x" }).to_string())
                    .await;
            assert_eq!(status, StatusCode::OK);
            let (status, _) =
                call(&app, "POST", "/api/repos/acme/widgets/reports", Some(DANA), &json!({ "about": "sam", "reason": who }).to_string())
                    .await;
            assert!(status == StatusCode::OK || status == StatusCode::CONFLICT);
        }
        let ids = |v: &JsonValue, list: &str| {
            v[list].as_array().expect("list").iter().map(|s| s["about"].as_str().unwrap_or_default().to_owned()).collect::<Vec<_>>()
        };
        let (_, first) = call(&app, "GET", "/api/repos/acme/widgets/queue?limit=2", Some(MAX), "").await;
        assert_eq!(ids(&first, "queue"), ["p3", "p2"]);
        let cursor = first["next"].as_str().expect("there is another page").to_owned();
        let (_, second) = call(&app, "GET", &format!("/api/repos/acme/widgets/queue?limit=2&cursor={cursor}"), Some(MAX), "").await;
        assert_eq!((ids(&second, "queue"), second["next"].is_null()), (vec!["p1".to_owned()], true));
        let (status, _) = call(&app, "GET", "/api/repos/acme/widgets/queue?cursor=not-a-cursor", Some(MAX), "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // The statements about one person page the same way: two vouched authors, a page of one.
        let (status, _) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(MAX), r#"{"about":"sam","reason":"again"}"#).await;
        assert_eq!(status, StatusCode::OK);
        let read = "/api/repos/acme/widgets/people/sam/statements";
        let (_, one) = call(&app, "GET", &format!("{read}?limit=1"), Some(MAX), "").await;
        assert_eq!(ids(&one, "statements").len(), 1);
        let cursor = one["next"].as_str().expect("another page").to_owned();
        let (_, two) = call(&app, "GET", &format!("{read}?limit=1&cursor={cursor}"), Some(MAX), "").await;
        assert_eq!((ids(&two, "statements").len(), two["next"].is_null()), (1, true), "{two}");
    }

    /// A write needs the token's grant and the person's level, the lower of the two: a `read` token
    /// writes nothing on any of these routes, whoever holds it.
    #[tokio::test]
    async fn a_read_token_writes_nothing() {
        let (app, stores) = app().await;
        let (project, sam) = (Project::parse("acme/widgets").expect("project"), Name::new("sam").expect("name"));
        let (status, report) =
            call(&app, "POST", "/api/repos/acme/widgets/reports", Some(DANA), r#"{"about":"sam","reason":"spam"}"#).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        let id = report["statement"]["id"].as_u64().expect("id");
        let say = r#"{"about":"sam","reason":"x"}"#;
        let writes: Vec<(&str, String, String)> = vec![
            ("PUT", "/api/owners/acme/people/nick".into(), level("vetted")),
            ("PUT", "/api/owners/acme/people/dana/agents/waaagh".into(), level("vetted")),
            ("POST", "/api/owners/acme/actions/1/undo".into(), String::new()),
            ("POST", "/api/repos/acme/widgets/vouches".into(), say.into()),
            ("POST", "/api/repos/acme/widgets/reports".into(), say.into()),
            ("POST", format!("/api/repos/acme/widgets/statements/{id}/retract"), String::new()),
            ("POST", format!("/api/repos/acme/widgets/statements/{id}/hide"), String::new()),
            ("POST", format!("/api/repos/acme/widgets/statements/{id}/unhide"), String::new()),
        ];
        // An owner's and a maintainer's `read` token alike are refused on every write route.
        for token in [OLIVE_READ, MAX_READ] {
            for (method, path, body) in &writes {
                let (status, answer) = call(&app, method, path, Some(token), body).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {answer}");
                assert!(answer.to_string().contains(DENIED), "{method} {path}: {answer}");
            }
        }
        // And nothing changed: nick has no level, the report stands, unhidden, unretracted.
        let nick = Name::new("nick").expect("name");
        assert_eq!(stores.trust.level(&Name::new("acme").expect("name"), &nick).await.expect("level"), Level::Stranger);
        let standing = stores.vouches.about(&project, &sam, 10, true, None).await.expect("about");
        assert_eq!(standing.len(), 1);
        assert!(standing[0].hidden.is_none() && standing[0].retracted_at_ms.is_none());
        // Reading is still theirs: the same people, with the same tokens.
        assert_eq!(call(&app, "GET", "/api/owners/acme/people", Some(OLIVE_READ), "").await.0, StatusCode::OK);
        assert_eq!(call(&app, "GET", "/api/repos/acme/widgets/people/sam/statements", Some(MAX_READ), "").await.0, StatusCode::OK);
    }

    /// Changing a level or undoing one needs `maintain` or `admin`, as settings do; vouching, reporting,
    /// retracting and hiding need `triage`. A maintainer with a `triage` token does the second only.
    #[tokio::test]
    async fn a_level_needs_a_maintain_token_and_a_statement_a_triage_one() {
        let (app, _) = app().await;
        let (status, body) = call(&app, "PUT", "/api/owners/acme/people/nick", Some(MAX_TRIAGE), &level("vetted")).await;
        assert_eq!((status, body.to_string().contains(DENIED)), (StatusCode::FORBIDDEN, true), "{body}");
        let (status, changed) = call(&app, "PUT", "/api/owners/acme/people/nick", Some(MAX), &level("vetted")).await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        let id = changed["entry"]["id"].as_u64().expect("id");
        assert_eq!(call(&app, "POST", &format!("/api/owners/acme/actions/{id}/undo"), Some(MAX_TRIAGE), "").await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "POST", &format!("/api/owners/acme/actions/{id}/undo"), Some(MAX), "").await.0, StatusCode::OK);
        let (status, report) =
            call(&app, "POST", "/api/repos/acme/widgets/reports", Some(MAX_TRIAGE), r#"{"about":"sam","reason":"spam"}"#).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        let id = report["statement"]["id"].as_u64().expect("id");
        // Another maintainer's report: hidden and shown again with a `triage` token.
        let (_, other) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(DANA), r#"{"about":"nick","reason":"rude"}"#).await;
        let other = other["statement"]["id"].as_u64().expect("id");
        for what in ["hide", "unhide"] {
            let path = format!("/api/repos/acme/widgets/statements/{other}/{what}");
            assert_eq!(call(&app, "POST", &path, Some(MAX_TRIAGE), "").await.0, StatusCode::OK, "{what}");
        }
        assert_eq!(
            call(&app, "POST", &format!("/api/repos/acme/widgets/statements/{id}/retract"), Some(MAX_TRIAGE), "").await.0,
            StatusCode::OK
        );
    }

    /// Who hid a report is for maintainers: its author, who may retract it, isn't told, in any answer.
    #[tokio::test]
    async fn the_author_of_a_report_is_not_told_who_hid_it() {
        let (app, _) = app().await;
        let (_, report) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(DANA), r#"{"about":"sam","reason":"spam"}"#).await;
        let id = report["statement"]["id"].as_u64().expect("id");
        assert!(report["statement"].get("hidden").is_none());
        let (status, hidden) = call(&app, "POST", &format!("/api/repos/acme/widgets/statements/{id}/hide"), Some(MAX), "").await;
        assert_eq!((status, hidden["statement"]["hidden"]["by"].as_str()), (StatusCode::OK, Some("max")), "{hidden}");
        // Dana is a contributor: her answer to retracting says it is retracted, and nothing of the hiding.
        let (status, retracted) = call(&app, "POST", &format!("/api/repos/acme/widgets/statements/{id}/retract"), Some(DANA), "").await;
        assert_eq!(status, StatusCode::OK, "{retracted}");
        assert!(retracted["statement"]["retracted_at_ms"].is_u64());
        assert!(!retracted.to_string().contains("hidden") && !retracted.to_string().contains("max"), "{retracted}");
        // A maintainer reads it, who hid it included.
        let (_, read) = call(&app, "GET", "/api/repos/acme/widgets/people/sam/statements?hidden=true", Some(MAX), "").await;
        assert_eq!(read["statements"][0]["hidden"]["by"], "max");
        // A maintainer hiding what isn't there is told no more than that: not that it is "of theirs".
        let (status, unknown) = call(&app, "POST", "/api/repos/acme/widgets/statements/999/hide", Some(MAX), "").await;
        assert_eq!((status, unknown["error"]["message"].as_str()), (StatusCode::NOT_FOUND, Some("no such statement in this project")));
    }

    /// A token whose agent and person names are too long together for one level's name is a 4xx, not a
    /// server's failure.
    #[tokio::test]
    async fn a_token_whose_names_are_too_long_is_refused_not_failed() {
        let (app, _) = app().await;
        let (status, body) = call(&app, "GET", "/api/owners/acme/people", Some(LONG_BOT), "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    #[tokio::test]
    async fn an_agents_level_is_its_own_and_never_above_its_person() {
        let (app, _) = app().await;
        assert_eq!(call(&app, "PUT", "/api/owners/acme/people/dana", Some(MAX), &level("collaborator")).await.0, StatusCode::OK);
        let agent = "/api/owners/acme/people/dana/agents/waaagh";
        let (status, body) = call(&app, "PUT", agent, Some(OLIVE), &level("maintainer")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = call(&app, "PUT", agent, Some(OLIVE), &level("vetted")).await;
        assert_eq!((status, body["person"]["name"].as_str()), (StatusCode::OK, Some("waaagh@dana")), "{body}");
        let (_, view) = call(&app, "GET", "/api/owners/acme/people/dana", Some(MAX), "").await;
        assert_eq!(view["agents"][0]["level"], "vetted");
        // Dana is lowered to a stranger, and the agent with her.
        assert_eq!(call(&app, "PUT", "/api/owners/acme/people/dana", Some(MAX), &level("stranger")).await.0, StatusCode::OK);
        let (_, view) = call(&app, "GET", "/api/owners/acme/people/dana", Some(MAX), "").await;
        assert_eq!(view["agents"], json!([]));
        let (status, log) = call(&app, "GET", "/api/owners/acme/people/dana/log?agent=waaagh", Some(MAX), "").await;
        // The agent's own level was set by olive, and lowered with dana: two entries, the second dana's lowering.
        assert_eq!((status, log["entries"].as_array().map(Vec::len)), (StatusCode::OK, Some(2)));
        // A person's name has no `@`, so a path can't name an agent's level as a person's.
        assert_eq!(
            call(&app, "PUT", "/api/owners/acme/people/waaagh@dana", Some(OLIVE), &level("vetted")).await.0,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn vouches_reports_and_hiding() {
        let (app, stores) = app().await;
        let project = Project::parse("acme/widgets").expect("project");
        let sam = Name::new("sam").expect("name");
        let said = |about: &str, reason: &str| json!({ "about": about, "reason": reason }).to_string();
        // To vouch, be vetted or above; one standing statement per person; an agent never vouches.
        let (status, why) = call(&app, "POST", "/api/repos/acme/widgets/vouches", Some(NICK), &said("sam", "fixed my build")).await;
        assert_eq!((status, why["error"]["message"].as_str()), (StatusCode::FORBIDDEN, Some("to vouch, be vetted or above")), "{why}");
        let (status, vouch) = call(&app, "POST", "/api/repos/acme/widgets/vouches", Some(MAX), &said("sam", "fixed my build")).await;
        assert_eq!(status, StatusCode::OK, "{vouch}");
        let (status, why) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(MAX), &said("sam", "no")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{why}");
        let (status, why) = call(&app, "POST", "/api/repos/acme/widgets/vouches", Some(BOT), &said("olive", "")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "an agent never vouches: {why}");
        let (status, why) = call(&app, "POST", "/api/repos/acme/widgets/vouches", Some(BOT), &said("sam", "")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "an agent never vouches: {why}");
        // An agent reports someone but its own person.
        let (status, _) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(BOT), &said("olive", "x")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(DANA), &said("dana", "x")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "nobody reports themselves");
        let (status, report) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(DANA), &said("sam", "spam")).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        let id = report["statement"]["id"].as_u64().expect("id");

        // Maintainers read them; an agent and a contributor don't. A stranger's and an agent's reports are
        // queued, not among them, and each is told only that its report was received.
        let (status, strangers) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(NICK), &said("sam", "no reason to")).await;
        assert_eq!(status, StatusCode::OK, "{strangers}");
        let (status, bots) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(BOT), &said("sam", "odd")).await;
        assert_eq!(status, StatusCode::OK, "{bots}");
        let keys = |v: &JsonValue| v["statement"].as_object().map(|o| o.keys().cloned().collect::<Vec<_>>());
        assert_eq!((strangers["received"].as_bool(), keys(&strangers)), (Some(true), keys(&report)), "the same answer, queued or not");
        assert_eq!(keys(&bots), keys(&report));
        let read = "/api/repos/acme/widgets/people/sam/statements";
        let (status, read_all) = call(&app, "GET", read, Some(MAX), "").await;
        assert_eq!((status, read_all["statements"].as_array().map(Vec::len)), (StatusCode::OK, Some(2)), "{read_all}");
        assert!(read_all["statements"].as_array().is_some_and(|l| l.iter().all(|s| s["queued"] == false)), "{read_all}");
        let queue = "/api/repos/acme/widgets/queue";
        let (status, queued) = call(&app, "GET", queue, Some(MAX), "").await;
        assert_eq!(status, StatusCode::OK, "{queued}");
        let in_queue: Vec<_> =
            queued["queue"].as_array().expect("queue").iter().map(|s| (s["author"].as_str(), s["queued"].as_bool())).collect();
        assert_eq!(in_queue, [(Some("waaagh@olive"), Some(true)), (Some("nick"), Some(true))]);
        assert_eq!(call(&app, "GET", queue, Some(OLIVE), "").await.0, StatusCode::OK, "the owner opens it too");
        for token in [BOT, DANA, NICK] {
            let (status, body) = call(&app, "GET", queue, Some(token), "").await;
            assert!(status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED, "{status} {body}");
            assert!(!body.to_string().contains("no reason to"));
        }
        // Nobody hides a queued report by hand.
        let queued_id = strangers["statement"]["id"].as_u64().expect("id");
        let (status, _) = call(&app, "POST", &format!("/api/repos/acme/widgets/statements/{queued_id}/hide"), Some(MAX), "").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(call(&app, "GET", read, Some(BOT), "").await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, "GET", read, Some(DANA), "").await.0, StatusCode::FORBIDDEN);

        // Another's statement can't be retracted, and says no more than an unknown one.
        let (s1, b1) = call(&app, "POST", &format!("/api/repos/acme/widgets/statements/{id}/retract"), Some(NICK), "").await;
        let (s2, b2) = call(&app, "POST", "/api/repos/acme/widgets/statements/999/retract", Some(NICK), "").await;
        assert_eq!((s1, &b1), (s2, &b2));
        assert_eq!(s1, StatusCode::NOT_FOUND);

        // A maintainer hides the report, never a vouch; it stays stored and the log says who.
        let hide = format!("/api/repos/acme/widgets/statements/{id}/hide");
        let (status, hidden) = call(&app, "POST", &hide, Some(MAX), "").await;
        assert_eq!(status, StatusCode::OK, "{hidden}");
        assert_eq!(hidden["statement"]["hidden"]["by"], "max");
        let vouch_id = vouch["statement"]["id"].as_u64().expect("id");
        let (status, _) = call(&app, "POST", &format!("/api/repos/acme/widgets/statements/{vouch_id}/hide"), Some(MAX), "").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(call(&app, "POST", &hide, Some(MAX), "").await.0, StatusCode::CONFLICT);
        let (_, shown) = call(&app, "GET", read, Some(MAX), "").await;
        assert_eq!(shown["statements"].as_array().map(Vec::len), Some(1));
        let (_, all) = call(&app, "GET", &format!("{read}?hidden=true"), Some(MAX), "").await;
        assert_eq!(all["statements"].as_array().map(Vec::len), Some(2));
        assert_eq!(stores.vouches.about(&project, &sam, 10, true, None).await.expect("about").len(), 2, "stored whole");
        let (_, log) = call(&app, "GET", &format!("/api/repos/acme/widgets/statements/{id}/log"), Some(MAX), "").await;
        assert_eq!((log["entries"][0]["what"].as_str(), log["entries"][0]["actor"].as_str()), (Some("vouch.hide"), Some("user:max")));
        // Never a report about oneself: nick reports max, and max can't hide it.
        let (_, about_max) = call(&app, "POST", "/api/repos/acme/widgets/reports", Some(DANA), &said("max", "rude")).await;
        let about_max = about_max["statement"]["id"].as_u64().expect("id");
        let (status, why) = call(&app, "POST", &format!("/api/repos/acme/widgets/statements/{about_max}/hide"), Some(MAX), "").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{why}");
        assert_eq!(
            call(&app, "POST", &format!("/api/repos/acme/widgets/statements/{about_max}/hide"), Some(OLIVE), "").await.0,
            StatusCode::OK
        );
        // Shown again, and its author retracts their own.
        assert_eq!(call(&app, "POST", &format!("/api/repos/acme/widgets/statements/{id}/unhide"), Some(OLIVE), "").await.0, StatusCode::OK);
        let (status, retracted) = call(&app, "POST", &format!("/api/repos/acme/widgets/statements/{id}/retract"), Some(DANA), "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(retracted["statement"]["retracted_at_ms"].is_u64());
    }
}
