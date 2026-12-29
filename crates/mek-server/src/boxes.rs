//! Box runs (#277, #278, #279): `POST /api/v1/box/runs` starts a developer's command on their repository's box over
//! their working tree, and `GET /api/v1/box/runs/{id}/log` follows its log to its end.
//!
//! Who (#284): the daemon's bearer token (`MEK_DAEMON_TOKEN`, the operator's), or a developer's own box token. `mek
//! box login` gets one: GitHub's device flow for the App (`GET /api/v1/box/login` names its client id), then `POST
//! /api/v1/box/token` with the App's user token, which mek uses once to ask GitHub whose it is and keeps nowhere. The
//! box token names the GitHub login and its expiry, signed with an HMAC under `MEK_MACHINE_SECRET` with its own
//! prefix, so it is never a job's or a machine's. At every run mek asks GitHub the login's role in the repository now
//! and the repository's `boxes` setting (`off`, the default, `maintain` or `write`): a person who loses write access,
//! or whose tenant turns boxes off, can't start another run. A developer follows only their own runs.
//!
//! A run's request carries the daemon's change manifest: its blobs are uploaded first through the daemon's routes,
//! which scan them with erk, and the manifest is scanned and recorded here as `POST /daemon/changes` does, so its
//! blobs are kept while the run reads them. The machine fetches each blob it writes from
//! `GET /machine/jobs/{id}/blobs/{hash}` with its job's token (`machine_jobs`).
//!
//! What is followed is in memory: a run's log on the [`Board`] while its machine runs, then its end, kept for
//! [`KEEP`] after it. A mek that restarts loses its runs' logs; the machine's booking and the sweep are as for any
//! job.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use mek_core::clock::lock;
use mek_github::boxes::{Boxes, Refused, Request};
use mek_machines::Size;
use mek_machines::board::Board;
use mek_machines::job::OverlayFile;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::daemon::{Daemon, authorize, content_length, malformed, rate_limited, too_large};
use crate::error::ApiError;
use crate::state::AppState;
use crate::unpushed::{Action, MAX_FILES};
use mek_core::ratelimit::Bucket;
use mek_settings::store::{Scope, Store};
use mek_settings::{Change, Key, Settings};

/// The largest run request: the manifest's 1 MiB and the command's 64 KiB.
const MAX_REQUEST: usize = 1 << 21;

/// The most of a log one answer carries.
const MAX_ANSWER: usize = 256 << 10;

/// The longest a log request waits for more, under the server's request timeout (10 s by default).
const MAX_WAIT: Duration = Duration::from_secs(8);

/// How long a run's end is kept for its follower after it.
pub const KEEP: Duration = Duration::from_hours(1);

/// The most runs kept at once; past it, the oldest that has ended is forgotten.
const MAX_RUNS: usize = 64;

/// How long a developer's box token lasts: then `mek box login` again.
pub const TOKEN_LIFETIME: Duration = Duration::from_hours(30 * 24);

/// The largest `POST /api/v1/box/token` body.
const MAX_TOKEN_REQUEST: usize = 4 << 10;

/// The box runs of this mek: what starts them, the board their logs are on, and the runs being followed.
pub struct BoxApi {
    boxes: Arc<Boxes>,
    board: Arc<Board>,
    runs: Mutex<HashMap<String, Arc<Run>>>,
    /// Developers' sign-in: what signs their tokens, and the App's client id for GitHub's device flow.
    sign_in: Option<SignIn>,
    /// Where the `boxes` setting is read; without it, the server's default, `off`.
    settings: Option<Arc<dyn Store>>,
    /// Whether this mek may start machines yet; `None`: always (`mek_runs::handover`).
    may_start: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

struct SignIn {
    secret: Vec<u8>,
    client_id: String,
    /// Every `POST /api/v1/box/token` asks GitHub once: this keeps strangers from making mek ask it often.
    limiter: Bucket,
}

impl BoxApi {
    #[must_use]
    pub fn new(boxes: Boxes, board: Arc<Board>) -> Self {
        BoxApi { boxes: Arc::new(boxes), board, runs: Mutex::default(), sign_in: None, settings: None, may_start: None }
    }

    /// Developers sign in with GitHub's device flow for the App whose client id is `client_id` (public), and their
    /// tokens are signed under `secret` (at least 32 bytes; `MEK_MACHINE_SECRET`).
    #[must_use]
    pub fn with_sign_in(mut self, secret: Vec<u8>, client_id: String, clock: mek_core::clock::SharedClock) -> Self {
        self.sign_in = Some(SignIn { secret, client_id, limiter: Bucket::new(1.0, 10, clock) });
        self
    }

