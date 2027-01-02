//! The writes of a signed-in admin, under `/api/app/repositories/{owner}/{repo}/pulls/{number}/...`: a comment, a
//! review, a reply, a comment on a line, a merge, a stack's landing (`land`), closing and reopening. Each is a `POST` that passed [`SameOrigin`],
//! for a repository mek is configured for, done with the person's own token and sent to GitHub once.
//!
//! A write goes on in its own task, so that a caller who gives up, or mek's own deadline, doesn't cut it off half
//! way: the caller is told the outcome is unknown, and the caches and the action log are still looked after. That
//! deadline is counted from the request's arrival ([`Arrived`]) and ends before the server's own, which would answer
//! a bare 408 that says nothing of what was sent.

mod land;

pub(crate) use land::land;

use super::{ActApi, AdminEmail, SameOrigin, Signed, api, forget, refuse};
use crate::read_api::no_store;
use crate::state::AppState;
use axum::Extension;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use mek_github::Repository;
use mek_github::person::{Line, PersonError};
use mek_github::pulls::PullReads;
use mek_settings::action::{Action, Name, Principal};
use mek_ux::wire;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// The longest request read: a comment of [`wire::MAX_COMMENT`] characters, however JSON escapes them.
const MAX_REQUEST: usize = 512 << 10;
/// The longest path of a file commented on, in bytes.
const MAX_PATH: usize = 4096;
/// The longest a caller is kept waiting, from when the request arrived.
const LIMIT: Duration = Duration::from_secs(8);

/// When a request arrived: put on it outside the server's deadline, so it is no later than that deadline's start.
#[derive(Clone, Copy)]
pub(crate) struct Arrived(Instant);

impl Arrived {
    pub(crate) fn now() -> Arrived {
        Arrived(Instant::now())
    }

    /// When a write's caller is answered: [`LIMIT`] after arrival, and a fifth of the server's deadline before it.
    fn deadline(self, request_timeout: Duration) -> Instant {
        let within = request_timeout.checked_div(5).map_or(request_timeout, |margin| request_timeout.saturating_sub(margin));
        self.0.checked_add(within.min(LIMIT)).unwrap_or(self.0)
    }
}

/// A write that has passed every check mek can make alone.
struct Act {
    api: Arc<ActApi>,
    reads: Arc<PullReads>,
    repository: Repository,
    number: u64,
    signed: Signed,
    deadline: Instant,
}

type PullPath = (String, String, String);

fn bad(message: &str) -> Response {
    refuse(StatusCode::BAD_REQUEST, "bad_request", message)
}

fn missing(message: &str) -> Response {
    refuse(StatusCode::NOT_FOUND, "not_found", message)
}

/// A number from 1, in digits alone.
fn number(text: &str) -> Option<u64> {
    Some(text).filter(|t| t.bytes().all(|b| b.is_ascii_digit()))?.parse().ok().filter(|n| *n > 0)
}

/// Checks the repository, the number and the sign-in, then reads the request.
async fn begin<T: DeserializeOwned>(
    state: &AppState,
    arrived: Arrived,
    email: &str,
    (owner, repo, pull): &PullPath,
    headers: &HeaderMap,
    body: Body,
) -> Result<(Act, T), Response> {
    let api = api(state)?;
    let unserved = || missing("mek doesn't serve this repository");
    let reads = state.0.github.as_ref().map(mek_github::Receiver::pulls).ok_or_else(unserved)?;
    let repository = reads.served(&format!("{owner}/{repo}")).ok_or_else(unserved)?;
    let number = wire::github_number(pull).ok_or_else(|| missing("no such pull request"))?;
    let signed =
        api.signed(headers, email).ok_or_else(|| forget(refuse(StatusCode::UNAUTHORIZED, wire::GITHUB_SIGNED_OUT, "sign in to GitHub")))?;
    let deadline = arrived.deadline(state.0.request_timeout);
    let body = tokio::time::timeout_at(deadline, axum::body::to_bytes(body, MAX_REQUEST))
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "timeout", "the request took too long: nothing was done"))?
        .map_err(|_| refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "the request is too large"))?;
    let asked = serde_json::from_slice(&body).map_err(|_| bad("the request doesn't read"))?;
    Ok((Act { api, reads, repository, number, signed, deadline }, asked))
}

