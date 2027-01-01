//! `mek hook`: the agent harness's hooks that record each edit for mek's provenance log
//! (docs/verification/provenance.md, steps 1 and 2).
//!
//! - `pre` runs before a file-editing tool call: it keeps the file's SHA-256 (or that it doesn't
//!   exist), under the tool call's id, in the git directory.
//! - `post` runs after it: it reads that hash and the file's new one, signs the record with the user's
//!   key and sends it to mek at once. A record mek can't take now waits in a spool, sent before the next.
//!
//! A hook never blocks the agent: every failure is a warning on stderr and exit 0. Its records are
//! the user's own claims, signed with the user's key; mek counts an edit as the agent's only with a
//! provider proof, which `post` attaches when reseetz has left one for the tool call
//! (`<git dir>/mek-provenance/proofs/<tool_use_id>`, base64). The input is Claude Code's hook JSON
//! (`tool_name`, `tool_use_id`, `tool_input.file_path`, `cwd`); only a single file's tools are recorded.

use crate::daemon::git_text;
use crate::error::{Error, why_unreachable};
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderValue, Method};
use mek_client::{ClientOptions, HttpClient};
use mek_provenance::key::SigningKey;
use mek_provenance::record::{Edit, Signed};
use mek_provenance::{hex, sha256};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// The tools whose single-file edits are recorded.
pub const TOOLS: [&str; 4] = ["Edit", "MultiEdit", "NotebookEdit", "Write"];

/// What a hook reads from stdin, as Claude Code sends it; other fields are ignored.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Input {
    pub tool_name: String,
    pub tool_use_id: String,
    #[serde(default)]
    pub tool_input: ToolInput,
    pub cwd: PathBuf,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct ToolInput {
    #[serde(default)]
    pub file_path: Option<PathBuf>,
    #[serde(default)]
    pub notebook_path: Option<PathBuf>,
}

impl Input {
    /// Reads the hook's JSON; `None` for a tool call that isn't one file's edit.
    pub fn parse(json: &[u8]) -> Result<Option<Input>, Error> {
        let input: Input =
            serde_json::from_slice(json).map_err(|e| Error::Usage(format!("the hook input isn't Claude Code's hook JSON: {e}")))?;
        let has_file = input.tool_input.file_path.is_some() || input.tool_input.notebook_path.is_some();
        Ok((TOOLS.contains(&input.tool_name.as_str()) && has_file && safe_id(&input.tool_use_id)).then_some(input))
    }

    /// The file the tool call edits, absolute.
    pub fn file(&self) -> PathBuf {
        let path = self.tool_input.file_path.clone().or_else(|| self.tool_input.notebook_path.clone()).unwrap_or_default();
        if path.is_absolute() { path } else { self.cwd.join(path) }
    }
}

/// Whether `id` is safe as a file name: the harness's ids are letters, digits, `_` and `-`.
fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 200 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The SHA-256 hex of the file at `path`, `None` when it doesn't exist.
pub fn file_hash(path: &Path) -> Result<Option<String>, Error> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(hex(&sha256(&bytes)))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::Usage(format!("reading the edited file: {e}"))),
    }
}

/// Where a repository's hook state lives: `<git dir>/mek-provenance`.
pub fn state_dir(worktree: &Path) -> Result<PathBuf, Error> {
    let dir = git_text(worktree, &["rev-parse", "--absolute-git-dir"])?;
    Ok(PathBuf::from(dir).join("mek-provenance"))
}

/// `pre`: keeps the file's hash before the call.
pub fn pre(input: &Input) -> Result<(), Error> {
    let dir = state_dir(&input.cwd)?;
    std::fs::create_dir_all(&dir).map_err(|e| Error::Usage(format!("creating the hook's state: {e}")))?;
    let before = file_hash(&input.file())?.unwrap_or_else(|| "-".into());
    std::fs::write(dir.join(format!("{}.before", input.tool_use_id)), before)
        .map_err(|e| Error::Usage(format!("writing the hook's state: {e}")))
}

/// `post`'s record: the file's hash before (from `pre`) and after, where it is in the repository, and
/// the base commit. `None` when the file is outside the repository or `pre` didn't run for this call.
pub fn record(input: &Input) -> Result<Option<Edit>, Error> {
    let dir = state_dir(&input.cwd)?;
    let kept = dir.join(format!("{}.before", input.tool_use_id));
    let Ok(before) = std::fs::read_to_string(&kept) else { return Ok(None) };
    let _ = std::fs::remove_file(&kept);
    let before = (before.trim() != "-").then(|| before.trim().to_owned());
    let after = file_hash(&input.file())?;
    if before == after {
        return Ok(None);
    }
    let top = PathBuf::from(git_text(&input.cwd, &["rev-parse", "--show-toplevel"])?);
    let Some(path) = relative(&top, &input.file()) else { return Ok(None) };
    let proof = std::fs::read_to_string(dir.join("proofs").join(&input.tool_use_id)).ok().map(|p| p.trim().to_owned());
    Ok(Some(Edit {
        repository: crate::daemon::remote_repo(&input.cwd)?,
        base: git_text(&input.cwd, &["rev-parse", "HEAD"])?,
        path,
        before,
        after,
        tool: input.tool_name.clone(),
        tool_use_id: input.tool_use_id.clone(),
        proof,
    }))
}

