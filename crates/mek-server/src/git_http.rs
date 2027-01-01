//! `git clone` and `git fetch` from mek's git mirrors (#185), over git's smart HTTP in protocol v2:
//!
//! - `GET /{owner}/{repo}.git/info/refs?service=git-upload-pack`: what the server can do.
//! - `POST /{owner}/{repo}.git/git-upload-pack`: one command, `ls-refs` or `fetch`. Shallow and partial clones work.
//!
//! Reading only: there is no `git-receive-pack`, so a push is refused.
//!
//! The routes are there only with mirrors and `MEK_API_TOKENS`. The token comes first, as the password of HTTP basic
//! auth (any user name) or as a bearer token: without one of `MEK_API_TOKENS` every repository, a public or unknown one
//! too, is the same 401. A token of another tenant gets the 404 of a repository mek doesn't serve, and an agent's a 403
//! whatever repository it names, so neither says what exists. A person with any role in the tenant reads.
//!
//! Only the configured repositories are served. A few requests run git at once, each with a limit of bytes and time
//! (`mek_git::serve`); a request's body has a limit too, before and after it is unzipped. Errors are plain text, which
//! git shows its user.
#![deny(clippy::arithmetic_side_effects)]

use crate::settings::{Action, ApiTokens, allows, presented};
use crate::state::AppState;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mek_core::clock::SharedClock;
use mek_git::serve::{Ask, Limits};
use mek_git::{Name, Store};
use mek_settings::store::Scope;
use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// How many requests run git at once. Each may take some 100 MB of the machine's 1 GB while it makes a pack.
const AT_ONCE: usize = 3;
/// How long a request waits for its turn.
const TURN: Duration = Duration::from_secs(3);
/// The largest command read, zipped or not: some 80,000 objects named by id, as the checkout of a clone without files
/// asks for them.
const MAX_COMMAND: usize = 4 << 20;
/// What one answer may take.
const LIMITS: Limits = Limits { bytes: 2 << 30, total: Duration::from_secs(600), idle: Duration::from_secs(30) };

const SERVICE: &str = "git-upload-pack";

/// The git routes' state.
pub struct GitHttp {
    store: Store,
    repositories: Vec<String>,
    tokens: Arc<ApiTokens>,
    clock: SharedClock,
    turns: Arc<Semaphore>,
}

impl GitHttp {
    /// Serves `store`'s mirrors of `repositories` (`owner/name`), and no other, to whom `tokens` lets read them.
    #[must_use]
    pub fn new(store: Store, repositories: &[String], tokens: Arc<ApiTokens>, clock: SharedClock) -> GitHttp {
        GitHttp { store, repositories: repositories.to_vec(), tokens, clock, turns: Arc::new(Semaphore::new(AT_ONCE)) }
    }

    /// The repository a request may read. The token is checked before anything else.
    fn admit(&self, headers: &HeaderMap, owner: &str, repo: &str) -> Result<Name, Response> {
        let token = token(headers);
        let Some((tenant, grant)) = token.as_deref().and_then(|token| self.tokens.grant(token)) else {
            let mut answer = refuse(StatusCode::UNAUTHORIZED, "sign in with any user name and a token of mek as the password");
            answer.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"mek\", charset=\"UTF-8\""));
            return Err(answer);
        };
        let missing = || refuse(StatusCode::NOT_FOUND, "no such repository, or your token can't read it");
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        let scope = Scope::repository(owner, repo).map_err(|_| missing())?;
        if scope.owner() != *tenant {
            return Err(missing());
        }
        if !allows(tenant, grant, Action::ReadRepository, &scope) {
            return Err(refuse(StatusCode::FORBIDDEN, "this token can't read code"));
        }
        let asked = format!("{owner}/{repo}");
        self.repositories
            .iter()
            .find(|served| served.eq_ignore_ascii_case(&asked))
            .and_then(|served| Name::parse(served))
            .ok_or_else(missing)
    }

    async fn turn(&self) -> Result<OwnedSemaphorePermit, Response> {
        if let Ok(Ok(turn)) = tokio::time::timeout(TURN, self.turns.clone().acquire_owned()).await {
            return Ok(turn);
        }
        let mut answer = refuse(StatusCode::SERVICE_UNAVAILABLE, "mek is serving too many clones and fetches: try again");
        answer.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("10"));
        Err(answer)
    }

    /// git's answer, streamed. `turn` is held until git ends, whether or not the client still reads.
    fn answer(&self, name: &Name, ask: Ask, turn: OwnedSemaphorePermit, kind: &'static str) -> Response {
        match self.store.serve(self.clock.clone(), name, ask, LIMITS, turn) {
            Ok(answer) => {
                let pieces = futures_util::stream::unfold(answer, async |mut answer| answer.recv().await.map(|piece| (piece, answer)));
                let headers = [(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "no-store")];
                (headers, Body::from_stream(pieces)).into_response()
            }
            Err(error) => {
                tracing::error!(%error, "could not serve git");
                refuse(StatusCode::SERVICE_UNAVAILABLE, "mek can't read its mirror now: try again")
            }
        }
    }
}

