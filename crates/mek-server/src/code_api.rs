//! `GET /api/app/repositories/{owner}/{repo}/...`: a repository's refs, one directory, one file and its commits, as
//! JSON for the app (`mek_ux::wire`), read from mek's git mirror (`mek_git::browse`). Behind the same gate as
//! `read_api`: the routes exist only with Cloudflare Access and mirrors, and each handler asks for the admin.
//!
//! Only the repositories mek is configured for are read. A request's text never reaches git: a ref is found among
//! the mirror's, a path and a cursor are compared with what git prints. git runs off the async runtime, at most
//! a few requests at a time, each with a deadline. Nothing here reads a database or runs on a timer.
#![deny(clippy::arithmetic_side_effects)]

use crate::error::ApiError;
use crate::read_api::{SignedIn, no_store};
use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use mek_core::clock::SharedClock;
use mek_git::browse::{Deadline, Failure};
use mek_git::status::ALERT_AFTER;
use mek_git::{Entry, Name, Ref, Store};
use mek_ux::wire;
use percent_encoding::percent_decode_str;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// How many requests run git at once.
const AT_ONCE: usize = 4;
/// How long a request waits for its turn.
const TURN: Duration = Duration::from_secs(2);
/// How long a request's git may take, all of it together. Under the server's request timeout with [`TURN`].
const GIT_LIMIT: Duration = Duration::from_secs(5);
/// The largest file sent.
const MAX_FILE: u64 = 1 << 20;
/// The longest path read, in bytes, and the most names in it.
const MAX_PATH: usize = 4096;
const MAX_DEPTH: usize = 64;
/// The page sizes when `limit` isn't given, and the largest.
const REFS: (usize, usize) = (100, 500);
const ENTRIES: (usize, usize) = (200, 1000);
const COMMITS: (usize, usize) = (30, 100);

/// The mirrors the app reads.
pub struct CodeApi {
    store: Store,
    repositories: Vec<String>,
    clock: SharedClock,
    turns: Arc<Semaphore>,
}

impl CodeApi {
    /// Reads `store`'s mirrors of `repositories` (`owner/name`), and no other.
    #[must_use]
    pub fn new(store: Store, repositories: &[String], clock: SharedClock) -> CodeApi {
        CodeApi { store, repositories: repositories.to_vec(), clock, turns: Arc::new(Semaphore::new(AT_ONCE)) }
    }

    /// Runs `work` on the mirror of `repository` under the same limits as the code routes; `None` when the
    /// repository isn't configured or has no mirror, or no turn came: the caller has another source.
    pub(crate) async fn with_mirror<T: Send + 'static>(
        self: &Arc<CodeApi>,
        repository: &str,
        work: impl FnOnce(&Store, &Name, Deadline<'_>) -> T + Send + 'static,
    ) -> Option<T> {
        let name = self.repositories.iter().find(|r| *r == repository).and_then(|r| Name::parse(r))?;
        let turn = tokio::time::timeout(TURN, self.turns.clone().acquire_owned()).await.ok()?.ok()?;
        let code = self.clone();
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            if !code.store.path(&name).join("HEAD").is_file() {
                return None;
            }
            let now = code.clock.now();
            let deadline = Deadline { clock: &*code.clock, at: now.checked_add(GIT_LIMIT).unwrap_or(now) };
            Some(work(&code.store, &name, deadline))
        })
        .await
        .ok()
        .flatten()
    }

    /// How many repositories' mirrors aren't known to be current, how many are failing, and how many tries at a fetch
    /// failed. No git runs.
    pub(crate) fn behind(&self) -> (usize, usize, u64) {
        let watch = self.store.watch();
        let statuses: Vec<_> = self.repositories.iter().map(|r| Name::parse(r).map(|name| watch.status(&name))).collect();
        let behind = statuses.iter().filter(|status| status.as_ref().is_none_or(|s| s.current != Some(true))).count();
        let failing = statuses.iter().flatten().filter(|s| s.failed_in_a_row >= ALERT_AFTER).count();
        (behind, failing, watch.failed())
    }

    /// The configured repository that `asked` (`owner/name`, in any case) names.
    pub(crate) fn served(&self, asked: &str) -> Option<Name> {
        self.repositories.iter().find(|r| r.eq_ignore_ascii_case(asked)).and_then(|r| Name::parse(r))
    }

    /// One repository's mirror as it is now; `None` when no turn came.
    pub(crate) async fn mirror(self: &Arc<CodeApi>, name: Name) -> Option<wire::Mirror> {
        let turn = tokio::time::timeout(TURN, self.turns.clone().acquire_owned()).await.ok()?.ok()?;
        let code = self.clone();
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            mirror(&code.store, &name)
        })
        .await
        .ok()
    }

    /// Every repository's mirror as it is now; `None` when no turn came. All of it in one turn.
    pub(crate) async fn mirrors(self: &Arc<CodeApi>) -> Option<wire::Mirrors> {
        let turn = tokio::time::timeout(TURN, self.turns.clone().acquire_owned()).await.ok()?.ok()?;
        let code = self.clone();
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            let mirrors = code.repositories.iter().filter_map(|r| Some(mirror(&code.store, &Name::parse(r)?))).collect();
            wire::Mirrors { mirrors, disk: code.store.disk().map(|d| wire::Disk { total: d.total, used: d.used }) }
        })
        .await
        .ok()
    }
}

