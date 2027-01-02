//! The `mek daemon` client: watch a git worktree and send each tracked change to mek as content
//! hashes, then only the files the server lacks, then the change manifest (slice 1 of #44/#45;
//! docs/cli.md, "Before the push").
//!
//! The scan is pure git + filesystem: only tracked files that differ from the newest pushed commit are read, and
//! untracked and ignored files are never read, sent or named — only their counts. The manifest is the
//! same canonical JSON the server records ([`canonical_manifest`]); its SHA-256 is what makes a replay
//! (the same manifest sent again) free. The transport and the sleeper are injected, so tests drive time
//! with a fake clock and the network with a fake transport.
//!
//! Every change is scrubbed with erk before any request leaves (#69): each upsert's content and the
//! manifest's path and ref strings are scanned with a fresh [`erk_scan::Scanner`]. A finding holds the
//! whole change (nothing is sent, the safe report is printed) until the working tree is redacted and
//! the daemon runs with `--send-redacted`, which sends the working tree's bytes unchanged only when a
//! re-scan finds nothing. A scan error holds too: nothing unscanned is ever sent.

use crate::backend::BoxFut;
use crate::error::{Error, why_unreachable};
use crate::wait::Sleep;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderName, HeaderValue, Method};
use mek_client::{ClientOptions, HttpClient};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The largest file a blob may be, matching `mek-server`'s `unpushed::MAX_BLOB`: 4 MiB. A tracked file
/// over this is left out with a reason, not uploaded.
pub const MAX_BLOB: usize = 4 << 20;

/// What a change does to one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Upsert,
    Delete,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Action::Upsert => "upsert",
            Action::Delete => "delete",
        }
    }
}

/// One tracked change, with the content of an upsert (already hashed) ready to upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub path: String,
    pub action: Action,
    pub mode: Option<&'static str>,
    pub sha256: Option<String>,
    /// The file's bytes, or a symlink's target bytes; only for an upsert.
    pub content: Option<Vec<u8>>,
}

/// A tracked file left out, and why (never its content).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub path: String,
    pub reason: String,
}

/// What the scan found: every tracked change against its base, and only the counts of what it left out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scan {
    pub base: String,
    /// The branch, or `HEAD` when detached.
    pub reference: String,
    /// Sorted by path.
    pub files: Vec<File>,
    pub skipped: Vec<Skipped>,
    pub untracked: usize,
    pub ignored: usize,
}

/// SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    out.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, data).as_ref());
    out
}

/// Lowercase hex of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `url` is a server mek may send a token to: `https://` anywhere, or plain `http://` only to a
/// loopback host. Returns the URL without a trailing slash. Errors name that URL, so it can't hold a password.
pub fn server_url(url: &str) -> Result<String, Error> {
    let uri: http::Uri = url.parse().map_err(|_| Error::Usage("the server isn't a URL: write https://HOST".into()))?;
    // `http::Uri` drops a fragment, so it is looked for in what was written.
    if uri.authority().is_some_and(|a| a.as_str().contains('@')) || uri.query().is_some() || url.contains('#') {
        return Err(Error::Usage(
            "the server's URL has a user, a password, a query or a fragment, which mek doesn't use: write https://HOST".into(),
        ));
    }
    let host = uri.host().unwrap_or_default();
    let loopback = matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]");
    let ok = uri.scheme_str() == Some("https") || (uri.scheme_str() == Some("http") && loopback);
    if !ok {
        return Err(Error::Usage("the server must be https:// unless its host is loopback".into()));
    }
    Ok(url.trim_end_matches('/').to_owned())
}

/// The canonical manifest JSON, matching `mek-server`'s `unpushed::Manifest` (sorted paths, stable field
/// names; the slice-2 contract). `files` and `skipped` are sorted here, so the server and client hash
/// the same bytes. `redacted` marks a change the user reviewed and redacted (#69); the server always
/// reads it, and a client that predates it is the same as `false`.
pub fn canonical_manifest(
    repository: &str,
    base: &str,
    reference: &str,
    worktree: &str,
    redacted: bool,
    files: &[File],
    skipped: &[Skipped],
) -> Value {
    let mut files: Vec<&File> = files.iter().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| action_order(a.action).cmp(&action_order(b.action))));
    let mut skipped: Vec<&Skipped> = skipped.iter().collect();
    skipped.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.reason.cmp(&b.reason)));
    let files = files.iter().map(|f| json!({"path": f.path, "action": f.action.as_str(), "mode": f.mode, "sha256": f.sha256}));
    let skipped = skipped.iter().map(|s| json!({"path": s.path, "reason": s.reason}));
    json!({
        "version": 1,
        "repository": repository,
        "base": base,
        "ref": reference,
        "worktree": worktree,
        "redacted": redacted,
        "files": files.collect::<Vec<_>>(),
        "skipped": skipped.collect::<Vec<_>>(),
    })
}

fn action_order(action: Action) -> u8 {
    match action {
        Action::Delete => 0,
        Action::Upsert => 1,
    }
}

/// Sends the three daemon requests. The real one is [`HttpTransport`]; tests use a fake.
pub trait Transport: Send + Sync {
    fn missing<'a>(&'a self, server: &'a str, hashes: &'a [String], token: &'a str) -> BoxFut<'a, Result<Vec<String>, Error>>;
    fn put_blob<'a>(
        &'a self,
        server: &'a str,
        hash: &'a str,
        repository: &'a str,
        bytes: &'a [u8],
        token: &'a str,
    ) -> BoxFut<'a, Result<(), Error>>;
    fn change<'a>(&'a self, server: &'a str, manifest: &'a Value, token: &'a str) -> BoxFut<'a, Result<(), Error>>;
}

/// The transport over [`HttpClient`], with the bearer token in the `Authorization` header (and never in
/// a log: the client keeps headers out of its `Debug`).
pub struct HttpTransport {
    http: HttpClient,
}

impl HttpTransport {
    pub fn new() -> Result<HttpTransport, Error> {
        Ok(HttpTransport { http: HttpClient::new(ClientOptions::default()).map_err(|e| Error::Usage(e.to_string()))? })
    }

    fn headers(token: &str) -> Vec<(HeaderName, HeaderValue)> {
        let mut auth = HeaderValue::try_from(format!("Bearer {token}")).unwrap_or_else(|_| HeaderValue::from_static("Bearer"));
        auth.set_sensitive(true);
        vec![(AUTHORIZATION, auth)]
    }
}

