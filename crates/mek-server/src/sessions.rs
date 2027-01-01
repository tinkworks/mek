//! The app's sessions (owner, 2026-12-18): what each of a person's windows showed, kept on mek's server
//! so they pick up where they left off on the web, the desktop or the command line (`mek session`).
//!
//! - `PUT /api/sessions/{id}` with `{"client": "web" | "desktop", "session": "<text>"}`: keep a window
//!   as it is now. The text is `mek_ux::session`'s format, checked strictly before anything is kept.
//! - `GET /api/sessions`: yours, newest first. `GET /api/sessions/{id}`: one.
//!
//! The app itself keeps and lists its windows under `/api/account/app-sessions`, with the browser's sign-in
//! (`accounts`), in the same store.
//!
//! Every route checks its bearer token first, against `MEK_API_TOKENS`, then as the session of an account that
//! `mek auth login` signed in (`grants`); without that secret the routes aren't registered. A session is its
//! person's own: an agent's token is refused, and no one reads another's. Each person keeps at most
//! [`MAX_KEPT`]; the oldest goes when a new one comes, inside the same write, never on a timer (docs/hosting.md).
#![deny(clippy::arithmetic_side_effects)]

use crate::error::ApiError;
use crate::grants::{self, Asker};
use crate::settings::{ApiTokens, Principal};
use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, Request as HttpRequest, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use mek_core::cache::BoxFut;
use mek_settings::store::Scope;
use mek_ux::session::{Node, Session, Tabs, Theme};
use serde_json::{Value as JsonValue, json};
use std::sync::{Arc, Mutex};

#[cfg(feature = "postgres")]
mod pg;
#[cfg(feature = "postgres")]
pub use pg::PgSessions;

/// The most sessions a person keeps: a window each, on every device.
pub const MAX_KEPT: usize = 20;

/// The longest `PUT` body: the session's text at its limit, escaped, and the rest.
const MAX_JSON: usize = mek_ux::session::MAX_BYTES * 2 + 256;

pub use mek_ux::session::{MAX_ID, plain_id};

/// Where a session was: the app on the web or on the desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Client {
    Web,
    Desktop,
}

impl Client {
    pub fn as_str(self) -> &'static str {
        match self {
            Client::Web => "web",
            Client::Desktop => "desktop",
        }
    }

    pub fn parse(text: &str) -> Option<Client> {
        match text {
            "web" => Some(Client::Web),
            "desktop" => Some(Client::Desktop),
            _ => None,
        }
    }
}

/// Whose a session is: a person, in a tenant.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Owner {
    pub tenant: String,
    pub user: String,
}

/// The tenant of an account's sessions, which are its own whatever tenants it has a role in. No GitHub owner has
/// an `@` in its name, so no person of `MEK_API_TOKENS` is ever one of these.
const ACCOUNTS: &str = "@account";

impl Owner {
    /// An account's.
    pub fn account(id: &str) -> Owner {
        Owner { tenant: ACCOUNTS.to_owned(), user: id.to_owned() }
    }

    /// The account's id, if an account owns them.
    pub fn account_id(&self) -> Option<&str> {
        (self.tenant == ACCOUNTS).then_some(self.user.as_str())
    }
}

/// A kept session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    pub id: String,
    pub client: Client,
    pub updated_ms: u64,
    /// `mek_ux::session`'s text, checked when it was kept.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("sessions store: {0}")]
    Store(String),
}

/// Where sessions are kept.
pub trait Sessions: Send + Sync {
    /// Keeps `kept` for `owner`, in place of a session with its id; then, if the owner keeps more than
    /// [`MAX_KEPT`], drops the least recently kept.
    fn put<'a>(&'a self, owner: &'a Owner, kept: &'a Kept) -> BoxFut<'a, Result<(), StoreError>>;

    /// The owner's sessions, the most recently kept first.
    fn list<'a>(&'a self, owner: &'a Owner) -> BoxFut<'a, Result<Vec<Kept>, StoreError>>;

    /// One of the owner's sessions.
    fn get<'a>(&'a self, owner: &'a Owner, id: &'a str) -> BoxFut<'a, Result<Option<Kept>, StoreError>>;
}

