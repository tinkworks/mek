//! `release({ changelog })`: what merging the pull request would release, as release-plan decides it for the push to
//! the default branch that the merge makes, with no machine (docs/design.md).
//!
//! release-plan takes facts and gathers none. mek gives it the root `Cargo.toml`'s version at the merge and at the
//! target's commit, whether the repository has the tag of a version that changed, and the declared changelog at the
//! merge. A version is released when it is raised: release-plan's `Policy::Raised`, tags named `v{version}`.

use crate::api::{Error, File, Sha};
use crate::pipeline::{Context, digest};
use crate::summary::fenced;
use mek_core::clock::lock;
use mek_runs::{Answer, Inputs, Job, Kind, Outcome};
use release_plan::{Changelog, Event, Mode, Policy, TagFormat, Version, manifest};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// The release-plan mek links, one of a job's inputs: a test compares it with `Cargo.lock`'s.
const RELEASE_PLAN: &str = "release-plan 0.5.1";

const MANIFEST: &str = "Cargo.toml";

/// The longest manifest or changelog mek reads: release-plan's own limit on a manifest, and its caller's to set on a
/// changelog.
const MAX_TEXT: usize = 1 << 20;

const MAX_PATH: usize = 200;

/// The `changelog` option: a file's path from the repository's root, or none.
pub(crate) fn changelog_option(fields: Option<&Map<String, Value>>) -> Result<Option<String>, String> {
    let Some(value) = fields.and_then(|fields| fields.get("changelog")) else { return Ok(None) };
    let plain = |path: &&str| {
        path.len() <= MAX_PATH
            && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
            && path.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    };
    match value.as_str().filter(plain) {
        Some(path) => Ok(Some(path.to_owned())),
        None => Err("release: `changelog` is a file's path in the repository, such as `CHANGELOG.md`".to_owned()),
    }
}

/// A file as the tree lists it: its kind and blob id.
type Slot = (String, Kind, String);

/// The facts of each declared changelog, gathered once in a run: the inputs and the answer see the same files and tag.
pub(crate) type Gathered = Mutex<BTreeMap<Option<String>, Arc<Result<Facts, String>>>>;

/// What release-plan decides on.
pub(crate) struct Facts {
    version: Version,
    /// The target's version; `None` when it has no manifest or no version.
    before: Option<Version>,
    /// Whether `version` has its tag; `None` when the version didn't change, which asks no tag.
    tagged: Option<bool>,
    package: Option<String>,
    /// The changelog's path and text, when the call declares one.
    changelog: Option<(String, String)>,
    /// The files read, for the job's inputs.
    slots: Vec<Slot>,
}

impl Facts {
    fn decide(&self) -> Result<release_plan::Decision, release_plan::Error> {
        let event = Event::Push { before: self.before.clone(), tagged: self.tagged, policy: Policy::Raised };
        let changelog = self.changelog.as_ref().map(|(name, text)| Changelog { name, text, package: self.package.as_deref() });
        release_plan::decide(&self.version, &event, changelog.as_ref())
    }
}

/// Parses off the async threads: a manifest or changelog of a stranger's is up to [`MAX_TEXT`].
async fn off_thread<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|_| Err("reading the repository's files stopped".to_owned()))
}

/// A job that couldn't be decided, and why. The reason can quote the repository's files, so it is fenced, and a NUL
/// they hold, which no store keeps, is replaced.
fn undecided(why: &str) -> Result<Answer, Error> {
    let why = why.replace('\0', "\u{fffd}");
    let value = json!({"ok": false, "conclusion": "failure", "title": "Can't decide", "why": why});
    Answer::new(Outcome::Failed, value, &fenced(&why)).map_err(Error::Runs)
}

fn answer(facts: &Facts) -> Result<Answer, Error> {
    let decision = match facts.decide() {
        Ok(decision) => decision,
        Err(error) => return undecided(&error.to_string()),
    };
    let mode = decision.mode.to_string();
    let version = decision.version.to_string();
    let title = match decision.mode {
        Mode::Release => format!("release {version}"),
        Mode::DryRun | Mode::Skip => format!("{mode} {version}"),
    };
    let summary = format!("Merging this: **{mode}**, version `{version}` (tag `{}`). {}.", decision.tag, decision.why);
    let value = json!({
        "ok": true,
        "conclusion": "success",
        "title": title,
        "mode": mode,
        "version": version,
        "tag": decision.tag,
        "why": decision.why,
    });
    Answer::new(Outcome::Passed, value, &summary).map_err(Error::Runs)
}