impl Transport for HttpTransport {
    fn missing<'a>(&'a self, server: &'a str, hashes: &'a [String], token: &'a str) -> BoxFut<'a, Result<Vec<String>, Error>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            struct Answer {
                missing: Vec<String>,
            }
            let body = serde_json::to_vec(&json!({"hashes": hashes})).map_err(|e| Error::Usage(e.to_string()))?;
            let mut headers = Self::headers(token);
            headers.push((CONTENT_TYPE, HeaderValue::from_static("application/json")));
            let answer =
                self.http.send(Method::POST, &format!("{server}/daemon/blobs/missing"), &headers, Some(body.into())).await.map_err(
                    |e| Error::Unreachable { what: "asking for missing blobs", host: server.to_owned(), why: why_unreachable(&e) },
                )?;
            if !answer.status.is_success() {
                return Err(Error::Status { what: "asking for missing blobs", host: server.to_owned(), status: answer.status.as_u16() });
            }
            let answer: Answer = serde_json::from_slice(&answer.body)
                .map_err(|_| Error::Answer { what: "the missing-blob answer", host: server.to_owned() })?;
            Ok(answer.missing)
        })
    }

    fn put_blob<'a>(
        &'a self,
        server: &'a str,
        hash: &'a str,
        repository: &'a str,
        bytes: &'a [u8],
        token: &'a str,
    ) -> BoxFut<'a, Result<(), Error>> {
        Box::pin(async move {
            let url = format!("{server}/daemon/blobs/{hash}?repository={repository}");
            let answer = self
                .http
                .send(Method::POST, &url, &Self::headers(token), Some(bytes.to_vec().into()))
                .await
                .map_err(|e| Error::Unreachable { what: "uploading a blob", host: server.to_owned(), why: why_unreachable(&e) })?;
            if answer.status.is_success() {
                Ok(())
            } else {
                Err(Error::Status { what: "uploading a blob", host: server.to_owned(), status: answer.status.as_u16() })
            }
        })
    }

    fn change<'a>(&'a self, server: &'a str, manifest: &'a Value, token: &'a str) -> BoxFut<'a, Result<(), Error>> {
        Box::pin(async move {
            let body = serde_json::to_vec(manifest).map_err(|e| Error::Usage(e.to_string()))?;
            let mut headers = Self::headers(token);
            headers.push((CONTENT_TYPE, HeaderValue::from_static("application/json")));
            let answer = self
                .http
                .send(Method::POST, &format!("{server}/daemon/changes"), &headers, Some(body.into()))
                .await
                .map_err(|e| Error::Unreachable { what: "recording the change", host: server.to_owned(), why: why_unreachable(&e) })?;
            if answer.status.is_success() {
                Ok(())
            } else {
                Err(Error::Status { what: "recording the change", host: server.to_owned(), status: answer.status.as_u16() })
            }
        })
    }
}

/// Runs `git args` in `worktree`, returning its stdout. A failure is an error naming the command, never
/// a path a stranger chose.
#[expect(
    clippy::disallowed_methods,
    reason = "git is the only way to read a worktree's tracked changes; each daemon step runs a few, not one per request"
)]
fn git(worktree: &Path, args: &[&str]) -> Result<Vec<u8>, Error> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(worktree)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| Error::Usage(format!("running git: {e}")))?;
    if !out.status.success() {
        // Only this cause is read from what git says: the rest of it may quote a remote's URL.
        if String::from_utf8_lossy(&out.stderr).contains("not a git repository") {
            return Err(Error::Usage("not in a git repository: run this in a clone".into()));
        }
        return Err(Error::Usage(format!("git {} failed", args.join(" "))));
    }
    Ok(out.stdout)
}

pub(crate) fn git_text(worktree: &Path, args: &[&str]) -> Result<String, Error> {
    let out = git(worktree, args)?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

/// The newest commit of `worktree`'s branch that its remote has: the merge base of `HEAD` with the branch's upstream,
/// else with the remote's default branch (`origin/HEAD`, else `origin/main` or `origin/master`, which a clone made by
/// `git clone --no-checkout` or a fetch of one branch may have alone). What a box run's overlay is over, so the machine can fetch
/// it from GitHub (`mek box run`, #278).
pub fn pushed_base(worktree: &Path) -> Result<String, Error> {
    for upstream in
        ["@{upstream}", "refs/remotes/upstream/HEAD", "refs/remotes/origin/HEAD", "refs/remotes/origin/main", "refs/remotes/origin/master"]
    {
        if git(worktree, &["rev-parse", "--verify", "--quiet", upstream]).is_ok() {
            let base = git_text(worktree, &["merge-base", "HEAD", upstream])?;
            if !base.is_empty() {
                return Ok(base);
            }
        }
    }
    Err(Error::Usage("no upstream branch and no origin/HEAD to start from: push the branch, or name a commit with --base".into()))
}

/// Counts the NUL-separated entries in `out`.
fn count_entries(out: &[u8]) -> usize {
    out.split(|b| *b == 0).filter(|part| !part.is_empty()).count()
}

/// The stable worktree id: SHA-256 hex of the canonical path, so the path itself never leaves the
/// machine.
pub fn worktree_id(worktree: &Path) -> Result<String, Error> {
    let canonical = std::fs::canonicalize(worktree).map_err(|e| Error::Usage(format!("the worktree isn't readable: {e}")))?;
    Ok(hex(&sha256(canonical.as_os_str().as_encoded_bytes())))
}

/// The repository as `owner/name`, from the git remote: `upstream`, else `origin`, else the only one.
pub fn remote_repo(worktree: &Path) -> Result<String, Error> {
    let url = remote_url(worktree)?;
    // The URL isn't quoted: it may hold a token.
    repo_from_url(&url).ok_or_else(|| Error::Usage("the git remote's URL doesn't name an OWNER/NAME: set --repo OWNER/NAME".into()))
}

/// Whether the remote that [`remote_repo`] reads is on GitHub. An ssh alias for it isn't known to be. This finds a mix-up
/// of hosts; it doesn't make a checkout's code safe to build.
pub fn remote_is_github(worktree: &Path) -> Result<bool, Error> {
    let url = remote_url(worktree)?;
    let github = |host: &str| ["github.com", "www.github.com", "ssh.github.com"].iter().any(|g| host.eq_ignore_ascii_case(g));
    Ok(host_from_url(&url).is_some_and(github))
}

fn remote_url(worktree: &Path) -> Result<String, Error> {
    let remotes = git_text(worktree, &["remote"])?;
    let names: Vec<&str> = remotes.lines().collect();
    let pick = names
        .iter()
        .find(|n| **n == "upstream")
        .or_else(|| names.iter().find(|n| **n == "origin"))
        .copied()
        .or_else(|| (names.len() == 1).then(|| names[0]));
    let Some(name) = pick else {
        return Err(Error::Usage("no git remote, and --repo wasn't given; set --repo OWNER/NAME".into()));
    };
    git_text(worktree, &["remote", "get-url", name])
}

/// The host of a remote URL, without a user or a port. Git reads `git@host:path` up to the first colon. None for a URL
/// whose host git may read in another way: it ends the host at a `?` or `#`, and decodes `%2F`.
fn host_from_url(url: &str) -> Option<&str> {
    let authority = match url.split_once("://") {
        Some((_, rest)) => rest.split('/').next()?,
        None => url.split_once(':')?.0,
    };
    if !authority.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-:@".contains(&b)) {
        return None;
    }
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = host.split_once(':').map_or(host, |(host, _)| host);
    (!host.is_empty()).then_some(host)
}

