//! Who a bearer token speaks for, and the roles accounts have in a tenant (docs/accounts.md, "Roles in a tenant").
//!
//! The settings and sessions routes, and the ones here, take two kinds of token ([`asker`]): an entry of
//! `MEK_API_TOKENS`, looked up first, and with `MEK_ACCOUNTS=open` the session `mek auth login` got. An account may do
//! what its role in the tenant says, read from the store on each request, and nothing in a tenant where it has none.
//! A browser's session is never one of them, as a cookie or as a bearer: only `Authorization` is read, and a command
//! line's session is kept under another digest. While accounts are private (`MEK_ACCOUNTS=on`) no session counts here,
//! because these routes can't ask for Cloudflare Access.
//!
//! - `GET /api/owners/{owner}/access`: which accounts have a role, and the latest changes.
//! - `PUT /api/owners/{owner}/access/{account}` `{"role": "maintain"}`: gives the account that role.
//! - `DELETE` the same path: takes it away.
//!
//! All three are for a person with `admin` in the tenant, by either kind of token; never an agent, nor a person's token
//! that an agent holds ([`ACTING_AS`]). The routes are there only with `MEK_API_TOKENS` and `MEK_ACCOUNTS=open`.
//! `admin` itself is given only by a token of `MEK_API_TOKENS`, so a stolen session can't make another admin.
#![deny(clippy::arithmetic_side_effects)]

use crate::error::ApiError;
use crate::settings::{ACTING_AS, Access, ApiTokens, Grant, May, Principal, Role, presented};
use crate::state::AppState;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use mek_accounts::grants::{By, CliSession, Gave, RoleChange, Written, account_name};
use mek_accounts::{Accounts, Refused};
use mek_settings::store::Scope;
use serde_json::{Value as JsonValue, json};

/// The largest `PUT` body read.
const MAX_BODY: usize = 256;

/// The most changes `GET .../access` shows.
const MAX_LOG: u32 = 100;

fn refuse(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    ApiError::new(status, code, message).into_response()
}

fn failed(e: &Refused) -> Response {
    tracing::error!(error = %e, "accounts failed");
    refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "accounts are unavailable; try again")
}

/// The accounts whose command-line sessions count: none while they are private.
fn open_accounts(state: &AppState) -> Option<&Accounts> {
    state.0.accounts.as_ref().filter(|a| a.is_open()).map(crate::accounts::AccountsApi::accounts)
}

/// Whether the request says an agent sent it.
pub(crate) fn by_agent(headers: &HeaderMap) -> bool {
    headers.get(ACTING_AS).and_then(|v| v.to_str().ok()) == Some("agent")
}

/// Whose token a request presents.
pub(crate) enum Asker<'a> {
    /// An entry of `MEK_API_TOKENS`: its holder, tenant and grant.
    Token(&'a Principal, &'a Scope, Grant),
    /// The session a command line is signed in with.
    Account(CliSession),
}

/// Whether the account has a role in any tenant.
pub(crate) async fn has_role(state: &AppState, account: &str) -> Result<bool, Response> {
    let Some(accounts) = open_accounts(state) else { return Ok(false) };
    accounts.has_role(account).await.map_err(|e| failed(&e))
}

/// Whose token the request presents, or a 401.
pub(crate) async fn asker<'a>(state: &AppState, tokens: &'a ApiTokens, headers: &HeaderMap) -> Result<Asker<'a>, Response> {
    let sent = presented(headers, false);
    if let Some((principal, tenant, grant)) = sent.and_then(|p| tokens.holder(p)) {
        return Ok(Asker::Token(principal, tenant, grant));
    }
    let Some(accounts) = open_accounts(state) else {
        return Err(refuse(StatusCode::UNAUTHORIZED, "unauthorized", "the bearer token is missing or wrong"));
    };
    if let Some(token) = sent.and_then(|p| std::str::from_utf8(p).ok())
        && let Some((account, session)) = accounts.cli_current(token).await.map_err(|e| failed(&e))?
    {
        return Ok(Asker::Account(CliSession { account: account.id, session: session.digest }));
    }
    let message = "the bearer token is missing, wrong or ended: sign in with `mek auth login`";
    Err(refuse(StatusCode::UNAUTHORIZED, "unauthorized", message))
}