/// `file` relative to `top`, with `/` separators; `None` outside it. Both are made canonical first
/// where they exist, so a symlinked checkout still matches.
pub fn relative(top: &Path, file: &Path) -> Option<String> {
    let top = std::fs::canonicalize(top).unwrap_or_else(|_| top.to_path_buf());
    let file = match (file.parent().and_then(|p| std::fs::canonicalize(p).ok()), file.file_name()) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => file.to_path_buf(),
    };
    let rest = file.strip_prefix(&top).ok()?;
    let parts: Option<Vec<&str>> = rest.components().map(|c| c.as_os_str().to_str()).collect();
    let joined = parts?.join("/");
    (!joined.is_empty()).then_some(joined)
}

/// Signs `edit` and puts it in the spool; then sends the spool, oldest first. A record the server
/// refuses (4xx) is dropped with a warning; one it can't take now stays for the next run.
pub async fn send(edit: &Edit, key: &SigningKey, dir: &Path, server: &str, token: &str) -> Result<usize, Error> {
    let spool = dir.join("spool");
    std::fs::create_dir_all(&spool).map_err(|e| Error::Usage(format!("creating the spool: {e}")))?;
    let signed = Signed::sign(edit, key);
    let name = format!("{:020}-{}.json", now_nanos(), edit.tool_use_id);
    std::fs::write(spool.join(name), signed.to_json()).map_err(|e| Error::Usage(format!("writing the spool: {e}")))?;

    let mut files: Vec<PathBuf> = std::fs::read_dir(&spool)
        .map_err(|e| Error::Usage(format!("reading the spool: {e}")))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    let http = HttpClient::new(ClientOptions::default()).map_err(|e| Error::Usage(e.to_string()))?;
    let mut auth =
        HeaderValue::try_from(format!("Bearer {token}")).map_err(|_| Error::Usage("MEK_DAEMON_TOKEN isn't a header value".into()))?;
    auth.set_sensitive(true);
    let headers = [(AUTHORIZATION, auth), (CONTENT_TYPE, HeaderValue::from_static("application/json"))];
    let mut sent = 0;
    for file in files {
        let Ok(body) = std::fs::read(&file) else { continue };
        let answer = http
            .send(Method::POST, &format!("{server}/daemon/provenance/records"), &headers, Some(body.into()))
            .await
            .map_err(|e| Error::Unreachable { what: "sending an edit record", host: server.to_owned(), why: why_unreachable(&e) })?;
        if answer.status.is_success() {
            sent += 1;
        } else if answer.status.is_client_error() && answer.status.as_u16() != 429 {
            // The server's error code and message are its own words, never the record's bytes.
            let why = serde_json::from_slice::<serde_json::Value>(&answer.body)
                .ok()
                .and_then(|v| Some(format!("{}: {}", v["error"]["code"].as_str()?, v["error"]["message"].as_str()?)))
                .unwrap_or_default();
            eprintln!("mek hook: the server refused an edit record ({} {why}); dropping it", answer.status.as_u16());
        } else {
            return Err(Error::Status { what: "sending an edit record", host: server.to_owned(), status: answer.status.as_u16() });
        }
        let _ = std::fs::remove_file(&file);
    }
    Ok(sent)
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_files_edit_tools_are_recorded() {
        let json = |tool: &str, id: &str| {
            format!(r#"{{"tool_name":"{tool}","tool_use_id":"{id}","tool_input":{{"file_path":"src/a.rs"}},"cwd":"/w","session_id":"s"}}"#)
        };
        let input = Input::parse(json("Edit", "toolu_01").as_bytes()).expect("parses").expect("an edit");
        assert_eq!(input.file(), PathBuf::from("/w/src/a.rs"));
        assert_eq!(Input::parse(json("Bash", "toolu_01").as_bytes()).expect("parses"), None);
        assert_eq!(Input::parse(json("Write", "../../etc").as_bytes()).expect("parses"), None, "an id that isn't a file name");
        assert!(Input::parse(b"not json").is_err());
        let none = r#"{"tool_name":"Write","tool_use_id":"t","tool_input":{},"cwd":"/w"}"#;
        assert_eq!(Input::parse(none.as_bytes()).expect("parses"), None);
    }

    #[test]
    fn paths_are_relative_to_the_top_and_nothing_outside_it() {
        assert_eq!(relative(Path::new("/nonexistent/top"), Path::new("/nonexistent/top/src/a.rs")).as_deref(), Some("src/a.rs"));
        assert_eq!(relative(Path::new("/nonexistent/top"), Path::new("/nonexistent/other/a.rs")), None);
        assert_eq!(relative(Path::new("/nonexistent/top"), Path::new("/nonexistent/top")), None);
    }
}