    /// Reads each repository's `boxes` setting from `store`.
    #[must_use]
    pub fn with_settings(mut self, store: Arc<dyn Store>) -> Self {
        self.settings = Some(store);
        self
    }

    /// Starts no run while `may_start` says no: a mek that takes over from another starts no machine before the other
    /// has stopped. A run then gets a 503.
    #[must_use]
    pub fn held_until(mut self, may_start: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.may_start = Some(may_start);
        self
    }

    /// The `boxes` setting of `repository` (`owner/name`): `off` when it can't be read.
    async fn setting(&self, repository: &str) -> &'static str {
        boxes_setting(self.settings.as_deref(), repository).await
    }
}

/// The `boxes` setting of `repository` (`owner/name`) in `store`: the repository's, else its tenant's, else `off`,
/// which is also the answer when it can't be read.
async fn boxes_setting(store: Option<&dyn Store>, repository: &str) -> &'static str {
    let off = Key::Boxes.choices()[0];
    let Some(store) = store else { return off };
    let Some((owner, name)) = repository.split_once('/') else { return off };
    let Ok(scope) = Scope::repository(owner, name) else { return off };
    let stored = match store.stored(&scope).await {
        Ok(stored) => stored,
        Err(error) => {
            tracing::warn!(%error, repository, "reading the boxes setting failed: off");
            return off;
        }
    };
    match Settings::read(Settings::builtin_server(), stored, Change { message: "", fork: false }) {
        Ok(settings) => {
            let value = settings.get(Key::Boxes).value;
            Key::Boxes.choices().iter().copied().find(|c| *c == value.as_str()).unwrap_or(off)
        }
        Err(_) => off,
    }
}

/// A developer's box token for `login`, good until `expires` (seconds since the epoch):
/// `mekbox_<login>_<expires>_<hmac>`. A login has no `_`, so the parts can't run into each other.
#[must_use]
pub fn developer_token(secret: &[u8], login: &str, expires: u64) -> String {
    let tag = mek_machines::job::token(secret, &format!("box-developer:{login}:{expires}"));
    format!("mekbox_{login}_{expires}_{tag}")
}

/// The login `presented` signs in, if it is a box token under `secret` that hasn't expired at `now`.
fn verify_developer(secret: &[u8], presented: &str, now: Duration) -> Option<String> {
    let rest = presented.strip_prefix("mekbox_")?;
    let mut parts = rest.split('_');
    let (login, expires, tag) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || !mek_github::is_login(login) {
        return None;
    }
    let expires: u64 = expires.parse().ok()?;
    let fresh = now.as_secs() < expires;
    let signed = mek_machines::job::verify(secret, &format!("box-developer:{login}:{expires}"), tag);
    (signed && fresh).then(|| login.to_owned())
}

/// The developer a request's bearer token signs in, if it is a box token this mek signed and it hasn't expired.
pub(crate) fn developer(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let sign_in = api(state)?.sign_in.as_ref()?;
    let presented = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")?;
    verify_developer(&sign_in.secret, presented, state.0.clock.unix())
}

/// Who asks: the operator, with the daemon's token, or a developer, with their box token.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Who {
    Operator,
    Developer(String),
}

fn who<'a>(state: &'a AppState, headers: &HeaderMap) -> Result<(&'a Daemon, Who), Response> {
    match authorize(state, headers) {
        Ok(daemon) => Ok((daemon, Who::Operator)),
        Err(refused) => match (&state.0.daemon, developer(state, headers)) {
            (Some(daemon), Some(login)) => Ok((daemon, Who::Developer(login))),
            _ => Err(refused),
        },
    }
}

/// `GET /api/v1/box/login`: the App's client id, for `mek box login`'s device flow with GitHub. Public: GitHub shows
/// it to anyone who signs in. A 404 when developers can't sign in here.
pub(crate) async fn login(State(state): State<AppState>) -> Response {
    match api(&state).and_then(|api| api.sign_in.as_ref()) {
        Some(sign_in) => Json(json!({"client_id": sign_in.client_id, "github": "https://github.com"})).into_response(),
        None => ApiError::not_found().into_response(),
    }
}

/// The body of `POST /api/v1/box/token`.
#[derive(Deserialize)]
struct TokenRequest {
    /// The App's user token from GitHub's device flow: used once, to ask GitHub whose it is.
    github_token: String,
}