/// Sessions in memory, for tests and a server without a database.
#[derive(Default)]
pub struct MemSessions {
    /// Every owner's, oldest first: a put moves its session to the end.
    kept: Mutex<Vec<(Owner, Kept)>>,
}

impl MemSessions {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Sessions for MemSessions {
    fn put<'a>(&'a self, owner: &'a Owner, kept: &'a Kept) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut all = self.kept.lock().map_err(|_| StoreError::Store("poisoned".into()))?;
            all.retain(|(o, k)| !(o == owner && k.id == kept.id));
            all.push((owner.clone(), kept.clone()));
            let mine = all.iter().filter(|(o, _)| o == owner).count();
            if let Some(over) = mine.checked_sub(MAX_KEPT).filter(|n| *n > 0) {
                let mut left = over;
                all.retain(|(o, _)| {
                    if left > 0 && o == owner {
                        left = left.saturating_sub(1);
                        false
                    } else {
                        true
                    }
                });
            }
            Ok(())
        })
    }

    fn list<'a>(&'a self, owner: &'a Owner) -> BoxFut<'a, Result<Vec<Kept>, StoreError>> {
        Box::pin(async move {
            let all = self.kept.lock().map_err(|_| StoreError::Store("poisoned".into()))?;
            Ok(all.iter().rev().filter(|(o, _)| o == owner).map(|(_, k)| k.clone()).collect())
        })
    }

    fn get<'a>(&'a self, owner: &'a Owner, id: &'a str) -> BoxFut<'a, Result<Option<Kept>, StoreError>> {
        Box::pin(async move {
            let all = self.kept.lock().map_err(|_| StoreError::Store("poisoned".into()))?;
            Ok(all.iter().find(|(o, k)| o == owner && k.id == id).map(|(_, k)| k.clone()))
        })
    }
}

/// The store's contract, for the memory store here and Postgres in the e2e tests.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{Client, Kept, MAX_KEPT, Owner, Sessions};

    fn owner(tenant: &str, user: &str) -> Owner {
        Owner { tenant: tenant.into(), user: user.into() }
    }

    fn kept(id: &str, at: u64) -> Kept {
        Kept { id: id.into(), client: Client::Web, updated_ms: at, text: format!("mek-session 1\n{id}\n") }
    }

    pub async fn run(store: &dyn Sessions) {
        each_person_keeps_their_own_newest_first(store).await;
        the_oldest_go_past_the_limit(store).await;
    }

    /// A put replaces its id and moves it to the front; another person, or the same name in another
    /// tenant, sees none of it.
    pub async fn each_person_keeps_their_own_newest_first(store: &dyn Sessions) {
        let alice = owner("acme", "alice");
        store.put(&alice, &kept("w-1", 1)).await.expect("put");
        store.put(&alice, &kept("d-1", 2)).await.expect("put");
        let ids = |v: Vec<Kept>| v.into_iter().map(|k| k.id).collect::<Vec<_>>();
        assert_eq!(ids(store.list(&alice).await.expect("list")), ["d-1", "w-1"]);
        let mut again = kept("w-1", 3);
        again.client = Client::Desktop;
        store.put(&alice, &again).await.expect("put");
        assert_eq!(ids(store.list(&alice).await.expect("list")), ["w-1", "d-1"]);
        assert_eq!(store.get(&alice, "w-1").await.expect("get"), Some(again));
        assert!(store.get(&alice, "nope").await.expect("get").is_none());
        for other in [owner("acme", "bob"), owner("other", "alice")] {
            assert!(store.list(&other).await.expect("list").is_empty(), "{other:?}");
            assert!(store.get(&other, "w-1").await.expect("get").is_none(), "{other:?}");
        }
    }

    /// Past [`MAX_KEPT`] the least recently kept go, and only the owner's.
    pub async fn the_oldest_go_past_the_limit(store: &dyn Sessions) {
        let carol = owner("acme", "carol");
        let dave = owner("acme", "dave");
        store.put(&dave, &kept("w-dave", 1)).await.expect("put");
        for i in 0..MAX_KEPT {
            store.put(&carol, &kept(&format!("w-{i}"), u64::try_from(i).unwrap_or(0))).await.expect("put");
        }
        store.put(&carol, &kept("w-new", 1000)).await.expect("put");
        let mine = store.list(&carol).await.expect("list");
        assert_eq!(mine.len(), MAX_KEPT);
        assert_eq!(mine[0].id, "w-new");
        assert!(mine.iter().all(|k| k.id != "w-0"), "the oldest went");
        assert_eq!(store.list(&dave).await.expect("list").len(), 1, "another person's stay");
    }
}

