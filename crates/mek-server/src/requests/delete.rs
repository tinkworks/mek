//! Deleting strangers' requests and restoring them (docs/issues.md, "Requests"): what the store is asked and
//! answers, the rules both stores share, and the maintainers' routes.
//!
//! - `POST .../requests/delete` takes `{"ids": [..]}`, `{"before_ms": N}` or `{"all": true}`. Without `confirm` it
//!   deletes nothing and answers how many there are and the `confirm` to send. With it, it deletes exactly those
//!   counted, or answers 409 if they have changed. One that arrived in between stays.
//! - `GET .../requests/deleted` lists the deleted ones: all of them to an admin, and to a maintainer those they
//!   deleted themselves and can still take back.
//! - `POST .../requests/deletions/{id}/undo` restores what entry `id` of the action log hid, or hides again what it
//!   restored. `POST .../requests/deletions/{id}/skip` ends what is left of the wait.
//!
//! No row is removed here ([`super::remove`] does that). What someone may not see is answered like what isn't there.

use super::{Asked, MAX_KEPT, Page, Request, StoreError, asked, refuse, store_failed};
use crate::state::AppState;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use mek_settings::action::{self, InvalidAction, Name};
use mek_settings::store::Scope;
use serde_json::{Value as JsonValue, json};
use std::collections::BTreeSet;
use std::fmt;

/// The action log's `what` of a deletion, and so of every step that undoes one or redoes it.
const DELETE: &str = "request.delete";

/// The action log's `what` for ending the wait early.
const SKIP: &str = "request.skip";

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// How long the maintainer who deleted a request can take it back: 7 days, unless the server is told otherwise.
pub const TAKE_BACK_MS: u64 = 7 * DAY_MS;

/// The longest JSON the delete route reads: [`MAX_KEPT`] ids of 20 digits fit.
const MAX_ASK: usize = 64 << 10;

/// Who asks: a person with `maintain` or `admin` in the tenant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Who {
    pub name: Name,
    pub admin: bool,
}

/// Which of a repository's requests to delete. One that isn't there, or is deleted already, is not among them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Which {
    All,
    /// Those that came before this time, in milliseconds.
    Before(u64),
    Ids(BTreeSet<u64>),
}

impl Which {
    pub(super) fn has(&self, request: &Request) -> bool {
        match self {
            Which::All => true,
            Which::Before(ms) => request.at_ms < *ms,
            Which::Ids(ids) => ids.contains(&request.id),
        }
    }
}

/// The requests that were counted: how many, the newest one's id, and a digest of all their ids. Sent back with the second
/// ask, it makes a deletion cover those and no others. It guards against a mistake and is no secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Counted {
    pub count: u64,
    pub through: u64,
    digest: String,
}

impl Counted {
    /// Of `ids`, in increasing order.
    pub(super) fn of(ids: &[u64]) -> Counted {
        let text = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        Counted {
            count: u64::try_from(ids.len()).unwrap_or(u64::MAX),
            through: ids.last().copied().unwrap_or_default(),
            digest: crate::daemon::hex(&crate::unpushed::sha256(text.as_bytes())),
        }
    }

    pub fn parse(text: &str) -> Option<Counted> {
        let mut parts = text.splitn(3, '-');
        let counted = Counted {
            count: parts.next()?.parse().ok()?,
            through: parts.next()?.parse().ok()?,
            digest: parts.next().filter(|d| d.len() == 64)?.to_owned(),
        };
        Some(counted)
    }
}

impl fmt::Display for Counted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}-{}", self.count, self.through, self.digest)
    }
}

/// A deletion, or the undo of one, as it was done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Done {
    /// The action log's entry: undoing it takes this step back.
    pub entry: u64,
    pub count: u64,
    /// Whether the requests are hidden now.
    pub hidden: bool,
    /// Until when who deleted them can take it back.
    pub until_ms: u64,
}

/// A deleted request, and the entry that hides it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deleted {
    pub request: Request,
    pub entry: u64,
    pub by: Name,
    pub at_ms: u64,
    pub until_ms: u64,
}

/// What a request's row says of its newest deletion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Hide {
    /// The newest entry of the action log that hid the request or showed it again.
    pub entry: u64,
    pub at_ms: u64,
    pub until_ms: u64,
    pub hidden: bool,
}