/// `POST /api/v1/box/token`: a box token for the GitHub user the App's user token belongs to.
pub(crate) async fn token(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let Some(api) = api(&state) else { return ApiError::not_found().into_response() };
    let Some(sign_in) = &api.sign_in else { return ApiError::not_found().into_response() };
    if !sign_in.limiter.allow() {
        return rate_limited();
    }
    if content_length(&headers).is_some_and(|length| length > MAX_TOKEN_REQUEST) {
        return too_large("the token request");
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_TOKEN_REQUEST).await else { return too_large("the token request") };
    let Ok(request) = serde_json::from_slice::<TokenRequest>(&bytes) else {
        return malformed("the body isn't {\"github_token\": \"...\"}");
    };
    let fits = !request.github_token.is_empty() && request.github_token.bytes().all(|b| b.is_ascii_graphic());
    if !fits {
        return malformed("the GitHub token isn't one");
    }
    let Ok(login) = api.boxes.who(&request.github_token).await else {
        return ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "GitHub didn't take the token").into_response();
    };
    let expires = state.0.clock.unix().saturating_add(TOKEN_LIFETIME).as_secs();
    let token = developer_token(&sign_in.secret, &login, expires);
    tracing::info!(login, "a developer signed in for boxes");
    Json(json!({"token": token, "login": login, "expires": expires})).into_response()
}

/// One run: its job on the board, and its end once it has come.
struct Run {
    job: String,
    /// The developer who started it; `None` for the operator, who may follow every run.
    who: Option<String>,
    ended: watch::Sender<Option<Arc<Ended>>>,
    started: Duration,
}

/// How a run ended, as its follower is told.
#[derive(Debug, PartialEq, Eq)]
struct Ended {
    log: Vec<u8>,
    /// `passed`, `failed`, `timed_out`, `broken`, or `none` when the machine sent no report.
    ending: String,
    exit: Option<i32>,
    summary: String,
    cents: u64,
    /// Where the time went, in milliseconds: mek's start and settle, and the machine's phases.
    timing: Value,
}

/// The body of `POST /api/v1/box/runs`.
#[derive(Deserialize)]
struct Start {
    /// The daemon's change manifest, as `POST /daemon/changes` takes it.
    manifest: Value,
    argv: Vec<String>,
    /// A box size's name ([`Size::BOXES`]); `16x` when left out.
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    limit_secs: Option<u64>,
    /// A network tier's name ([`mek_machines::net::Tier::ALL`]); `full` when left out.
    #[serde(default)]
    network: Option<String>,
}

fn api(state: &AppState) -> Option<&Arc<BoxApi>> {
    state.0.boxes.as_ref()
}