/// The routes' state: the tokens and the store.
pub struct SessionsApi {
    tokens: Arc<ApiTokens>,
    store: Arc<dyn Sessions>,
}

impl SessionsApi {
    /// `tokens` may be shared with the other routes that `MEK_API_TOKENS` authorizes.
    pub fn new(tokens: impl Into<Arc<ApiTokens>>, store: Arc<dyn Sessions>) -> Self {
        SessionsApi { tokens: tokens.into(), store }
    }
}

fn refuse(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    ApiError::new(status, code, message).into_response()
}

fn store_failed(e: &StoreError) -> Response {
    tracing::error!(error = %e, "the sessions store failed");
    refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "the sessions store failed; try again")
}

fn now_ms(s: &AppState) -> u64 {
    u64::try_from(s.0.clock.unix().as_millis()).unwrap_or(u64::MAX)
}

/// Checks the token (401) and that a person holds it (403), an account only once it has a role in some tenant:
/// whose sessions these are.
async fn person(state: &AppState, api: &SessionsApi, headers: &HeaderMap) -> Result<Owner, Response> {
    let forbidden = |why| Err(refuse(StatusCode::FORBIDDEN, "forbidden", why));
    let no_agent = "a session is its person's own: no agent reads or keeps one";
    match grants::asker(state, &api.tokens, headers).await? {
        Asker::Token(Principal::User(user), tenant, _) => Ok(Owner { tenant: tenant_name(tenant), user: user.clone() }),
        Asker::Token(Principal::Agent { .. }, ..) => forbidden(no_agent),
        Asker::Account(..) if grants::by_agent(headers) => forbidden(no_agent),
        Asker::Account(signed) if grants::has_role(state, &signed.account).await? => Ok(Owner::account(&signed.account)),
        Asker::Account(..) => forbidden("this account has no role in any tenant yet: an admin of one gives it"),
    }
}

fn tenant_name(tenant: &Scope) -> String {
    tenant.tenant_name().to_owned()
}

/// A kept session as the API shows it: the text read into its parts, and the text itself.
fn shown(kept: &Kept) -> JsonValue {
    let mut out = json!({ "id": kept.id, "client": kept.client.as_str(), "updatedAt": kept.updated_ms, "session": kept.text });
    if let Ok(s) = Session::decode(&kept.text) {
        let panes: Vec<JsonValue> = s
            .panes()
            .iter()
            .map(|p| json!({ "path": p.path, "lens": p.lens, "scope": p.scope, "sel": p.sel, "detail": p.detail }))
            .collect();
        out["panes"] = panes.into();
        out["focus"] = s.focus.into();
        out["maximized"] = s.maximized.map_or(JsonValue::Null, Into::into);
        out["tabs"] = (if s.tabs == Tabs::Top { "top" } else { "side" }).into();
        out["theme"] = match s.theme {
            Theme::System => "system",
            Theme::Light => "light",
            Theme::Dark => "dark",
        }
        .into();
        out["splits"] = splits(&s.root).into();
    }
    out
}

fn splits(node: &Node) -> usize {
    match node {
        Node::Pane(_) => 0,
        Node::Split { first, second, .. } => splits(first).saturating_add(splits(second)).saturating_add(1),
    }
}

/// `GET /api/sessions`.
pub(crate) async fn list(State(s): State<AppState>, headers: HeaderMap) -> Response {
    let Some(api) = &s.0.sessions else { return ApiError::not_found().into_response() };
    let owner = match person(&s, api, &headers).await {
        Ok(owner) => owner,
        Err(refused) => return refused,
    };
    listed(api.store.as_ref(), &owner).await
}

/// `owner`'s sessions, newest first.
pub(crate) async fn listed(store: &dyn Sessions, owner: &Owner) -> Response {
    match store.list(owner).await {
        Ok(all) => Json(json!({ "sessions": all.iter().map(shown).collect::<Vec<_>>() })).into_response(),
        Err(e) => store_failed(&e),
    }
}