/// git shows a plain-text body to its user, and no other.
fn refuse(status: StatusCode, message: &'static str) -> Response {
    let headers = [(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CACHE_CONTROL, "no-store")];
    (status, headers, format!("{message}\n")).into_response()
}

/// The token a request presents: the password of basic auth, which git sends, or a bearer token.
fn token(headers: &HeaderMap) -> Option<Vec<u8>> {
    if let Some(token) = presented(headers, false) {
        return Some(token.to_vec());
    }
    let (scheme, encoded) = headers.get(header::AUTHORIZATION)?.to_str().ok()?.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = STANDARD.decode(encoded.trim()).ok()?;
    let colon = decoded.iter().position(|b| *b == b':')?;
    decoded.get(colon.checked_add(1)?..).map(<[u8]>::to_vec)
}

/// Whether the client speaks protocol v2, git's default since 2.26: `Git-Protocol: version=2`, among other keys.
fn speaks_v2(headers: &HeaderMap) -> bool {
    headers.get("git-protocol").and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(':').any(|key| key == "version=2"))
}

const ONLY_V2: &str = "mek speaks git's protocol v2 only: use git 2.26 or later, without `protocol.version` set to less";

/// `GET /{owner}/{repo}.git/info/refs?service=git-upload-pack`.
pub(crate) async fn info_refs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let Some(git) = state.0.git.clone() else { return crate::error::ApiError::not_found().into_response() };
    let name = match git.admit(&headers, &owner, &repo) {
        Ok(name) => name,
        Err(refused) => return refused,
    };
    let service = query.as_deref().unwrap_or_default().split('&').find_map(|pair| pair.strip_prefix("service="));
    match service {
        Some(SERVICE) => {}
        Some("git-receive-pack") => return refuse(StatusCode::FORBIDDEN, "mek takes no push: push to the repository's own remote"),
        _ => return refuse(StatusCode::FORBIDDEN, "mek serves git's smart HTTP only"),
    }
    if !speaks_v2(&headers) {
        return refuse(StatusCode::BAD_REQUEST, ONLY_V2);
    }
    let turn = match git.turn().await {
        Ok(turn) => turn,
        Err(refused) => return refused,
    };
    // A mirror that is missing or still filling would look like an empty repository.
    let (store, mirror) = (git.store.clone(), name.clone());
    if !tokio::task::spawn_blocking(move || store.exists(&mirror)).await.unwrap_or(false) {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "mek's mirror of this repository isn't ready: try again later");
    }
    git.answer(&name, Ask::Capabilities, turn, "application/x-git-upload-pack-advertisement")
}

/// `POST /{owner}/{repo}.git/git-upload-pack`.
pub(crate) async fn upload_pack(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    body: Body,
) -> Response {
    let Some(git) = state.0.git.clone() else { return crate::error::ApiError::not_found().into_response() };
    let name = match git.admit(&headers, &owner, &repo) {
        Ok(name) => name,
        Err(refused) => return refused,
    };
    if headers.get(header::CONTENT_TYPE).is_none_or(|kind| kind != "application/x-git-upload-pack-request") {
        return refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "the body isn't a git-upload-pack request");
    }
    if !speaks_v2(&headers) {
        return refuse(StatusCode::BAD_REQUEST, ONLY_V2);
    }
    // Before the body is read, so that only a few are in memory. The server's request timeout ends a slow one.
    let turn = match git.turn().await {
        Ok(turn) => turn,
        Err(refused) => return refused,
    };
    let too_large = || refuse(StatusCode::PAYLOAD_TOO_LARGE, "the request names too many objects, or broke off");
    let Ok(sent) = to_bytes(body, MAX_COMMAND).await else { return too_large() };
    let command = match headers.get(header::CONTENT_ENCODING).map(HeaderValue::as_bytes) {
        None | Some(b"identity") => sent,
        // git zips a command longer than 1 KB.
        Some(b"gzip" | b"x-gzip") => match tokio::task::spawn_blocking(move || unzipped(&sent, MAX_COMMAND)).await {
            Ok(Ok(command)) => command,
            Ok(Err(Unzip::TooLarge)) => return too_large(),
            _ => return refuse(StatusCode::BAD_REQUEST, "the body isn't gzip"),
        },
        Some(_) => return refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "a body is gzip or plain"),
    };
    git.answer(&name, Ask::Command(command), turn, "application/x-git-upload-pack-result")
}