fn mirror(store: &Store, name: &Name) -> wire::Mirror {
    let status = store.watch().status(name);
    let state = match status.current {
        _ if !store.exists(name) => "missing",
        Some(true) => "current",
        Some(false) => "behind",
        None => "unknown",
    };
    wire::Mirror {
        repository: name.full_name(),
        state: state.to_owned(),
        size: store.size(name),
        delivered: status.delivered.map(|d| wire::MirrorPush { at_ms: d.at_ms, r#ref: d.reference, after: d.after }),
        fetched: status.fetched.map(|f| wire::MirrorFetch {
            at_ms: f.at_ms,
            total_ms: u64::try_from(f.total.as_millis()).unwrap_or(u64::MAX),
            error: f.error,
        }),
        failed_in_a_row: status.failed_in_a_row,
        failing: status.failed_in_a_row >= ALERT_AFTER,
    }
}

/// Why there is no answer.
enum Refused {
    Bad(&'static str),
    Missing(&'static str),
    Unready,
    TooLarge,
    Busy,
    Timeout,
    Broken(String),
}

impl From<Failure> for Refused {
    fn from(failure: Failure) -> Refused {
        match failure {
            Failure::Timeout => Refused::Timeout,
            Failure::TooLarge => Refused::TooLarge,
            Failure::Cursor => Refused::Bad("`before` isn't a commit of this ref: start again without it"),
            Failure::Git(error) => Refused::Broken(error.to_string()),
        }
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Refused::Bad(message) => (StatusCode::BAD_REQUEST, "bad_request", message),
            Refused::Missing(message) => (StatusCode::NOT_FOUND, "not_found", message),
            Refused::Unready => (
                StatusCode::SERVICE_UNAVAILABLE,
                wire::MIRROR_UNREADY,
                "mek has no branch or tag of this repository yet: its mirror is missing or still filling",
            ),
            Refused::TooLarge => (StatusCode::UNPROCESSABLE_ENTITY, "too_large", "too large to read"),
            Refused::Busy => (StatusCode::SERVICE_UNAVAILABLE, "busy", "too many reads at once: ask again"),
            Refused::Timeout => (StatusCode::SERVICE_UNAVAILABLE, "timeout", "the read took too long"),
            Refused::Broken(error) => {
                tracing::warn!(%error, "could not read a mirror for the app");
                (StatusCode::SERVICE_UNAVAILABLE, "unavailable", "the mirror can't be read now")
            }
        };
        no_store(ApiError::new(status, code, message))
    }
}

/// What a request asks by. Unknown names are ignored.
#[derive(Debug, Default, PartialEq, Eq)]
struct Asked {
    reference: Option<String>,
    path: String,
    after: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
}

/// Reads a query, percent-decoded; a `+` is a `+`. A value that doesn't read is refused, never taken for no value.
fn asked(query: Option<&str>) -> Result<Asked, &'static str> {
    let mut asked = Asked::default();
    for pair in query.unwrap_or_default().split('&') {
        let Some((key, value)) = pair.split_once('=') else { continue };
        if !matches!(key, "ref" | "path" | "after" | "before" | "limit") {
            continue;
        }
        let value = percent_decode_str(value).decode_utf8().map_err(|_| "a value isn't UTF-8")?.into_owned();
        if value.len() > MAX_PATH || value.chars().any(char::is_control) {
            return Err("a value is too long or has a control character");
        }
        match key {
            "ref" => asked.reference = Some(value),
            "path" => asked.path = value,
            "after" => asked.after = Some(value),
            "before" => asked.before = Some(value),
            _ => asked.limit = Some(value.parse().ok().filter(|n| *n > 0).ok_or("`limit` is a number from 1")?),
        }
    }
    Ok(asked)
}

fn limit(asked: &Asked, (usual, most): (usize, usize)) -> usize {
    asked.limit.map_or(usual, |limit| limit.min(most))
}

/// The names of `path` from the top, none for the top. A path that isn't as git writes one is refused.
fn parts(path: &str) -> Result<Vec<&str>, Refused> {
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let parts: Vec<&str> = path.split('/').collect();
    let odd = |part: &&str| {
        part.is_empty() || matches!(*part, "." | "..") || part.eq_ignore_ascii_case(".git") || part.contains('\\') || part.len() > 255
    };
    if path.len() > MAX_PATH || parts.len() > MAX_DEPTH || parts.iter().any(odd) {
        return Err(Refused::Bad("`path` is names from the top joined by `/`, without `.`, `..` or `\\`"));
    }
    Ok(parts)
}

/// `main`, else `master`, else the first branch. The mirror's `HEAD` is git's own default, not the remote's.
fn default_ref(refs: &[Ref]) -> Option<&Ref> {
    let named = |name: &str| refs.iter().find(|r| r.name == name);
    named("refs/heads/main").or_else(|| named("refs/heads/master")).or_else(|| refs.iter().find(|r| r.name.starts_with("refs/heads/")))
}

/// The ref `asked` names among the mirror's: by full name, else a branch's short name, else a tag's.
fn find<'a>(refs: &'a [Ref], asked: Option<&str>) -> Result<&'a Ref, Refused> {
    let Some(asked) = asked else { return default_ref(refs).ok_or(Refused::Missing("no branch to read: name a `ref`")) };
    let named = |name: &str| refs.iter().find(|r| r.name == name);
    named(asked)
        .or_else(|| named(&format!("refs/heads/{asked}")))
        .or_else(|| named(&format!("refs/tags/{asked}")))
        .ok_or(Refused::Missing("no such branch or tag"))
}