/// Reads `owner/name` from a remote URL, in any form git takes.
fn repo_from_url(url: &str) -> Option<String> {
    let path = if let Some((_, rest)) = url.split_once("://") {
        rest.split_once('/').map(|(_, path)| path)?
    } else {
        // git@host:owner/name.git
        url.split_once(':')?.1
    };
    let path = path.trim_start_matches('/').trim_end_matches('/').strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.rsplit_once('/')?;
    if owner.is_empty() || name.is_empty() || owner.contains('/') {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

/// Scans `worktree`: the tracked changes against the newest commit its remote has, committed or not, and only the
/// counts of what is left out. mek judges them on a commit GitHub has (#45). Without such a commit, against `HEAD`.
pub fn scan(worktree: &Path) -> Result<Scan, Error> {
    scan_against(worktree, pushed_base(worktree).as_deref().unwrap_or("HEAD"))
}

/// Scans `worktree` against commit `base`: every tracked file that differs from it, committed or not, and only the
/// counts of what is left out. A box run's overlay is over a commit GitHub has (`mek box run`, #278), which `HEAD`
/// may not be yet.
pub fn scan_against(worktree: &Path, base: &str) -> Result<Scan, Error> {
    if base.starts_with('-') {
        return Err(Error::Usage(format!("not a commit: {base}")));
    }
    let base = git_text(worktree, &["rev-parse", "--verify", &format!("{base}^{{commit}}")])?;
    if base.len() != 40 || !base.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(Error::Usage(format!("HEAD is not a 40-digit commit id: {base}")));
    }
    // The daemon also verifies the base is a commit in the repository.
    let _ = git(worktree, &["cat-file", "-e", &format!("{base}^{{commit}}")])?;
    // A detached `HEAD` (a worktree checked out at a commit) has no branch: `symbolic-ref` fails there.
    let reference = {
        let branch = git_text(worktree, &["symbolic-ref", "--quiet", "--short", "HEAD"]).unwrap_or_default();
        if branch.is_empty() { "HEAD".to_owned() } else { branch }
    };

    // Only tracked changes against the base; renames come as delete(old) + upsert(new).
    let diff = git(worktree, &["diff", "--name-status", "-z", "--find-renames", &base])?;
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    let mut parts = diff.split(|b| *b == 0);
    while let Some(status) = parts.next() {
        if status.is_empty() {
            break;
        }
        let status = String::from_utf8_lossy(status).into_owned();
        if status.starts_with('R') || status.starts_with('C') {
            let (Some(old), Some(new)) = (parts.next(), parts.next()) else { break };
            files.push(File { path: lossy(old), action: Action::Delete, mode: None, sha256: None, content: None });
            push_upsert(worktree, &lossy(new), &mut files, &mut skipped);
        } else {
            let Some(path) = parts.next() else { break };
            match status.chars().next() {
                Some('D') => files.push(File { path: lossy(path), action: Action::Delete, mode: None, sha256: None, content: None }),
                _ => push_upsert(worktree, &lossy(path), &mut files, &mut skipped),
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| action_order(a.action).cmp(&action_order(b.action))));
    skipped.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.reason.cmp(&b.reason)));

    let untracked = count_entries(&git(worktree, &["ls-files", "--others", "--exclude-standard", "-z"])?);
    let ignored = count_entries(&git(worktree, &["ls-files", "--others", "--ignored", "--exclude-standard", "-z"])?);

    Ok(Scan { base, reference, files, skipped, untracked, ignored })
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Reads a tracked file's content and mode into an upsert, or records it as skipped with a reason.
fn push_upsert(worktree: &Path, path: &str, files: &mut Vec<File>, skipped: &mut Vec<Skipped>) {
    let full = worktree.join(path);
    let meta = match std::fs::symlink_metadata(&full) {
        Ok(meta) => meta,
        Err(e) => {
            skipped.push(Skipped { path: path.to_owned(), reason: format!("unreadable: {e}") });
            return;
        }
    };
    if meta.file_type().is_symlink() {
        match std::fs::read_link(&full) {
            Ok(target) => {
                let content = target.as_os_str().as_encoded_bytes().to_vec();
                files.push(File {
                    path: path.to_owned(),
                    action: Action::Upsert,
                    mode: Some("120000"),
                    sha256: Some(hex(&sha256(&content))),
                    content: Some(content),
                });
            }
            Err(e) => skipped.push(Skipped { path: path.to_owned(), reason: format!("unreadable: {e}") }),
        }
        return;
    }
    if !meta.is_file() {
        skipped.push(Skipped { path: path.to_owned(), reason: "not a regular file (a directory or submodule)".into() });
        return;
    }
    // Check the size before reading, so a huge tracked file is skipped without being loaded whole.
    if meta.len() > u64::try_from(MAX_BLOB).unwrap_or(u64::MAX) {
        skipped.push(Skipped { path: path.to_owned(), reason: "over 4 MiB".into() });
        return;
    }
    match std::fs::read(&full) {
        Ok(content) if content.len() > MAX_BLOB => skipped.push(Skipped { path: path.to_owned(), reason: "over 4 MiB".into() }),
        Ok(content) => {
            let mode = if is_executable(&meta) { "100755" } else { "100644" };
            files.push(File {
                path: path.to_owned(),
                action: Action::Upsert,
                mode: Some(mode),
                sha256: Some(hex(&sha256(&content))),
                content: Some(content),
            });
        }
        Err(e) => skipped.push(Skipped { path: path.to_owned(), reason: format!("unreadable: {e}") }),
    }
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

/// What one step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The change was sent.
    Sent,
    /// Nothing changed since the last step, or the same held change was already reported.
    Unchanged,
    /// A finding, or a scan that failed: nothing was sent; the safe report is on stderr.
    Held,
}

/// The safe findings of one change: report JSON v1 lines, and whether a path or ref itself holds one
/// (which the user can only fix by renaming, never by redacting content).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Findings {
    /// One report JSON v1 per scanned input that had a finding, each with a safe source label.
    pub reports: Vec<String>,
    /// A path or the ref string itself had a finding.
    pub in_name: bool,
}