impl Asker<'_> {
    /// What the asker may do in `tenant`, and the name the audit log gives them; `None` if nothing there.
    ///
    /// `mek` says an agent asks with its person's token: it then acts as that person's agent, which reads issues as an
    /// agent does, may write settings if the person may, and is recorded as the agent, not as the person.
    pub(crate) async fn standing(&self, state: &AppState, tenant: &Scope, acting: bool) -> Result<Option<(Grant, String)>, Response> {
        let (grant, name) = match self {
            Asker::Token(_, own, _) if *own != tenant => return Ok(None),
            Asker::Token(principal, _, grant) => (*grant, principal.to_string()),
            Asker::Account(signed) => {
                let Some(accounts) = open_accounts(state) else { return Ok(None) };
                let role = accounts.role(&signed.account, tenant.tenant_name()).await.map_err(|e| failed(&e))?;
                let Some(role) = role else { return Ok(None) };
                (Grant::Role(role), account_name(&signed.account))
            }
        };
        Ok(Some(match grant {
            Grant::Role(role) if acting => {
                let access = if role >= Role::Maintain { Access::Write } else { Access::Read };
                (Grant::Agent(May { settings: Some(access), issues: true, ..May::default() }), format!("agent:mek for {name}"))
            }
            grant => (grant, name),
        }))
    }
}

/// Checks, in order: the token (401), the tenant's name (400), that an admin of it asks in person (403). Answers the
/// accounts, the tenant, and the admin.
async fn admin<'a>(state: &'a AppState, headers: &HeaderMap, owner: &str) -> Result<(&'a Accounts, Scope, By), Response> {
    let (Some(api), Some(accounts)) = (&state.0.settings, open_accounts(state)) else {
        return Err(ApiError::not_found().into_response());
    };
    let asker = asker(state, api.tokens(), headers).await?;
    let tenant = Scope::tenant(owner).map_err(|e| refuse(StatusCode::BAD_REQUEST, "bad_name", e.to_string()))?;
    let Some((Grant::Role(Role::Admin), name)) = asker.standing(state, &tenant, by_agent(headers)).await? else {
        return Err(not_admin(&tenant));
    };
    let by = match asker {
        Asker::Token(..) => By::Token(name),
        Asker::Account(signed) => By::Account(signed),
    };
    Ok((accounts, tenant, by))
}

fn not_admin(tenant: &Scope) -> Response {
    refuse(StatusCode::FORBIDDEN, "forbidden", format!("only an admin of {tenant}, in person, may do this"))
}

fn change_json(c: &RoleChange) -> JsonValue {
    json!({ "account": c.account, "role": c.role.map(Role::as_str), "actor": c.actor, "at_ms": c.at_ms })
}

/// `GET /api/owners/{owner}/access`.
pub(crate) async fn list(State(s): State<AppState>, headers: HeaderMap, Path(owner): Path<String>) -> Response {
    let (accounts, tenant, _) = match admin(&s, &headers, &owner).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    match accounts.roles_in(tenant.tenant_name(), MAX_LOG).await {
        Ok((roles, log)) => {
            let roles: Vec<JsonValue> = roles
                .iter()
                .map(|r| json!({ "account": r.account, "role": r.role.as_str(), "actor": r.actor, "at_ms": r.at_ms }))
                .collect();
            let log: Vec<JsonValue> = log.iter().map(change_json).collect();
            Json(json!({ "scope": tenant.to_string(), "roles": roles, "log": log })).into_response()
        }
        Err(e) => failed(&e),
    }
}

/// The body of a `PUT`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Put {
    role: String,
}

