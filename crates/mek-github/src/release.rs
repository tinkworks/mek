//! `release({ changelog })`: what merging the pull request would release, as release-plan decides it for the push to
//! the default branch that the merge makes, with no machine (docs/design.md).
//!
//! release-plan takes facts and gathers none. mek gives it the root `Cargo.toml`'s version at the merge and at the
//! target's commit, whether the repository has the tag of a version that changed, and the declared changelog at the
//! merge. A version is released when it is raised: release-plan's `Policy::Raised`, tags named `v{version}`.

use crate::api::{Error, File, Sha};
use crate::pipeline::{Context, digest};
use crate::repo_toml;
use crate::summary::fenced;
use mek_core::clock::lock;
use mek_runs::{Answer, Inputs, Job, Kind, Outcome};
use release_plan::{Changelog, Event, Mode, Policy, TagFormat, manifest};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;

/// The release-plan mek links, one of a job's inputs: a test compares it with `Cargo.lock`'s.
const RELEASE_PLAN: &str = "release-plan 0.5.1";

const MANIFEST: &str = "Cargo.toml";

/// The longest changelog mek reads, which release-plan leaves to its caller. A manifest is read within the limits of
/// `repo_toml.rs`.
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

/// What a run keeps of a call's files: their places in the inputs and the decision, not their text.
pub(crate) struct Facts {
    /// Whether the version has its tag; `None` when the version didn't change, which asks no tag.
    tagged: Option<bool>,
    /// release-plan's decision, or why it can't decide.
    decision: Result<release_plan::Decision, String>,
    /// The files read, for the job's inputs.
    slots: Vec<Slot>,
}

/// The process's limit on parsing: one at a time, whatever the number of runs.
static PARSING: Semaphore = Semaphore::const_new(1);

/// Runs `work` off the async threads, as one of at most the permits of `limit`. The permit goes with the work, so it is
/// held until the work ends, also when its caller is gone.
async fn limited<T: Send + 'static>(
    limit: &'static Semaphore,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let stopped = || "reading the repository's files stopped".to_owned();
    let permit = limit.acquire().await.map_err(|_| stopped())?;
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    });
    task.await.unwrap_or_else(|_| Err(stopped()))
}

/// A job that couldn't be decided, and why. The reason can quote the repository's files, so it is fenced, and a NUL
/// they hold, which no store keeps, is replaced.
fn undecided(why: &str) -> Result<Answer, Error> {
    let why = why.replace('\0', "\u{fffd}");
    let value = json!({"ok": false, "conclusion": "failure", "title": "Can't decide", "why": why});
    Answer::new(Outcome::Failed, value, &fenced(&why)).map_err(Error::Runs)
}

fn answer(facts: &Facts) -> Result<Answer, Error> {
    let decision = match &facts.decision {
        Ok(decision) => decision,
        Err(why) => return undecided(why),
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
                Ok(text) if path == MANIFEST && repo_toml::check(&text).is_err() => Err(format!("`{path}` is over what mek reads of it")),
                Ok(text) => Ok(Some((text, (format!("{slot}:{path}"), entry.kind, entry.sha.to_owned())))),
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
        let parsed = limited(&PARSING, move || {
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
        let decision = limited(&PARSING, move || {
            let event = Event::Push { before, tagged, policy: Policy::Raised };
            let changelog = changelog.as_ref().map(|(name, text)| Changelog { name, text, package: package.as_deref() });
            release_plan::decide(&version, &event, changelog.as_ref()).map_err(|error| error.to_string())
        })
        .await;
        Ok(Ok(Facts { tagged, decision, slots }))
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
        match self.release_facts(changelog).await?.as_ref() {
            Ok(facts) => answer(facts),
            Err(why) => undecided(why),
        }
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

    #[tokio::test]
    async fn the_limit_holds_while_the_work_runs_even_without_its_caller() {
        static ONE: Semaphore = Semaphore::const_new(1);
        let (started, has_started) = tokio::sync::oneshot::channel();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let first = tokio::spawn(limited(&ONE, move || {
            started.send(()).map_err(|()| "nobody waits".to_owned())?;
            ended.recv().map_err(|error| error.to_string())
        }));
        has_started.await.expect("it started");
        first.abort();
        assert!(first.await.expect_err("aborted").is_cancelled());
        assert_eq!(ONE.available_permits(), 0, "the work still runs");
        end.send(()).expect("the work waits");
        assert_eq!(limited(&ONE, || Ok(2)).await, Ok(2));
        assert_eq!(ONE.available_permits(), 1);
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