/// Whether GitHub may have done what was sent: it didn't say either way.
fn unanswered(error: &PersonError) -> bool {
    matches!(error, PersonError::Unanswered(_) | PersonError::Answer(_))
}

/// What GitHub's error means to the caller. `sent` says a write had been sent: without an answer to it, nobody knows
/// whether it happened.
fn why(error: PersonError, sent: bool) -> Response {
    match error {
        PersonError::SignedOut => {
            forget(refuse(StatusCode::UNAUTHORIZED, wire::GITHUB_SIGNED_OUT, "GitHub ended this sign-in: sign in again"))
        }
        PersonError::Refused { status, message } => {
            let status = if status == StatusCode::METHOD_NOT_ALLOWED { StatusCode::CONFLICT } else { status };
            let message = if message.is_empty() { "GitHub refused" } else { &message };
            refuse(status, wire::GITHUB_REFUSED, message)
        }
        PersonError::Limited(wait) => {
            let mut response =
                refuse(StatusCode::SERVICE_UNAVAILABLE, wire::GITHUB_RATE_LIMITED, "GitHub asks you to wait: try again later");
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(wait.as_secs().max(1)));
            response
        }
        error => {
            tracing::warn!(%error, sent, "GitHub didn't answer a person's request");
            if sent {
                unknown()
            } else {
                refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "GitHub can't be read now: nothing was done")
            }
        }
    }
}

fn unknown() -> Response {
    refuse(StatusCode::BAD_GATEWAY, wire::OUTCOME_UNKNOWN, "GitHub didn't answer: look at the pull request before trying again")
}

impl Act {
    /// Runs the write to its end, and waits for it no longer than the request's deadline. What mek kept of the repository is
    /// dropped once it ends, however it ends.
    async fn run<F>(self, work: impl FnOnce(Arc<Act>) -> F) -> Response
    where
        F: Future<Output = Result<Response, Response>> + Send + 'static,
    {
        self.run_or(unknown, work).await
    }

    /// The same, with `late` the answer when the deadline comes first.
    async fn run_or<F>(self, late: impl FnOnce() -> Response, work: impl FnOnce(Arc<Act>) -> F) -> Response
    where
        F: Future<Output = Result<Response, Response>> + Send + 'static,
    {
        let deadline = self.deadline;
        let act = Arc::new(self);
        let work = work(act.clone());
        let task = tokio::spawn(async move {
            let answer = work.await.unwrap_or_else(|refused| refused);
            act.reads.forget(&act.repository);
            answer
        });
        match tokio::time::timeout_at(deadline, task).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => unknown(),
            Err(_) => late(),
        }
    }

    /// The pull request as GitHub has it now. A write starts with it: it is one, and not an issue, and this person
    /// can see it.
    async fn pull(&self) -> Result<mek_github::person::PullNow, Response> {
        let pull = self.api.person.pull(&self.repository, self.number, &self.signed.token).await;
        pull.map_err(|error| why(error, false))
    }

    /// Refuses unless the head is still the one the person saw; the pull request as it is now.
    async fn head_is(&self, seen: &str) -> Result<mek_github::person::PullNow, Response> {
        if matches!(seen.len(), 40 | 64) && seen.bytes().all(|b| b.is_ascii_hexdigit()) {
            let pull = self.pull().await?;
            if pull.head == seen {
                Ok(pull)
            } else {
                Err(refuse(StatusCode::CONFLICT, wire::HEAD_MOVED, "the pull request has new commits: look at them first"))
            }
        } else {
            Err(bad("`head` is the commit you looked at"))
        }
    }

    /// The answer to a merge, close or reopen that was sent and failed. One that may have happened all the same is
    /// written in the action log as `<what>.unknown`.
    async fn failed(&self, what: &str, error: PersonError) -> Response {
        if unanswered(&error) {
            self.record(&format!("{what}.unknown"), "look on GitHub: it may not have happened").await;
        }
        why(error, true)
    }

    /// Writes a merge, a close or a reopen in the action log. The thing is done either way, so a log that can't be
    /// written is only warned of.
    async fn record(&self, what: &str, undo: &str) {
        self.record_of(self.number, what, undo).await;
    }

    /// The same, of pull request `number`.
    async fn record_of(&self, number: u64, what: &str, undo: &str) {
        let target = format!("{}#{number}", self.repository);
        tracing::info!(login = %self.signed.login, what, target = %target, "done on GitHub as the person asked");
        let Some(actions) = &self.api.actions else { return };
        let action = Name::new(&self.signed.login).and_then(|user| Action::done(Principal::person(user), what, &target, undo));
        match action {
            Ok(action) => {
                if let Err(error) = actions.append(&action).await {
                    tracing::warn!(%error, what, target = %target, "the action log couldn't be written");
                }
            }
            Err(error) => tracing::warn!(%error, what, target = %target, "not an action the log takes"),
        }
    }
}