/// One request's read of one mirror.
struct Read<'a> {
    store: &'a Store,
    name: Name,
    deadline: Deadline<'a>,
}

impl Read<'_> {
    fn refs(&self) -> Result<Vec<Ref>, Refused> {
        self.store.browse_refs(&self.name, self.deadline)?.ok_or(Refused::Unready)
    }

    /// The asked ref's full name and its commit.
    fn commit(&self, asked: &Asked) -> Result<(String, String), Refused> {
        let refs = self.refs()?;
        let found = find(&refs, asked.reference.as_deref())?;
        let commit = self.store.commit_of(&self.name, &found.object, self.deadline)?;
        Ok((found.name.clone(), commit.ok_or(Refused::Missing("that tag names no commit"))?))
    }

    fn directory(&self, commit: &str, parts: &[&str]) -> Result<Vec<Entry>, Refused> {
        self.store.directory(&self.name, commit, parts, self.deadline)?.ok_or(Refused::Missing("no such directory"))
    }
}

/// Runs `work` on the mirror of `owner/repo` off the async runtime, when it is a configured repository and its turn
/// comes. A turn is held until git ends, whether or not the request still waits.
async fn read<T: Serialize + Send + 'static>(
    state: AppState,
    (owner, repo): (String, String),
    query: Option<String>,
    work: impl FnOnce(&Read<'_>, Asked) -> Result<T, Refused> + Send + 'static,
) -> Response {
    let Some(code) = state.0.code.clone() else { return Refused::Missing("no code to read").into_response() };
    let full = format!("{owner}/{repo}");
    let Some(name) = code.repositories.iter().find(|r| **r == full).and_then(|r| Name::parse(r)) else {
        return Refused::Missing("mek doesn't serve this repository").into_response();
    };
    let asked = match asked(query.as_deref()) {
        Ok(asked) => asked,
        Err(why) => return Refused::Bad(why).into_response(),
    };
    let Ok(Ok(turn)) = tokio::time::timeout(TURN, code.turns.clone().acquire_owned()).await else {
        return Refused::Busy.into_response();
    };
    let done = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        let now = code.clock.now();
        let deadline = Deadline { clock: &*code.clock, at: now.checked_add(GIT_LIMIT).unwrap_or(now) };
        work(&Read { store: &code.store, name, deadline }, asked)
    })
    .await;
    match done {
        Ok(Ok(body)) => no_store(Json(body)),
        Ok(Err(refused)) => refused.into_response(),
        Err(error) => Refused::Broken(error.to_string()).into_response(),
    }
}

