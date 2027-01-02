//! What cargo downloads, kept in the fetch cache for the repositories `MEK_CRATE_CACHE` names: the registry's index and
//! crates and the clones of git dependencies ([`fetch::CRATE_PATHS`]), one copy of each workspace's newest from main.
//!
//! Only main's own run writes it: the first call of the run that fetches a workspace's crates, on a machine that takes no
//! warm slot, and only when main's `Cargo.lock` isn't the one the copy was made of. Every other job reads it and has no URL
//! that writes. docs/machines.md, "Crates and git dependencies".

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use mek_core::clock::lock;
use mek_machines::{fetch, store::Bucket};
use serde_json::Value;

use crate::api::File;
use crate::commands::{self, Command};
use crate::pipeline::{Context, HEAD_LIFE, MAX_TEXT, join, options_of, place, workspace};

/// The repositories a list names, `owner/name` separated by commas, in lower case. Empty: none.
///
/// # Errors
/// The name that isn't `owner/name`.
pub fn parse(list: &str) -> Result<BTreeSet<String>, String> {
    let name = |part: &str| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    list.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| match entry.split_once('/') {
            Some((owner, repository)) if name(owner) && name(repository) => Ok(entry.to_ascii_lowercase()),
            _ => Err(format!("{entry:?} isn't owner/name")),
        })
        .collect()
}

/// The `Cargo.lock` main's run last started a job to keep the crates of, by the copy's key, since mek started: saving that
/// fails isn't tried again at every push, only for another lockfile or after a restart.
pub(crate) type Tried = Arc<Mutex<BTreeMap<String, String>>>;

/// The crate cache of one run.
pub(crate) struct Crates {
    tried: Tried,
    /// In main's own run, the call that writes each workspace's, from crates.io and from muztazh: the first that asked. The
    /// jobs of one have no use for the other's ([`fetch::crates`]).
    writers: Mutex<BTreeMap<(String, bool), String>>,
}

impl Crates {
    pub(crate) fn new(tried: Tried) -> Crates {
        Crates { tried, writers: Mutex::default() }
    }
}

/// Whether main's own run may have `function` keep the crates: not `releaseCheck`, which runs there for its own answer, on a
/// warm slot, each time.
fn may_write(function: &str) -> bool {
    function != crate::release_check::NAME
}

/// Whether `command`, called with `arguments`, gains from kept crates: it runs on mek's own machines, downloads the crates
/// of its workspace, and keeps nothing else in the fetch cache (a job has one).
fn gains(arguments: &Value, command: &Command) -> bool {
    matches!(place(arguments), Ok(None)) && commands::fetches_crates(&command.prepare) && commands::kept(&command.prepare).is_none()
}

impl Context<'_> {
    /// The kept crates for a job of `command`: read by every run, written by main's own alone.
    pub(crate) fn crates_for(&self, function: &str, arguments: &Value, command: &Command) -> Option<fetch::Cache> {
        let (Some(_), Some(bucket)) = (&self.crates, self.fetch_cache.as_deref()) else { return None };
        if !gains(arguments, command) {
            return None;
        }
        let life = fetch::url_life(std::time::Duration::from_secs(command.limit_secs));
        Some(fetch::crates(
            bucket,
            &self.repository,
            &workspace(arguments).ok()?,
            self.through_muztazh(arguments, command).map(|crates| crates.index).as_deref(),
            // Main's job that only compiles dependencies can be another than the one that keeps the crates.
            self.push && may_write(function) && (!self.writes_built(function, arguments) || self.writes_crates(function, arguments)),
            self.clock.unix(),
            life,
        ))
    }

    /// How a job of `command` gets its crates through muztazh (`mek_machines::muztazh`): for the repositories
    /// `MEK_MUZTAZH_REPOSITORIES` names, never for a fork's change. One that fetches another workspace's crates too goes on with
    /// crates.io, as `mek job` fetches the job's own alone.
    pub(crate) fn through_muztazh(&self, arguments: &Value, command: &Command) -> Option<mek_machines::muztazh::Crates> {
        let fits = self.muztazh && self.own && matches!(place(arguments), Ok(None)) && commands::fetches_only_its_crates(&command.prepare);
        fits.then(|| mek_machines::muztazh::Crates::at(mek_machines::muztazh::URL, &self.repository))
    }

    /// Whether main's own run has this call write its workspace's crates: the first call of the run that could.
    pub(crate) fn writes_crates(&self, function: &str, arguments: &Value) -> bool {
        let (Some(crates), true, Some(_)) = (&self.crates, self.push, &self.fetch_cache) else { return false };
        // A partitioned test's build goes another way (`archive`).
        if !may_write(function) || !matches!(commands::archived(function, options_of(arguments)), Ok(None)) {
            return false;
        }
        let (Ok(command), Ok(workspace)) = (commands::command(function, options_of(arguments)), workspace(arguments)) else { return false };
        if !gains(arguments, &command) {
            return false;
        }
        // By what it runs: a call's arguments are looked at before and after they are put in order.
        let call = format!("{function} {command:?}");
        let from = (workspace, self.through_muztazh(arguments, &command).is_some());
        *lock(&crates.writers).entry(from).or_insert_with(|| call.clone()) == call
    }

    /// Whether main's run has no crates to keep under `key`: the copy is of main's `Cargo.lock`, a job was started for that
    /// one already, or there is no telling, when another push is soon enough.
    pub(crate) async fn crates_kept(&self, bucket: &Bucket, key: &str, arguments: &Value) -> Result<bool, String> {
        let Some(crates) = &self.crates else { return Ok(true) };
        let path = join(&workspace(arguments)?, "Cargo.lock");
        let digest = match self.file("reading Cargo.lock", self.merge, &path, MAX_TEXT).await.map_err(|e| e.to_string())? {
            File::Bytes(bytes) => fetch::lock_digest(&bytes),
            File::Missing | File::TooLarge => return Ok(true),
        };
        let (manifest, parts) = fetch::crates_looks(bucket, &self.repository, key, &digest, self.clock.unix(), HEAD_LIFE);
        let manifest = self.presence.text(manifest).await?;
        let mut whole = manifest.is_some_and(|text| fetch::manifest_lock(&text).is_some_and(|(lock, _)| lock == digest));
        for part in parts {
            whole = whole && self.presence.present(part).await?;
        }
        // The workspace's key is the same in each repository.
        let tried = lock(&crates.tried).insert(format!("{} {key}", self.repository), digest.clone());
        Ok(whole || tried == Some(digest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_names_repositories_or_is_refused() {
        assert_eq!(parse("Octo/Repo, a/b.c,"), Ok(BTreeSet::from(["a/b.c".to_owned(), "octo/repo".to_owned()])));
        assert_eq!(parse(""), Ok(BTreeSet::new()));
        for bad in ["octo", "octo/", "/repo", "a/b/c", "a/b c", "*/*"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