impl Hide {
    /// Whether `who` sees this deletion and may undo it, `by` being who did `entry`. An admin always. A maintainer only
    /// their own: a deletion until the wait ends, and a restoring, which takes nothing from view, at any time.
    pub(super) fn open_to(&self, by: &Name, who: &Who, now_ms: u64) -> bool {
        who.admin || (*by == who.name && (!self.hidden || now_ms < self.until_ms))
    }
}

/// The action log's `what` for an operator's look at deleted requests.
const LOOK: &str = "request.look";

/// The action log's target for `scope`'s requests.
pub(super) fn target(scope: &Scope) -> String {
    format!("requests/{scope}")
}

fn requests(n: u64) -> String {
    if n == 1 { "1 request".to_owned() } else { format!("{n} requests") }
}

/// The entry of a deletion: how many, and never a word of a request.
pub(super) fn deletion(scope: &Scope, who: &Who, count: u64) -> Result<action::Action, InvalidAction> {
    let by = action::Principal::person(who.name.clone());
    action::Action::done(by, DELETE, &target(scope), &format!("restores {}", requests(count)))
}

/// The entry that undoes `entry`, which hid `count` of `scope`'s requests (`hidden`) or restored them.
pub(super) fn undoing(scope: &Scope, entry: u64, who: &Who, hidden: bool, count: u64) -> Result<action::Action, InvalidAction> {
    let undo = format!("{} {}", if hidden { "hides" } else { "restores" }, requests(count));
    let step = action::Step::Undo { of: entry, undo };
    let action =
        action::Action { principal: action::Principal::person(who.name.clone()), what: DELETE.to_owned(), target: target(scope), step };
    action.check()?;
    Ok(action)
}

/// The entry for a look that showed `count` deleted requests.
pub(super) fn looking(scope: &Scope, who: &Who, count: usize) -> Result<action::Action, InvalidAction> {
    let undo = format!("nothing to undo: it showed {}", requests(u64::try_from(count).unwrap_or(u64::MAX)));
    action::Action::done(action::Principal::person(who.name.clone()), LOOK, &target(scope), &undo)
}

/// The entry for ending the wait of deletion `entry`.
pub(super) fn skipping(scope: &Scope, who: &Who, entry: u64) -> Result<action::Action, InvalidAction> {
    let undo = format!("nothing to undo: it ended the wait of deletion {entry}, which an admin can still restore");
    action::Action::done(action::Principal::person(who.name.clone()), SKIP, &target(scope), &undo)
}

/// `{"ids": [..]}`, `{"before_ms": N}` or `{"all": true}`, and `confirm` the second time.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    ids: Option<BTreeSet<u64>>,
    before_ms: Option<u64>,
    all: Option<bool>,
    confirm: Option<String>,
}

fn which(ask: &Ask) -> Option<Which> {
    match (&ask.ids, ask.before_ms, ask.all) {
        (Some(ids), None, None) if (1..=MAX_KEPT).contains(&ids.len()) => Some(Which::Ids(ids.clone())),
        (None, Some(ms), None) => Some(Which::Before(ms)),
        (None, None, Some(true)) => Some(Which::All),
        _ => None,
    }
}

fn days(ms: u64) -> String {
    let n = ms.div_ceil(DAY_MS);
    if n == 1 { "1 day".to_owned() } else { format!("{n} days") }
}

fn not_there() -> Response {
    refuse(StatusCode::NOT_FOUND, "not_found", "there is no such deletion")
}

pub(super) fn done_json(done: &Done) -> JsonValue {
    let mut answer = json!({ "entry": done.entry, "count": done.count, "deleted": done.hidden });
    if done.hidden {
        answer["until_ms"] = json!(done.until_ms);
    }
    answer
}