/// A comment's text: something, and not too long.
fn text(body: &str) -> Result<(), Response> {
    if body.trim().is_empty() {
        return Err(bad("say something"));
    }
    short(body)
}

fn short(body: &str) -> Result<(), Response> {
    if body.chars().count() > wire::MAX_COMMENT {
        return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "the text is too long"));
    }
    Ok(())
}

fn written(id: u64) -> Response {
    no_store(Json(wire::Written { id }))
}

pub(crate) async fn comment(
    AdminEmail(email): AdminEmail,
    _: SameOrigin,
    Extension(arrived): Extension<Arrived>,
    State(state): State<AppState>,
    Path(path): Path<PullPath>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (act, asked) = match begin::<wire::NewComment>(&state, arrived, &email, &path, &headers, body).await {
        Ok(begun) => begun,
        Err(response) => return response,
    };
    if let Err(response) = text(&asked.body) {
        return response;
    }
    act.run(async move |act| {
        act.pull().await?;
        let id = act.api.person.comment(&act.repository, act.number, &asked.body, &act.signed.token).await;
        id.map(written).map_err(|error| why(error, true))
    })
    .await
}

pub(crate) async fn review(
    AdminEmail(email): AdminEmail,
    _: SameOrigin,
    Extension(arrived): Extension<Arrived>,
    State(state): State<AppState>,
    Path(path): Path<PullPath>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (act, asked) = match begin::<wire::NewReview>(&state, arrived, &email, &path, &headers, body).await {
        Ok(begun) => begun,
        Err(response) => return response,
    };
    let event = match asked.event {
        wire::ReviewEvent::Approve => "APPROVE",
        wire::ReviewEvent::RequestChanges => "REQUEST_CHANGES",
        wire::ReviewEvent::Comment => "COMMENT",
    };
    // GitHub wants words with anything but an approval.
    let words = if asked.event == wire::ReviewEvent::Approve { short(&asked.body) } else { text(&asked.body) };
    if let Err(response) = words {
        return response;
    }
    act.run(async move |act| {
        act.head_is(&asked.head).await?;
        let id = act.api.person.review(&act.repository, act.number, &asked.head, event, &asked.body, &act.signed.token).await;
        id.map(written).map_err(|error| why(error, true))
    })
    .await
}