/// `GET /api/sessions/{id}`.
pub(crate) async fn get(State(s): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let Some(api) = &s.0.sessions else { return ApiError::not_found().into_response() };
    let owner = match person(&s, api, &headers).await {
        Ok(owner) => owner,
        Err(refused) => return refused,
    };
    if !plain_id(&id) {
        return refuse(StatusCode::BAD_REQUEST, "bad_id", "a session's id is lowercase letters, digits and `-`");
    }
    match api.store.get(&owner, &id).await {
        Ok(Some(kept)) => Json(shown(&kept)).into_response(),
        Ok(None) => refuse(StatusCode::NOT_FOUND, "not_found", "no session of yours by that id"),
        Err(e) => store_failed(&e),
    }
}

#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sent {
    client: String,
    session: String,
}

/// `PUT /api/sessions/{id}`: in order, the token (401), a person (403), the declared size (413), the id
/// (400), the read (413), the shape (400), the session's text (400); then the store.
pub(crate) async fn put(State(s): State<AppState>, Path(id): Path<String>, request: HttpRequest) -> Response {
    let Some(api) = &s.0.sessions else { return ApiError::not_found().into_response() };
    let (parts, body) = request.into_parts();
    let owner = match person(&s, api, &parts.headers).await {
        Ok(owner) => owner,
        Err(refused) => return refused,
    };
    let too_large = || refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", format!("the body is over {MAX_JSON} bytes"));
    if crate::daemon::content_length(&parts.headers).is_some_and(|length| length > MAX_JSON) {
        return too_large();
    }
    if !plain_id(&id) {
        return refuse(StatusCode::BAD_REQUEST, "bad_id", "a session's id is lowercase letters, digits and `-`");
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_JSON).await else { return too_large() };
    let Ok(sent) = serde_json::from_slice::<Sent>(&bytes) else {
        return refuse(StatusCode::BAD_REQUEST, "malformed", "the body is `{\"client\": \"web\" or \"desktop\", \"session\": \"...\"}`");
    };
    keep(&s, api.store.as_ref(), &owner, id, &sent).await
}

/// Keeps the window `sent` as `owner`'s session `id`, once the id, the client and the text are checked (400).
pub(crate) async fn keep(s: &AppState, store: &dyn Sessions, owner: &Owner, id: String, sent: &Sent) -> Response {
    if !plain_id(&id) {
        return refuse(StatusCode::BAD_REQUEST, "bad_id", "a session's id is lowercase letters, digits and `-`");
    }
    let Some(client) = Client::parse(&sent.client) else {
        return refuse(StatusCode::BAD_REQUEST, "bad_client", "`client` is `web` or `desktop`");
    };
    let session = match Session::decode(&sent.session) {
        Ok(session) => session,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, "bad_session", e.to_string()),
    };
    // Kept as written again, so what is stored is always this format's own text.
    let kept = Kept { id, client, updated_ms: now_ms(s), text: session.encode() };
    match store.put(owner, &kept).await {
        Ok(()) => Json(shown(&kept)).into_response(),
        Err(e) => store_failed(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_store_keeps_its_contract() {
        conformance::run(&MemSessions::new()).await;
    }

    #[test]
    fn ids_and_clients_are_plain() {
        assert!(plain_id("w-3f2a9c"));
        for bad in ["", "W-1", "a/b", "..", "a b", &"a".repeat(MAX_ID.saturating_add(1))] {
            assert!(!plain_id(bad), "{bad}");
        }
        assert_eq!(Client::parse("web"), Some(Client::Web));
        assert_eq!(Client::parse("Desktop"), None);
    }

    #[test]
    fn a_session_shows_its_parts() {
        let text = Session::single("/northwind/ledger").encode();
        let v = shown(&Kept { id: "w-1".into(), client: Client::Desktop, updated_ms: 5, text });
        assert_eq!(v["panes"][0]["path"], "/northwind/ledger");
        assert_eq!((v["focus"].as_u64(), v["client"].as_str(), v["splits"].as_u64()), (Some(0), Some("desktop"), Some(0)));
        assert!(v["maximized"].is_null());
    }
}