/// Why a zipped body wasn't read.
#[derive(Debug, PartialEq, Eq)]
enum Unzip {
    Broken,
    TooLarge,
}

/// The gzip body `sent` unzipped, of at most `max` bytes: no more than that is ever unzipped.
fn unzipped(sent: &[u8], max: usize) -> Result<Bytes, Unzip> {
    let most = u64::try_from(max).ok().and_then(|max| max.checked_add(1)).ok_or(Unzip::TooLarge)?;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(sent).take(most).read_to_end(&mut out).map_err(|_| Unzip::Broken)?;
    if out.len() > max { Err(Unzip::TooLarge) } else { Ok(out.into()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, router};
    use axum::Router;
    use axum::http::Request;
    use mek_core::clock::System;
    use mek_testkit::Scratch;
    use std::io::Write as _;
    use tower::ServiceExt as _;

    const READER: &str = "git-reader-token-aaaaaaaaaaaaaaaaaaaaaaaa";
    const AGENT: &str = "git-agent-token-bbbbbbbbbbbbbbbbbbbbbbbbb";
    const OTHER: &str = "git-other-tenant-token-cccccccccccccccccc";
    const REFS: &str = "/acme/widgets.git/info/refs?service=git-upload-pack";
    const PACK: &str = "/acme/widgets.git/git-upload-pack";

    fn git(dir: &std::path::Path, args: &[&str]) {
        #[expect(clippy::disallowed_methods, reason = "makes the repository the test serves")]
        let mut command = std::process::Command::new("git");
        command.current_dir(dir).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args);
        command.env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null").env_remove("GIT_DIR");
        let output = command.output().expect("git");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    /// mek serving `acme/widgets`, which has a mirror, and `acme/later`, which has none; `acme/hidden` has a mirror and
    /// isn't served.
    fn served(scratch: &Scratch) -> Arc<GitHttp> {
        let source = scratch.join("source");
        std::fs::create_dir(&source).expect("dir");
        git(&source, &["init", "--quiet", "--initial-branch=main"]);
        git(&source, &["commit", "--quiet", "--allow-empty", "-m", "first"]);
        let store = Store::new(scratch.join("mirrors"));
        for name in ["acme/widgets", "acme/hidden"] {
            let name = Name::parse(name).expect("a name");
            store.fetch(&System, &name, source.to_str().expect("UTF-8"), None).expect("fetch");
        }
        let tokens = ApiTokens::parse(&format!(
            "user:ada acme read {READER}\nagent:bot@ada acme settings:write+checks:read {AGENT}\nuser:eve other admin {OTHER}"
        ))
        .expect("tokens");
        Arc::new(GitHttp::new(store, &["acme/widgets".to_owned(), "acme/later".to_owned()], Arc::new(tokens), Arc::new(System)))
    }

    fn app(git: Option<Arc<GitHttp>>) -> Router {
        router(AppState::new(Config { git, request_timeout: Duration::from_secs(600), ..Config::default() }))
    }

    fn basic(token: &str) -> String {
        format!("Basic {}", STANDARD.encode(format!("any:{token}")))
    }

    struct Said {
        status: u16,
        headers: HeaderMap,
        body: String,
    }

    async fn send(app: &Router, path: &str, authorization: Option<&str>, headers: &[(&str, &str)], body: Option<Vec<u8>>) -> Said {
        let mut request = Request::builder().method(if body.is_some() { "POST" } else { "GET" }).uri(path);
        for (name, value) in authorization.map(|a| ("authorization", a)).iter().chain(headers) {
            request = request.header(*name, *value);
        }
        let request = request.body(body.map_or_else(Body::empty, Body::from)).expect("a request");
        let answer = app.clone().oneshot(request).await.expect("an answer");
        let (status, headers) = (answer.status().as_u16(), answer.headers().clone());
        let body = to_bytes(answer.into_body(), usize::MAX).await.expect("a body");
        Said { status, headers, body: String::from_utf8_lossy(&body).into_owned() }
    }

    const V2: (&str, &str) = ("git-protocol", "version=2");
    const KIND: (&str, &str) = ("content-type", "application/x-git-upload-pack-request");
    const LS_REFS: &[u8] = b"0014command=ls-refs\n0000";

    /// A stranger learns nothing: each repository is the same 401, whatever else is wrong with the request.
    #[tokio::test]
    async fn without_a_token_every_repository_answers_the_same() {
        let scratch = Scratch::new("git-http-stranger");
        let app = app(Some(served(&scratch)));
        let bodies = async |authorization: Option<&str>| {
            let mut answers = Vec::new();
            for path in [REFS, "/acme/hidden.git/info/refs", "/acme/none/info/refs?service=x", "/..%2f/x/info/refs"] {
                answers.push(send(&app, path, authorization, &[V2], None).await);
            }
            answers.push(send(&app, PACK, authorization, &[], Some(vec![0; MAX_COMMAND + 1])).await);
            answers
        };
        let wrong = basic("not-a-token-of-mek-dddddddddddddddddddddd");
        let as_user = format!("Basic {}", STANDARD.encode(format!("{READER}:")));
        for refused in [None, Some(wrong.as_str()), Some(as_user.as_str()), Some("Basic %%%"), Some("Basic"), Some("Bearer ")] {
            let answers = bodies(refused).await;
            for answer in &answers {
                assert_eq!((answer.status, &answer.body), (401, &answers[0].body), "{refused:?}");
                assert!(answer.headers[header::WWW_AUTHENTICATE].to_str().is_ok_and(|v| v.starts_with("Basic ")));
            }
        }
    }

    #[tokio::test]
    async fn only_a_person_of_the_tenant_reads_and_only_what_is_served() {
        let scratch = Scratch::new("git-http-tenant");
        let app = app(Some(served(&scratch)));
        let (reader, agent, other) = (basic(READER), basic(AGENT), basic(OTHER));
        let get = async |path: &str, who: &str| send(&app, path, Some(who), &[V2], None).await;
        for who in [reader.as_str(), &format!("Bearer {READER}")] {
            let answer = get(REFS, who).await;
            assert_eq!(answer.status, 200, "{}", answer.body);
            assert!(answer.body.starts_with("000eversion 2\n"), "{}", answer.body);
            assert_eq!(answer.headers[header::CONTENT_TYPE], "application/x-git-upload-pack-advertisement");
            assert_eq!(answer.headers[header::CACHE_CONTROL], "no-store");
        }
        assert_eq!(get("/Acme/Widgets/info/refs?service=git-upload-pack", &reader).await.status, 200, "as GitHub takes a name");

        // The same answer for what another tenant has, what isn't served and what isn't there.
        let unknown = get("/acme/none.git/info/refs?service=git-upload-pack", &reader).await;
        assert_eq!(unknown.status, 404);
        for (path, who) in
            [(REFS, &other), ("/acme/hidden.git/info/refs?service=git-upload-pack", &reader), ("/other/x.git/info/refs", &reader)]
        {
            let answer = get(path, who).await;
            assert_eq!((answer.status, &answer.body), (404, &unknown.body), "{path}");
        }
        // An agent has no grant that names code, and isn't told which repositories there are.
        for path in [REFS, "/acme/none.git/info/refs"] {
            assert_eq!(get(path, &agent).await.status, 403, "{path}");
        }
        let later = get("/acme/later.git/info/refs?service=git-upload-pack", &reader).await;
        assert_eq!(later.status, 503, "a mirror still to come isn't an empty repository: {}", later.body);
    }

    #[tokio::test]
    async fn without_mirrors_and_tokens_there_are_no_routes() {
        let app = app(None);
        assert_eq!(send(&app, REFS, Some(&basic(READER)), &[V2], None).await.status, 404);
        assert_eq!(send(&app, PACK, Some(&basic(READER)), &[V2, KIND], Some(LS_REFS.to_vec())).await.status, 404);
    }

    #[tokio::test]
    async fn what_isnt_a_read_in_protocol_v2_is_refused() {
        let scratch = Scratch::new("git-http-odd");
        let app = app(Some(served(&scratch)));
        let reader = basic(READER);
        let get = async |query: &str, headers: &[(&str, &str)]| {
            send(&app, &format!("/acme/widgets.git/info/refs{query}"), Some(&reader), headers, None).await.status
        };
        assert_eq!(get("?service=git-receive-pack", &[V2]).await, 403);
        assert_eq!(get("", &[V2]).await, 403);
        assert_eq!(get("?service=git-upload-pack", &[]).await, 400);
        assert_eq!(get("?service=git-upload-pack", &[("git-protocol", "version=1")]).await, 400);
        assert_eq!(get("?service=git-upload-pack", &[("git-protocol", "other=1:version=2")]).await, 200);
        let post = async |headers: &[(&str, &str)], body: Vec<u8>| send(&app, PACK, Some(&reader), headers, Some(body)).await;
        assert_eq!(post(&[V2], LS_REFS.to_vec()).await.status, 415);
        assert_eq!(post(&[KIND], LS_REFS.to_vec()).await.status, 400);
        assert_eq!(post(&[V2, KIND, ("content-encoding", "br")], LS_REFS.to_vec()).await.status, 415);
        assert_eq!(post(&[V2, KIND, ("content-encoding", "gzip")], LS_REFS.to_vec()).await.status, 400);
        assert_eq!(post(&[V2, KIND], vec![b'0'; MAX_COMMAND + 1]).await.status, 413);
        let push = send(&app, "/acme/widgets.git/git-receive-pack", Some(&reader), &[V2], Some(Vec::new())).await;
        assert_eq!(push.status, 404, "no such route");
    }

    fn zipped(bytes: &[u8]) -> Vec<u8> {
        let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        out.write_all(bytes).expect("zip");
        out.finish().expect("zip")
    }

    #[tokio::test]
    async fn a_command_is_read_zipped_or_plain_and_its_answer_never_zipped() {
        let scratch = Scratch::new("git-http-zip");
        let app = app(Some(served(&scratch)));
        let reader = basic(READER);
        let accepts = ("accept-encoding", "deflate, gzip");
        for (encoding, body) in [("identity", LS_REFS.to_vec()), ("gzip", zipped(LS_REFS))] {
            let answer = send(&app, PACK, Some(&reader), &[V2, KIND, accepts, ("content-encoding", encoding)], Some(body)).await;
            assert_eq!(answer.status, 200, "{}", answer.body);
            assert!(answer.body.contains("refs/heads/main"), "{}", answer.body);
            assert_eq!(answer.headers[header::CONTENT_TYPE], "application/x-git-upload-pack-result");
            assert!(!answer.headers.contains_key(header::CONTENT_ENCODING), "a pack is compressed already");
        }
    }

    #[test]
    fn a_small_body_cant_unzip_to_a_large_one() {
        assert_eq!(unzipped(&zipped(&[0; 100]), 100).map(|b| b.len()), Ok(100));
        assert_eq!(unzipped(&zipped(&[0; 101]), 100), Err(Unzip::TooLarge));
        let whole = zipped(b"text");
        assert_eq!(unzipped(&whole[..whole.len() - 1], 100), Err(Unzip::Broken));
        assert_eq!(unzipped(b"", 100), Err(Unzip::Broken));
    }

    /// With every turn taken a request waits a moment, then is told to come back.
    #[tokio::test(start_paused = true)]
    async fn a_request_past_the_turns_is_told_to_come_back() {
        let scratch = Scratch::new("git-http-turns");
        let git = served(&scratch);
        let all = u32::try_from(AT_ONCE).expect("small");
        let turns = git.turns.clone().acquire_many_owned(all).await.expect("the turns");
        let app = app(Some(git.clone()));
        let answer = send(&app, PACK, Some(&basic(READER)), &[V2, KIND], Some(LS_REFS.to_vec())).await;
        assert_eq!((answer.status, answer.headers.contains_key(header::RETRY_AFTER)), (503, true));
        drop(turns);
        assert!(git.turn().await.is_ok());
    }
}
