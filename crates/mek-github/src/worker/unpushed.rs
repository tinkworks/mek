//! A run of the pipeline on files that aren't pushed ([`crate::unpushed`], #45).

use super::{Pipeline, Worker};
use crate::api::{Error, File, Sha};
use crate::mirrored::Mirror;
use crate::pipeline;
use crate::queue::Job;
use crate::time;
use crate::unpushed::{Unpushed, UnpushedJob};
use mek_core::clock::lock;
use mek_core::retry::{Sleeper, Verdict as Retry};
use mek_git::overlay::{Edit, Overlay};
use mek_runs::{Commit, Ending, Held, NewRun, Opened};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;

/// What a look at unpushed work came to, for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Looked {
    Ran,
    /// These files have a run already.
    Known,
    /// mek keeps no mirror to read them over, or GitHub doesn't have the commit they are changes to.
    NoMirror,
    /// A file's content was pruned meanwhile.
    Gone,
    /// The files have more than [`MAX_BYTES`] together.
    TooLarge,
    Conflict,
    NoPipeline,
}

/// The most bytes the files of one change may have together, each file counted, also when several have the same content.
const MAX_BYTES: usize = 32 << 20;

/// One change's contents in memory at a time, whatever the number of worktrees.
static LOADING: Semaphore = Semaphore::const_new(1);

fn git(error: mek_git::Error) -> Error {
    Error::Mirror(error)
}

/// `work` off the async threads.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, mek_git::Error> + Send + 'static) -> Result<T, Error> {
    tokio::task::spawn_blocking(work).await.map_err(|_| Error::Answer { what: "git on unpushed files stopped" })?.map_err(git)
}

