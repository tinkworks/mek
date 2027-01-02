//! Writes to mek's own fields of an issue (blockers, route, decisions): `POST
//! /api/app/repositories/{owner}/{repo}/issues/{number}/own` replaces them and `.../own/{entry}/undo` puts back what
//! a write replaced. They change mek's store alone, nothing on GitHub, and each is in the action log under the
//! person's GitHub login.
//!
//! Only a person: an admin signed in through Cloudflare Access and to GitHub, from mek's own page, as every other
//! write of the app (`act::write`). No agent's grant names this, so a request that says an agent asks is refused.
//!
//! The text is cleaned as it is written, and refused if erk finds a secret in it.
//!
//! `POST .../issues/{number}/accept` accepts the text of an issue from outside, so that agents may read it, and
//! `.../accept/{entry}/undo` takes that back, for the same person in the same way. It is asked with the digest that the
//! issue was read with (`wire::IssueDetail::digest`): another text, or one that was shown cut, isn't accepted.
#![deny(clippy::arithmetic_side_effects)]

use crate::act::{AdminEmail, SameOrigin, api, refuse};
use crate::daemon::{Erk, Scan};
use crate::read_api::no_store;
use crate::settings::ACTING_AS;
use crate::state::AppState;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use mek_core::text::{clean, line};
use mek_github::pulls::{Reader, issue_detail};
use mek_issues::{Decision, Own, Scope, Store, StoreError, Written};
use mek_settings::action::{Name, Principal};
use mek_ux::wire;
use std::sync::Arc;

/// The longest request read.
const MAX_REQUEST: usize = 1 << 20;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    /// The revision of the fields that were read.
    revision: u64,
    /// All of them: what is left out is cleared.
    own: AskedOwn,
}

/// [`Own`] as a request sends it: a name it doesn't have is refused, never taken for a field left out, which would
/// clear it. Stored rows are read as `Own`, which takes a newer mek's fields.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AskedOwn {
    #[serde(default)]
    blocked_by: Vec<String>,
    #[serde(default)]
    route: Option<String>,
    #[serde(default)]
    decisions: Vec<AskedDecision>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AskedDecision {
    question: String,
    #[serde(default)]
    answer: Option<String>,
}

impl From<AskedOwn> for Own {
    fn from(asked: AskedOwn) -> Own {
        let decision = |d: AskedDecision| Decision { question: d.question, answer: d.answer };
        Own { blocked_by: asked.blocked_by, route: asked.route, decisions: asked.decisions.into_iter().map(decision).collect() }
    }
}

/// A request that may write: whose it is, and which issue of which configured repository.
struct Write {
    store: Arc<dyn Store>,
    scope: Scope,
    number: u64,
    who: Principal,
}

fn missing(message: &str) -> Response {
    refuse(StatusCode::NOT_FOUND, "not_found", message)
}

fn begin(state: &AppState, email: &str, headers: &HeaderMap, (owner, repo, issue): (&str, &str, &str)) -> Result<Write, Response> {
    if headers.contains_key(ACTING_AS) {
        return Err(refuse(StatusCode::FORBIDDEN, "forbidden", "no agent's grant names a write to an issue"));
    }
    let api = api(state)?;
    let unserved = || missing("mek doesn't serve this repository");
    let reads = state.0.github.as_ref().map(mek_github::Receiver::pulls).ok_or_else(unserved)?;
    reads.served(&format!("{owner}/{repo}")).ok_or_else(unserved)?;
    let scope = Scope::repository(owner, repo).map_err(|_| unserved())?;
    let store = state.0.issues.as_ref().map(|issues| issues.store.clone()).ok_or_else(|| missing("no such issue"))?;
    let number = wire::github_number(issue).ok_or_else(|| missing("no such issue"))?;
    let signed =
        api.signed(headers, email).ok_or_else(|| refuse(StatusCode::UNAUTHORIZED, wire::GITHUB_SIGNED_OUT, "sign in to GitHub"))?;
    let login = Name::new(&signed.login).map_err(|_| refuse(StatusCode::FORBIDDEN, "forbidden", "not a login the action log takes"))?;
    Ok(Write { store, scope, number, who: Principal::person(login) })
}

/// `own` with its text cleaned, refused if it holds a secret. Both as it was sent and as it is kept are scanned:
/// cleaning may join the lines of a key.
async fn checked(own: Own) -> Result<Own, Response> {
    let trimmed = |text: &str| clean(text).trim().to_owned();
    let kept = Own {
        blocked_by: own.blocked_by.clone(),
        route: own.route.as_deref().map(|route| line(route, usize::MAX)),
        decisions: own
            .decisions
            .iter()
            .map(|d| Decision { question: trimmed(&d.question), answer: d.answer.as_deref().map(trimmed) })
            .collect(),
    };
    let text = |own: &Own| {
        let decided = own.decisions.iter().flat_map(|d| [Some(&d.question), d.answer.as_ref()]);
        own.route.iter().chain(decided.flatten()).map(String::as_str).collect::<Vec<_>>().join("\n")
    };
    let both = format!("{}\n{}", text(&own), text(&kept));
    let scanned = tokio::task::spawn_blocking(move || Erk.scan(both.as_bytes()).map(|report| report.is_empty())).await;
    match scanned {
        Ok(Ok(true)) => Ok(kept),
        Ok(Ok(false)) => Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "secret",
            "the text holds what looks like a secret, so nothing was kept. Remove it and send it again",
        )),
        Ok(Err(_)) | Err(_) => {
            Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "scan_failed", "the text couldn't be scanned, so nothing was kept"))
        }
    }
}