/// The daemon: scans `worktree` on each poll and sends each new manifest, hashes first, then only the
/// blobs the server lacks. The sleeper is injected so tests drive time without waiting.
pub struct Daemon {
    pub transport: Arc<dyn Transport>,
    pub server: String,
    pub token: String,
    pub repository: String,
    pub worktree: PathBuf,
    pub worktree_id: String,
    pub poll: Duration,
    pub once: bool,
    /// Send a change whose working tree is already redacted, marking the manifest `redacted: true`.
    pub send_redacted: bool,
    /// erk's known-secret store; `None`: only the built-in detectors.
    pub known: Option<erk_store::Store>,
    pub sleeper: Arc<dyn Sleep>,
}

impl Daemon {
    /// The canonical manifest for `scan`, and its SHA-256 (the replay key). `redacted` is the
    /// `--send-redacted` marker: the change's content was reviewed and redacted by the user.
    pub fn manifest(&self, scan: &Scan, redacted: bool) -> (Value, [u8; 32]) {
        let manifest =
            canonical_manifest(&self.repository, &scan.base, &scan.reference, &self.worktree_id, redacted, &scan.files, &scan.skipped);
        let hash = sha256(&serde_json::to_vec(&manifest).expect("a JSON value serializes"));
        (manifest, hash)
    }

    /// A scanner for one change: erk's built-ins, plus the enrolled known secrets when a store was
    /// opened. One scanner is one run: it is never kept across changes or shared.
    fn scanner(&self) -> Result<erk_scan::Scanner, String> {
        let mut detectors = erk_scan::builtin();
        if let Some(store) = &self.known {
            detectors.push(Box::new(store.matcher().map_err(|e| e.to_string())?));
        }
        Ok(erk_scan::Scanner::new(detectors))
    }

    /// Scans every upsert's content and the manifest's path and ref strings of `scan`. The reports
    /// name each input by a redacted label, so neither a secret nor a path holding one is printed.
    /// `Err` is a safe scan-error message: the change is held, never sent partly scanned.
    pub fn findings(&self, scan: &Scan) -> Result<Findings, String> {
        let scanner = self.scanner()?;
        let mut findings = Findings::default();
        for file in &scan.files {
            let path = scanner.scan(file.path.as_bytes()).map_err(|e| format!("couldn't scan a path: {e}"))?;
            let safe_path = String::from_utf8_lossy(&path.redacted).into_owned();
            if !path.report.is_empty() {
                findings.in_name = true;
                findings.reports.push(path.report.to_json(Some(&format!("{safe_path} (path)"))));
            }
            if file.action != Action::Upsert {
                continue;
            }
            let content = file.content.as_deref().unwrap_or_default();
            let content = scanner.scan(content).map_err(|e| format!("couldn't scan {safe_path}: {e}"))?;
            if !content.report.is_empty() {
                findings.reports.push(content.report.to_json(Some(&safe_path)));
            }
        }
        let reference = scanner.scan(scan.reference.as_bytes()).map_err(|e| format!("couldn't scan the ref: {e}"))?;
        if !reference.report.is_empty() {
            findings.in_name = true;
            let safe = String::from_utf8_lossy(&reference.redacted).into_owned();
            findings.reports.push(reference.report.to_json(Some(&format!("{safe} (ref)"))));
        }
        Ok(findings)
    }

    /// Says what was held and what to do about it, from the safe report only.
    fn held(findings: &Findings) {
        for report in &findings.reports {
            eprintln!("held: {report}");
        }
        if findings.in_name {
            eprintln!("held: a path or ref has a possible secret in its name; rename it (redaction can't fix a name)");
        }
        eprintln!("held: nothing was sent. Redact the working tree (for example with `erk redact`), then run again with --send-redacted");
    }

    /// Sends one scan: announce the hashes, upload only the missing blobs, then record the manifest.
    pub async fn send(&self, scan: &Scan, manifest: &Value) -> Result<(), Error> {
        let upserts: Vec<(&File, &str)> =
            scan.files.iter().filter(|f| f.action == Action::Upsert).map(|f| (f, f.sha256.as_deref().unwrap_or_default())).collect();
        let hashes: Vec<String> = upserts.iter().map(|(_, hash)| (*hash).to_owned()).collect();
        let missing = self.transport.missing(&self.server, &hashes, &self.token).await?;
        let missing: BTreeSet<&str> = missing.iter().map(String::as_str).collect();
        for (file, hash) in &upserts {
            if missing.contains(hash) {
                let content = file.content.as_deref().unwrap_or_default();
                self.transport.put_blob(&self.server, hash, &self.repository, content, &self.token).await?;
            }
        }
        self.transport.change(&self.server, manifest, &self.token).await?;
        Ok(())
    }

    /// Scans once and, if the manifest has changed since `last`, either sends it or holds it. A held
    /// change is remembered like a sent one, so the poll loop reports it once, not every poll.
    pub async fn step(&self, last: &mut Option<[u8; 32]>) -> Result<(Step, Scan), Error> {
        let scan = scan(&self.worktree)?;
        let (manifest, hash) = self.manifest(&scan, self.send_redacted);
        if *last == Some(hash) {
            return Ok((Step::Unchanged, scan));
        }
        match self.findings(&scan) {
            Ok(findings) if findings.reports.is_empty() => {}
            Ok(findings) => {
                if self.send_redacted {
                    Self::held(&findings);
                    return Err(Error::Usage(
                        "--send-redacted sends only a redacted tree, and a finding is still there: redact it first".into(),
                    ));
                }
                Self::held(&findings);
                *last = Some(hash);
                return Ok((Step::Held, scan));
            }
            Err(reason) => {
                if self.send_redacted {
                    return Err(Error::Usage(format!("{reason}; nothing was sent")));
                }
                eprintln!("held: {reason}; nothing was sent");
                *last = Some(hash);
                return Ok((Step::Held, scan));
            }
        }
        self.send(&scan, &manifest).await?;
        *last = Some(hash);
        Ok((Step::Sent, scan))
    }

