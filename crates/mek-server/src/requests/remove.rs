//! Removing the text of a stranger's request (docs/requests.md, "Removing a request's text"): a secret purge or a legal
//! takedown, the irreversible actions of `mek_settings::action`. It is asked for, confirmed by who asked, and waits;
//! any admin may end the wait or cancel it. Only completing it removes the row, in one transaction with its entry in
//! the action log, and keeps the id. No agent takes any step, and no entry holds a word of a request.

use super::delete::Who;
use super::{Asked, StoreError, asked, clock_ms, failed, refuse, store_failed};
use crate::state::AppState;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use mek_settings::action::{self, Exception, InvalidAction, Refused, Step};
use mek_settings::store::Scope;
use serde_json::{Value as JsonValue, json};

const HOUR_MS: u64 = 60 * 60 * 1000;

/// The longest JSON the asking reads.
const MAX_ASK: usize = 1 << 10;

/// How long a confirmed removal waits, unless the server is told otherwise: a day.
pub const REMOVAL_WAIT_MS: u64 = 24 * HOUR_MS;

/// The wait from `MEK_REQUEST_REMOVAL_WAIT_HOURS`, 1 to 720 whole hours; `None` for anything else that is set.
/// Unset or empty is [`REMOVAL_WAIT_MS`].
pub fn removal_wait_ms(hours: Option<&str>) -> Option<u64> {
    let Some(hours) = hours.map(str::trim).filter(|h| !h.is_empty()) else { return Some(REMOVAL_WAIT_MS) };
    hours.parse::<u64>().ok().filter(|h| (1..=720).contains(h)).map(|h| h.saturating_mul(HOUR_MS))
}

/// A step that follows the asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemovalStep {
    /// The second ask, by who asked. Starts the wait.
    Confirm,
    /// Ends the wait.
    Override,
    Cancel,
    /// Removes the row, once confirmed and waited for or overridden.
    Complete,
}

impl RemovalStep {
    pub fn named(name: &str) -> Option<RemovalStep> {
        match name {
            "confirm" => Some(RemovalStep::Confirm),
            "override" => Some(RemovalStep::Override),
            "cancel" => Some(RemovalStep::Cancel),
            "complete" => Some(RemovalStep::Complete),
            _ => None,
        }
    }

    pub(super) fn action(self, who: &Who, thread: &action::Entry) -> action::Action {
        let by = action::Principal::person(who.name.clone());
        match self {
            RemovalStep::Confirm => action::Action::confirm(by, thread),
            RemovalStep::Override => action::Action::override_wait(by, thread),
            RemovalStep::Cancel => action::Action::cancel(by, thread),
            RemovalStep::Complete => action::Action::complete(by, thread),
        }
    }
}

/// A removal after a step of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removal {
    /// The action log's entry that asked for it: what the next step names.
    pub entry: u64,
    /// The request's id.
    pub request: u64,
    pub exception: Exception,
    /// From when it may be completed, said by the confirmation.
    pub until_ms: Option<u64>,
}

/// The action log's target for removing request `id` of `scope`.
fn target(scope: &Scope, id: u64) -> String {
    format!("{}/{id}", super::delete::target(scope))
}

/// The entry that asks for the removal of request `id`.
pub(super) fn asking(scope: &Scope, id: u64, who: &Who, exception: Exception, wait_ms: u64) -> Result<action::Action, InvalidAction> {
    let by = action::Principal::person(who.name.clone());
    action::Action::request(by, &target(scope, id), exception, wait_ms)
}

/// The removal that `thread` asked for, if it is one of `scope`'s.
pub(super) fn of(scope: &Scope, thread: &action::Entry) -> Option<Removal> {
    let Step::Request { exception, .. } = thread.action.step else { return None };
    let id = thread.action.target.strip_prefix(&super::delete::target(scope))?.strip_prefix('/')?.parse().ok()?;
    Some(Removal { entry: thread.id, request: id, exception, until_ms: None })
}

/// `removal` after `step`, whose entry is `done`.
pub(super) fn after(mut removal: Removal, thread: &action::Entry, step: RemovalStep, done: &action::Entry) -> Removal {
    if let (RemovalStep::Confirm, Step::Request { wait_ms, .. }) = (step, &thread.action.step) {
        removal.until_ms = Some(done.at_ms.saturating_add(*wait_ms));
    }
    removal
}