/// `PUT /api/owners/{owner}/access/{account}`. The token and its role are checked before a byte of the body is read, and
/// an account's again in the write: whoever asks may hold the body back until they are no longer an admin.
pub(crate) async fn give(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, account)): Path<(String, String)>,
    body: Body,
) -> Response {
    let (accounts, tenant, by) = match admin(&s, &headers, &owner).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY).await else {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", format!("the body is over {MAX_BODY} bytes"));
    };
    let Some(role) = serde_json::from_slice::<Put>(&bytes).ok().and_then(|p| Role::parse(&p.role)) else {
        let message = "the body is `{\"role\": \"...\"}`, one of read, triage, write, maintain and admin";
        return refuse(StatusCode::BAD_REQUEST, "malformed", message);
    };
    if role == Role::Admin && matches!(by, By::Account(_)) {
        return refuse(StatusCode::FORBIDDEN, "admin_by_token", "only a token of MEK_API_TOKENS gives `admin`, never an account");
    }
    match accounts.give_role(&account, tenant.tenant_name(), role, &by).await {
        Ok(gave @ (Gave::Changed | Gave::Same)) => {
            let changed = gave == Gave::Changed;
            if changed {
                tracing::info!(%account, scope = %tenant, %role, %by, "an account's role changed");
            }
            Json(json!({ "account": account, "role": role.as_str(), "changed": changed })).into_response()
        }
        Ok(Gave::NoAccount) => {
            refuse(StatusCode::NOT_FOUND, "no_account", "no account has that id: `mek auth status` shows its person theirs")
        }
        Ok(Gave::Unverified) => {
            refuse(StatusCode::CONFLICT, "unverified", "the account's email address isn't verified: its person verifies it first")
        }
        Ok(Gave::NotAdmin) => not_admin(&tenant),
        Err(e) => failed(&e),
    }
}

