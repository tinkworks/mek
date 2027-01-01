//! A repository, its pull requests, commits, branches, trees and files in GitHub's shapes (docs/github-api.md), so
//! that `gh api` and waaagh's scripts read them from mek as from GitHub. Read from GitHub as they are asked
//! (`mek_github::pulls::Ask`), which sends on only the fields it names.
//!
//! The routes are there only with `MEK_API_TOKENS`, a run store and the GitHub App, beside `checks`. The token comes
//! first, then the tenant, then the grant: a person's with any role in the tenant reads, an agent's never does, as no
//! grant names this yet. Only the repositories mek is configured for are read, and another is the same 404 as one
//! that doesn't exist. Nothing is written, kept in a database or run on a timer; a few requests read at a time, each
//! with a deadline, and below the hourly budget kept for runs none does.
//!
//! What mek doesn't serve of these (another method, a list it doesn't read, a media type such as
//! `application/vnd.github.diff`) is a 501, never an answer of another shape.
#![deny(clippy::arithmetic_side_effects)]

use crate::api::fallback;
use crate::checks::{authorized, decoded, refuse};
use crate::read_api::no_store;
use crate::settings::Action;
use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mek_github::pulls::{Answered, Ask, Refused};
use serde_json::Value;
use std::time::Duration;

/// How many requests read GitHub at once.
pub(crate) const AT_ONCE: usize = 4;
/// How long a request waits for its turn.
const TURN: Duration = Duration::from_secs(2);
/// How long a request's read may take. Under the server's request timeout with [`TURN`].
const LIMIT: Duration = Duration::from_secs(7);

/// What a request's `Accept` asks for.
#[derive(Debug, PartialEq, Eq)]
enum Media {
    Json,
    Raw,
    /// A form GitHub has and mek doesn't serve.
    Other,
}

/// GitHub's media types are `application/vnd.github[.v3][.FORM][+json]`; a preview's name changes nothing.
fn media(headers: &HeaderMap) -> Media {
    let accepts = headers.get_all(header::ACCEPT).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(','));
    for accept in accepts {
        let accept = accept.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        let Some(form) = accept.strip_prefix("application/vnd.github.") else { continue };
        let form = form.strip_prefix("v3.").unwrap_or(form);
        match form.strip_suffix("+json").unwrap_or(form) {
            "raw" => return Media::Raw,
            "diff" | "patch" | "html" | "text" | "full" | "object" | "sha" => return Media::Other,
            _ => {}
        }
    }
    Media::Json
}

fn not_found() -> Response {
    refuse(StatusCode::NOT_FOUND, "Not Found")
}

fn why(refused: &Refused) -> Response {
    if let Some(status) = refused.of_the_request() {
        let message = match status {
            StatusCode::NOT_FOUND => "Not Found",
            StatusCode::CONFLICT => "GitHub answered a conflict: the repository may be empty",
            _ => "Validation Failed",
        };
        return refuse(status, message);
    }
    match refused {
        Refused::Repository => not_found(),
        Refused::TooLarge => refuse(StatusCode::UNPROCESSABLE_ENTITY, "Too large for mek to read"),
        Refused::Held(wait) => {
            let message = "GitHub's hourly budget is kept for checks; ask again later";
            let mut response = refuse(StatusCode::SERVICE_UNAVAILABLE, message);
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(wait.as_secs().max(1)));
            response
        }
        error => {
            tracing::warn!(%error, "could not read GitHub for the GitHub-shaped API");
            refuse(StatusCode::SERVICE_UNAVAILABLE, "GitHub can't be read now; try again")
        }
    }
}

fn pairs(uri: &Uri) -> impl Iterator<Item = (&str, &str)> {
    uri.query().unwrap_or_default().split('&').filter(|p| !p.is_empty()).map(|p| p.split_once('=').unwrap_or((p, "")))
}

