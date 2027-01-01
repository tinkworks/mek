//! `GET /api/repos/{owner}/{repo}`: what mek knows of a repository it serves, for `mek repo view` (#542). Today that is
//! whether mek's git mirror of it is there and current, the same as the app shows an admin (`code_api`).
//!
//! The route is there only with mirrors and `MEK_API_TOKENS`, beside `git_http`, and lets in whom a clone does: the
//! token comes first (401), then the tenant and the repositories mek is configured for (one 404 for both), then the
//! grant: a person with any role reads, an agent never, nor one that asks with its person's token (403). Why a fetch
//! failed can name paths on mek's disk, so it stays with the admin's routes and the log. Nothing here reads a database
//! or runs on a timer.
#![deny(clippy::arithmetic_side_effects)]

use crate::error::ApiError;
use crate::read_api::no_store;
use crate::settings::{ACTING_AS, Action, allows, presented};
use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use mek_settings::store::Scope;
use mek_ux::wire;

/// What the answer says of a fetch that failed.
const FAILED: &str = "the fetch failed; mek's log says why";

fn refuse(status: StatusCode, code: &'static str, message: &'static str) -> Response {
    no_store(ApiError::new(status, code, message))
}

fn missing() -> Response {
    refuse(StatusCode::NOT_FOUND, "not_found", "no such repository, or your token can't read it")
}

/// `GET /api/repos/{owner}/{repo}`.
pub(crate) async fn view(State(state): State<AppState>, headers: HeaderMap, Path((owner, repo)): Path<(String, String)>) -> Response {
    let (Some(git), Some(code)) = (&state.0.git, &state.0.code) else { return no_store(ApiError::not_found()) };
    let Some((tenant, grant)) = presented(&headers, false).and_then(|token| git.tokens().grant(token)) else {
        return refuse(StatusCode::UNAUTHORIZED, "unauthorized", "the bearer token is missing or wrong");
    };
    let Ok(scope) = Scope::repository(&owner, &repo) else { return missing() };
    if scope.owner() != *tenant {
        return missing();
    }
    if headers.contains_key(ACTING_AS) || !allows(tenant, grant, Action::ReadRepository, &scope) {
        return refuse(StatusCode::FORBIDDEN, "forbidden", "only a person with a role in the tenant reads a repository");
    }
    let Some(name) = code.served(&format!("{owner}/{repo}")) else { return missing() };
    let Some(mut mirror) = code.mirror(name).await else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "mek is reading too many mirrors: try again");
    };
    if let Some(error) = mirror.fetched.as_mut().and_then(|fetched| fetched.error.as_mut()) {
        FAILED.clone_into(error);
    }
    no_store(Json(wire::RepositoryView { name: mirror.repository.clone(), mirror }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_api::CodeApi;
    use crate::git_http::GitHttp;
    use crate::settings::ApiTokens;
    use crate::{Config, router};
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use mek_core::clock::{Fake, System};
    use mek_git::{Name, Store};
    use mek_testkit::Scratch;
    use std::sync::Arc;
    use std::time::Duration;
    use tower::ServiceExt as _;

    const READER: &str = "repo-reader-token-aaaaaaaaaaaaaaaaaaaaaaaa";
    const AGENT: &str = "repo-agent-token-bbbbbbbbbbbbbbbbbbbbbbbbb";
    const OTHER: &str = "repo-other-tenant-token-cccccccccccccccccc";

    fn app(store: &Store, with_mirrors: bool) -> Router {
        let tokens = ApiTokens::parse(&format!(
            "user:ada acme read {READER}\nagent:bot@ada acme settings:write+checks:read+agents:write {AGENT}\nuser:eve other admin {OTHER}"
        ));
        let (tokens, served) = (Arc::new(tokens.expect("tokens")), ["acme/widgets".to_owned()]);
        let git = Arc::new(GitHttp::new(store.clone(), &served, tokens, Arc::new(System)));
        let code = Arc::new(CodeApi::new(store.clone(), &served, Arc::new(System)));
        let (git, code) = (with_mirrors.then_some(git), with_mirrors.then_some(code));
        router(AppState::new(Config { code, git, ..Config::default() }))
    }

    async fn get(app: &Router, path: &str, token: Option<&str>, acting: bool) -> (u16, String) {
        let mut request = Request::builder().uri(path);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if acting {
            request = request.header(ACTING_AS, "agent");
        }
        let answer = app.clone().oneshot(request.body(Body::empty()).expect("a request")).await.expect("an answer");
        let status = answer.status().as_u16();
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await.expect("a body");
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// Nobody but a person of the tenant learns anything, whether there is such a repository included.
    #[tokio::test]
    async fn only_a_person_of_the_tenant_reads_a_repository() {
        let scratch = Scratch::new("repo-api-gate");
        let store = Store::new(scratch.join("mirrors"));
        let served = app(&store, true);
        let (here, unknown) = ("/api/repos/acme/widgets", "/api/repos/acme/gadgets");
        for path in [here, unknown] {
            let mut said = Vec::new();
            for (token, acting, status) in [
                (None, false, 401),
                (Some("not-a-token"), false, 401),
                (Some(OTHER), false, 404),
                (Some(AGENT), false, 403),
                (Some(READER), true, 403),
            ] {
                let (got, body) = get(&served, path, token, acting).await;
                assert_eq!(got, status, "{path} {token:?}: {body}");
                said.push(body);
            }
            assert!(said.iter().all(|body| !body.contains("mirror")), "{said:?}");
        }
        assert_eq!(get(&served, unknown, Some(READER), false).await.0, 404);
        let (status, body) = get(&served, "/api/repos/Acme/Widgets", Some(READER), false).await;
        assert_eq!(status, 200, "{body}");
        let view: wire::RepositoryView = serde_json::from_str(&body).expect("a view");
        assert_eq!((view.name.as_str(), view.mirror.state.as_str()), ("acme/widgets", "missing"));
        assert_eq!(get(&app(&store, false), here, Some(READER), false).await.0, 404, "no such route without mirrors");
    }

    #[tokio::test]
    async fn why_a_fetch_failed_stays_with_mek() {
        let scratch = Scratch::new("repo-api-error");
        let store = Store::new(scratch.join("mirrors"));
        let name = Name::parse("acme/widgets").expect("a name");
        store.watch().try_failed(&Fake::at_unix(1_000), &name, Duration::from_millis(7), "cannot open /data/git/acme");
        let (status, body) = get(&app(&store, true), "/api/repos/acme/widgets", Some(READER), false).await;
        assert_eq!(status, 200, "{body}");
        assert!(!body.contains("/data"), "{body}");
        let view: wire::RepositoryView = serde_json::from_str(&body).expect("a view");
        let fetched = wire::MirrorFetch { at_ms: 1_000_000, total_ms: 7, error: Some(FAILED.to_owned()) };
        assert_eq!(view.mirror.fetched, Some(fetched));
    }
}