    /// Scans and sends until `--once`, or forever: a manifest that hasn't changed isn't sent again.
    /// With `--once`, a held change is reported as held, not as a failure: the caller decides.
    pub async fn run(&self) -> Result<Step, Error> {
        let mut last: Option<[u8; 32]> = None;
        loop {
            let (step, scan) = self.step(&mut last).await?;
            if step == Step::Sent {
                eprintln!(
                    "sent {} change: {} files, {} skipped; {} untracked and {} ignored left out",
                    self.repository,
                    scan.files.len(),
                    scan.skipped.len(),
                    scan.untracked,
                    scan.ignored,
                );
            }
            if self.once {
                return Ok(step);
            }
            self.sleeper.sleep_for(self.poll).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_core::clock::lock;
    use mek_core::retry::Instant;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[test]
    fn a_remotes_host_is_read_in_any_form_git_takes() {
        for (url, host) in [
            ("https://github.com/acme/widgets.git", Some("github.com")),
            ("https://user@GitHub.com/acme/widgets", Some("GitHub.com")),
            ("ssh://git@github.com:22/acme/widgets.git", Some("github.com")),
            ("git@github.com:acme/widgets.git", Some("github.com")),
            ("https://github.com@elsewhere.example/acme/widgets", Some("elsewhere.example")),
            ("https://elsewhere.example/github.com/widgets", Some("elsewhere.example")),
            ("ssh://git@ssh.github.com:443/acme/widgets.git", Some("ssh.github.com")),
            // Git connects to elsewhere.example for each of these.
            ("https://elsewhere.example?@github.com/acme/widgets", None),
            ("https://elsewhere.example#@github.com/acme/widgets", None),
            ("ssh://elsewhere.example%2Fx@github.com/acme/widgets", None),
            ("/srv/git/widgets.git", None),
            ("file:///srv/git/widgets.git", None),
        ] {
            assert_eq!(host_from_url(url), host, "{url}");
        }
    }

    /// A transport that records what was sent and answers `missing` from a script.
    #[derive(Default)]
    struct Fake {
        missing: Mutex<VecDeque<Vec<String>>>,
        missing_asked: Mutex<Vec<Vec<String>>>,
        put_blobs: Mutex<Vec<(String, String, Vec<u8>)>>,
        changes: Mutex<Vec<Value>>,
        /// With a clock: the fake time of each recorded change.
        clock: Option<mek_core::clock::Fake>,
        stamps: Mutex<Vec<std::time::Instant>>,
    }

    impl Fake {
        fn missing_answer(&self, answer: Vec<String>) -> &Self {
            lock(&self.missing).push_back(answer);
            self
        }

        /// Every request the fake was asked to send, in any form.
        fn calls(&self) -> usize {
            lock(&self.missing_asked).len() + lock(&self.put_blobs).len() + lock(&self.changes).len()
        }
    }

    impl Transport for Fake {
        fn missing<'a>(&'a self, _server: &'a str, hashes: &'a [String], _token: &'a str) -> BoxFut<'a, Result<Vec<String>, Error>> {
            let answer = lock(&self.missing).pop_front().unwrap_or_else(|| hashes.to_vec());
            lock(&self.missing_asked).push(hashes.to_vec());
            Box::pin(async move { Ok(answer) })
        }

        fn put_blob<'a>(
            &'a self,
            _server: &'a str,
            hash: &'a str,
            repository: &'a str,
            bytes: &'a [u8],
            _token: &'a str,
        ) -> BoxFut<'a, Result<(), Error>> {
            lock(&self.put_blobs).push((hash.to_owned(), repository.to_owned(), bytes.to_vec()));
            Box::pin(async move { Ok(()) })
        }

        fn change<'a>(&'a self, _server: &'a str, manifest: &'a Value, _token: &'a str) -> BoxFut<'a, Result<(), Error>> {
            lock(&self.changes).push(manifest.clone());
            if let Some(clock) = &self.clock {
                lock(&self.stamps).push(mek_core::clock::Clock::now(clock));
            }
            Box::pin(async move { Ok(()) })
        }
    }

    /// A git repository in a scratch directory, with an initial commit of `files`.
    fn repo(tag: &str, files: &[(&str, &str)]) -> mek_testkit::Scratch {
        let s = mek_testkit::Scratch::new(tag);
        git(&s, &["init", "-q"]);
        git(&s, &["config", "user.email", "t@example.com"]);
        git(&s, &["config", "user.name", "t"]);
        git(&s, &["config", "commit.gpgsign", "false"]);
        git(&s, &["remote", "add", "origin", "https://github.com/o/r.git"]);
        for (name, content) in files {
            std::fs::write(s.join(name), content).expect("write");
        }
        git(&s, &["add", "."]);
        git(&s, &["commit", "-q", "-m", "initial"]);
        s
    }