/// `POST /api/v1/box/runs`: starts a run and answers its id, `202`.
pub(crate) async fn start(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let Some(api) = api(&state) else { return ApiError::not_found().into_response() };
    let (daemon, who) = match who(&state, &headers) {
        Ok(found) => found,
        Err(response) => return response,
    };
    if !daemon.limiter.allow() {
        return rate_limited();
    }
    if api.may_start.as_ref().is_some_and(|may| !may()) {
        let why = "mek is taking over from the instance before; try again in a moment";
        return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "handover", why).into_response();
    }
    if content_length(&headers).is_some_and(|length| length > MAX_REQUEST) {
        return too_large("the run request");
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_REQUEST).await else { return too_large("the run request") };
    let Ok(start) = serde_json::from_slice::<Start>(&bytes) else {
        return malformed("the body isn't {\"manifest\": {...}, \"argv\": [...], \"size\"?, \"limit_secs\"?}");
    };
    let size = match box_size(start.size.as_deref()) {
        Ok(size) => size,
        Err(response) => return response,
    };
    let name = start.network.as_deref().unwrap_or("full");
    let Some(tier) = mek_machines::net::Tier::named(name) else {
        let names: Vec<&str> = mek_machines::net::Tier::ALL.iter().map(|(n, _)| *n).collect();
        return malformed(format!("no network tier {name:?}: one of {}", names.join(", ")));
    };
    let Ok(manifest_bytes) = serde_json::to_vec(&start.manifest) else { return malformed("the manifest isn't JSON") };
    // Before the store is asked anything: a repository with no box records nothing.
    let repository = start.manifest.get("repository").and_then(Value::as_str).unwrap_or_default().to_owned();
    if !api.boxes.has(&repository) {
        return ApiError::new(StatusCode::NOT_FOUND, "no_box", format!("{repository} has no box on this mek")).into_response();
    }
    if let Who::Developer(login) = &who
        && let Err(response) = may(api, &repository, login).await
    {
        return response;
    }
    let (manifest, _change) = match crate::daemon::record(&state, daemon, &manifest_bytes).await {
        Ok(recorded) => recorded,
        Err(response) => return response,
    };
    if manifest.files.len() > MAX_FILES {
        return malformed(format!("at most {MAX_FILES} files"));
    }
    let overlay = manifest
        .files
        .iter()
        .map(|f| match f.action {
            Action::Upsert => OverlayFile { path: f.path.clone(), sha256: f.sha256.clone(), mode: f.mode.map(str::to_owned) },
            Action::Delete => OverlayFile { path: f.path.clone(), sha256: None, mode: None },
        })
        .collect();
    let run = state.0.ids.next_id();
    let request = Request {
        repository: manifest.repository.clone(),
        base: manifest.base.clone(),
        overlay,
        argv: start.argv,
        size,
        limit_secs: start.limit_secs.unwrap_or(mek_github::boxes::DEFAULT_LIMIT_SECS),
        run: run.clone(),
        tier,
    };
    let started = match api.boxes.start(request).await {
        Ok(started) => started,
        Err(Refused::NoBox(repository)) => {
            return ApiError::new(StatusCode::NOT_FOUND, "no_box", format!("{repository} has no box on this mek")).into_response();
        }
        Err(Refused::Invalid(why)) => return malformed(why),
        Err(e @ Refused::Settings(_)) => {
            return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable", format!("{e}; try again")).into_response();
        }
        Err(e @ Refused::Github(..)) => {
            tracing::warn!(error = %e, "a box run got no token from GitHub");
            return ApiError::new(StatusCode::BAD_GATEWAY, "github", e.to_string()).into_response();
        }
    };
    let (ended, _) = watch::channel(None);
    let developer = match who {
        Who::Operator => None,
        Who::Developer(login) => Some(login),
    };
    let entry = Arc::new(Run { job: started.job.clone(), who: developer.clone(), ended, started: state.0.clock.unix() });
    keep(api, &run, entry.clone(), state.0.clock.unix());
    let job = started.job;
    tracing::info!(run, job, repository = manifest.repository, developer, "box run started");
    tokio::spawn(follow(entry, started.running));
    (StatusCode::ACCEPTED, Json(json!({"run": run, "job": job}))).into_response()
}

/// Whether `login` may start a run on `repository`'s box now: its `boxes` setting, then its role on GitHub.
async fn may(api: &BoxApi, repository: &str, login: &str) -> Result<(), Response> {
    let setting = api.setting(repository).await;
    if setting == "off" {
        let why = format!("boxes are off for {repository}: its tenant turns them on with `mek settings set boxes write`");
        return Err(ApiError::new(StatusCode::FORBIDDEN, "boxes_off", why).into_response());
    }
    let role = match api.boxes.role(repository, login).await {
        Ok(role) => role,
        Err(e) => {
            tracing::warn!(error = %e, "a box run couldn't read a developer's role");
            return Err(ApiError::new(StatusCode::BAD_GATEWAY, "github", e.to_string()).into_response());
        }
    };
    if mek_github::boxes::allows(setting, &role) {
        Ok(())
    } else {
        let why = format!("{login} may not use {repository}'s box: its setting lets {setting} and up, GitHub says {role}");
        Err(ApiError::new(StatusCode::FORBIDDEN, "not_allowed", why).into_response())
    }
}

/// The box size `name` names, `16x` when there is none, or the answer for one there isn't.
fn box_size(name: Option<&str>) -> Result<Size, Response> {
    let name = name.unwrap_or("16x");
    Size::of_box(name).ok_or_else(|| {
        let names: Vec<&str> = Size::BOXES.iter().map(|(n, _)| *n).collect();
        malformed(format!("no box size {name:?}: one of {}", names.join(", ")))
    })
}

