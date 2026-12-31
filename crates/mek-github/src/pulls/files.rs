//! The files a pull request changes, from GitHub's list of them, and the merge base they are compared from.

use super::{KEPT_FOR, Key, MAX_LIST, PullReads, Refused, Value, refused};
use crate::api::{Error, Sha};
use mek_ux::wire;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

/// The files in a page.
pub const FILES_PAGE: usize = 50;
/// The last page of files: GitHub lists at most 3,000.
pub const FILE_PAGES: u32 = 60;
/// The longest patch sent, in bytes and in lines.
pub const MAX_PATCH: usize = 512 << 10;
pub const MAX_PATCH_LINES: usize = 10_000;
/// The longest page of files read: each comes with its patch.
const MAX_FILES_ANSWER: usize = MAX_LIST.saturating_mul(2);
/// How long a merge base is kept: that of two commits doesn't change.
const BASE_KEPT_FOR: Duration = Duration::from_secs(3600);

#[derive(Deserialize)]
struct Changed {
    filename: String,
    previous_filename: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    additions: u64,
    #[serde(default)]
    deletions: u64,
    #[serde(default)]
    changes: u64,
    patch: Option<String>,
}

impl Changed {
    /// GitHub sends no patch and counts no line for a binary file; a rename without a change is the same but for
    /// its status.
    fn binary(&self) -> bool {
        self.patch.is_none() && self.changes == 0 && !matches!(self.status.as_str(), "renamed" | "copied")
    }

    fn row(&self) -> wire::PullFile {
        let status = match self.status.as_str() {
            "added" | "removed" | "renamed" | "copied" | "changed" => self.status.as_str(),
            _ => "modified",
        };
        wire::PullFile {
            path: self.filename.clone(),
            previous_path: self.previous_filename.clone(),
            status: status.to_owned(),
            additions: self.additions,
            deletions: self.deletions,
            binary: self.binary(),
        }
    }
}

/// A commit's id that is safe in a URL.
fn commit(text: &str) -> Result<Sha, Refused> {
    mek_runs::Commit::new(text).map(|c| Sha::of(&c)).ok_or(Refused::Github(Error::Answer { what: "reading the pull request" }))
}

impl PullReads {
    /// Where `head` left `base`, as GitHub compares them: what a pull request's diff and the lines of its comments
    /// are counted from.
    pub async fn merge_base(&self, repository: &str, base: &str, head: &str) -> Result<Arc<str>, Refused> {
        let repository = self.repository(repository)?;
        let (base, head) = (commit(base)?, commit(head)?);
        let key = Key::MergeBase(repository.to_string(), base.to_string(), head.to_string());
        if let Some(Value::MergeBase(found)) = self.kept(&key) {
            return Ok(found);
        }
        let api = self.api(repository).await?;
        let found: Arc<str> = api.merge_base(&base, &head).await.map_err(refused)?.as_str().into();
        self.keep(key, Value::MergeBase(found.clone()), BASE_KEPT_FOR);
        Ok(found)
    }

    async fn changed(&self, repository: &str, number: u64, page: u32) -> Result<Vec<Changed>, Refused> {
        let repository = self.repository(repository)?;
        let api = self.api(repository).await?;
        let path = format!("/pulls/{number}/files?per_page={FILES_PAGE}&page={page}");
        api.get_keeping(&self.etags, "listing the pull request's files", &path, MAX_FILES_ANSWER).await.map_err(refused)
    }

    /// Page `page` (from 1) of the files pull request `number` changes, from GitHub's list. It answers for a fork's
    /// pull request too.
    pub async fn files(&self, repository: &str, number: u64, page: u32) -> Result<Arc<wire::PullFiles>, Refused> {
        let pull = self.one(repository, number).await?;
        let head = pull.pull.head.commit.clone();
        let page = page.clamp(1, FILE_PAGES);
        let key = Key::Files(repository.to_owned(), number, head.clone(), page);
        if let Some(Value::Files(files)) = self.kept(&key) {
            return Ok(files);
        }
        let changed = self.changed(repository, number, page).await?;
        let full = changed.len() >= FILES_PAGE;
        let files = Arc::new(wire::PullFiles {
            head,
            merge_base: None,
            total: pull.changed_files,
            page,
            files: changed.iter().take(FILES_PAGE).map(Changed::row).collect(),
            next: (full && page < FILE_PAGES).then(|| page.saturating_add(1).to_string()),
            truncated: page == FILE_PAGES && full,
        });
        self.keep(key, Value::Files(files.clone()), KEPT_FOR);
        Ok(files)
    }

    /// The hunks of the file `path` that page `page` of GitHub's list has. The patches are not kept here: asked
    /// again, GitHub answers 304 from what the client kept, which costs nothing.
    pub async fn patch(&self, repository: &str, number: u64, path: &str, page: u32) -> Result<wire::PullPatch, Refused> {
        let pull = self.one(repository, number).await?;
        let changed = self.changed(repository, number, page.clamp(1, FILE_PAGES)).await?;
        let found = changed.into_iter().find(|c| c.filename == path).ok_or(Refused::NoFile)?;
        let file = found.row();
        let (patch, omitted) = match found.patch {
            Some(patch) if patch.len() > MAX_PATCH || patch.lines().count() > MAX_PATCH_LINES => (None, Some("too_large")),
            Some(patch) => (Some(patch), None),
            None if file.binary => (None, Some("binary")),
            // Lines changed and GitHub sends none of them: it holds them too large.
            None if found.changes > 0 => (None, Some("too_large")),
            None => (Some(String::new()), None),
        };
        Ok(wire::PullPatch { head: pull.pull.head.commit.clone(), file, patch, omitted: omitted.map(str::to_owned) })
    }
}
