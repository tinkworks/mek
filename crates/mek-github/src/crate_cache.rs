//! What cargo downloads, kept in the fetch cache for the repositories `MEK_CRATE_CACHE` names: the registry's index and
//! crates and the clones of git dependencies ([`fetch::CRATE_PATHS`]), one copy of each workspace's newest from main.
//!
//! Only main's own run writes it: the first call of the run that fetches a workspace's crates, on a machine that takes no
//! warm slot, and only when main's `Cargo.lock` isn't the one the copy was made of. Every other job reads it and has no URL
//! that writes. docs/machines.md, "Crates and git dependencies".

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use mek_core::clock::lock;
use mek_machines::fetch;
use serde_json::Value;

use crate::api::{Error, File};
use crate::commands::{self, Command};
use crate::pipeline::{Context, MAX_TEXT, join, options_of, place, workspace};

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

/// The crate cache of one run.
#[derive(Default)]
pub(crate) struct Crates {
    /// In main's own run, the call that writes each workspace's: the first that asked.
    writers: Mutex<BTreeMap<String, String>>,
}

/// Whether `command`, called with `arguments`, gains from kept crates: it runs on mek's own machines, downloads the crates
/// of its workspace, and keeps nothing else in the fetch cache (a job has one).
fn gains(arguments: &Value, command: &Command) -> bool {
    matches!(place(arguments), Ok(None)) && commands::fetches_crates(&command.prepare) && commands::kept(&command.prepare).is_none()
}

impl Context<'_> {
    /// The kept crates for a job of `command`: read by every run, written by main's own alone.
    pub(crate) fn crates_for(&self, arguments: &Value, command: &Command) -> Option<fetch::Cache> {
        let (Some(_), Some(bucket)) = (&self.crates, self.fetch_cache.as_deref()) else { return None };
        if !gains(arguments, command) {
            return None;
        }
        let life = fetch::url_life(std::time::Duration::from_secs(command.limit_secs));
        Some(fetch::crates(bucket, &self.repository, &workspace(arguments).ok()?, self.push, self.clock.unix(), life))
    }

    /// Whether main's own run has this call write its workspace's crates: the first call of the run that could.
    pub(crate) fn writes_crates(&self, function: &str, arguments: &Value) -> bool {
        let (Some(crates), true, Some(_)) = (&self.crates, self.push, &self.fetch_cache) else { return false };
        // A partitioned test's build goes another way (`archive`).
        if !matches!(commands::archived(function, options_of(arguments)), Ok(None)) {
            return false;
        }
        let (Ok(command), Ok(workspace)) = (commands::command(function, options_of(arguments)), workspace(arguments)) else { return false };
        if !gains(arguments, &command) {
            return false;
        }
        // By what it runs: a call's arguments are looked at before and after they are put in order.
        let call = format!("{function} {command:?}");
        *lock(&crates.writers).entry(workspace).or_insert_with(|| call.clone()) == call
    }

    /// Whether the crates whose manifest is `manifest` are of main's own `Cargo.lock`, so there is nothing new to keep.
    pub(crate) async fn crates_are_of(&self, manifest: &str, arguments: &Value) -> Result<bool, Error> {
        let path = join(&workspace(arguments).unwrap_or_default(), "Cargo.lock");
        Ok(match self.file("reading Cargo.lock", self.merge, &path, MAX_TEXT).await? {
            File::Bytes(bytes) => fetch::manifest_lock(manifest) == Some(fetch::lock_digest(&bytes).as_str()),
            File::Missing | File::TooLarge => false,
        })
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