impl<S: Sleeper> Worker<S> {
    /// Runs the pipeline on a worktree's files, merged into the default branch's newest commit, and keeps the answers
    /// for the push. Posts nothing. A failure is tried again when it may pass; then the push does the work.
    pub(super) async fn look_unpushed(&self, job: &Job, unpushed: &UnpushedJob) {
        let repository = &job.repository;
        let open = Mutex::new(None);
        let tried = self
            .retry
            .run(
                |_| self.check_unpushed(job, &unpushed.change, &open),
                |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop },
            )
            .await;
        match tried {
            Ok(looked) => tracing::info!(%repository, ?looked, "looked at work that isn't pushed"),
            Err(error) => {
                tracing::warn!(%repository, %error, "could not check work that isn't pushed; its push is checked");
                let held = lock(&open).take();
                if let Some(held) = held {
                    self.end_unpushed(held).await;
                }
            }
        }
    }

    /// Deletes what a mek that stopped left of its runs of unpushed work. Once, at start, before the first job.
    pub(super) async fn clear_unpushed(&self) {
        let Some(store) = self.mirror.clone() else { return };
        if let Err(error) = blocking(move || store.clear_overlays()).await {
            tracing::warn!(%error, "couldn't delete what an earlier start left of unpushed files");
        }
    }

    /// Ends a run of unpushed work that has no end of its own. The answers it has stay.
    pub(super) async fn end_unpushed(&self, held: Held) {
        if let Err(error) = self.runs.end(held, Ending::Cancelled, "mek stopped before the run's end.").await {
            tracing::warn!(run = held.run(), %error, "couldn't end a run of unpushed work");
        }
    }

    /// One try; `open` is the run it has, as soon as there is one.
    async fn check_unpushed(&self, job: &Job, change: &Unpushed, open: &Mutex<Option<Held>>) -> Result<Looked, Error> {
        let read_only = &self.unpushed;
        let installation = read_only.github.installation_of(&job.repository).await?;
        let github = read_only.github.installation(installation, &job.repository).await?;
        let about = github.repository().await?;
        let target = github.branch_sha(&about.default_branch).await?;
        let Some(base) = Commit::new(&change.base).map(|base| Sha::of(&base)) else { return Ok(Looked::NoMirror) };
        // The mirror, with both commits in it: what a run needs of GitHub's merge and its target, these need too.
        let commits = Pipeline { source: String::new(), base: target.clone(), merge: base };
        if !matches!(self.run_mirror(&github, job, &commits).await, Ok(Some(_))) {
            return Ok(Looked::NoMirror);
        }
        let (Some(store), Some(name)) = (self.mirror.clone(), mek_git::Name::parse(&job.repository.to_string())) else {
            return Ok(Looked::NoMirror);
        };

        let made = {
            let _one = LOADING.acquire().await.map_err(|_| Error::Busy)?;
            let edits = match edits(change).await? {
                Ok(edits) => edits,
                Err(looked) => return Ok(looked),
            };
            let (name, key) = (name.clone(), change.worktree.clone());
            let (base, target) = (change.base.clone(), target.as_str().to_owned());
            blocking(move || {
                let overlay = store.overlay(&name, &key)?;
                let change = overlay.commit(&base, &edits)?;
                let merge = overlay.merge(&target, &change)?;
                Ok(merge.map(|merge| (overlay, change, merge)))
            })
            .await?
        };
        // The overlay is deleted after the run, which reads from it: dropped last.
        let Some((overlay, commit, merge)) = made else { return Ok(Looked::Conflict) };
        let overlay: Arc<Overlay> = Arc::new(overlay);
        let _hidden = read_only.hide([&commit, &merge]);
        let files = Commit::new(&merge).ok_or(Error::Answer { what: "a commit of unpushed files" })?;
        let merge = Sha::of(&files);

        let mirror = Mirror::new(Arc::new(overlay.store().clone()), name);
        let Some(source) = program(&mirror, &merge).await? else { return Ok(Looked::NoPipeline) };

        let boot = *self.boot.get_or_try_init(|| self.runs.boot()).await.map_err(Error::Runs)?;
        let repository = mek_runs::Repository { id: about.id, name: job.repository.to_string() };
        let run = NewRun { repository, scope: change.scope(), files, head: None, round: 1 };
        let held = match self.runs.open(boot, &run).await.map_err(Error::Runs)? {
            Opened::New(held) | Opened::Mine(held) => held,
            Opened::Known(_) => return Ok(Looked::Known),
        };
        *lock(open) = Some(held);
        let context = pipeline::Context {
            github: &github,
            workflows: None,
            judge: &self.judge,
            store: &*self.runs,
            held,
            round: 1,
            again: None,
            base: &target,
            merge: &merge,
            head: &merge,
            // Its pull request may not exist yet, so the program isn't told of one.
            change: json!({ "number": null, "labels": [], "unpushed": true }),
            trust_local: false,
            local: pipeline::AgainstLocal::default(),
            // As its push's run reads it: the setting is one of a job's inputs.
            packages: self.named_packages(job).await?,
            own: true,
            push: false,
            unpushed: true,
            silent: true,
            fresh: false,
            below: None,
            proof: None,
            trees: self.trees.clone(),
            unlisted: Mutex::default(),
            rules_file: Mutex::default(),
            tree: std::sync::OnceLock::new(),
            released: crate::release::Gathered::default(),
            changed: Mutex::default(),
            push_time: None,
            receipt: time::unix_ms(&*self.clock),
            clock: &*self.clock,
            repository: job.repository.to_string(),
            provenance: None,
            mirror: Some(mirror),
            machines: None,
            places: std::collections::BTreeMap::new(),
            fetch_cache: None,
            crates: None,
            muztazh: false,
            built_deps: None,
            grotz: None,
            nagz: self.nagz.clone(),
            presence: Arc::new(crate::archive::HttpPresence(read_only.github.http.clone())),
            mint: Arc::new(|| Box::pin(std::future::ready(Err("no machine runs work that isn't pushed".to_owned())))),
            firsts: Arc::new(mek_runs::MemFirsts::default()),
            repository_id: 0,
        };
        context.run(&source).await?;
        *lock(open) = None;
        Ok(Looked::Ran)
    }
}

/// The pipeline's program in the files of `merge`; `None` when there is none, or none that can be read, which the push's
/// check says.
async fn program(mirror: &Mirror, merge: &Sha) -> Result<Option<String>, Error> {
    Ok(match mirror.file(merge, pipeline::FILE, pipeline::MAX_SOURCE).await.map_err(git)? {
        File::Missing => None,
        file => pipeline::source(file).and_then(Result::ok),
    })
}

/// The change's files with their contents, or why it has no run: one is gone, or they are too large together.
async fn edits(change: &Unpushed) -> Result<Result<Vec<(String, Edit)>, Looked>, Error> {
    let mut room = MAX_BYTES;
    let mut edits = Vec::with_capacity(change.files.len());
    for (path, content) in &change.files {
        let edit = match content {
            None => Edit::Delete,
            Some((mode, sha256)) => {
                let blob = change.blobs.blob(sha256).await;
                match blob.map_err(|e| Error::Runs(mek_runs::Error::Store(format!("unpushed files: {e}"))))? {
                    Some(bytes) => {
                        let Some(left) = room.checked_sub(bytes.len()) else { return Ok(Err(Looked::TooLarge)) };
                        room = left;
                        Edit::Write { mode, bytes }
                    }
                    None => return Ok(Err(Looked::Gone)),
                }
            }
        };
        edits.push((path.clone(), edit));
    }
    Ok(Ok(edits))
}