    fn git(scratch: &std::path::Path, args: &[&str]) -> String {
        #[expect(clippy::disallowed_methods, reason = "the tests build scratch git repositories to scan")]
        let out = std::process::Command::new("git").args(args).current_dir(scratch).output().expect("git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn daemon(scratch: &std::path::Path, transport: Arc<Fake>) -> Daemon {
        Daemon {
            transport,
            server: "https://mek.fly.dev".into(),
            token: "secret".into(),
            repository: "o/r".into(),
            worktree: scratch.to_path_buf(),
            worktree_id: "a".repeat(64),
            poll: Duration::from_millis(250),
            once: false,
            send_redacted: false,
            known: None,
            sleeper: Arc::new(Instant::default()),
        }
    }

    fn actions(files: &[File]) -> Vec<(&str, &str)> {
        files.iter().map(|f| (f.path.as_str(), if f.action == Action::Upsert { "upsert" } else { "delete" })).collect()
    }

    #[test]
    fn scan_reports_modified_added_deleted_and_renamed() {
        let s = repo("scan-kinds", &[("a", "a1"), ("b", "b1"), ("d", "d1")]);
        std::fs::write(s.join("a"), "a2").expect("modify a");
        std::fs::write(s.join("c"), "c1").expect("new c");
        git(&s, &["add", "c"]);
        std::fs::remove_file(s.join("b")).expect("delete b");
        git(&s, &["add", "b"]);
        git(&s, &["mv", "d", "e"]);

        let scan = scan(&s).expect("scan");
        let mut got = actions(&scan.files);
        got.sort_unstable();
        assert_eq!(got, [("a", "upsert"), ("b", "delete"), ("c", "upsert"), ("d", "delete"), ("e", "upsert")]);
    }

    /// mek judges the change on a commit GitHub has, so a commit that isn't pushed is part of the change (#45).
    #[test]
    fn scan_is_against_the_newest_pushed_commit() {
        let s = repo("scan-pushed", &[("a", "a1"), ("b", "b1")]);
        let pushed = git(&s, &["rev-parse", "HEAD"]);
        git(&s, &["update-ref", "refs/remotes/origin/main", &pushed]);
        std::fs::write(s.join("a"), "a2").expect("modify a");
        git(&s, &["commit", "-q", "-am", "not pushed"]);
        std::fs::write(s.join("b"), "b2").expect("modify b");

        let scan = scan(&s).expect("scan");
        assert_eq!(scan.base, pushed);
        assert_eq!(actions(&scan.files), [("a", "upsert"), ("b", "upsert")]);
    }

    #[cfg(unix)]
    #[test]
    fn scan_hashes_exec_bit_and_symlink_target() {
        use std::os::unix::fs::PermissionsExt as _;
        let s = repo("scan-modes", &[("x", "x1")]);
        std::fs::write(s.join("x"), "x2").expect("modify x");
        let mut perms = std::fs::metadata(s.join("x")).expect("meta").permissions();
        perms.set_mode(0o100_755);
        std::fs::set_permissions(s.join("x"), perms).expect("chmod");
        std::os::unix::fs::symlink("target.txt", s.join("l")).expect("symlink");
        git(&s, &["add", "l"]);

        let scan = scan(&s).expect("scan");
        let exec = scan.files.iter().find(|f| f.path == "x").expect("x is there");
        assert_eq!(exec.mode, Some("100755"));
        let link = scan.files.iter().find(|f| f.path == "l").expect("l is there");
        assert_eq!(link.mode, Some("120000"));
        assert_eq!(link.content.as_deref(), Some(&b"target.txt"[..]));
        let target_hash = hex(&sha256(b"target.txt"));
        assert_eq!(link.sha256.as_deref(), Some(target_hash.as_str()));
    }

    #[test]
    fn a_tracked_file_over_the_cap_is_skipped_not_uploaded() {
        let s = repo("scan-large", &[("a", "a1")]);
        let big = vec![b'x'; MAX_BLOB + 1];
        std::fs::write(s.join("big"), &big).expect("big file");
        git(&s, &["add", "big"]);

        let scan = scan(&s).expect("scan");
        assert!(scan.files.iter().all(|f| f.path != "big"), "the big file isn't a blob");
        assert!(scan.skipped.iter().any(|k| k.path == "big" && k.reason.contains("4 MiB")), "{:?}", scan.skipped);
    }

    #[test]
    fn untracked_and_ignored_are_counted_and_never_named() {
        let s = repo("scan-private", &[(".gitignore", "ignored.txt\n"), ("a", "a1")]);
        std::fs::write(s.join("ignored.txt"), "ignored secret").expect("ignored");
        std::fs::write(s.join("secret.txt"), "untracked secret").expect("untracked");

        let scan = scan(&s).expect("scan");
        assert_eq!((scan.untracked, scan.ignored), (1, 1));
        let manifest = canonical_manifest("o/r", &scan.base, &scan.reference, &"a".repeat(64), false, &scan.files, &scan.skipped);
        let text = manifest.to_string();
        assert!(!text.contains("secret.txt") && !text.contains("untracked secret"), "untracked content/name leaked: {text}");
        assert!(!text.contains("ignored.txt") && !text.contains("ignored secret"), "ignored content/name leaked: {text}");
        assert!(scan.files.is_empty(), "no tracked change");
    }

    #[test]
    fn a_detached_worktree_scans_against_the_remotes_branch() {
        let s = repo("scan-detached", &[("a", "a1")]);
        let first = git(&s, &["rev-parse", "HEAD"]);
        // As a fetch of `main` leaves it: `origin/main`, no `origin/HEAD`, and a checkout at a commit.
        git(&s, &["update-ref", "refs/remotes/origin/main", &first]);
        git(&s, &["checkout", "-q", "--detach", &first]);
        std::fs::write(s.join("a"), "a2").expect("modify a");
        let base = pushed_base(&s).expect("a base from origin/main");
        assert_eq!(base, first);
        let scan = scan_against(&s, &base).expect("a detached HEAD scans");
        assert_eq!(actions(&scan.files), [("a", "upsert")]);
    }

    #[test]
    fn a_head_that_isnt_a_commit_is_an_error() {
        let s = mek_testkit::Scratch::new("scan-no-commit");
        git(&s, &["init", "-q"]);
        let error = scan(&s).expect_err("no commit");
        assert!(error.to_string().contains("git"), "{error}");
    }

    #[test]
    fn the_server_must_be_https_unless_loopback() {
        for good in ["https://mek.fly.dev", "http://localhost:8080", "http://127.0.0.1:8080", "http://[::1]:8080"] {
            assert!(server_url(good).is_ok(), "{good}");
        }
        for bad in ["http://mek.fly.dev", "ftp://localhost", "mek.fly.dev", "https://mek.fly.dev/#runs", "https://mek.fly.dev#x"] {
            assert!(server_url(bad).is_err(), "{bad}");
        }
        assert_eq!(server_url("https://mek.fly.dev/").expect("url"), "https://mek.fly.dev");
    }

    #[test]
    fn the_repository_comes_from_the_remote() {
        let s = repo("scan-remote", &[("a", "a1")]);
        assert_eq!(remote_repo(&s).expect("repo"), "o/r");
        git(&s, &["remote", "add", "upstream", "https://github.com/up/repo.git"]);
        assert_eq!(remote_repo(&s).expect("repo"), "up/repo", "upstream wins");
        git(&s, &["remote", "remove", "upstream"]);
        git(&s, &["remote", "remove", "origin"]);
        assert!(remote_repo(&s).is_err(), "no remote");
    }

    #[test]
    fn a_remote_that_names_no_repository_is_not_quoted() {
        let s = repo("scan-remote-token", &[("a", "a1")]);
        git(&s, &["remote", "set-url", "origin", "https://x:secret-token@example.com/only-one-part"]);
        let error = remote_repo(&s).expect_err("no owner").to_string();
        assert!(error.contains("--repo"), "{error}");
        assert!(!error.contains("secret-token"), "{error}");
    }

    #[test]
    fn outside_a_repository_that_is_what_is_said() {
        let s = mek_testkit::Scratch::new("no-repository");
        let error = remote_repo(&s).expect_err("no repository").to_string();
        assert!(error.starts_with("not in a git repository"), "{error}");
    }

    #[tokio::test]
    async fn only_the_missing_blobs_are_uploaded_and_then_the_manifest() {
        let s = repo("send", &[("a", "a1"), ("b", "b1")]);
        std::fs::write(s.join("a"), "a2").expect("modify a");
        std::fs::write(s.join("b"), "b2").expect("modify b");
        let scan = scan(&s).expect("scan");
        let transport = Arc::new(Fake::default());
        // Only a's hash is missing on the server; b is already there.
        let a_hash = scan.files.iter().find(|f| f.path == "a").expect("a").sha256.clone().expect("hash");
        transport.missing_answer(vec![a_hash.clone()]);
        let d = daemon(&s, transport.clone());
        let (manifest, _) = d.manifest(&scan, false);
        d.send(&scan, &manifest).await.expect("send");

        let put = lock(&transport.put_blobs).clone();
        assert_eq!(put.len(), 1, "only the missing blob is uploaded");
        assert_eq!(put[0].0, a_hash);
        assert_eq!(put[0].1, "o/r", "the blob names its repository");
        assert_eq!(lock(&transport.changes).len(), 1, "the manifest is recorded last");
        assert_eq!(lock(&transport.missing_asked).len(), 1);
    }

    #[tokio::test]
    async fn an_unchanged_manifest_is_not_sent_again() {
        let s = repo("replay", &[("a", "a1")]);
        std::fs::write(s.join("a"), "a2").expect("modify a");
        let transport = Arc::new(Fake::default());
        let d = daemon(&s, transport.clone());
        let mut last = None;
        assert_eq!(d.step(&mut last).await.expect("step").0, Step::Sent, "the first scan sends");
        assert_eq!(d.step(&mut last).await.expect("step").0, Step::Unchanged, "the same manifest isn't sent again");
        assert_eq!(lock(&transport.changes).len(), 1);
        // An edit changes the content, so it sends again.
        std::fs::write(s.join("a"), "a3").expect("edit again");
        assert_eq!(d.step(&mut last).await.expect("step").0, Step::Sent, "a content change sends a new manifest");
        assert_eq!(lock(&transport.changes).len(), 2);
    }

    /// A fake provider key, made at run time so no key of any shape is written in the source.
    fn fake_key() -> String {
        const BODY: &str = "aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dF3hJ5kL7";
        format!("ghp_{}", &BODY[..36])
    }

    /// A transcript-shaped file holding `key`, as an agent's session log would.
    fn transcript(key: &str) -> String {
        format!("{{\"role\":\"assistant\",\"content\":\"here it is: {key}\"}}\n")
    }

    #[test]
    fn the_fake_key_is_actually_found() {
        let key = fake_key();
        let scan = erk_scan::Scanner::default().scan(transcript(&key).as_bytes()).expect("scans");
        assert!(!scan.report.is_empty(), "the fixture must be a finding, or the hold tests prove nothing");
        let report = scan.report.to_json(Some("t.jsonl"));
        assert!(!report.contains(&key), "the report never holds the key: {report}");
        assert!(report.contains("[ERK:"), "a placeholder names it: {report}");
    }

    #[tokio::test]
    async fn a_finding_holds_the_change_and_sends_nothing() {
        let s = repo("held", &[("a", "a1")]);
        let key = fake_key();
        std::fs::write(s.join("t.jsonl"), transcript(&key)).expect("a transcript-shaped file");
        git(&s, &["add", "t.jsonl"]);
        let transport = Arc::new(Fake::default());
        let d = daemon(&s, transport.clone());
        let mut last = None;
        assert_eq!(d.step(&mut last).await.expect("step").0, Step::Held);
        assert_eq!(transport.calls(), 0, "nothing at all reaches the server");
        assert_eq!(d.step(&mut last).await.expect("step").0, Step::Unchanged, "the hold isn't reported every poll");

        let scan = scan(&s).expect("scan");
        let findings = d.findings(&scan).expect("findings");
        assert!(!findings.in_name);
        let reports: Vec<Value> = findings.reports.iter().map(|r| serde_json::from_str(r).expect("report JSON")).collect();
        let report = reports.iter().find(|r| r["source"] == "t.jsonl").unwrap_or_else(|| panic!("a report for the file: {reports:?}"));
        assert_eq!(report["version"], 1);
        assert_eq!(report["count"], report["findings"].as_array().expect("findings").len());
        let mut keys: Vec<&String> = report.as_object().expect("object").keys().collect();
        keys.sort();
        assert_eq!(keys, ["count", "findings", "source", "version"], "exactly the v1 keys");
        assert!(report["findings"].as_array().expect("findings").iter().any(|f| f["kind"] == "github-pat"), "{report}");
        let all = findings.reports.join("\n");
        assert!(!all.contains(&key), "no report holds the key: {all}");
    }

    #[tokio::test]
    async fn send_redacted_refuses_while_a_finding_remains() {
        let s = repo("refuse", &[("a", "a1")]);
        let key = fake_key();
        std::fs::write(s.join("t.jsonl"), transcript(&key)).expect("a transcript-shaped file");
        git(&s, &["add", "t.jsonl"]);
        let transport = Arc::new(Fake::default());
        let d = Daemon { send_redacted: true, ..daemon(&s, transport.clone()) };
        let mut last = None;
        assert!(d.step(&mut last).await.is_err(), "the key is still there, so it refuses");
        assert_eq!(transport.calls(), 0, "a refusal sends nothing");
    }

    #[tokio::test]
    async fn send_redacted_sends_the_redacted_tree_unchanged_and_marks_the_manifest() {
        let s = repo("redacted", &[("a", "a1")]);
        let key = fake_key();
        std::fs::write(s.join("t.jsonl"), transcript(&key)).expect("a transcript-shaped file");
        git(&s, &["add", "t.jsonl"]);
        let transport = Arc::new(Fake::default());
        let d = daemon(&s, transport.clone());
        let mut last = None;
        assert_eq!(d.step(&mut last).await.expect("a hold").0, Step::Held);
        let findings = d.findings(&scan(&s).expect("scan")).expect("findings");
        let placeholder = findings
            .reports
            .iter()
            .find_map(|report| {
                let report: Value = serde_json::from_str(report).expect("report");
                report["findings"].as_array()?.iter().find_map(|f| f["placeholder"].as_str().map(str::to_owned))
            })
            .expect("a placeholder to redact with");

        // The user applies the same redaction to the working tree, then says so.
        let redacted = transcript(&key).replace(&key, &placeholder);
        std::fs::write(s.join("t.jsonl"), &redacted).expect("redacted in place");
        let d = Daemon { send_redacted: true, ..daemon(&s, transport.clone()) };
        let mut last = None;
        assert_eq!(d.step(&mut last).await.expect("step").0, Step::Sent);

        let changes = lock(&transport.changes).clone();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["redacted"], true, "the manifest says the user reviewed it");
        let put = lock(&transport.put_blobs).clone();
        assert_eq!(put.len(), 1);
        assert_eq!(put[0].2, redacted.as_bytes(), "the working tree's bytes, not a rewrite");
        assert_eq!(put[0].0, hex(&sha256(redacted.as_bytes())), "the hash matches those bytes");
        assert!(!String::from_utf8_lossy(&put[0].2).contains(&key), "the key never left");
    }