/// The first `limit` of `items`, and whether there were more.
fn page<T>(items: impl Iterator<Item = T>, limit: usize) -> (Vec<T>, bool) {
    let mut page: Vec<T> = items.take(limit.saturating_add(1)).collect();
    let more = page.len() > limit;
    page.truncate(limit);
    (page, more)
}

pub(crate) async fn refs(
    _: SignedIn,
    State(state): State<AppState>,
    Path(repository): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    read(state, repository, query, |read, asked| {
        let refs = read.refs()?;
        let after = asked.after.as_deref();
        let rows = refs.iter().filter(|r| after.is_none_or(|after| r.name.as_str() > after)).map(|r| wire::Ref {
            name: r.name.clone(),
            kind: if r.name.starts_with("refs/tags/") { "tag" } else { "branch" }.to_owned(),
            object: r.object.clone(),
        });
        let (rows, more) = page(rows, limit(&asked, REFS));
        let next = more.then(|| rows.last().map(|r| r.name.clone())).flatten();
        Ok(wire::Refs { default: default_ref(&refs).map(|r| r.name.clone()), refs: rows, next })
    })
    .await
}

fn kind(entry: &Entry) -> &'static str {
    match entry.mode.as_str() {
        "040000" => "directory",
        "100755" => "executable",
        "120000" => "symlink",
        "160000" => "submodule",
        _ => "file",
    }
}

pub(crate) async fn tree(
    _: SignedIn,
    State(state): State<AppState>,
    Path(repository): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    read(state, repository, query, |read, asked| {
        let parts = parts(&asked.path)?;
        let (reference, commit) = read.commit(&asked)?;
        let mut entries = read.directory(&commit, &parts)?;
        // Directories first, then by name. The cursor stays a name: the listing says whether it was a directory's.
        let order = |e: &Entry| e.mode != "040000";
        entries.sort_by(|a, b| (order(a), &a.path).cmp(&(order(b), &b.path)));
        let after = asked.after.as_deref().map(|after| (!entries.iter().any(|e| e.path == after && !order(e)), after.to_owned()));
        let rest = entries.into_iter().filter(|e| after.as_ref().is_none_or(|(rank, after)| (order(e), &e.path) > (*rank, after)));
        let (entries, more) = page(rest, limit(&asked, ENTRIES));
        // Only this page's files are asked for their sizes.
        let blobs: Vec<&str> = entries.iter().filter(|e| e.kind == "blob").map(|e| e.object.as_str()).collect();
        let mut sizes = read.store.sizes(&read.name, &blobs, read.deadline)?.into_iter();
        let entries: Vec<wire::TreeEntry> = entries
            .iter()
            .map(|e| wire::TreeEntry {
                name: e.path.clone(),
                kind: kind(e).to_owned(),
                size: if e.kind == "blob" { sizes.next().flatten() } else { None },
            })
            .collect();
        let next = more.then(|| entries.last().map(|e| e.name.clone())).flatten();
        Ok(wire::Tree { reference, commit, path: asked.path, entries, next })
    })
    .await
}