/// An append's refusal, told apart from a store that failed.
pub(super) fn refused(e: action::AppendError) -> StoreError {
    match e {
        action::AppendError::Refused(why) => StoreError::Refused(why),
        other @ action::AppendError::Store(_) => failed(other),
    }
}

pub(super) fn refusal(why: &Refused, now_ms: u64) -> Response {
    let code = if matches!(why, Refused::Waiting { until_ms, .. } if now_ms < *until_ms) { "waiting" } else { "refused" };
    refuse(StatusCode::CONFLICT, code, why.to_string())
}

fn removal_json(removal: &Removal) -> JsonValue {
    let mut answer = json!({ "removal": removal.entry, "request": removal.request, "exception": removal.exception.name() });
    if let Some(until_ms) = removal.until_ms {
        answer["until_ms"] = json!(until_ms);
    }
    answer
}

fn not_there() -> Response {
    refuse(StatusCode::NOT_FOUND, "not_found", "there is no such request or removal")
}

/// An admin of the repository, and never an agent: [`asked`], then the role.
fn admin<'a>(s: &'a AppState, headers: &HeaderMap, owner: &str, repo: &str) -> Result<Asked<'a>, Box<Response>> {
    let asked = asked(s, headers, owner, repo)?;
    if !asked.who.admin {
        let message = format!("only an admin of {} removes a request's text", asked.scope.owner());
        return Err(Box::new(refuse(StatusCode::FORBIDDEN, "forbidden", message)));
    }
    Ok(asked)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    exception: String,
}

fn answer(s: &Asked<'_>, done: Result<Removal, StoreError>) -> Response {
    match done {
        Ok(removal) => {
            tracing::info!(removal = removal.entry, request = removal.request, scope = %s.scope, "a removal of a stranger's request changed");
            Json(removal_json(&removal)).into_response()
        }
        Err(StoreError::NoRemoval) => not_there(),
        Err(StoreError::Refused(why)) => refusal(&why, clock_ms(s.api.clock.as_ref())),
        Err(e) => store_failed(&e),
    }
}

/// `POST /api/repos/{owner}/{repo}/requests/{id}/removal` with `{"exception": "secret-purge"}` or `"legal-takedown"`.
pub(crate) async fn ask(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, id)): Path<(String, String, String)>,
    body: Body,
) -> Response {
    let asked = match admin(&s, &headers, &owner, &repo) {
        Ok(asked) => asked,
        Err(r) => return *r,
    };
    let Ok(id) = id.parse::<u64>() else { return refuse(StatusCode::BAD_REQUEST, "bad_id", "a request's id is a number") };
    // Read only once the asker is allowed.
    let Ok(bytes) = axum::body::to_bytes(body, MAX_ASK).await else {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", format!("the body is over {MAX_ASK} bytes"));
    };
    let exception = serde_json::from_slice::<Ask>(&bytes).ok().and_then(|a| Exception::named(&a.exception));
    let Some(exception @ (Exception::SecretPurge | Exception::LegalTakedown)) = exception else {
        return refuse(StatusCode::BAD_REQUEST, "malformed", "the body is `{\"exception\": \"secret-purge\"}` or `\"legal-takedown\"`");
    };
    let done = asked.api.store.ask_removal(&asked.scope, id, &asked.who, exception, asked.api.removal_wait_ms).await;
    answer(&asked, done)
}

/// `POST /api/repos/{owner}/{repo}/requests/removals/{id}/{step}`: `confirm`, `override`, `cancel` or `complete`.
pub(crate) async fn step(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, id, step)): Path<(String, String, String, String)>,
) -> Response {
    let asked = match admin(&s, &headers, &owner, &repo) {
        Ok(asked) => asked,
        Err(r) => return *r,
    };
    let (Ok(id), Some(step)) = (id.parse::<u64>(), RemovalStep::named(&step)) else { return not_there() };
    let done = asked.api.store.step_removal(&asked.scope, id, &asked.who, step).await;
    answer(&asked, done)
}