/// `POST /api/repos/{owner}/{repo}/requests/delete`: a person with `maintain` or `admin`.
pub(crate) async fn delete(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    body: Body,
) -> Response {
    let Asked { api, who, scope } = match asked(&s, &headers, &owner, &repo) {
        Ok(asked) => asked,
        Err(r) => return *r,
    };
    let Ok(bytes) = axum::body::to_bytes(body, MAX_ASK).await else {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", format!("the body is over {MAX_ASK} bytes"));
    };
    let ask = serde_json::from_slice::<Ask>(&bytes).ok();
    let Some((ask, which)) = ask.and_then(|a| which(&a).map(|w| (a, w))) else {
        let shape = format!(
            "the body is `{{\"ids\": [1, 2]}}` with up to {MAX_KEPT} ids, `{{\"before_ms\": 0}}` or `{{\"all\": true}}`, and `confirm` the second time"
        );
        return refuse(StatusCode::BAD_REQUEST, "malformed", shape);
    };
    let nothing = || refuse(StatusCode::NOT_FOUND, "nothing", "there is no such request to delete");
    let Some(confirm) = &ask.confirm else {
        return match api.store.count(&scope, &which).await {
            Ok(counted) if counted.count == 0 => nothing(),
            Ok(counted) => Json(json!({
                "count": counted.count,
                "confirm": counted.to_string(),
                "question": format!(
                    "Delete {}: hidden from everyone but this repository's admins and mek's operators. An admin can restore it. \
                     You can take it back for {}. Send this again with `confirm` to do it.",
                    requests(counted.count),
                    days(api.take_back_ms),
                ),
            }))
            .into_response(),
            Err(e) => store_failed(&e),
        };
    };
    let Some(counted) = Counted::parse(confirm) else {
        return refuse(StatusCode::BAD_REQUEST, "bad_confirm", "`confirm` is what the first answer gave");
    };
    if counted.count == 0 {
        return nothing();
    }
    let done = match api.store.delete(&scope, &which, &counted, &who, api.take_back_ms).await {
        Ok(done) => done,
        Err(e) => return store_failed(&e),
    };
    tracing::info!(entry = done.entry, count = done.count, scope = %scope, "strangers' requests were deleted");
    let mut answer = done_json(&done);
    // Done already: a failure here must not read as if it weren't.
    match api.store.room(&scope).await {
        Ok(room) if room.past_deleted(api.store.caps()) => {
            answer["note"] = json!(
                "They are hidden. There are more deleted requests than their limit now, and those past it take room from new ones, so this made less room or none. An admin can ask mek's operators to raise the limit."
            );
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "couldn't tell whether a deletion made room"),
    }
    Json(answer).into_response()
}

/// `GET /api/repos/{owner}/{repo}/requests/deleted`, paged as the list of the others is.
pub(crate) async fn deleted(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let Asked { api, who, scope } = match asked(&s, &headers, &owner, &repo) {
        Ok(asked) => asked,
        Err(r) => return *r,
    };
    let page = match Page::parse(query.as_deref()) {
        Ok(page) => page,
        Err(r) => return *r,
    };
    match api.store.deleted(&scope, &who, page).await {
        Ok(found) => {
            let next = page.next(found.last().map(|d| d.request.id), found.len());
            let found: Vec<JsonValue> = found
                .iter()
                .map(|d| {
                    let mut request = super::request_json(&d.request);
                    request["deletion"] = json!({ "entry": d.entry, "by": d.by.as_str(), "at_ms": d.at_ms, "until_ms": d.until_ms });
                    request
                })
                .collect();
            Json(super::list_json(&scope, found, next)).into_response()
        }
        Err(e) => store_failed(&e),
    }
}

/// `POST /api/repos/{owner}/{repo}/requests/deletions/{id}/undo`: who did it, or an admin.
pub(crate) async fn undo(State(s): State<AppState>, headers: HeaderMap, Path(path): Path<(String, String, String)>) -> Response {
    step(&s, &headers, path, false).await
}

/// `POST /api/repos/{owner}/{repo}/requests/deletions/{id}/skip`: an admin.
pub(crate) async fn skip(State(s): State<AppState>, headers: HeaderMap, Path(path): Path<(String, String, String)>) -> Response {
    step(&s, &headers, path, true).await
}

async fn step(s: &AppState, headers: &HeaderMap, (owner, repo, id): (String, String, String), skip: bool) -> Response {
    let Asked { api, who, scope } = match asked(s, headers, &owner, &repo) {
        Ok(asked) => asked,
        Err(r) => return *r,
    };
    if skip && !who.admin {
        return refuse(StatusCode::FORBIDDEN, "forbidden", format!("only an admin of {} skips the wait", scope.owner()));
    }
    let Ok(id) = id.parse::<u64>() else { return refuse(StatusCode::BAD_REQUEST, "bad_id", "a deletion's id is a number") };
    let done = if skip { api.store.skip(&scope, id, &who).await } else { api.store.undo(&scope, id, &who, api.take_back_ms).await };
    match done {
        Ok(done) => {
            tracing::info!(entry = done.entry, count = done.count, hidden = done.hidden, skip, scope = %scope, "a deletion of strangers' requests changed");
            Json(done_json(&done)).into_response()
        }
        Err(StoreError::NoDeletion) => not_there(),
        Err(e) => store_failed(&e),
    }
}