/// A file's text, or why it isn't sent.
fn text(bytes: Vec<u8>) -> (Option<String>, Option<String>) {
    match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => (Some(text), None),
        _ => (None, Some("binary".to_owned())),
    }
}

pub(crate) async fn file(
    _: SignedIn,
    State(state): State<AppState>,
    Path(repository): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    read(state, repository, query, |read, asked| {
        let mut parts = parts(&asked.path)?;
        let file = parts.pop().ok_or(Refused::Bad("`path` names a file"))?;
        let (reference, commit) = read.commit(&asked)?;
        let entry = read.directory(&commit, &parts)?.into_iter().find(|e| e.path == file && e.kind == "blob");
        let entry = entry.ok_or(Refused::Missing("no such file"))?;
        let size = read.store.sizes(&read.name, &[&entry.object], read.deadline)?.first().copied().flatten();
        let size = size.ok_or_else(|| Refused::Broken("the mirror is missing a file's object".to_owned()))?;
        let (text, omitted) = if size > MAX_FILE {
            (None, Some("too_large".to_owned()))
        } else {
            let max = usize::try_from(MAX_FILE).unwrap_or(usize::MAX);
            text(read.store.blob(&read.name, &entry.object, max, read.deadline)?)
        };
        Ok(wire::File { reference, commit, kind: kind(&entry).to_owned(), path: asked.path, size, text, omitted })
    })
    .await
}