pub(crate) async fn reply(
    AdminEmail(email): AdminEmail,
    _: SameOrigin,
    Extension(arrived): Extension<Arrived>,
    State(state): State<AppState>,
    Path((owner, repo, pull, thread)): Path<(String, String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let path = (owner, repo, pull);
    let (act, asked) = match begin::<wire::NewReply>(&state, arrived, &email, &path, &headers, body).await {
        Ok(begun) => begun,
        Err(response) => return response,
    };
    let Some(thread) = number(&thread) else { return missing("no such thread") };
    if let Err(response) = text(&asked.body) {
        return response;
    }
    act.run(async move |act| {
        act.pull().await?;
        let id = act.api.person.reply(&act.repository, act.number, thread, &asked.body, &act.signed.token).await;
        id.map(written).map_err(|error| why(error, true))
    })
    .await
}

pub(crate) async fn line_comment(
    AdminEmail(email): AdminEmail,
    _: SameOrigin,
    Extension(arrived): Extension<Arrived>,
    State(state): State<AppState>,
    Path(path): Path<PullPath>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (act, asked) = match begin::<wire::NewLineComment>(&state, arrived, &email, &path, &headers, body).await {
        Ok(begun) => begun,
        Err(response) => return response,
    };
    if let Err(response) = text(&asked.body) {
        return response;
    }
    let lines = asked.line > 0 && asked.start_line.is_none_or(|start| start > 0 && start < asked.line);
    if !lines || asked.path.is_empty() || asked.path.len() > MAX_PATH {
        return bad("`path` and `line` name a line of the diff");
    }
    act.run(async move |act| {
        act.head_is(&asked.head).await?;
        let side = match asked.side {
            wire::Side::Left => "LEFT",
            wire::Side::Right => "RIGHT",
        };
        let at = Line { path: &asked.path, line: asked.line, start_line: asked.start_line, side };
        let id = act.api.person.line_comment(&act.repository, act.number, &asked.head, &at, &asked.body, &act.signed.token).await;
        id.map(written).map_err(|error| why(error, true))
    })
    .await
}

pub(crate) async fn merge(
    AdminEmail(email): AdminEmail,
    _: SameOrigin,
    Extension(arrived): Extension<Arrived>,
    State(state): State<AppState>,
    Path(path): Path<PullPath>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (act, asked) = match begin::<wire::MergePull>(&state, arrived, &email, &path, &headers, body).await {
        Ok(begun) => begun,
        Err(response) => return response,
    };
    act.run(async move |act| {
        let allowed = act.api.person.merge_methods(&act.repository, &act.signed.token).await.map_err(|error| why(error, false))?;
        let (method, allowed) = match asked.method {
            wire::MergeMethod::Merge => ("merge", allowed.merge),
            wire::MergeMethod::Squash => ("squash", allowed.squash),
            wire::MergeMethod::Rebase => ("rebase", allowed.rebase),
        };
        if allowed != Some(true) {
            let message = "the repository doesn't let you merge that way";
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, wire::MERGE_METHOD_REFUSED, message));
        }
        // Read last: GitHub's merge checks the head itself, but not the branch merged into.
        if act.head_is(&asked.head).await?.base != asked.base {
            let message = "the pull request is now into another branch: look at it again";
            return Err(refuse(StatusCode::CONFLICT, wire::BASE_MOVED, message));
        }
        let commit = match act.api.person.merge(&act.repository, act.number, &asked.head, method, None, &act.signed.token).await {
            Ok(commit) => commit,
            Err(error) => return Err(act.failed("pull.merge", error).await),
        };
        act.record("pull.merge", &format!("revert {commit} on GitHub")).await;
        Ok(no_store(Json(wire::Merged { commit })))
    })
    .await
}

pub(crate) async fn set_state(
    AdminEmail(email): AdminEmail,
    _: SameOrigin,
    Extension(arrived): Extension<Arrived>,
    State(state): State<AppState>,
    Path(path): Path<PullPath>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (act, asked) = match begin::<wire::SetPullState>(&state, arrived, &email, &path, &headers, body).await {
        Ok(begun) => begun,
        Err(response) => return response,
    };
    act.run(async move |act| {
        act.pull().await?;
        let (what, undo) = if asked.open { ("pull.reopen", "close it on GitHub") } else { ("pull.close", "reopen it on GitHub") };
        if let Err(error) = act.api.person.set_open(&act.repository, act.number, asked.open, &act.signed.token).await {
            return Err(act.failed(what, error).await);
        }
        act.record(what, undo).await;
        Ok(no_store(Json(wire::PullState { open: asked.open })))
    })
    .await
}

#[cfg(test)]
mod tests;