/// `DELETE /api/owners/{owner}/access/{account}`.
pub(crate) async fn take(State(s): State<AppState>, headers: HeaderMap, Path((owner, account)): Path<(String, String)>) -> Response {
    let (accounts, tenant, by) = match admin(&s, &headers, &owner).await {
        Ok(ok) => ok,
        Err(r) => return r,
    };
    match accounts.take_role(&account, tenant.tenant_name(), &by).await {
        Ok(Written::Changed) => {
            tracing::info!(%account, scope = %tenant, %by, "an account's role was taken away");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Written::NotAdmin) => not_admin(&tenant),
        Ok(Written::Same) => refuse(StatusCode::NOT_FOUND, "no_role", format!("that account has no role in {tenant}")),
        Err(e) => failed(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{AccountsApi, COOKIE};
    use crate::sessions::{MemSessions, SessionsApi};
    use crate::settings::SettingsApi;
    use crate::state::Config;
    use axum::Router;
    use mek_accounts::cli_login::Poll;
    use mek_accounts::password::Cost;
    use mek_accounts::{MemStore, Policy, SignIn, Store as _};
    use mek_core::clock::Fake;
    use std::sync::Arc;
    use std::time::Duration;
    use tower::ServiceExt as _;

    const OP: &str = "op-token-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const MAINTAINER: &str = "maintainer-token-bbbbbbbbbbbbbbbbbbbbbbbbb";
    const BOT: &str = "bot-token-cccccccccccccccccccccccccccccccc";
    const PASSWORD: &str = "correct horse battery";
    const TRUST: &str = "/api/owners/acme/settings/trust";
    const LOCAL: &str = r#"{"value":"local"}"#;

    /// A person's account, signed in on a command line and in a browser.
    struct Person {
        id: String,
        cli: String,
        browser: String,
    }

    struct World {
        app: Router,
        accounts: Arc<Accounts>,
        store: Arc<MemStore>,
        logins: std::sync::atomic::AtomicU8,
    }

    fn world(open: bool) -> World {
        let tokens = ApiTokens::parse(&format!(
            "user:op acme admin {OP}\nuser:max acme maintain {MAINTAINER}\nagent:bot@op acme settings:write {BOT}"
        ));
        let tokens = Arc::new(tokens.expect("tokens"));
        let store = Arc::new(MemStore::new());
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, device_interval: Duration::ZERO, ..Policy::default() };
        let accounts = Arc::new(Accounts::new(store.clone(), Arc::new(Fake::default()), policy).expect("accounts"));
        let api = AccountsApi::new(accounts.clone());
        let config = Config {
            accounts: Some(if open { api.open() } else { api }),
            settings: Some(SettingsApi::new(tokens.clone(), Arc::new(mek_settings::store::MemStore::new()))),
            sessions: Some(SessionsApi::new(tokens, Arc::new(MemSessions::new()))),
            ..Config::default()
        };
        World { app: crate::router(AppState::new(config)), accounts, store, logins: std::sync::atomic::AtomicU8::new(1) }
    }

    impl World {
        async fn person(&self, email: &str) -> Person {
            let a = &self.accounts;
            a.sign_up(email, PASSWORD, "192.0.2.1").await.expect("sign up");
            let Ok(SignIn::Done(signed)) = a.sign_in(email, PASSWORD, "192.0.2.1").await else { panic!("not signed in") };
            self.store.set_verified(&signed.account.id, 1).await.expect("verify");
            let browser = signed.token.reveal().to_owned();
            Person { id: signed.account.id, cli: self.cli(&browser).await, browser }
        }

        /// A command line's new session, approved in `browser`'s. Each asks from a network of its own, for the limit per network.
        async fn cli(&self, browser: &str) -> String {
            let a = &self.accounts;
            let network = format!("192.0.2.{}", self.logins.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            let start = a.device_start(&network, "mek/0.1.0 (Linux)").await.expect("start");
            assert!(a.device_decide(browser, &start.user_code, true).await.expect("approve"));
            let Ok(Poll::Done(cli)) = a.device_poll(start.device_code.reveal()).await else { panic!("no session") };
            cli.token.reveal().to_owned()
        }

        async fn send(&self, method: &str, path: &str, headers: &[(&str, String)], body: &str) -> (StatusCode, JsonValue) {
            let mut request = axum::http::Request::builder().method(method).uri(path);
            for (name, value) in headers {
                request = request.header(*name, value);
            }
            let request = request.body(Body::from(body.to_owned())).expect("request");
            let resp = self.app.clone().oneshot(request).await.expect("response");
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            (status, serde_json::from_slice(&bytes).unwrap_or(JsonValue::Null))
        }

        async fn call(&self, method: &str, path: &str, token: &str, body: &str) -> (StatusCode, JsonValue) {
            self.send(method, path, &[("authorization", format!("Bearer {token}"))], body).await
        }

        async fn give(&self, by: &str, tenant: &str, to: &Person, role: &str) -> StatusCode {
            let path = format!("/api/owners/{tenant}/access/{}", to.id);
            self.call("PUT", &path, by, &json!({ "role": role }).to_string()).await.0
        }
    }

    #[tokio::test]
    async fn an_account_changes_settings_with_its_role_and_the_log_names_it() {
        let w = world(true);
        let ada = w.person("ada@example.com").await;
        let (status, body) = w.call("PUT", TRUST, &ada.cli, LOCAL).await;
        assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::FORBIDDEN, Some("forbidden")), "no role yet: {body}");
        assert_eq!(w.call("GET", TRUST, &ada.cli, "").await.0, StatusCode::FORBIDDEN, "nor may it read");

        for role in ["read", "triage", "write"] {
            assert_eq!(w.give(OP, "acme", &ada, role).await, StatusCode::OK);
            assert_eq!(w.call("GET", TRUST, &ada.cli, "").await.0, StatusCode::OK, "{role}");
            let (status, body) = w.call("PUT", TRUST, &ada.cli, LOCAL).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role}");
            assert_eq!(body["error"]["message"], "this token may not change the settings of acme", "as a token's 403");
        }
        assert_eq!(w.give(OP, "Acme", &ada, "maintain").await, StatusCode::OK, "GitHub owners ignore case");
        let (status, body) = w.call("PUT", TRUST, &ada.cli, LOCAL).await;
        assert_eq!((status, body["entry"]["actor"].as_str()), (StatusCode::OK, Some(format!("account:{}", ada.id).as_str())), "{body}");
        assert_eq!(w.call("DELETE", "/api/repos/acme/w/settings/trust", &ada.cli, "").await.0, StatusCode::OK);
        assert_eq!(w.call("GET", "/api/owners/other/settings", &ada.cli, "").await.0, StatusCode::FORBIDDEN, "another tenant");

        // Taken away, it counts at once.
        let path = format!("/api/owners/acme/access/{}", ada.id);
        assert_eq!(w.call("DELETE", &path, OP, "").await.0, StatusCode::NO_CONTENT);
        assert_eq!(w.call("PUT", TRUST, &ada.cli, LOCAL).await.0, StatusCode::FORBIDDEN);
        assert_eq!(w.call("DELETE", &path, OP, "").await.0, StatusCode::NOT_FOUND);
    }

    /// Only the command line's session, as a bearer, and only while it lasts.
    #[tokio::test]
    async fn a_browsers_session_and_an_ended_one_are_refused() {
        let w = world(true);
        let ada = w.person("ada@example.com").await;
        assert_eq!(w.give(OP, "acme", &ada, "admin").await, StatusCode::OK);
        let access = format!("/api/owners/acme/access/{}", ada.id);
        let routes = [("PUT", TRUST), ("GET", TRUST), ("GET", "/api/sessions"), ("GET", "/api/owners/acme/access"), ("DELETE", &access)];
        for (method, path) in routes {
            for headers in [
                vec![("cookie", format!("{COOKIE}={}", ada.browser))],
                vec![("cookie", format!("{COOKIE}={}", ada.cli))],
                vec![("authorization", format!("Bearer {}", ada.browser))],
                vec![("authorization", format!("token {}", ada.cli))],
                vec![],
            ] {
                let (status, body) = w.send(method, path, &headers, LOCAL).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path} {headers:?}");
                assert!(body["error"]["message"].as_str().is_some_and(|m| m.contains("`mek auth login`")), "{body}");
            }
        }
        assert_eq!(w.call("GET", TRUST, &ada.cli, "").await.0, StatusCode::OK);
        w.accounts.cli_sign_out(&ada.cli).await.expect("sign out");
        assert_eq!(w.call("GET", TRUST, &ada.cli, "").await.0, StatusCode::UNAUTHORIZED);
    }

    /// `MEK_ACCOUNTS=on` keeps accounts behind Cloudflare Access, which these routes don't ask for.
    #[tokio::test]
    async fn while_accounts_are_private_no_session_counts() {
        let w = world(false);
        let ada = w.person("ada@example.com").await;
        w.accounts.give_role(&ada.id, "acme", Role::Admin, &By::Token("user:op".into())).await.expect("give");
        for path in [TRUST, "/api/sessions"] {
            assert_eq!(w.call("GET", path, &ada.cli, "").await.0, StatusCode::UNAUTHORIZED, "{path}");
        }
        assert_eq!(w.call("GET", TRUST, OP, "").await.0, StatusCode::OK, "a token of MEK_API_TOKENS still does");
        assert_eq!(w.call("GET", "/api/owners/acme/access", OP, "").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn only_an_admin_in_person_gives_and_takes_roles() {
        let w = world(true);
        let (ada, bob) = (w.person("ada@example.com").await, w.person("bob@example.com").await);
        assert_eq!(w.give(OP, "acme", &ada, "maintain").await, StatusCode::OK);
        let path = format!("/api/owners/acme/access/{}", bob.id);
        let admin = r#"{"role":"admin"}"#;
        for token in [MAINTAINER, BOT, &ada.cli, &bob.cli] {
            assert_eq!(w.call("PUT", &path, token, admin).await.0, StatusCode::FORBIDDEN);
            assert_eq!(w.call("DELETE", &path, token, "").await.0, StatusCode::FORBIDDEN);
            assert_eq!(w.call("GET", "/api/owners/acme/access", token, "").await.0, StatusCode::FORBIDDEN);
        }
        // Itself, a maintainer is not raised.
        assert_eq!(w.give(&ada.cli, "acme", &ada, "admin").await, StatusCode::FORBIDDEN);
        assert_eq!(w.give("nonsense", "acme", &ada, "admin").await, StatusCode::UNAUTHORIZED);

        assert_eq!(w.give(OP, "acme", &ada, "admin").await, StatusCode::OK);
        assert_eq!(w.give(OP, "other", &bob, "read").await, StatusCode::FORBIDDEN, "another tenant");
        assert_eq!(w.give(&ada.cli, "other", &bob, "read").await, StatusCode::FORBIDDEN, "another tenant");
        for token in [OP, &ada.cli] {
            let agent = [("authorization", format!("Bearer {token}")), (ACTING_AS, "agent".to_owned())];
            assert_eq!(w.send("PUT", &path, &agent, admin).await.0, StatusCode::FORBIDDEN, "an agent with an admin's token");
            assert_eq!(w.send("DELETE", &path, &agent, "").await.0, StatusCode::FORBIDDEN);
        }
        assert_eq!(w.give(&ada.cli, "acme", &bob, "admin").await, StatusCode::FORBIDDEN, "only a token gives admin");
        assert_eq!(w.give(&ada.cli, "acme", &bob, "write").await, StatusCode::OK, "an admin's account gives one");

        let (status, body) = w.call("GET", "/api/owners/acme/access", &ada.cli, "").await;
        assert_eq!((status, body["roles"].as_array().map(Vec::len)), (StatusCode::OK, Some(2)), "{body}");
        let log: Vec<_> =
            body["log"].as_array().expect("a log").iter().map(|e| (e["role"].as_str(), e["actor"].as_str().unwrap_or(""))).collect();
        let by_ada = account_name(&ada.id);
        assert_eq!(log, [(Some("write"), by_ada.as_str()), (Some("admin"), "user:op"), (Some("maintain"), "user:op")]);
    }

    /// Sends a `PUT` whose body comes only after the first checks passed and `meanwhile` is done.
    async fn held_put(w: &World, path: &str, token: &str, body: &'static str, meanwhile: impl Future<Output = ()>) -> StatusCode {
        let (asked, reading) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let held = futures_util::stream::once(async move {
            asked.send(()).expect("the test waits");
            released.await.expect("released");
            Ok::<_, std::io::Error>(body)
        });
        let request = axum::http::Request::put(path)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from_stream(held))
            .expect("request");
        let put = tokio::spawn(w.app.clone().oneshot(request));
        reading.await.expect("the body is read");
        meanwhile.await;
        release.send(()).expect("the body is waited for");
        put.await.expect("no panic").expect("response").status()
    }

    /// Found in review: a `PUT` with its body held back outlived its asker's role, and their session.
    #[tokio::test]
    async fn a_held_body_writes_nothing_once_its_asker_may_not() {
        for signs_out in [false, true] {
            let w = world(true);
            let (ada, bob) = (w.person("ada@example.com").await, w.person("bob@example.com").await);
            let (own, bobs) = (format!("/api/owners/acme/access/{}", ada.id), format!("/api/owners/acme/access/{}", bob.id));
            let maintain = r#"{"role":"maintain"}"#;
            assert_eq!(w.give(OP, "acme", &ada, "admin").await, StatusCode::OK);
            assert_eq!(held_put(&w, TRUST, &ada.cli, LOCAL, async {}).await, StatusCode::OK, "held, and still an admin");
            assert_eq!(held_put(&w, &bobs, &ada.cli, maintain, async {}).await, StatusCode::OK, "held, and still an admin");
            assert_eq!(w.call("DELETE", &bobs, OP, "").await.0, StatusCode::NO_CONTENT);

            // Each path with its own sign-in, since the first sign-out ends one.
            for (path, body) in [(own.as_str(), maintain), (&bobs, maintain), (TRUST, r#"{"value":"remote"}"#)] {
                let w = &w;
                assert!(w.give(OP, "acme", &ada, "admin").await.is_success());
                let cli = w.cli(&ada.browser).await;
                let status = held_put(w, path, &cli, body, async {
                    if signs_out {
                        w.accounts.cli_sign_out(&cli).await.expect("sign out");
                    } else {
                        assert_eq!(w.call("DELETE", &own, OP, "").await.0, StatusCode::NO_CONTENT);
                    }
                })
                .await;
                let expected = if signs_out && path == TRUST { StatusCode::UNAUTHORIZED } else { StatusCode::FORBIDDEN };
                assert_eq!(status, expected, "{path}, signed out: {signs_out}");
            }
            let left = signs_out.then_some(Role::Admin);
            assert_eq!(w.accounts.role(&ada.id, "acme").await, Ok(left), "as the token left it");
            assert_eq!(w.accounts.role(&bob.id, "acme").await, Ok(None));
            let (_, log) = w.call("GET", "/api/owners/acme/settings/log", OP, "").await;
            assert_eq!(log["entries"].as_array().map(Vec::len), Some(1), "only the one while an admin: {log}");
        }
    }

    #[tokio::test]
    async fn a_role_needs_a_verified_account_and_a_name_mek_knows() {
        let w = world(true);
        w.accounts.sign_up("eve@example.com", PASSWORD, "192.0.2.1").await.expect("sign up");
        let email = mek_accounts::Email::parse("eve@example.com").expect("an address");
        let eve = w.store.by_email(&email).await.expect("read").expect("there").id;
        let path = format!("/api/owners/acme/access/{eve}");
        let code = |(status, body): (StatusCode, JsonValue)| (status, body["error"]["code"].as_str().unwrap_or("").to_owned());
        let read = r#"{"role":"read"}"#;
        assert_eq!(code(w.call("PUT", &path, OP, read).await), (StatusCode::CONFLICT, "unverified".into()));
        assert_eq!(code(w.call("PUT", "/api/owners/acme/access/nope", OP, read).await), (StatusCode::NOT_FOUND, "no_account".into()));
        for bad in ["", "{}", r#"{"role":"owner"}"#, r#"{"role":"read","tenant":"other"}"#] {
            assert_eq!(code(w.call("PUT", &path, OP, bad).await), (StatusCode::BAD_REQUEST, "malformed".into()), "{bad}");
        }
        let long = format!(r#"{{"role":"{}"}}"#, "x".repeat(MAX_BODY));
        assert_eq!(w.call("PUT", &path, OP, &long).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// An agent with its person's sign-in is that person's agent, as with a token of `MEK_API_TOKENS`.
    #[tokio::test]
    async fn an_agent_with_an_accounts_session_is_recorded_as_the_agent() {
        let w = world(true);
        let ada = w.person("ada@example.com").await;
        let agent = [("authorization", format!("Bearer {}", ada.cli)), (ACTING_AS, "agent".to_owned())];
        assert_eq!(w.send("PUT", TRUST, &agent, LOCAL).await.0, StatusCode::FORBIDDEN);
        assert_eq!(w.give(OP, "acme", &ada, "write").await, StatusCode::OK);
        assert_eq!(w.send("PUT", TRUST, &agent, LOCAL).await.0, StatusCode::FORBIDDEN, "no more than its person");
        assert_eq!(w.give(OP, "acme", &ada, "maintain").await, StatusCode::OK);
        let (status, body) = w.send("PUT", TRUST, &agent, LOCAL).await;
        let actor = format!("agent:mek for account:{}", ada.id);
        assert_eq!((status, body["entry"]["actor"].as_str()), (StatusCode::OK, Some(actor.as_str())), "{body}");
        assert_eq!(w.send("GET", "/api/sessions", &agent, "").await.0, StatusCode::FORBIDDEN, "no agent reads its sessions");
    }

    #[tokio::test]
    async fn an_account_keeps_its_own_app_sessions_once_it_has_a_role() {
        let w = world(true);
        let (ada, bob) = (w.person("ada@example.com").await, w.person("bob@example.com").await);
        let text = mek_ux::session::Session::single("/acme/widgets").encode();
        let body = json!({ "client": "web", "session": text }).to_string();
        assert_eq!(w.call("PUT", "/api/sessions/w-1", &ada.cli, &body).await.0, StatusCode::FORBIDDEN, "no role anywhere");
        assert_eq!(w.give(OP, "acme", &ada, "read").await, StatusCode::OK);
        assert_eq!(w.give(OP, "acme", &bob, "admin").await, StatusCode::OK);
        assert_eq!(w.call("PUT", "/api/sessions/w-1", &ada.cli, &body).await.0, StatusCode::OK);
        assert_eq!(w.call("GET", "/api/sessions/w-1", &ada.cli, "").await.0, StatusCode::OK);
        for other in [&bob.cli, OP] {
            assert_eq!(w.call("GET", "/api/sessions/w-1", other, "").await.0, StatusCode::NOT_FOUND, "another person's");
        }
    }
}