pub(crate) async fn commits(
    _: SignedIn,
    State(state): State<AppState>,
    Path(repository): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    read(state, repository, query, |read, asked| {
        let (reference, commit) = read.commit(&asked)?;
        let found = read.store.commits(&read.name, &commit, asked.before.as_deref(), limit(&asked, COMMITS), read.deadline)?;
        let next = found.more.then(|| found.commits.last().map(|c| c.id.clone())).flatten();
        let commits = found
            .commits
            .into_iter()
            .map(|c| wire::Commit {
                id: c.id,
                parents: c.parents,
                author: c.author,
                committed_ms: c.committed.saturating_mul(1000),
                subject: c.subject,
            })
            .collect();
        Ok(wire::Commits { reference, commits, next })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::tests::{NOW, access, claims, sign, token};
    use crate::{Config, router};
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use mek_core::clock::System;
    use mek_testkit::Scratch;
    use serde_json::json;
    use tower::ServiceExt;

    fn git(dir: &std::path::Path, args: &[&str]) {
        #[expect(clippy::disallowed_methods, reason = "the test's repository is made by git, as the mirror reads it")]
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(dir).args(args).env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null");
        command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "hidden@example.com");
        command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "hidden@example.com");
        let out = command.output().expect("run git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// Mirrors of `o/r` (two commits) and `o/private`, which isn't configured; `o/later` has none.
    fn mirrors(scratch: &Scratch) -> Store {
        let source = scratch.join("remote");
        std::fs::create_dir_all(source.join("src")).expect("dirs");
        git(&source, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(source.join("src/lib.rs"), "fn a() {}\n").expect("write");
        std::fs::write(source.join("src/main.rs"), "fn main() {}\n").expect("write");
        std::fs::write(source.join("blob.bin"), [0_u8, 1, 2]).expect("write");
        std::fs::write(source.join("big.txt"), vec![b'x'; (1 << 20) + 1]).expect("write");
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "first"]);
        git(&source, &["commit", "--quiet", "--allow-empty", "-m", "second"]);
        git(&source, &["tag", "v1"]);
        let store = Store::new(scratch.join("mirrors"));
        for repository in ["o/r", "o/private"] {
            let name = Name::parse(repository).expect("a name");
            store.fetch(&System, &name, source.to_str().expect("UTF-8"), None).expect("fetch");
        }
        store
    }

    fn app(store: Store, with_access: bool) -> Router {
        let gate = with_access.then(|| Arc::new(access(mek_core::clock::Fake::at_unix(NOW)).0));
        let served = ["o/r".to_owned(), "o/later".to_owned()];
        let code = Arc::new(CodeApi::new(store, &served, Arc::new(System)));
        router(AppState::new(Config { access: gate, code: Some(code), request_timeout: Duration::from_secs(600), ..Config::default() }))
    }

    async fn get(app: &Router, path: &str, token: Option<&str>) -> (StatusCode, String, String) {
        let mut req = Request::builder().uri(path);
        if let Some(token) = token {
            req = req.header(crate::access::HEADER, token);
        }
        let response = app.clone().oneshot(req.body(Body::empty()).expect("request")).await.expect("response");
        let status = response.status();
        let cache = response.headers().get("cache-control").and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
        (status, cache, String::from_utf8_lossy(&body).into_owned())
    }

    fn paths() -> [String; 4] {
        [
            wire::refs("o/r", None),
            wire::tree("o/r", None, "", None),
            wire::file("o/r", None, "src/lib.rs"),
            wire::commits("o/r", None, None),
        ]
    }

    #[tokio::test]
    async fn only_an_admins_token_reads_code() {
        let scratch = Scratch::new("code-api-gate");
        let store = mirrors(&scratch);
        let gated = app(store.clone(), true);
        let stranger = token("stranger@example.com");
        let mut expired = claims("owner@example.com");
        expired["exp"] = json!(NOW - 3600);
        let expired = sign(&json!({"alg": "RS256", "kid": "k1"}), &expired);
        let admin = token("owner@example.com");
        let odd = [wire::file("o/r", Some("--all"), "../x"), wire::refs("o/private", None)];
        for path in paths().iter().chain(&odd) {
            for refused in [None, Some("not a token"), Some(stranger.as_str()), Some(expired.as_str())] {
                let (status, cache, body) = get(&gated, path, refused).await;
                assert_eq!((status, cache.as_str()), (StatusCode::FORBIDDEN, "no-store"), "{path} {refused:?}");
                assert!(!body.contains("refs/heads") && !body.contains("fn a"), "{path}: {body}");
            }
        }
        for path in paths() {
            let (status, cache, body) = get(&gated, &path, Some(&admin)).await;
            assert_eq!((status, cache.as_str()), (StatusCode::OK, "no-store"), "{path}: {body}");
            assert!(!body.contains("hidden@"), "no addresses: {body}");
            // Without Access there is no route at all.
            assert_eq!(get(&app(store.clone(), false), &path, Some(&admin)).await.0, StatusCode::NOT_FOUND, "{path}");
        }
    }

    /// Both routes say the same of each configured repository and name no other; only the internal one has no gate.
    #[tokio::test]
    async fn the_mirrors_say_whether_they_are_current() {
        let scratch = Scratch::new("code-api-mirrors");
        let store = mirrors(&scratch);
        let app = app(store.clone(), true);
        let admin = token("owner@example.com");
        let (status, cache, body) = get(&app, wire::MIRRORS, None).await;
        assert_eq!((status, cache.as_str()), (StatusCode::FORBIDDEN, "no-store"));
        assert!(!body.contains("o/r"), "{body}");

        let (status, _, body) = get(&app, wire::MIRRORS, Some(&admin)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let all: wire::Mirrors = serde_json::from_str(&body).expect("mirrors");
        let states: Vec<_> = all.mirrors.iter().map(|m| (m.repository.as_str(), m.state.as_str(), m.size > 0)).collect();
        assert_eq!(states, [("o/r", "current", true), ("o/later", "missing", false)]);

        let after = "ab".repeat(20);
        let push = mek_git::status::Delivery { at_ms: 5, reference: "refs/heads/main".to_owned(), after: after.clone() };
        store.watch().delivered(&Name::parse("o/r").expect("a name"), push, true);
        let served = ["o/r".to_owned(), "o/later".to_owned()];
        let code = Some(Arc::new(CodeApi::new(store, &served, Arc::new(System))));
        let internal = crate::internal_router(AppState::new(Config { code, ..Config::default() }));
        let (status, _, body) = get(&internal, "/mirrors", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let all: wire::Mirrors = serde_json::from_str(&body).expect("mirrors");
        assert_eq!(all.mirrors[0].state, "behind");
        assert_eq!(all.mirrors[0].delivered, Some(wire::MirrorPush { at_ms: 5, r#ref: "refs/heads/main".to_owned(), after }));
        let (_, _, text) = get(&internal, "/metrics", None).await;
        assert!(text.contains("mek_mirrors_behind 2\n"), "{text}");

        let none = crate::internal_router(AppState::new(Config::default()));
        assert_eq!(get(&none, "/mirrors", None).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn an_admin_browses_a_configured_repository() {
        let scratch = Scratch::new("code-api-read");
        let app = app(mirrors(&scratch), true);
        let admin = token("owner@example.com");
        let ok = |path: String| {
            let (app, admin) = (app.clone(), admin.clone());
            async move {
                let (status, _, body) = get(&app, &path, Some(&admin)).await;
                assert_eq!(status, StatusCode::OK, "{path}: {body}");
                body
            }
        };
        let read = |body: String| serde_json::from_str::<serde_json::Value>(&body).expect("json");

        let refs: wire::Refs = serde_json::from_str(&ok(format!("{}?limit=1", wire::refs("o/r", None))).await).expect("refs");
        assert_eq!((refs.default.as_deref(), refs.next.as_deref()), (Some("refs/heads/main"), Some("refs/heads/main")));
        let rest: wire::Refs = serde_json::from_str(&ok(wire::refs("o/r", refs.next.as_deref())).await).expect("refs");
        assert_eq!((rest.refs[0].name.as_str(), rest.refs[0].kind.as_str(), rest.next), ("refs/tags/v1", "tag", None));

        let top: wire::Tree = serde_json::from_str(&ok(format!("{}?limit=2", wire::tree("o/r", None, "", None))).await).expect("tree");
        let names = |tree: &wire::Tree| tree.entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&top), ["src", "big.txt"], "the directory leads");
        assert_eq!((top.entries[0].kind.as_str(), top.entries[0].size, top.next.as_deref()), ("directory", None, Some("big.txt")));
        let rest: wire::Tree = serde_json::from_str(&ok(wire::tree("o/r", Some("v1"), "", top.next.as_deref())).await).expect("tree");
        assert_eq!((names(&rest), rest.entries[0].size, rest.reference.as_str()), (vec!["blob.bin".to_owned()], Some(3), "refs/tags/v1"));
        // A page that ends at a directory goes on at the first file, whatever its name.
        let one: wire::Tree = serde_json::from_str(&ok(format!("{}?limit=1", wire::tree("o/r", None, "", None))).await).expect("tree");
        assert_eq!((names(&one), one.next.as_deref()), (vec!["src".to_owned()], Some("src")));
        let after: wire::Tree = serde_json::from_str(&ok(wire::tree("o/r", None, "", one.next.as_deref())).await).expect("tree");
        assert_eq!(names(&after), ["big.txt", "blob.bin"]);
        let src: wire::Tree = serde_json::from_str(&ok(wire::tree("o/r", Some("main"), "src", None)).await).expect("tree");
        assert_eq!(src.entries.len(), 2);

        let file: wire::File = serde_json::from_str(&ok(wire::file("o/r", None, "src/lib.rs")).await).expect("file");
        assert_eq!((file.text.as_deref(), file.size, file.omitted), (Some("fn a() {}\n"), 10, None));
        let binary = read(ok(wire::file("o/r", None, "blob.bin")).await);
        assert_eq!((binary["text"].is_null(), binary["omitted"].as_str()), (true, Some("binary")));
        let big = read(ok(wire::file("o/r", None, "big.txt")).await);
        assert_eq!((big["text"].is_null(), big["omitted"].as_str(), big["size"].as_u64()), (true, Some("too_large"), Some((1 << 20) + 1)));

        let first: wire::Commits =
            serde_json::from_str(&ok(format!("{}?limit=1", wire::commits("o/r", None, None))).await).expect("commits");
        assert_eq!(first.commits[0].subject, "second");
        let rest: wire::Commits = serde_json::from_str(&ok(wire::commits("o/r", None, first.next.as_deref())).await).expect("commits");
        assert_eq!((rest.commits[0].subject.as_str(), rest.next), ("first", None));
    }

    #[tokio::test]
    async fn odd_requests_are_refused() {
        let scratch = Scratch::new("code-api-refused");
        let app = app(mirrors(&scratch), true);
        let admin = token("owner@example.com");
        let repo = "/api/app/repositories/o/r";
        let cases = [
            // Not configured, though mirrored; and names that would leave the root.
            (wire::refs("o/private", None), 404, "not_found"),
            ("/api/app/repositories/../r/refs".to_owned(), 404, "not_found"),
            ("/api/app/repositories/%2E%2E/r/refs".to_owned(), 404, "not_found"),
            ("/api/app/repositories/o/r%2F..%2Fprivate/refs".to_owned(), 404, "not_found"),
            (wire::refs("o/later", None), 503, wire::MIRROR_UNREADY),
            // Only a ref of the mirror's: no option, no revision, no commit id.
            (format!("{repo}/commits?ref=--all"), 404, "not_found"),
            (format!("{repo}/commits?ref=-n1"), 404, "not_found"),
            (format!("{repo}/commits?ref=main~1"), 404, "not_found"),
            (format!("{repo}/commits?ref=main..v1"), 404, "not_found"),
            (format!("{repo}/commits?ref=HEAD"), 404, "not_found"),
            (format!("{repo}/commits?ref={}", "0".repeat(40)), 404, "not_found"),
            (format!("{repo}/commits?before=--all"), 400, "bad_request"),
            (format!("{repo}/commits?limit=0"), 400, "bad_request"),
            (format!("{repo}/tree?path=.."), 400, "bad_request"),
            (format!("{repo}/tree?path=src/../.."), 400, "bad_request"),
            (format!("{repo}/tree?path=%2E%2E"), 400, "bad_request"),
            (format!("{repo}/tree?path=/src"), 400, "bad_request"),
            (format!("{repo}/tree?path=src/"), 400, "bad_request"),
            (format!("{repo}/tree?path=src%00"), 400, "bad_request"),
            (format!("{repo}/tree?path=%FF"), 400, "bad_request"),
            (format!("{repo}/file?path=.git/config"), 400, "bad_request"),
            (format!("{repo}/file"), 400, "bad_request"),
            (format!("{repo}/file?path=src"), 404, "not_found"),
            (format!("{repo}/file?path=--help"), 404, "not_found"),
            (format!("{repo}/file?path=:(glob)*"), 404, "not_found"),
            (format!("{repo}/tree?path=blob.bin"), 404, "not_found"),
        ];
        for (path, status, code) in cases {
            let (got, cache, body) = get(&app, &path, Some(&admin)).await;
            assert_eq!(got.as_u16(), status, "{path}: {body}");
            assert!(body.contains(code), "{path}: {body}");
            // A path the router itself doesn't match is the fallback's 404.
            assert!(cache == "no-store" || body.contains("no route"), "{path}: {cache}");
        }
    }

    #[test]
    fn a_query_is_decoded_and_bounded() {
        let read = asked(Some("ref=a%2Fb&path=x%20y+z&limit=999999&other=%FF&flag")).expect("reads");
        assert_eq!((read.reference.as_deref(), read.path.as_str()), (Some("a/b"), "x y+z"));
        assert_eq!(limit(&read, ENTRIES), ENTRIES.1);
        assert_eq!(limit(&Asked::default(), COMMITS), COMMITS.0);
        for bad in ["limit=x", "limit=-1", "ref=%0A", "path=%00"] {
            assert!(asked(Some(bad)).is_err(), "{bad}");
        }
        assert!(asked(Some(&format!("path={}", "a".repeat(MAX_PATH + 1)))).is_err());
        assert!(parts(&"a/".repeat(MAX_DEPTH)).is_err());
        assert!(parts(&vec!["a"; MAX_DEPTH + 1].join("/")).is_err());
    }
}