impl Context<'_> {
    /// The text of the regular file at `path` in `at`, with its place in the inputs; `None` when there is none. The
    /// inner error is why it can't be read: the repository's to fix.
    async fn release_text(&self, slot: &str, at: &Sha, path: &str) -> Result<Result<Option<(String, Slot)>, String>, Error> {
        let entries = self.tree_entries(at).await?;
        let Some(entry) = entries.iter().find(|entry| entry.path == path) else { return Ok(Ok(None)) };
        if !matches!(entry.kind, Kind::File | Kind::Executable) {
            return Ok(Err(format!("`{path}` isn't a regular file")));
        }
        Ok(match self.file("reading a file for release()", at, path, MAX_TEXT).await? {
            File::Missing => Ok(None),
            File::TooLarge => Err(format!("`{path}` is over {} KiB, the most mek reads of it", MAX_TEXT >> 10)),
            File::Bytes(bytes) => match String::from_utf8(bytes.into()) {
                Ok(text) => Ok(Some((text, (format!("{slot}:{path}"), entry.kind, entry.sha.clone())))),
                Err(_) => Err(format!("`{path}` isn't UTF-8 text")),
            },
        })
    }

    /// The facts of a call that declares `changelog`, as this run first gathered them.
    async fn release_facts(&self, changelog: Option<String>) -> Result<Arc<Result<Facts, String>>, Error> {
        if let Some(facts) = lock(&self.released).get(&changelog) {
            return Ok(facts.clone());
        }
        let facts = Arc::new(self.gather_release(changelog.as_deref()).await?);
        lock(&self.released).insert(changelog, facts.clone());
        Ok(facts)
    }

    async fn gather_release(&self, changelog: Option<&str>) -> Result<Result<Facts, String>, Error> {
        let (merged, slot) = match self.release_text("merge", self.merge, MANIFEST).await? {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(Err(format!("the merge has no `{MANIFEST}`"))),
            Err(why) => return Ok(Err(why)),
        };
        let mut slots = vec![slot];
        let target = match self.release_text("base", self.base, MANIFEST).await? {
            Ok(Some((text, slot))) => {
                slots.push(slot);
                Some(text)
            }
            Ok(None) => None,
            Err(why) => return Ok(Err(format!("at the target, {why}"))),
        };
        let changelog = match changelog {
            None => None,
            Some(path) => match self.release_text("merge", self.merge, path).await? {
                Ok(Some((text, slot))) => {
                    slots.push(slot);
                    Some((path.to_owned(), text))
                }
                Ok(None) => return Ok(Err(format!("the merge has no `{path}`, the changelog the pipeline names"))),
                Err(why) => return Ok(Err(why)),
            },
        };
        let parsed = off_thread(move || {
            let version = manifest::version(&merged).map_err(|error| format!("`{MANIFEST}` at the merge: {error}"))?;
            let package = manifest::name(&merged).unwrap_or_default();
            let before = match target {
                Some(text) => manifest::find_version(&text).map_err(|error| format!("`{MANIFEST}` at the target: {error}"))?,
                None => None,
            };
            Ok((version, package, before))
        })
        .await;
        let (version, package, before) = match parsed {
            Ok(parsed) => parsed,
            Err(why) => return Ok(Err(why)),
        };
        let tagged =
            if before.as_ref() == Some(&version) { None } else { Some(self.github.has_tag(&TagFormat::default().name(&version)).await?) };
        Ok(Ok(Facts { version, before, tagged, package, changelog, slots }))
    }

    /// `release` inputs: the manifest at the target and at the merge and the declared changelog, and whether a version
    /// that changed has its tag. None when a file can't be read: that answer fails, and is never reused.
    pub(crate) async fn release_inputs(&self, arguments: &Value) -> Result<Option<Inputs>, Error> {
        let Ok(changelog) = changelog_option(crate::pipeline::options_of(arguments)) else { return Ok(None) };
        let facts = self.release_facts(changelog).await?;
        let Ok(facts) = facts.as_ref() else { return Ok(None) };
        let named = [
            ("mek".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
            ("release-plan".to_owned(), RELEASE_PLAN.to_owned()),
            ("tagged".to_owned(), format!("{:?}", facts.tagged)),
        ];
        Ok(Some(digest("release", arguments, &named, &facts.slots)))
    }

    pub(crate) async fn release(&self, job: &Job) -> Result<Answer, Error> {
        let changelog =
            changelog_option(crate::pipeline::options_of(&job.arguments)).map_err(|why| Error::Runs(mek_runs::Error::Refused(why)))?;
        let facts = self.release_facts(changelog).await?;
        let decided = off_thread(move || {
            Ok(match facts.as_ref() {
                Ok(facts) => answer(facts),
                Err(why) => undecided(why),
            })
        })
        .await;
        decided.unwrap_or_else(|why| undecided(&why))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_inputs_name_the_linked_release_plan() {
        let lock = include_str!("../workspace-Cargo.lock");
        let (name, version) = RELEASE_PLAN.split_once(' ').expect("a name and a version");
        assert!(lock.contains(&format!("name = \"{name}\"\nversion = \"{version}\"\n")), "update RELEASE_PLAN");
    }

    #[test]
    fn a_changelog_is_a_path_in_the_repository() {
        let option = |value: Value| {
            let Value::Object(fields) = json!({"changelog": value}) else { unreachable!() };
            changelog_option(Some(&fields))
        };
        assert_eq!(changelog_option(None), Ok(None));
        assert_eq!(option(json!("crates/a/CHANGELOG.md")), Ok(Some("crates/a/CHANGELOG.md".to_owned())));
        for bad in [json!(""), json!("/etc/passwd"), json!("../x"), json!("a//b"), json!("a b"), json!(true), json!(["a"])] {
            assert!(option(bad.clone()).is_err(), "{bad}");
        }
    }
}
