//! The git mirrors: brought up to date on a push, and read by a run (#51).

use super::{Pipeline, Worker};
use crate::api::{Error, InstallationApi};
use crate::queue::{Job, Kind};
use mek_core::retry::{Sleeper, Verdict as Retry};
use mek_core::span;
use std::sync::Arc;

/// Where git reads a repository, from the API's address: `api.github.com` is `github.com`, and a GitHub
/// Enterprise Server's `https://host/api/v3` is `https://host`.
pub(super) fn git_host(api: &str) -> String {
    let api = api.trim_end_matches('/');
    if let Some(rest) = api.strip_prefix("https://api.") {
        return format!("https://{rest}");
    }
    api.strip_suffix("/api/v3").unwrap_or(api).to_owned()
}

/// [`mek_git::Store::exists`], which runs git, off the async runtime.
async fn mirrored(store: &Arc<mek_git::Store>, name: &mek_git::Name) -> bool {
    let (store, name) = (store.clone(), name.clone());
    tokio::task::spawn_blocking(move || store.exists(&name)).await.unwrap_or(false)
}

/// What a run that has no mirror to read says on its check. No error's text: it can name paths on mek's disk.
pub(super) const NO_MIRROR: &str = "mek has no git mirror of this repository yet, so this run read its files from GitHub's API.";
const NOT_FETCHED: &str = "mek's git mirror couldn't fetch this run's commits, so this run read its files from GitHub's API.";

/// What [`Worker::run_mirror`] gives a run.
pub(super) type RunMirror = Result<Option<crate::mirrored::Mirror>, &'static str>;

/// Why a run read from GitHub's API although mek keeps mirrors, if it did: it had none to read, or a read of the one
/// it had failed. Noted on the run's trace, where the app reads it.
pub(super) fn note_fallback(mirror: RunMirror, stages: &crate::stages::Stages) -> Option<&'static str> {
    let why = match mirror {
        Ok(mirror) => mirror.and_then(|mirror| mirror.fell_back()),
        Err(why) => Some(why),
    };
    if let Some(why) = why {
        stages.note(crate::stages::MIRROR_FALLBACK, why);
    }
    why
}

/// How often a mirror is fetched and published again after someone else changed the manifest first.
const PUBLISH_TRIES: usize = 3;

impl<S: Sleeper> Worker<S> {
    /// Queues one look at the mirror of each repository that has none yet, so that the first pull request after a new
    /// volume doesn't wait for a push to make it. Once, at start; a mirror that is there asks GitHub nothing. With
    /// object storage every mirror is looked at: one that was never published is, and one the mek before published
    /// while this one started is caught up.
    pub(super) async fn seed_mirrors(&self) {
        let Some(store) = &self.mirror else { return };
        for repository in &self.repositories {
            let Some(name) = mek_git::Name::parse(&repository.to_string()) else { continue };
            if self.mirror_remote.is_none() && mirrored(store, &name).await {
                continue;
            }
            match self.github.installation_of(repository).await {
                Ok(installation) => {
                    let queued = self.queue.push(Job { repository: repository.clone(), kind: Kind::Mirror, installation });
                    tracing::info!(%repository, queued, "fetching a mirror: none yet, or one to publish");
                }
                Err(error) => tracing::warn!(%repository, %error, "couldn't find the App's installation to make a mirror"),
            }
        }
    }

    /// Fetches the repository into its mirror, when mek keeps mirrors, and logs how long each step took.
    pub(super) async fn look_mirror(&self, job: &Job) {
        let Some(store) = self.mirror.clone() else { return };
        let Some(name) = mek_git::Name::parse(&job.repository.to_string()) else {
            tracing::error!(repository = %job.repository, "not a name the mirror takes");
            return;
        };
        for _ in 0..PUBLISH_TRIES {
            // The manifest's row is read, and the mirror filled from it, before the fetch.
            let session = match &self.mirror_remote {
                Some(remote) => Some(remote.begin(&name).await),
                None => None,
            };
            if !self.fetch_mirror(job, &store, &name).await {
                return;
            }
            let Some(session) = session else { return };
            match session.publish().await {
                Ok(mek_git::remote::Published::Lost) => {}
                Ok(_) => return,
                Err(error) => {
                    tracing::warn!(repository = %job.repository, %error, "couldn't publish the mirror; the next push does");
                    return;
                }
            }
        }
        tracing::warn!(repository = %job.repository, "the git manifest kept changing; the next push publishes");
    }