/// `response` with GitHub's `Link` to the page after the one asked for, which `gh api --paginate` follows. The
/// address is the one the request came to; only one on this machine is `http`, so that no token is sent in the clear.
pub(crate) fn linked(mut response: Response, uri: &Uri, headers: &HeaderMap, more: bool) -> Response {
    let authority = uri.authority().map(ToString::to_string);
    let host = authority.or_else(|| headers.get(header::HOST)?.to_str().ok().map(str::to_owned));
    let fits = |h: &String| !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    let Some(host) = host.filter(fits).filter(|_| more) else { return response };
    let name = host.rsplit_once(':').map_or(host.as_str(), |(name, port)| if port.ends_with(']') { &host } else { name });
    let scheme = if matches!(name, "localhost" | "127.0.0.1" | "[::1]") { "http" } else { "https" };
    let (mut page, mut query) = (1_u32, String::new());
    for (name, value) in pairs(uri) {
        if decoded(name) == "page" {
            page = decoded(value).parse().ok().filter(|n| *n > 0).unwrap_or(page);
        } else {
            query.push_str(&format!("{name}={value}&").replace('<', "%3C").replace('>', "%3E"));
        }
    }
    let next = page.saturating_add(1);
    let link = format!("<{scheme}://{host}{}?{query}page={next}>; rel=\"next\"", uri.path());
    if let Ok(link) = HeaderValue::try_from(link) {
        response.headers_mut().insert(header::LINK, link);
    }
    response
}

/// A file's bytes, for who asked for them raw.
fn raw(body: &Value) -> Response {
    let text = |name: &str| body.get(name).and_then(Value::as_str);
    let bytes = text("content").filter(|_| text("encoding") == Some("base64")).and_then(|content| {
        let content: String = content.split_ascii_whitespace().collect();
        STANDARD.decode(content).ok()
    });
    match bytes {
        Some(bytes) => no_store(([(header::CONTENT_TYPE, "application/vnd.github.raw; charset=utf-8")], bytes)),
        // GitHub sends the contents of a file over 1 MB only raw, and of a submodule never.
        None => refuse(StatusCode::NOT_IMPLEMENTED, "This file's contents are not served: it is over 1 MB, or no file"),
    }
}

/// What a request asks: an endpoint, one that mek doesn't serve, or nothing GitHub could have.
enum Asks {
    For(Ask),
    Unserved,
    Nothing,
}

impl From<Option<Ask>> for Asks {
    fn from(ask: Option<Ask>) -> Asks {
        ask.map_or(Asks::Nothing, Asks::For)
    }
}

/// Answers `asks` of `owner/repo`, once the request's token may read it.
async fn answer(state: &AppState, headers: &HeaderMap, uri: Uri, (owner, repo): (&str, &str), asks: Asks, files: bool) -> Response {
    let repository = match authorized(state, headers, owner, repo, Action::ReadRepository) {
        Ok(repository) => repository,
        Err(refusal) => return refusal,
    };
    let ask = match asks {
        Asks::For(ask) => ask,
        Asks::Unserved => return fallback(uri).await,
        Asks::Nothing => return not_found(),
    };
    let media = media(headers);
    if media == Media::Other || (media == Media::Raw && !files) {
        return refuse(StatusCode::NOT_IMPLEMENTED, "This media type is not served: ask for application/vnd.github+json");
    }
    let query: Vec<(String, String)> = pairs(&uri).map(|(name, value)| (decoded(name), decoded(value))).collect();
    let ask = match ask.with(&query) {
        Ok(ask) => ask,
        Err(why) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, why),
    };
    let Some(reads) = state.0.github.as_ref().map(mek_github::Receiver::pulls) else { return not_found() };
    let Ok(Ok(_turn)) = tokio::time::timeout(TURN, state.0.github_turns.acquire()).await else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "Too many reads at once; try again");
    };
    match tokio::time::timeout(LIMIT, reads.as_github(&repository, &ask)).await {
        Ok(Ok(Answered { body, .. })) if media == Media::Raw && body.is_object() => raw(&body),
        Ok(Ok(Answered { body, more })) => linked(no_store(Json(body)), &uri, headers, more),
        Ok(Err(refused)) => why(&refused),
        Err(_) => refuse(StatusCode::SERVICE_UNAVAILABLE, "GitHub took too long; try again"),
    }
}

type Two = Path<(String, String)>;
type Three = Path<(String, String, String)>;

/// `GET /repos/{owner}/{repo}`.
pub(crate) async fn repository(State(s): State<AppState>, headers: HeaderMap, uri: Uri, Path((owner, repo)): Two) -> Response {
    answer(&s, &headers, uri, (&owner, &repo), Asks::For(Ask::repository()), false).await
}