    #[tokio::test]
    async fn a_finding_in_a_path_is_held_and_refused_even_when_sending_redacted() {
        let s = repo("path-name", &[("a", "a1")]);
        let name = format!("{}.jsonl", fake_key());
        std::fs::write(s.join(&name), "nothing secret here\n").expect("a file with a secret in its name");
        git(&s, &["add", &name]);
        let transport = Arc::new(Fake::default());
        let d = daemon(&s, transport.clone());
        let mut last = None;
        assert_eq!(d.step(&mut last).await.expect("step").0, Step::Held);
        assert_eq!(transport.calls(), 0);
        let findings = d.findings(&scan(&s).expect("scan")).expect("findings");
        assert!(findings.in_name, "a path finding is named as one");
        assert!(findings.reports.iter().all(|r| !r.contains("ghp_")), "no report holds the path's key: {findings:?}");
        assert!(findings.reports.iter().any(|r| r.contains("(path)")), "{findings:?}");

        let d = Daemon { send_redacted: true, ..daemon(&s, transport.clone()) };
        let mut last = None;
        assert!(d.step(&mut last).await.is_err(), "a path can't be redacted, so it refuses");
        assert_eq!(transport.calls(), 0);
    }

    #[tokio::test]
    async fn a_known_secret_store_adds_a_detector_and_holds_what_the_builtins_miss() {
        let state = mek_testkit::Scratch::new("erk-state");
        let secret = "abcdefabcdefabcdefabcdef";
        erk_store::Store::open(state.join("known.json"), state.join("key"))
            .expect("open the store")
            .add("test", secret.as_bytes())
            .expect("enroll");

        let s = repo("known", &[("a", "a1")]);
        std::fs::write(s.join("a"), format!("value {secret}\n")).expect("write the known secret");

        // Without the store, the built-in detectors don't know this secret: it sends.
        let transport = Arc::new(Fake::default());
        let plain = daemon(&s, transport.clone());
        let mut last = None;
        assert_eq!(plain.step(&mut last).await.expect("step").0, Step::Sent, "the builtins don't know it");

        // With it, the matcher is one more detector, and a still-finding scan refuses.
        let transport = Arc::new(Fake::default());
        let known = Daemon {
            known: Some(erk_store::Store::open(state.join("known.json"), state.join("key")).expect("reopen")),
            ..daemon(&s, transport.clone())
        };
        let mut last = None;
        assert_eq!(known.step(&mut last).await.expect("step").0, Step::Held);
        assert_eq!(transport.calls(), 0);
        let refused = Daemon { send_redacted: true, ..known };
        let mut last = None;
        assert!(refused.step(&mut last).await.is_err());
        assert_eq!(transport.calls(), 0);
    }