/// Waits for `running` to end and keeps its end on `run` for the follower.
async fn follow(run: Arc<Run>, running: mek_github::Running) {
    let ended = match running.await {
        Ok(done) => {
            let (ending, exit, summary, phases) = match &done.report {
                Some(r) => (format!("{:?}", r.ending), r.exit, r.summary.clone(), serde_json::to_value(r.phases).unwrap_or_default()),
                None => ("none".to_owned(), None, "the machine sent no report before its limit".to_owned(), Value::Null),
            };
            let timing = json!({
                "start_ms": done.timing.start_ms,
                "start_steps": done.timing.start_steps,
                "report_ms": done.timing.report_ms,
                "settle_ms": done.timing.settle_ms,
                "phases": phases,
            });
            Ended { log: done.log, ending: snake(&ending), exit, summary, cents: done.cost.0, timing }
        }
        Err(why) => Ended {
            log: Vec::new(),
            ending: "broken".to_owned(),
            exit: None,
            summary: format!("no machine: {why}"),
            cents: 0,
            timing: Value::Null,
        },
    };
    run.ended.send_replace(Some(Arc::new(ended)));
}

/// `Passed` as `passed`, `TimedOut` as `timed_out`: the report's own names.
fn snake(debug: &str) -> String {
    let mut out = String::new();
    for (i, c) in debug.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// Keeps `run`, forgetting runs that ended more than [`KEEP`] ago, and the oldest ended one past [`MAX_RUNS`].
fn keep(api: &BoxApi, id: &str, run: Arc<Run>, now: Duration) {
    let mut runs = lock(&api.runs);
    runs.retain(|_, r| r.ended.borrow().is_none() || now.saturating_sub(r.started) < KEEP);
    if runs.len() >= MAX_RUNS
        && let Some(oldest) = runs.iter().filter(|(_, r)| r.ended.borrow().is_some()).min_by_key(|(_, r)| r.started).map(|(k, _)| k.clone())
    {
        runs.remove(&oldest);
    }
    runs.insert(id.to_owned(), run);
}

/// `from=N` of `GET /api/v1/box/runs/{id}/log`'s query: the byte the answer starts at, the last answer's `next`; 0
/// without one. `None` for a `from` that isn't a number.
fn from_query(query: Option<&str>) -> Option<usize> {
    let found = query.unwrap_or_default().split('&').find_map(|pair| pair.strip_prefix("from="));
    found.map_or(Some(0), |n| n.parse().ok())
}

/// `GET /api/v1/box/runs/{id}/log?from=N`: the log from byte `N`, as soon as there is any, or empty after
/// [`MAX_WAIT`]. `done` with the run's end once every byte has been read.
pub(crate) async fn log(State(state): State<AppState>, Path(id): Path<String>, RawQuery(query): RawQuery, headers: HeaderMap) -> Response {
    let Some(api) = api(&state) else { return ApiError::not_found().into_response() };
    let who = match who(&state, &headers) {
        Ok((_, who)) => who,
        Err(response) => return response,
    };
    let Some(from) = from_query(query.as_deref()) else { return malformed("from isn't a byte offset") };
    let found = lock(&api.runs).get(&id).cloned();
    // Another developer's run is answered as one that doesn't exist.
    let Some(run) = found.filter(|run| match &who {
        Who::Operator => true,
        Who::Developer(login) => run.who.as_deref() == Some(login.as_str()),
    }) else {
        return ApiError::new(StatusCode::NOT_FOUND, "no_run", "no such run, or it ended over an hour ago").into_response();
    };
    let mut ended = run.ended.subscribe();
    let deadline = tokio::time::Instant::now() + MAX_WAIT;
    loop {
        // Made before the look: a piece or an end between the look and the wait still wakes it.
        let changed = api.board.changes().notified();
        if let Some(end) = ended.borrow_and_update().clone() {
            return answer_ended(&end, from);
        }
        if let Some((piece, _)) = api.board.log_from(&run.job, from, MAX_ANSWER)
            && !piece.is_empty()
        {
            return answer(&piece, from, None);
        }
        tokio::select! {
            () = changed => {}
            _ = ended.changed() => {}
            () = tokio::time::sleep_until(deadline) => return answer(&[], from, None),
        }
    }
}

fn answer_ended(end: &Ended, from: usize) -> Response {
    let to = end.log.len().min(from.saturating_add(MAX_ANSWER));
    let piece = end.log.get(from..to).unwrap_or_default();
    let done = to >= end.log.len();
    answer(piece, from, done.then_some(end))
}

fn answer(piece: &[u8], from: usize, end: Option<&Ended>) -> Response {
    let mut body = json!({
        "data": base64::engine::general_purpose::STANDARD.encode(piece),
        "next": from.saturating_add(piece.len()),
        "done": end.is_some(),
    });
    if let Some(end) = end {
        body["ending"] = json!(end.ending);
        body["exit"] = json!(end.exit);
        body["summary"] = json!(end.summary);
        body["cents"] = json!(end.cents);
        body["timing"] = end.timing.clone();
    }
    Json(body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn boxes_are_off_until_the_tenant_or_the_repository_turns_them_on() {
        use mek_settings::store::{Actor, MemStore, Write};
        let store = MemStore::new();
        assert_eq!(boxes_setting(None, "acme/widgets").await, "off");
        assert_eq!(boxes_setting(Some(&store), "acme/widgets").await, "off");
        let write =
            |scope: Scope, value: &str| Write::set(scope, Key::Boxes, value, Actor::new("owner").expect("an actor"), 1).expect("a write");
        store.write(&write(Scope::tenant("acme").expect("a tenant"), "write")).await.expect("stored");
        assert_eq!(boxes_setting(Some(&store), "acme/widgets").await, "write");
        assert_eq!(boxes_setting(Some(&store), "other/widgets").await, "off", "another tenant's");
        store.write(&write(Scope::repository("acme", "widgets").expect("a repository"), "maintain")).await.expect("stored");
        assert_eq!(boxes_setting(Some(&store), "acme/widgets").await, "maintain");
        assert_eq!(boxes_setting(Some(&store), "acme/gadgets").await, "write");
        assert_eq!(boxes_setting(Some(&store), "not a repository").await, "off");
    }

    #[test]
    fn a_box_token_signs_in_its_login_until_it_expires_and_nothing_else() {
        let secret = b"a secret of at least thirty-two bytes!".to_vec();
        let now = Duration::from_secs(1_000);
        let token = developer_token(&secret, "kaeawc", 2_000);
        assert_eq!(verify_developer(&secret, &token, now), Some("kaeawc".to_owned()));
        assert_eq!(verify_developer(&secret, &token, Duration::from_secs(2_000)), None, "expired");
        assert_eq!(verify_developer(b"another secret entirely, also long", &token, now), None);
        // A later expiry, or another login, with the same tag.
        let tag = token.rsplit('_').next().expect("a tag");
        assert_eq!(verify_developer(&secret, &format!("mekbox_kaeawc_3000_{tag}"), now), None);
        assert_eq!(verify_developer(&secret, &format!("mekbox_other_2000_{tag}"), now), None);
        // A job's token for the same text is not a box token.
        let job = mek_machines::job::token(&secret, "kaeawc:2000");
        assert_eq!(verify_developer(&secret, &format!("mekbox_kaeawc_2000_{job}"), now), None);
        for bad in ["", "mekbox_", "mekbox_a_b_c", "mekbox_a_1_x_y", "Bearer x", "mekbox_-a_2000_00"] {
            assert_eq!(verify_developer(&secret, bad, now), None, "{bad}");
        }
    }

    #[test]
    fn the_offset_is_read_from_the_query() {
        assert_eq!(from_query(None), Some(0));
        assert_eq!(from_query(Some("from=42")), Some(42));
        assert_eq!(from_query(Some("x=1&from=7")), Some(7));
        assert_eq!(from_query(Some("from=-1")), None);
    }

    #[test]
    fn an_ending_reads_as_the_reports_own_name() {
        assert_eq!(snake("Passed"), "passed");
        assert_eq!(snake("TimedOut"), "timed_out");
    }

    #[test]
    fn an_ended_run_is_answered_in_pieces_then_done() {
        let end = Ended {
            log: vec![b'x'; MAX_ANSWER + 10],
            ending: "passed".to_owned(),
            exit: Some(0),
            summary: "box passed".to_owned(),
            cents: 3,
            timing: Value::Null,
        };
        let first = answer_ended(&end, 0);
        assert_eq!(first.status(), StatusCode::OK);
        let read = |r: Response| async move {
            let bytes = axum::body::to_bytes(r.into_body(), usize::MAX).await.expect("body");
            serde_json::from_slice::<Value>(&bytes).expect("JSON")
        };
        let rt = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
        let first = rt.block_on(read(first));
        assert_eq!((first["next"].as_u64(), first["done"].as_bool()), (Some(MAX_ANSWER as u64), Some(false)));
        let second = rt.block_on(read(answer_ended(&end, MAX_ANSWER)));
        assert_eq!(
            (second["next"].as_u64(), second["done"].as_bool(), second["exit"].as_i64()),
            (Some(MAX_ANSWER as u64 + 10), Some(true), Some(0))
        );
    }
}