/// `GET /repos/{owner}/{repo}/pulls`.
pub(crate) async fn pulls(State(s): State<AppState>, headers: HeaderMap, uri: Uri, Path((owner, repo)): Two) -> Response {
    answer(&s, &headers, uri, (&owner, &repo), Asks::For(Ask::pulls()), false).await
}

/// A pull request's number, in digits alone.
fn number(text: &str) -> Option<u64> {
    Some(text).filter(|t| t.bytes().all(|b| b.is_ascii_digit()))?.parse().ok().filter(|n| *n > 0)
}

/// `GET /repos/{owner}/{repo}/pulls/{number}`.
pub(crate) async fn pull(State(s): State<AppState>, headers: HeaderMap, uri: Uri, Path((owner, repo, pull)): Three) -> Response {
    // `/pulls/comments` lists the whole repository's.
    let asks = if pull == "comments" { Asks::Unserved } else { number(&pull).map(Ask::pull).into() };
    answer(&s, &headers, uri, (&owner, &repo), asks, false).await
}

/// `GET /repos/{owner}/{repo}/pulls/{number}/{list}`: `files`, `commits`, `reviews` or `comments`.
pub(crate) async fn pull_list(
    State(s): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path((owner, repo, pull, list)): Path<(String, String, String, String)>,
) -> Response {
    let asks = match number(&pull) {
        Some(number) => Ask::of_pull(number, &list).map_or(Asks::Unserved, Asks::For),
        None if pull == "comments" => Asks::Unserved,
        None => Asks::Nothing,
    };
    answer(&s, &headers, uri, (&owner, &repo), asks, false).await
}

/// `GET /repos/{owner}/{repo}/commits/{ref}`.
pub(crate) async fn commit(State(s): State<AppState>, headers: HeaderMap, uri: Uri, Path((owner, repo, at)): Three) -> Response {
    answer(&s, &headers, uri, (&owner, &repo), Ask::commit(&at).into(), false).await
}

/// `GET /repos/{owner}/{repo}/commits/{ref}/pulls`.
pub(crate) async fn commit_pulls(State(s): State<AppState>, headers: HeaderMap, uri: Uri, Path((owner, repo, at)): Three) -> Response {
    answer(&s, &headers, uri, (&owner, &repo), Ask::pulls_of(&at).into(), false).await
}

/// `GET /repos/{owner}/{repo}/branches/{branch}`, whose name may hold a `/`. Its protection isn't served.
pub(crate) async fn branch(State(s): State<AppState>, headers: HeaderMap, uri: Uri, Path((owner, repo, name)): Three) -> Response {
    let protection = name.ends_with("/protection") || name.contains("/protection/");
    let asks = if protection { Asks::Unserved } else { Ask::branch(&name).into() };
    answer(&s, &headers, uri, (&owner, &repo), asks, false).await
}

/// `GET /repos/{owner}/{repo}/compare/{base}...{head}`.
pub(crate) async fn compare(State(s): State<AppState>, headers: HeaderMap, uri: Uri, Path((owner, repo, range)): Three) -> Response {
    answer(&s, &headers, uri, (&owner, &repo), Ask::compare(&range).into(), false).await
}

/// `GET /repos/{owner}/{repo}/git/trees/{ref}`.
pub(crate) async fn tree(State(s): State<AppState>, headers: HeaderMap, uri: Uri, Path((owner, repo, at)): Three) -> Response {
    answer(&s, &headers, uri, (&owner, &repo), Ask::tree(&at).into(), false).await
}

/// `GET /repos/{owner}/{repo}/contents`: the top directory.
pub(crate) async fn top(State(s): State<AppState>, headers: HeaderMap, uri: Uri, Path((owner, repo)): Two) -> Response {
    answer(&s, &headers, uri, (&owner, &repo), Ask::contents("").into(), true).await
}

/// `GET /repos/{owner}/{repo}/contents/{path}`: a file or a directory.
pub(crate) async fn contents(State(s): State<AppState>, headers: HeaderMap, uri: Uri, Path((owner, repo, path)): Three) -> Response {
    answer(&s, &headers, uri, (&owner, &repo), Ask::contents(&path).into(), true).await
}

#[cfg(test)]
mod tests;