    /// The world the daemon sleeps in: a sleep edits the file once (at the start of the first poll
    /// interval, the worst case for the wait that follows), then moves the fake clock by what was asked
    /// and yields, so nothing here really waits.
    struct World {
        clock: mek_core::clock::Fake,
        file: PathBuf,
        edited_at: Mutex<Option<std::time::Instant>>,
    }

    impl mek_core::retry::Sleeper for World {
        fn sleep(&self, d: Duration) -> impl std::future::Future<Output = ()> + Send {
            let first = lock(&self.edited_at).is_none();
            if first {
                std::fs::write(&self.file, "a2").expect("edit a");
                *lock(&self.edited_at) = Some(mek_core::clock::Clock::now(&self.clock));
            }
            self.clock.advance(d);
            tokio::task::yield_now()
        }
    }

    /// Lets the daemon's task run between the test's checks, without waiting.
    struct Yield;

    impl mek_core::retry::Sleeper for Yield {
        fn sleep(&self, _: Duration) -> impl std::future::Future<Output = ()> + Send {
            tokio::task::yield_now()
        }
    }

    /// #44 done-when: an edit in a watched worktree reaches the server within a second. Time is the
    /// fake clock's: the edit lands at the start of a poll interval, and the change is recorded no more
    /// than one poll later (scan and send cost nothing on the fake). The real wall time is only the
    /// generous cap on the wait for the event (docs/timing-tests.md).
    #[tokio::test]
    async fn an_edit_reaches_the_server_within_a_second_on_the_fake_clock() {
        let s = repo("latency", &[("a", "a1")]);
        let clock = mek_core::clock::Fake::default();
        let transport = Arc::new(Fake { clock: Some(clock.clone()), ..Fake::default() });
        let world = Arc::new(World { clock, file: s.join("a"), edited_at: Mutex::new(None) });
        let mut d = daemon(&s, transport.clone());
        d.sleeper = world.clone();
        let poll = d.poll;
        let seen = mek_core::wait::until(
            &mek_core::clock::System,
            &Yield,
            "the edit's change reaching the server",
            mek_core::wait::Budget::TEST,
            || (lock(&transport.changes).len() >= 2).then_some(()),
        );
        tokio::select! {
            r = d.run() => panic!("the daemon stopped: {r:?}"),
            r = seen => r.expect("the change reached the server"),
        }
        let edited = lock(&world.edited_at).expect("the edit happened");
        let sent = *lock(&transport.stamps).get(1).expect("a second change");
        let latency = sent.saturating_duration_since(edited);
        assert!(latency <= poll, "the change took {latency:?}, more than one poll ({poll:?})");
        assert!(poll < Duration::from_secs(1), "a poll interval that long can't meet the one-second goal");
        assert!(lock(&transport.put_blobs).iter().any(|(_, _, bytes)| bytes == b"a2"), "the edited file's blob was uploaded");
    }
}
