//! `GET /api/repos/{owner}/{repo}/issues` and `.../issues/{number}`: the same issues as the app's, for `mek issue list` and
//! `mek issue view`, and for agents. Only with `MEK_API_TOKENS` and the GitHub App.
//!
//! The token comes first (401), then the tenant and the repositories mek serves (one 404 for both), then the grant
//! (403): a person with any role in the tenant reads, by a token or the session `mek auth login` got, and an agent whose
//! grant names `issues:read`, or that says it asks with its person's token. An agent, either way, is told only the
//! number, state and author of an issue from outside that no maintainer accepted (docs/issues.md, "Whose words an agent
//! reads"). Nothing is changed here: accepting is a signed-in admin's, in the module `write`.
#![deny(clippy::arithmetic_side_effects)]

use super::{list, one};
use crate::error::ApiError;
use crate::grants::asker;
use crate::pulls_api::refuse;
use crate::read_api::no_store;
use crate::settings::{ACTING_AS, Action, Grant, allows};
use crate::state::AppState;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use mek_github::pulls::Reader;
use mek_settings::store::Scope;

/// Who asks for the issues of `owner/repo`, once they may read them.
async fn reader(state: &AppState, headers: &HeaderMap, owner: &str, repo: &str) -> Result<Reader, Response> {
    let Some(api) = &state.0.settings else { return Err(no_store(ApiError::not_found())) };
    let missing = || refuse(StatusCode::NOT_FOUND, "not_found", "no such repository, or your token can't read it");
    let asker = asker(state, api.tokens(), headers).await.map_err(no_store)?;
    let scope = Scope::repository(owner, repo).map_err(|_| missing())?;
    let tenant = scope.owner();
    let acting = headers.contains_key(ACTING_AS);
    let (grant, _) = asker.standing(state, &tenant, acting).await.map_err(no_store)?.ok_or_else(missing)?;
    if !allows(&tenant, grant, Action::ReadIssues, &scope) {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            "forbidden",
            "this token may not read issues: an agent's grant has to name `issues:read`",
        ));
    }
    Ok(match grant {
        Grant::Role(_) => Reader::Person,
        Grant::Agent(_) => Reader::Agent,
    })
}

/// `GET /api/repos/{owner}/{repo}/issues`.
pub(crate) async fn issues(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    match reader(&state, &headers, &owner, &repo).await {
        Ok(reader) => list(&state, (&owner, &repo), query.as_deref(), reader).await,
        Err(refusal) => refusal,
    }
}

/// `GET /api/repos/{owner}/{repo}/issues/{number}`.
pub(crate) async fn issue(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, issue)): Path<(String, String, String)>,
) -> Response {
    match reader(&state, &headers, &owner, &repo).await {
        Ok(reader) => one(&state, (&owner, &repo, &issue), reader).await,
        Err(refusal) => refusal,
    }
}

#[cfg(test)]
mod tests;