    /// Fetches the mirror from GitHub, and logs how long each step took. Whether it did.
    async fn fetch_mirror(&self, job: &Job, store: &Arc<mek_git::Store>, name: &mek_git::Name) -> bool {
        let started = self.clock.now();
        let result = self
            .retry
            .run(|_| self.mirror_once(job, store, name), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop })
            .await;
        let total_ms = self.clock.now().saturating_duration_since(started).as_millis();
        match result {
            Ok((token_ms, fetched)) => {
                tracing::info!(
                    repository = %job.repository,
                    created = fetched.created,
                    refs = fetched.after.len(),
                    total_ms,
                    token_ms,
                    init_ms = fetched.init.as_millis(),
                    fetch_ms = fetched.fetch.as_millis(),
                    refs_ms = fetched.refs.as_millis(),
                    "mirrored"
                );
                true
            }
            Err(error) => {
                tracing::error!(repository = %job.repository, total_ms, %error, "could not mirror");
                // Once in a row of failures: the count says how long it lasts.
                if store.watch().gave_up(name) == mek_git::status::ALERT_AFTER {
                    tracing::error!(repository = %job.repository, "the git mirror is failing: 3 fetches in a row");
                }
                false
            }
        }
    }

    /// One try: a token for the repository, then the fetch off the async runtime. Also how long the
    /// token took, so the fetch's whole time is accounted for.
    async fn mirror_once(&self, job: &Job, store: &Arc<mek_git::Store>, name: &mek_git::Name) -> Result<(u128, mek_git::Fetched), Error> {
        let asked = self.clock.now();
        let github = self.github.installation(job.installation, &job.repository).await.inspect_err(|error| {
            let total = self.clock.now().saturating_duration_since(asked);
            store.watch().try_failed(&*self.clock, name, total, &format!("no token: {error}"));
        })?;
        let token = github.git_token();
        let token_ms = self.clock.now().saturating_duration_since(asked).as_millis();
        let remote = format!("{}/{}.git", git_host(&self.github.api), job.repository);
        let (store, name, clock) = (store.clone(), name.clone(), self.clock.clone());
        let fetched = tokio::task::spawn_blocking(move || store.fetch(&*clock, &name, &remote, Some(&token)))
            .await
            .map_err(|_| Error::Answer { what: "the mirror's fetch ended without an answer" })?
            .map_err(Error::Mirror)?;
        Ok((token_ms, fetched))
    }

    /// The mirror a run reads its files from, with the run's two commits in it: GitHub's merge is on no
    /// branch, so it is fetched by id, a small pack on top of what the push already brought. `None` when mek
    /// keeps no mirrors. An error when it does and this run can't read from this one: it then reads through the API,
    /// and says so.
    pub(super) async fn run_mirror(&self, github: &InstallationApi<'_>, job: &Job, files: &Pipeline) -> RunMirror {
        span::traced("git.run_mirror", self.ready_mirror(github, job, files)).await
    }

    async fn ready_mirror(&self, github: &InstallationApi<'_>, job: &Job, files: &Pipeline) -> RunMirror {
        let Some(store) = self.mirror.clone() else { return Ok(None) };
        let Some(name) = mek_git::Name::parse(&job.repository.to_string()) else { return Ok(None) };
        if !mirrored(&store, &name).await {
            return Err(NO_MIRROR);
        }
        let started = self.clock.now();
        let objects = [files.merge.as_str().to_owned(), files.base.as_str().to_owned()];
        let remote = format!("{}/{}.git", git_host(&self.github.api), job.repository);
        let token = github.git_token();
        let (fetch_store, fetch_name, clock) = (store.clone(), name.clone(), self.clock.clone());
        let fetched = tokio::task::spawn_blocking(move || -> Result<bool, mek_git::Error> {
            let ids: Vec<&str> = objects.iter().map(String::as_str).collect();
            if fetch_store.has(&fetch_name, &ids)? {
                return Ok(false);
            }
            fetch_store.fetch_objects(&*clock, &fetch_name, &remote, Some(&token), &ids)?;
            Ok(true)
        })
        .await;
        let ms = self.clock.now().saturating_duration_since(started).as_millis();
        match fetched {
            Ok(Ok(fetched)) => {
                tracing::info!(repository = %job.repository, fetched, ms, "the run reads from the mirror");
                Ok(Some(crate::mirrored::Mirror::new(store, name)))
            }
            Ok(Err(error)) => {
                tracing::warn!(repository = %job.repository, ms, %error, "the mirror can't serve this run; reading through the API");
                Err(NOT_FETCHED)
            }
            Err(_) => Err(NOT_FETCHED),
        }
    }
}