fn answer(written: Result<Written, StoreError>) -> Result<Response, Response> {
    match written {
        Ok(written) => Ok(no_store(Json(wire::IssueWritten { revision: written.revision, entry: written.entry }))),
        Err(error) => Err(unwritten(&error)),
    }
}

fn accepted(entry: Result<u64, StoreError>) -> Result<Response, Response> {
    entry.map(|entry| no_store(Json(wire::IssueAccepted { entry }))).map_err(|error| unwritten(&error))
}

fn unwritten(error: &StoreError) -> Response {
    match error {
        StoreError::Missing | StoreError::NoChange => missing(&error.to_string()),
        StoreError::Moved | StoreError::TextChanged => refuse(StatusCode::CONFLICT, "moved", &error.to_string()),
        StoreError::Refused(_) => refuse(StatusCode::BAD_REQUEST, "bad_request", &error.to_string()),
        StoreError::Store(_) => {
            tracing::warn!(%error, "could not write an issue");
            refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "the issue can't be written now")
        }
    }
}

/// The request's JSON, read only once it is known that it may write.
async fn sent<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, Response> {
    let body = axum::body::to_bytes(body, MAX_REQUEST)
        .await
        .map_err(|_| refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "the request is too large"))?;
    serde_json::from_slice(&body).map_err(|_| refuse(StatusCode::BAD_REQUEST, "bad_request", "the request doesn't read"))
}

pub(crate) async fn set(
    AdminEmail(email): AdminEmail,
    _: SameOrigin,
    State(state): State<AppState>,
    Path((owner, repo, issue)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let write = async {
        let write = begin(&state, &email, &headers, (&owner, &repo, &issue))?;
        let asked: Asked = sent(body).await?;
        let own = checked(asked.own.into()).await?;
        answer(write.store.set_own(&write.scope, write.number, asked.revision, &own, &write.who).await)
    };
    write.await.unwrap_or_else(|refused| refused)
}

pub(crate) async fn undo(
    AdminEmail(email): AdminEmail,
    _: SameOrigin,
    State(state): State<AppState>,
    Path((owner, repo, issue, entry)): Path<(String, String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let write = async {
        let write = begin(&state, &email, &headers, (&owner, &repo, &issue))?;
        let entry = crate::pulls_api::number(&entry).ok_or_else(|| missing("no such change of this issue's fields"))?;
        answer(write.store.undo_own(&write.scope, write.number, entry, &write.who).await)
    };
    write.await.unwrap_or_else(|refused| refused)
}

/// What accepting is asked with.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Accepting {
    /// [`wire::IssueDetail::digest`], of the text that was shown.
    digest: String,
}

pub(crate) async fn accept(
    AdminEmail(email): AdminEmail,
    _: SameOrigin,
    State(state): State<AppState>,
    Path((owner, repo, issue)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let write = async {
        let write = begin(&state, &email, &headers, (&owner, &repo, &issue))?;
        let Accepting { digest } = sent(body).await?;
        // A digest isn't secret: who was shown a text cut could work it out from GitHub's.
        let kept = write.store.one(&write.scope, write.number).await.map_err(|error| unwritten(&error))?;
        let kept = kept.ok_or_else(|| missing("no such issue"))?;
        if issue_detail(&kept, wire::IssueSync::default(), Reader::Person).digest.is_none() {
            return Err(refuse(StatusCode::BAD_REQUEST, "bad_request", "the text is too long to be shown whole, so it can't be accepted"));
        }
        accepted(write.store.accept(&write.scope, write.number, &digest, &write.who).await)
    };
    write.await.unwrap_or_else(|refused| refused)
}

pub(crate) async fn undo_accept(
    AdminEmail(email): AdminEmail,
    _: SameOrigin,
    State(state): State<AppState>,
    Path((owner, repo, issue, entry)): Path<(String, String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let write = async {
        let write = begin(&state, &email, &headers, (&owner, &repo, &issue))?;
        let entry = crate::pulls_api::number(&entry).ok_or_else(|| missing("no such change of this issue"))?;
        accepted(write.store.undo_accept(&write.scope, write.number, entry, &write.who).await)
    };
    write.await.unwrap_or_else(|refused| refused)
}

#[cfg(test)]
mod tests;
