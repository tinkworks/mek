//! Looks at the waiting pull requests, one at a time.
//!
//! A repository with a pipeline ([`pipeline::FILE`]) gets a run of it on the files as they would be after the merge,
//! a check for each job and mek's verdict, [`VERDICT`]. One without gets the check on `Cargo.lock` alone, as before
//! pipelines.

use crate::api::{CHECK, Error, File, Github, Http, InstallationApi, MAX_WAIT, Pull, Sha};
use crate::group;
use crate::lock::{Conclusion, JUDGE, Judge, Verdict};
use crate::pipeline::{self, VERDICT};
use crate::queue::{GroupJob, Job, Kind, PullJob, Queue, RunEvent};
use crate::settings::Settings;
use crate::stages::Stages;
use crate::time;
use crate::webhook::Receiver;
use mek_core::clock::SharedClock;
use mek_core::retry::{Executor, Policy, Sleeper, Verdict as Retry};
use mek_runs::{Boot, MainRun, MainRuns, MemMainRuns, MemStore, NewRun, Opened, RunId, Scope, Store, Timing};
use mek_telemetry::metrics::Metrics;
use serde_json::json;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

mod rerun;

/// The two halves of the App: what takes deliveries, and what acts on them. Runs are kept in memory until
/// [`Worker::with_runs`] gives them a database.
/// The most jobs the worker looks at at once.
const MAX_LOOKING: usize = 24;
/// The most of those that are one repository's. A run keeps its place while it waits for its machines, so with no such limit a
/// busy repository takes every place, and each other's checks wait for its machines: on 2026-12-25 from 02:00 to 06:00 UTC
/// 40 to 74 runs of simee were open, and checks that need no machine took 6 to 20 minutes for 2 seconds' work.
const MAX_LOOKING_FOR_ONE: usize = 16;
/// How long a stopping worker lets the jobs it is looking at end ([`Worker::run`]).
const STOP_GRACE: Duration = Duration::from_secs(2);

pub fn start<S: Sleeper>(settings: Settings, http: Arc<dyn Http>, clock: SharedClock, sleeper: S) -> (Receiver, Worker<S>) {
    let queue = Arc::new(Queue::default());
    let suites = Arc::new(crate::rerun::Remembered::default());
    let github = Arc::new(Github {
        http,
        api: settings.api,
        app_id: settings.app_id,
        key: settings.key,
        clock: clock.clone(),
        tokens: crate::api::Tokens::default(),
        answers: crate::api::Answers::default(),
        budget: crate::api::Budget::default(),
    });
    let pulls = Arc::new(crate::pulls::PullReads::new(github.clone(), settings.repositories.clone()));
    let receiver = Receiver {
        secret: settings.webhook_secret,
        repositories: settings.repositories.clone(),
        queue: queue.clone(),
        clock: clock.clone(),
        app_id: settings.app_id,
        suites: suites.clone(),
        founding: None,
        github: github.clone(),
        pulls,
    };
    let policy = Policy { max_attempts: 4, initial: Duration::from_secs(1), max_delay: Duration::from_secs(30), ..Policy::default() };
    let runs: Arc<dyn Store> = Arc::new(MemStore::default());
    let main_runs: Arc<dyn MainRuns> = Arc::new(MemMainRuns::default());
    let worker = Worker {
        queue,
        repositories: settings.repositories,
        github,
        retry: Executor::new(policy, sleeper),
        judge: Judge::new(),
        runs,
        main_runs,
        boot: tokio::sync::OnceCell::new(),
        clock,
        metrics: None,
        provenance: None,
        mirror: None,
        mirror_remote: None,
        machines: None,
        places: std::collections::BTreeMap::new(),
        fetch_cache: None,
        presence: None,
        grotz: None,
        trust: None,
        packages: None,
        resumed: std::sync::Mutex::default(),
        reruns: crate::rerun::Reruns::default(),
        suites,
        sweeping: crate::sweep::Sweeping::default(),
    };
    (receiver, worker)
}

/// Where git reads a repository, from the API's address: `api.github.com` is `github.com`, and a GitHub
/// Enterprise Server's `https://host/api/v3` is `https://host`.
fn git_host(api: &str) -> String {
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

/// How often a mirror is fetched and published again after someone else changed the manifest first.
const PUBLISH_TRIES: usize = 3;

/// How often one look compares again because the pull request moved meanwhile.
const MAX_ROUNDS: usize = 3;

/// Takes pull requests from the queue and posts their checks.
///
/// **A check sits on a commit, not on a pull request.** Two pull requests can have the same commit and
/// different targets, and GitHub shows the newest check of a name for both. So mek compares only with the
/// default branch, and then a commit has one question and one answer. A pull request for another branch
/// gets no check until it is retargeted, unless it is a layer of a stack (docs/stacks.md): its branch is on the
/// branch of the repository's one open pull request from it, and so on down to the default branch. Then the
/// question is the same, whether it may land there, with the layers below it. One branch with a pull request into
/// the layer below and another into the default branch has two answers on one commit, the newest on top: a stack
/// doesn't do that. A push to a lower layer doesn't judge the ones above again; `mek pr land` holds a layer whose
/// head doesn't have the newest head below it. Giving each target a check of its own was the other way, but then
/// no one name could be required.
pub struct Worker<S> {
    queue: Arc<Queue>,
    /// The repositories mek acts on: a run left open by an earlier start is resumed only for these.
    repositories: Vec<crate::settings::Repository>,
    github: Arc<Github>,
    retry: Executor<S>,
    judge: Judge,
    runs: Arc<dyn Store>,
    main_runs: Arc<dyn MainRuns>,
    /// This start of mek, asked of the store at its first run: an idle mek asks it nothing.
    boot: tokio::sync::OnceCell<Boot>,
    /// The process clock, for stamping a verdict's moment.
    clock: SharedClock,
    /// The process metrics, when [`Worker::with_metrics`] was given them.
    metrics: Option<Arc<Metrics>>,
    /// The provenance log a pipeline's `provenance()` reads, when mek keeps one.
    provenance: Option<Arc<dyn crate::provenance::ProvenanceLog>>,
    /// The git mirrors a push brings up to date, when mek keeps them (#51).
    mirror: Option<Arc<mek_git::Store>>,
    /// Where the mirrors are kept outside the machine, when they are.
    mirror_remote: Option<Arc<mek_git::remote::Remote>>,
    /// Where a pipeline's machine functions run, when mek has machines.
    machines: Option<Arc<dyn crate::Machines>>,
    /// Where a machine function with `on` runs, by that name (`mac`).
    places: std::collections::BTreeMap<&'static str, Arc<dyn crate::Machines>>,
    /// The bucket a fetch phase's cache is kept in (`bazel()`), when one is configured.
    fetch_cache: Option<Arc<mek_machines::store::Bucket>>,
    /// How a partitioned `test()` asks the store for its archive; `None`: over `github`'s HTTP client.
    presence: Option<Arc<dyn crate::archive::Presence>>,
    /// grotz, `bazel()`'s remote cache over Fly's private network, when it is configured.
    grotz: Option<Arc<mek_machines::grotz::Grotz>>,
    /// Where the `trust` setting is read; `None`: no change takes an answer from the owner's machine.
    trust: Option<Arc<dyn crate::trust::Trust>>,
    /// Where the `packages` setting is read; `None`: jobs see every package of mek's list.
    packages: Option<Arc<crate::packages::SettingsPackages>>,
    /// The runs [`Worker::resume`] took over, by repository and pull request: ended when the pull request turns
    /// out closed, so the next start doesn't resume them again (each resume costs GitHub calls).
    resumed: std::sync::Mutex<std::collections::HashMap<(String, u64), Vec<mek_runs::Held>>>,
    /// What someone asked to run again.
    reruns: crate::rerun::Reruns,
    /// The events for all checks that the receiver ignores when they come again.
    suites: Arc<crate::rerun::Remembered>,
    /// The sweep of machines nobody waits for (#505).
    sweeping: crate::sweep::Sweeping,
}

/// What a look at a pull request came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Closed,
    /// It isn't for the default branch.
    OtherTarget,
    AlreadyPosted,
    Posted(Conclusion),
    /// A push to the default branch: its run came to an end, or was left open for the next start.
    Ran,
    /// A push to the default branch whose files have no pipeline to run.
    NothingToRun,
}

/// What a pull request is tested with.
enum Files {
    /// The files tested have no pipeline: the check on `Cargo.lock` alone.
    Legacy,
    /// Only mek's verdict, with its id: nothing can run.
    Verdict(Verdict, String),
    /// The pipeline, the target's commit and GitHub's merge into it.
    Pipeline(Pipeline),
}

/// The pipeline, the target's commit and GitHub's merge into it.
struct Pipeline {
    source: String,
    base: Sha,
    merge: Sha,
}

/// What a run is about, beyond its files: the commit that gets the checks, and what the program is told.
struct Subject<'a> {
    /// The commit that gets the checks.
    head: &'a Sha,
    /// The repository's number, as GitHub said now.
    repository_id: u64,
    scope: Scope,
    /// What the program gets as `change`.
    change: serde_json::Value,
    /// Whether the change comes from the repository itself, not a fork: only then does a job get a machine or
    /// `actions()` start a workflow.
    own: bool,
    /// The layer below in a stack, whose machine answers its jobs may take (`mek_runs::Below`).
    below: Option<mek_runs::Below>,
    /// The run of its pull request that proved a merge group's code, whose machine answers the group takes
    /// ([`crate::group`]).
    proof: Option<RunId>,
    /// A line for the top of the check's summary: whose pull requests a merge group holds.
    note: Option<String>,
    /// Whether this is a push to the default branch, main's own run, not a merge group's (a group has `Scope::Group`):
    /// only then may a job write main's level of the fetch cache, and nothing is posted on the commit.
    push: bool,
}

impl<S: Sleeper> Worker<S> {
    /// Keeps the runs in `store`, the database's when mek has one.
    #[must_use]
    pub fn with_runs(mut self, store: Arc<dyn Store>) -> Self {
        self.runs = store;
        self
    }

    /// Keeps main's runs in `store`, the database's when mek has one.
    #[must_use]
    pub fn with_main_runs(mut self, store: Arc<dyn MainRuns>) -> Self {
        self.main_runs = store;
        self
    }

    /// Records push-to-verdict metrics into the process's `metrics`.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Lets a pipeline's `provenance()` read `log`.
    #[must_use]
    pub fn with_provenance(mut self, log: Arc<dyn crate::provenance::ProvenanceLog>) -> Self {
        self.provenance = Some(log);
        self
    }

    /// Brings a repository's mirror in `store` up to date on each push (#51).
    #[must_use]
    pub fn with_mirror(mut self, store: mek_git::Store) -> Self {
        self.mirror = Some(Arc::new(store));
        self
    }

    /// Keeps the mirrors of `remote`'s store in object storage too: filled from there, published after each fetch.
    #[must_use]
    pub fn with_mirror_remote(mut self, remote: Arc<mek_git::remote::Remote>) -> Self {
        self.mirror = Some(Arc::new(remote.store().clone()));
        self.mirror_remote = Some(remote);
        self
    }

    /// Keeps the fetch phase's cache of a pipeline's `bazel()` in `bucket`.
    #[must_use]
    pub fn with_fetch_cache(mut self, bucket: mek_machines::store::Bucket) -> Self {
        self.fetch_cache = Some(Arc::new(bucket));
        self
    }

    /// Gives a pipeline's `bazel()` grotz as its remote cache, through `mek job`'s proxy.
    #[must_use]
    pub fn with_grotz(mut self, grotz: mek_machines::grotz::Grotz) -> Self {
        self.grotz = Some(Arc::new(grotz));
        self
    }

    /// Reads the `trust` setting from `trust`, so that a change that trusts local answers takes them (mek#46).
    #[must_use]
    pub fn with_trust(mut self, trust: Arc<dyn crate::trust::Trust>) -> Self {
        self.trust = Some(trust);
        self
    }

    /// Takes no local answer, whatever the `trust` setting says.
    #[must_use]
    pub fn without_trust(mut self) -> Self {
        self.trust = None;
        self
    }

    /// Lets a pipeline's machine functions (`test()`) run on `machines`.
    #[must_use]
    pub fn with_machines(mut self, machines: Arc<dyn crate::Machines>) -> Self {
        self.machines = Some(machines);
        self
    }

    /// Lets a pipeline's machine functions run on `machines` when they say `on: place`, such as `"mac"`
    /// (`crate::pipeline::PLACES`). A place not given answers its calls "no machines".
    #[must_use]
    pub fn with_machines_on(mut self, place: &'static str, machines: Arc<dyn crate::Machines>) -> Self {
        self.places.insert(place, machines);
        self
    }

    /// Reads the `packages` setting from `packages`: which of mek's list a repository's jobs, and its box, see (#164).
    #[must_use]
    pub fn with_packages(mut self, packages: crate::packages::SettingsPackages) -> Self {
        self.packages = Some(Arc::new(packages));
        self
    }

    /// Works until `stop` resolves and the queue is empty. Dropped earlier, it loses what is waiting.
    /// The box runs this mek starts for `repositories` (`MEK_BOXES`, #277), on its machines: `None` when it has
    /// none. Made before [`Worker::run`] takes the worker.
    #[must_use]
    pub fn boxes(&self, repositories: std::collections::BTreeMap<String, u32>) -> Option<crate::boxes::Boxes> {
        let machines = self.machines.clone()?;
        Some(
            crate::boxes::Boxes::new(self.github.clone(), machines, repositories)
                .with_grotz(self.grotz.clone())
                .with_packages(self.packages.clone()),
        )
    }

    pub async fn run(self, stop: impl Future<Output = ()>) {
        self.resume().await;
        self.redeliver_missed().await;
        self.seed_mirrors().await;
        let mut stop = std::pin::pin!(stop);
        let mut stopping = false;
        // Once stopping, how long the jobs being looked at have to end. A run waiting on a machine may take minutes,
        // and holding mek down for it holds every pull request's checks: its run stays open, and the next start
        // resumes it and takes its machine's report (`resume`, mek#290).
        let grace = tokio::time::sleep(Duration::MAX);
        let mut grace = std::pin::pin!(grace);
        // Jobs being looked at, each to its end: a pipeline may wait minutes on a machine, and the other pull
        // requests don't wait for it.
        let mut looking = futures_util::stream::FuturesUnordered::new();
        let mut busy: Vec<Job> = Vec::new();
        // Each busy job's handle, to stop a pull request's look when a newer delivery for it waits.
        let mut handles: Vec<futures_util::future::AbortHandle> = Vec::new();
        let me = &self;
        // Beside the looks, so that no pull request waits for it.
        let mut sweeps = std::pin::pin!(me.sweeping.run(me.machines.as_deref(), &*me.runs, &me.retry));
        loop {
            if busy.len() < MAX_LOOKING
                && let Some(job) = self.queue.take_except(stopping, &busy, MAX_LOOKING_FOR_ONE)
            {
                let (handle, registration) = futures_util::future::AbortHandle::new_pair();
                busy.push(job.clone());
                handles.push(handle);
                looking.push(async move {
                    let _ = futures_util::future::Abortable::new(me.look(&job), registration).await;
                    job
                });
                continue;
            }
            if stopping && busy.is_empty() && self.queue.len() == 0 {
                return;
            }
            tokio::select! {
                Some(done) = futures_util::StreamExt::next(&mut looking) => {
                    if let Some(at) = busy.iter().position(|job| *job == done) {
                        busy.swap_remove(at);
                        handles.swap_remove(at);
                    }
                }
                () = &mut sweeps => {}
                () = self.queue.added() => {
                    // A newer push answers for the pull request: the run on its older head stops rather than make
                    // the new one wait for its machines. Its jobs' machines end on their own limits.
                    for (job, handle) in busy.iter().zip(&handles) {
                        if matches!(job.kind, Kind::Pull(_)) && self.queue.has(job) && !handle.is_aborted() {
                            tracing::info!(repository = %job.repository, "a newer delivery for a pull request stops its older run");
                            handle.abort();
                        }
                    }
                }
                () = &mut stop, if !stopping => {
                    stopping = true;
                    let now = tokio::time::Instant::now();
                    grace.as_mut().reset(now.checked_add(STOP_GRACE).unwrap_or(now));
                }
                () = &mut grace, if stopping => {
                    tracing::info!(busy = busy.len(), "stopping: the runs still open resume at the next start");
                    return;
                }
            }
        }
    }

    /// Takes over the pull requests' runs an earlier start of mek left open (a deploy stops mek in the middle of
    /// runs whose machines are still working) and queues each pull request again, so its run ends without
    /// waiting for another push. Once, at start: an idle mek asks the store nothing after this.
    async fn resume(&self) {
        let found = match self.boot.get_or_try_init(|| self.runs.boot()).await {
            Ok(boot) => self.runs.take_over(*boot).await,
            Err(error) => Err(error),
        };
        let found = match found {
            Ok(found) => found,
            Err(error) => {
                tracing::error!(%error, "couldn't take over the runs an earlier start left open");
                return;
            }
        };
        let receipt = time::unix_ms(&*self.clock);
        for (held, run) in found.runs {
            let number = match run.about.scope {
                mek_runs::Scope::Pull(number) => number,
                // Main's own push: its run is resumed by a look at the branch's newest commit, which ends this one if
                // it is for an older commit. A merge group's run isn't resumed: the queue asks again.
                mek_runs::Scope::Main if run.about.is_push() => PUSH,
                mek_runs::Scope::Main | mek_runs::Scope::Group(_) => continue,
            };
            let Some(repository) = self.repositories.iter().find(|r| r.is(&run.about.repository.name)) else { continue };
            let installation = match self.github.installation_of(repository).await {
                Ok(id) => id,
                Err(error) => {
                    tracing::warn!(%repository, number, %error, "couldn't find the App's installation to resume a run");
                    continue;
                }
            };
            mek_core::clock::lock(&self.resumed).entry((repository.to_string(), number)).or_default().push(held);
            let kind = if number == PUSH { Kind::Push } else { Kind::Pull(PullJob { number, push_time: None, receipt }) };
            let queued = self.queue.push(Job { repository: repository.clone(), kind, installation });
            tracing::info!(%repository, number, run = run.id, queued, "resuming a run an earlier start left open");
        }
    }

    /// Queues one look at the mirror of each repository that has none yet, so that the first pull request after a new
    /// volume doesn't wait for a push to make it. Once, at start; a mirror that is there asks GitHub nothing. With
    /// object storage every mirror is looked at: one that was never published is, and one the mek before published
    /// while this one started is caught up.
    async fn seed_mirrors(&self) {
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

    /// Asks GitHub to send again the deliveries it made while mek was down (`missed.rs`): one read of the App's
    /// deliveries and one call for each missed one. Once, at start.
    async fn redeliver_missed(&self) {
        let deliveries = match self.github.deliveries().await {
            Ok(deliveries) => deliveries,
            Err(error) => {
                tracing::warn!(%error, "couldn't read the App's deliveries to find the ones mek missed");
                return;
            }
        };
        let missed = crate::missed::to_redeliver(&deliveries, time::unix_ms(&*self.clock));
        for id in &missed {
            if let Err(error) = self.github.redeliver(*id).await {
                tracing::warn!(id, %error, "couldn't ask GitHub to send a missed delivery again");
            }
        }
        tracing::info!(listed = deliveries.len(), missed = missed.len(), "asked GitHub again for the deliveries mek missed");
    }

    /// Looks at one job and logs what came of it. The log has nothing the delivery's author wrote:
    /// what was found is in the check only.
    async fn look(&self, job: &Job) {
        match &job.kind {
            Kind::Pull(pull) => self.look_pull(job, pull).await,
            Kind::Run(run) => self.look_run(job, run).await,
            Kind::Group(group) => self.look_group(job, group).await,
            Kind::Mirror => self.look_mirror(job).await,
            Kind::Push => self.look_push(job).await,
            Kind::Rerun(rerun) => self.look_rerun(job, rerun).await,
        }
    }

    /// Judges a group of the merge queue, and posts a red "not judged" if that fails, so that the queue
    /// doesn't wait for a check that never comes.
    async fn look_group(&self, job: &Job, group: &GroupJob) {
        let repository = &job.repository;
        let head = group.head.as_str();
        let stages = Stages::picked(Some(group.receipt), &*self.clock);
        let tried = self
            .retry
            .run(|_| self.try_group(job, group, &stages), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop })
            .await;
        match tried {
            Ok(outcome) => tracing::info!(%repository, head, ?outcome, "looked at a merge group"),
            Err(error) => {
                tracing::error!(%repository, head, %error, "could not check a merge group");
                match self.give_up_group(job, group).await {
                    Ok(posted) => tracing::warn!(%repository, head, posted, "gave up on a merge group"),
                    Err(error) => tracing::error!(%repository, head, %error, "could not settle what the merge group shows"),
                }
            }
        }
    }

    /// [`Worker::check_group`], and after a rate limit that ends soon, the wait for its end.
    async fn try_group(&self, job: &Job, group: &GroupJob, stages: &Stages) -> Result<Outcome, Error> {
        let outcome = self.check_group(job, group, stages).await;
        if let Err(Error::RateLimited { wait, .. }) = &outcome
            && *wait <= MAX_WAIT
        {
            self.retry.sleeper().sleep(*wait).await;
        }
        outcome
    }

    /// Judges the group's commit against the queue's base, as a pull request's merge is judged against its
    /// target, and posts the checks on that commit unless they are there.
    ///
    /// The delivery is a hint: the queue must be on the default branch as GitHub says now, and the base on the
    /// group's line of first parents, or nothing is judged. The pipeline is the base's, never one that a pull
    /// request of the group brings: a fork's pull request can be in a group. A pull request that changes the
    /// pipeline is judged by its own pipeline on the pull request, and by it in the queue once it has landed.
    ///
    /// What the group may start and take is [`crate::group`]'s rule: a machine only for a group that is one of the
    /// repository's own pull requests alone, with the code that passed; its machine answers are its own, in
    /// `Scope::Group`, and it takes the passed machine answers of that pull request's run. Nothing is asked of GitHub
    /// when the verdict is there already.
    async fn check_group(&self, job: &Job, group: &GroupJob, stages: &Stages) -> Result<Outcome, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let repository = github.repository().await?;
        if group.base_ref != format!("refs/heads/{}", repository.default_branch) {
            return Ok(Outcome::OtherTarget);
        }
        let (head, base) = (Sha::of(&group.head), Sha::of(&group.base));
        // Errs unless the base is on the head's line of first parents.
        let merges = github.merges(&base, &head).await?;
        let file = github.file("reading the pipeline", &base, pipeline::FILE, pipeline::MAX_SOURCE).await?;
        let conclusion = match pipeline::source(file) {
            None => self.legacy_at(&github, &base, &head, receipt(job), false).await?,
            Some(Err(verdict)) => {
                post_once(&github, &head, VERDICT, &format!("{JUDGE} unread {head}"), &verdict, receipt(job), false).await?
            }
            Some(Ok(source)) => {
                if self.verdict_stands(&github, job, &head).await? {
                    return Ok(Outcome::AlreadyPosted);
                }
                let members = group::name(&github, &*self.runs, &job.repository.to_string(), &head, &group.head_ref, &merges).await?;
                let files = Pipeline { source, base, merge: head.clone() };
                let subject = Subject {
                    head: &head,
                    repository_id: repository.id,
                    scope: members.scope(),
                    change: json!({ "number": null, "labels": [], "mergeGroup": true }),
                    // A group can hold a fork's pull request: a machine only when GitHub says whose it holds.
                    own: members.own(),
                    below: None,
                    proof: members.alone().map(|member| member.proof),
                    note: Some(members.summary()),
                    push: false,
                };
                self.pipeline(&github, job, &subject, &files, stages).await?
            }
        };
        Ok(conclusion.map_or(Outcome::AlreadyPosted, Outcome::Posted))
    }

    /// Whether the group's verdict is on its commit already and nobody asks for it again.
    async fn verdict_stands(&self, github: &InstallationApi<'_>, job: &Job, head: &Sha) -> Result<bool, Error> {
        let id = crate::pipeline::external_id(&head.to_string());
        let newest = github.newest_checks(head).await?;
        let shown = newest.iter().find(|(name, _)| name == VERDICT).map(|(_, id)| id.as_str());
        Ok(shown.is_some_and(|shown| crate::rerun::without_round(shown) == id) && !self.wanted(job, head))
    }

    /// Posts a red "not judged" on the group's commit, once, unless a check of that name is there.
    async fn give_up_group(&self, job: &Job, group: &GroupJob) -> Result<bool, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let (head, base) = (Sha::of(&group.head), Sha::of(&group.base));
        let pipeline =
            !matches!(github.file("reading the pipeline", &base, pipeline::FILE, pipeline::MAX_SOURCE).await, Ok(File::Missing) | Err(_));
        let (name, verdict) = if pipeline { (VERDICT, pipeline::gave_up()) } else { (CHECK, Verdict::gave_up()) };
        if github.newest_check(&head, name).await?.is_some() {
            return Ok(false);
        }
        github.post_check(&head, name, &format!("{JUDGE} gave up"), &verdict, Some(group.receipt)).await?;
        Ok(true)
    }

    /// Runs the jobs of the default branch's newest commit that write what pull requests read, and logs how that went.
    /// A failure is tried again when it may pass; there is nothing to post when it doesn't: main's own run is no
    /// verdict on the commit, and `ci.yml` still judges it.
    async fn look_push(&self, job: &Job) {
        let repository = &job.repository;
        let stages = Stages::picked(None, &*self.clock);
        let tried =
            self.retry.run(|_| self.try_push(job, &stages), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop }).await;
        match tried {
            Ok(outcome) => tracing::info!(%repository, ?outcome, "looked at a push to the default branch"),
            Err(error) => tracing::error!(%repository, %error, "could not run main's jobs; the next push does"),
        }
    }

    /// [`Worker::check_push`], and after a rate limit that ends soon, the wait for its end.
    async fn try_push(&self, job: &Job, stages: &Stages) -> Result<Outcome, Error> {
        let outcome = self.check_push(job, stages).await;
        if let Err(Error::RateLimited { wait, .. }) = &outcome
            && *wait <= MAX_WAIT
        {
            self.retry.sleeper().sleep(*wait).await;
        }
        outcome
    }

    /// Runs the pipeline in the default branch's newest commit as main's own run. The delivery is a hint: GitHub is
    /// asked which branch is the default and what its newest commit is, so a delivery for an older commit, or for
    /// another branch, changes nothing. The pipeline is the commit's own: it is merged, and its authors have write
    /// access. What a call does there: docs/design.md, "Who may write the cache".
    async fn check_push(&self, job: &Job, stages: &Stages) -> Result<Outcome, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let repository = github.repository().await?;
        let head = github.branch_sha(&repository.default_branch).await?;
        let file = github.file("reading the pipeline", &head, pipeline::FILE, pipeline::MAX_SOURCE).await?;
        let source = match pipeline::source(file) {
            None => return Ok(Outcome::NothingToRun),
            Some(Err(_)) => {
                tracing::warn!(repository = %job.repository, %head, "main's pipeline can't be read: nothing runs");
                return Ok(Outcome::NothingToRun);
            }
            Some(Ok(source)) => source,
        };
        let files = Pipeline { source, base: head.clone(), merge: head.clone() };
        let subject = Subject {
            head: &head,
            repository_id: repository.id,
            scope: Scope::Main,
            change: json!({ "number": null, "labels": [], "mergeGroup": false, "push": true }),
            own: true,
            below: None,
            proof: None,
            note: None,
            push: true,
        };
        self.pipeline(&github, job, &subject, &files, stages).await?;
        Ok(Outcome::Ran)
    }

    async fn look_pull(&self, job: &Job, pull: &PullJob) {
        let repository = &job.repository;
        let number = pull.number;
        let look = self.reruns.look(&repository.to_string(), number);
        let tried = self.attempts(job, number).await;
        let outcome = tried.as_ref().ok().copied();
        match tried {
            Ok(outcome) => {
                tracing::info!(%repository, number, ?outcome, "looked at a pull request");
                if matches!(outcome, Outcome::Closed | Outcome::OtherTarget) {
                    self.end_resumed(repository, number).await;
                }
            }
            Err(error) => {
                tracing::error!(%repository, number, %error, "could not check a pull request");
                match self.give_up(job, number).await {
                    Ok(posted) => tracing::warn!(%repository, number, posted, "gave up on a pull request"),
                    Err(error) => tracing::error!(%repository, number, %error, "could not settle what the pull request shows"),
                }
            }
        }
        self.looked(job, number, look, outcome);
    }

    /// Run `run` is over, or this look at it is: there may be a machine or a booking to sweep.
    fn run_ended(&self, run: RunId) {
        let unsettled = self.machines.as_ref().is_some_and(|machines| machines.unsettled());
        self.sweeping.ended(run, self.clock.unix(), unsettled);
    }

    /// Ends the runs an earlier start left open for a pull request that is closed or no longer targets the default
    /// branch: nobody needs their answer, and left open they would be resumed at every start.
    async fn end_resumed(&self, repository: &crate::settings::Repository, number: u64) {
        let held = mek_core::clock::lock(&self.resumed).remove(&(repository.to_string(), number)).unwrap_or_default();
        for h in held {
            if let Err(error) = self.runs.end(h, mek_runs::Ending::Cancelled, "The pull request was closed.").await {
                tracing::warn!(%repository, number, %error, "couldn't end a run left open for a closed pull request");
            }
            self.run_ended(h.run());
        }
    }

    /// Ends the runs an earlier start left open for pull request `number` other than `current`: they were for older
    /// pushes, nobody waits for their answer, and left open each start would resume them all again (20 runs on 7 simee
    /// pull requests at 17:47 UTC on 2026-12-19, 3 of them for #4492).
    async fn end_superseded(&self, repository: &crate::settings::Repository, number: u64, current: RunId) {
        let held = mek_core::clock::lock(&self.resumed).remove(&(repository.to_string(), number)).unwrap_or_default();
        for h in held.into_iter().filter(|h| h.run() != current) {
            let run = h.run();
            match self.runs.end(h, mek_runs::Ending::Cancelled, "A newer push replaced it.").await {
                Ok(_) => tracing::info!(%repository, number, run = %run, "ended a run a newer push replaced"),
                Err(error) => tracing::warn!(%repository, number, %error, "couldn't end a run a newer push replaced"),
            }
            self.run_ended(run);
        }
    }

    /// Records a run of the repository's default branch, if this run is on it, and logs what came of it.
    async fn look_run(&self, job: &Job, run: &RunEvent) {
        let result =
            self.retry.run(|_| self.record_run(job, run), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop }).await;
        match result {
            Ok(recorded) => tracing::info!(repository = %job.repository, run = run.run, recorded, "looked at a run"),
            Err(error) => tracing::error!(repository = %job.repository, run = run.run, %error, "could not record a run"),
        }
    }

    /// Fetches the repository into its mirror, when mek keeps mirrors, and logs how long each step took.
    async fn look_mirror(&self, job: &Job) {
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
                false
            }
        }
    }

    /// One try: a token for the repository, then the fetch off the async runtime. Also how long the
    /// token took, so the fetch's whole time is accounted for.
    async fn mirror_once(&self, job: &Job, store: &Arc<mek_git::Store>, name: &mek_git::Name) -> Result<(u128, mek_git::Fetched), Error> {
        let asked = self.clock.now();
        let github = self.github.installation(job.installation, &job.repository).await?;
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
    /// keeps no mirror of the repository yet or the fetch failed: then the run reads through the API.
    async fn run_mirror(&self, github: &InstallationApi<'_>, job: &Job, files: &Pipeline) -> Option<crate::mirrored::Mirror> {
        let store = self.mirror.clone()?;
        let name = mek_git::Name::parse(&job.repository.to_string())?;
        if !mirrored(&store, &name).await {
            return None;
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
                Some(crate::mirrored::Mirror::new(store, name))
            }
            Ok(Err(error)) => {
                tracing::warn!(repository = %job.repository, ms, %error, "the mirror can't serve this run; reading through the API");
                None
            }
            Err(_) => None,
        }
    }

    /// Asks GitHub which branch is the repository's default, and records the run only when its
    /// `head_branch` is that branch: the event's word is never believed.
    async fn record_run(&self, job: &Job, run: &RunEvent) -> Result<bool, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let repository = github.repository().await?;
        if run.head_branch != repository.default_branch {
            return Ok(false);
        }
        let about = MainRun {
            repository: mek_runs::Repository { id: repository.id, name: job.repository.to_string() },
            run: run.run,
            head_sha: run.head_sha.clone(),
            status: run.status,
            conclusion: run.conclusion,
            attempt: run.attempt,
        };
        self.main_runs.record(&about).await.map_err(Error::Runs)?;
        Ok(true)
    }

    /// The next step of the bisect of main's red run `run`, given the caller's progress: the group's base
    /// and how the failed job went at each merge tested so far; a merge to test that isn't started yet is
    /// started as `ci.yml` there (`bisect.rs`). Nothing calls it on its own yet: `ci.yml` has no inputs
    /// to take, and the App may not write to Actions.
    pub async fn bisect(
        &self,
        installation: u64,
        repository: &crate::Repository,
        run: u64,
        progress: &crate::Progress,
    ) -> Result<crate::Bisected, Error> {
        crate::bisect::step(&self.github, &*self.main_runs, installation, repository, run, progress).await
    }

    /// Opens an issue for main's red run with the evidence, or comments on the one open for its cause
    /// (`red_main.rs`). Nothing calls it on its own yet: the App may not write to Issues.
    pub async fn report_red_main(
        &self,
        installation: u64,
        repository: &crate::Repository,
        red: &crate::RedMain,
    ) -> Result<crate::Reported, Error> {
        crate::red_main::report(&self.github, installation, repository, red).await
    }

    async fn attempts(&self, job: &Job, number: u64) -> Result<Outcome, Error> {
        let receipt = match &job.kind {
            Kind::Pull(pull) => Some(pull.receipt),
            Kind::Group(group) => Some(group.receipt),
            Kind::Run(_) | Kind::Mirror | Kind::Push | Kind::Rerun(_) => None,
        };
        let stages = Stages::picked(receipt, &*self.clock);
        self.retry.run(|_| self.try_once(job, number, &stages), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop }).await
    }

    /// [`Worker::check`], and after a rate limit that ends soon, the wait for its end.
    async fn try_once(&self, job: &Job, number: u64, stages: &Stages) -> Result<Outcome, Error> {
        let outcome = self.check(job, number, stages).await;
        if let Err(Error::RateLimited { wait, .. }) = &outcome
            && *wait <= MAX_WAIT
        {
            self.retry.sleeper().sleep(*wait).await;
        }
        outcome
    }

    /// Posts a red "not judged", once, so that a pull request doesn't wait for a check that never comes: mek's
    /// verdict if the repository has a pipeline, else the check on `Cargo.lock`. False if there is nothing to say:
    /// no check is due, or an earlier one is there and stays. If GitHub doesn't say whether one is there, it posts
    /// nothing either: it could cover a right answer.
    ///
    /// Another mek can post its answer between that question and this check. Then it looks at the pull request
    /// once more, which puts an answer back on top.
    async fn give_up(&self, job: &Job, number: u64) -> Result<bool, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let pull = github.pull(number).await?;
        if !pull.open || !pull.into_default {
            return Ok(false);
        }
        // When GitHub doesn't say, the check of a repository without a pipeline, as before pipelines.
        let pipeline = match github.branch_sha(&pull.base_branch).await {
            Ok(base) => has_pipeline(&github, &pull, &base).await.unwrap_or(false),
            Err(_) => false,
        };
        let (name, verdict) = if pipeline { (VERDICT, pipeline::gave_up()) } else { (CHECK, Verdict::gave_up()) };
        // One that only says the run goes on again isn't an answer, nor is an earlier round's.
        if let Some(id) = github.newest_check(&pull.head, name).await?
            && self.answers_now(job, &pull.head, std::slice::from_ref(&id)).await?
        {
            return Ok(false);
        }
        // No commit in the id: the next event for this pull request is judged as if this weren't here.
        let id = format!("{JUDGE} gave up");
        github.post_check(&pull.head, name, &id, &verdict, receipt(job)).await?;
        let others: Vec<String> = github.all_checks(&pull.head, name).await?.into_iter().filter(|other| *other != id).collect();
        if !others.is_empty() && self.answers_now(job, &pull.head, &others).await? {
            self.attempts(job, number).await?;
        }
        Ok(true)
    }

    /// Posts the checks unless they are there. Safe to repeat from the start, after any failure.
    ///
    /// After posting it looks again: another mek (two run during a deploy) may have posted a newer answer
    /// meanwhile, which this one just covered. Whoever posts last looks last, so the newest check is right.
    async fn check(&self, job: &Job, number: u64, stages: &Stages) -> Result<Outcome, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let mut posted = None;
        for _ in 0..MAX_ROUNDS {
            // GitHub makes a pull request's merge commit after the push, in about a second or two, once asked for
            // the pull request. It is asked again every [`MERGE_POLL`] rather than after the retry's 1, 2 and 4 s.
            let mut polls = 0;
            // Whether the pipeline is there, per head: asked once, not on every poll.
            let mut known = None;
            // The layer below, by the branch the pull request is on: asked once, not on every poll.
            let mut stacked: Option<(String, Option<mek_runs::Below>)> = None;
            let (pull, found, below) = loop {
                let pull = github.pull(number).await?;
                if !pull.open {
                    return Ok(posted.unwrap_or(Outcome::Closed));
                }
                let below = if pull.into_default {
                    None
                } else {
                    if stacked.as_ref().is_none_or(|(on, _)| *on != pull.base_branch) {
                        stacked = Some((pull.base_branch.clone(), layer_below(&github, &pull).await?));
                    }
                    match stacked.as_ref().and_then(|(_, below)| below.clone()) {
                        Some(below) => Some(below),
                        None => return Ok(posted.unwrap_or(Outcome::OtherTarget)),
                    }
                };
                match files(&github, &pull, &mut known).await {
                    Err(Error::NotMerged) if polls < MERGE_POLLS => {
                        polls = polls.saturating_add(1);
                        self.retry.sleeper().sleep(MERGE_POLL).await;
                    }
                    found => break (pull, found?, below),
                }
            };
            if polls > 0 {
                tracing::info!(repository = %job.repository, number, polls, "waited for GitHub's merge commit");
            }
            let again = self.wanted(job, &pull.head);
            let conclusion = match found {
                Files::Legacy => self.legacy(&github, &pull, receipt(job), again).await?,
                Files::Verdict(verdict, id) => post_once(&github, &pull.head, VERDICT, &id, &verdict, receipt(job), again).await?,
                Files::Pipeline(files) => {
                    // Only if GitHub's merge is onto the layer below's newest commit: that is the one whose runs count.
                    let below = below.filter(|below| below.head.as_str() == files.base.as_str());
                    let subject = Subject {
                        head: &pull.head,
                        repository_id: pull.repository_id,
                        scope: Scope::Pull(number),
                        change: json!({ "number": number, "labels": pull.labels }),
                        own: !pull.fork,
                        below,
                        proof: None,
                        note: None,
                        push: false,
                    };
                    self.pipeline(&github, job, &subject, &files, stages).await?
                }
            };
            if again && self.wanted(job, &pull.head) {
                // No run, so no round: the check posted is the answer.
                self.reruns.answers(&job.repository.to_string(), number, 1);
            }
            match conclusion {
                Some(conclusion) => posted = Some(Outcome::Posted(conclusion)),
                None => return Ok(posted.unwrap_or(Outcome::AlreadyPosted)),
            }
        }
        Ok(posted.unwrap_or(Outcome::AlreadyPosted))
    }

    /// The check on `Cargo.lock`, against where the branch left its target. `None` if it is there.
    /// With `again` it is judged and posted all the same.
    async fn legacy(
        &self,
        github: &InstallationApi<'_>,
        pull: &Pull,
        began: Option<i64>,
        again: bool,
    ) -> Result<Option<Conclusion>, Error> {
        let base = github.merge_base(&pull.base, &pull.head).await?;
        self.legacy_at(github, &base, &pull.head, began, again).await
    }

    /// The check on `Cargo.lock` at `head`, against `base`. `None` if it is there.
    async fn legacy_at(
        &self,
        github: &InstallationApi<'_>,
        base: &Sha,
        head: &Sha,
        began: Option<i64>,
        again: bool,
    ) -> Result<Option<Conclusion>, Error> {
        // Everything the verdict depends on, besides the commit the check is on.
        let id = format!("{JUDGE} {base}");
        if !again && github.newest_check(head, CHECK).await?.as_deref() == Some(&id) {
            return Ok(None);
        }
        let verdict = self.judge.judge(github.lockfile(base).await?, github.lockfile(head).await?).await?;
        github.post_check(head, CHECK, &id, &verdict, began).await?;
        Ok(Some(verdict.conclusion))
    }

    /// Runs the pipeline, unless a run of these files has ended, and posts mek's verdict with every job in it.
    /// `None` if the verdict is there, or another mek has the run now.
    async fn pipeline(
        &self,
        github: &InstallationApi<'_>,
        job: &Job,
        subject: &Subject<'_>,
        files: &Pipeline,
        stages: &Stages,
    ) -> Result<Option<Conclusion>, Error> {
        // The files decide the answer, with mek's version, which fixes the judge's.
        let id = crate::pipeline::external_id(&files.merge.to_string());
        // Main's own run posts nothing, so it has no verdict to find: a run that has ended is found in the store.
        let newest = if subject.push { Vec::new() } else { github.newest_checks(subject.head).await? };
        let shown = newest.iter().find(|(name, _)| name == VERDICT).map(|(_, id)| id.as_str());
        if let Some(shown) = shown.filter(|shown| crate::rerun::without_round(shown) == id)
            && !self.wanted(job, subject.head)
            // Only a pull request's files have rounds, and the newest one speaks, also when GitHub has only an earlier one's.
            && (!matches!(subject.scope, Scope::Pull(_)) || self.answers_now(job, subject.head, &[shown.to_owned()]).await?)
        {
            return Ok(None);
        }
        let gone = |id| Error::Runs(mek_runs::Error::Store(format!("run {id} is gone")));
        let (mut run_id, mut timing) = self.open_and_run(github, job, subject, files, shown, stages).await?;
        let (mut run, mut jobs) = self.runs.look(run_id).await.map_err(Error::Runs)?.ok_or_else(|| gone(run_id))?;
        // A run that a deploy interrupted can end with the old judge's answer. Its verdict isn't posted, not even for a
        // moment, as a green one could merge the pull request: the round that judges again comes first.
        let stale = jobs.iter().any(crate::rerun::judged_by_another);
        if stale && run.outcome.is_some() && matches!(subject.scope, Scope::Pull(_)) {
            (run_id, timing) = self.open_and_run(github, job, subject, files, shown, stages).await?;
            (run, jobs) = self.runs.look(run_id).await.map_err(Error::Runs)?.ok_or_else(|| gone(run_id))?;
        }
        if run.outcome.is_none() {
            return Ok(None);
        }
        if subject.push {
            // Main's run writes what pull requests read; it judges nothing, so it posts no check on the commit.
            tracing::info!(repository = %job.repository, run = run_id, outcome = ?run.outcome, "main's run ended");
            return Ok(None);
        }
        // One check per commit (owner, 2026-12-19): the jobs are in its summary, not checks of their own.
        let verdict = pipeline::run_verdict_with_jobs(&run, &jobs, subject.note.as_deref());
        let id = crate::rerun::with_round(&id, run.about.round);
        github.post_check(subject.head, VERDICT, &id, &verdict, receipt(job)).await?;
        if let Some(mut timing) = timing {
            timing.api_calls = Some(i64::try_from(github.calls()).unwrap_or(i64::MAX));
            self.record_verdict(job, run_id, timing, stages).await;
        }
        Ok(Some(verdict.conclusion))
    }

    /// Fills in the push-to-verdict time at the moment the verdict was posted, stores the run's
    /// timing (once: a verdict posted again never overwrites it), and observes the metrics. Best
    /// effort: a store that won't take the timing must not turn a posted verdict into a failure.
    ///
    /// For a merge group, push-to-verdict is from when the queue made the group's commit, and its metrics are the
    /// queue's own, apart from the pull requests'.
    async fn record_verdict(&self, job: &Job, run: RunId, mut timing: Timing, stages: &Stages) {
        let (kind, start) = match &job.kind {
            Kind::Pull(pull) => ("pull", pull.push_time),
            Kind::Group(group) => ("group", group.made),
            Kind::Run(_) | Kind::Mirror | Kind::Push | Kind::Rerun(_) => ("pull", None),
        };
        if let Some(start) = start {
            // A timestamp from GitHub ahead of mek's clock is no time, never a negative one.
            timing.push_to_verdict_ms = Some(time::unix_ms(&*self.clock).saturating_sub(start).max(0));
        }
        match self.runs.record_timing(run, timing.clone()).await {
            Ok(true) => {
                if let Some(metrics) = &self.metrics {
                    if kind == "group" {
                        metrics.observe_queue_verdict(timing.push_to_verdict_ms, timing.run_ms, timing.computed_ms);
                    } else {
                        metrics.observe_verdict(timing.push_to_verdict_ms, timing.webhook_ms, timing.run_ms, timing.computed_ms);
                    }
                    if let Some(calls) = timing.api_calls {
                        metrics.observe_api_calls(kind, calls);
                    }
                    let trace = stages.observe(metrics, &*self.clock);
                    tracing::info!(run, trace = %trace, "push to verdict");
                }
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(run, %error, "could not record a run's timing"),
        }
    }

    /// Makes a source token for `job`'s repository whenever it is called: a machine job's, as it is dispatched.
    fn mint_for(&self, job: &Job) -> crate::archive::Mint {
        let (github, installation, repository) = (self.github.clone(), job.installation, job.repository.clone());
        Arc::new(move || {
            let (github, repository) = (github.clone(), repository.clone());
            Box::pin(async move {
                let api = github.installation(installation, &repository).await.map_err(|e| e.to_string())?;
                api.machine_token().await.map_err(|e| e.to_string())
            })
        })
    }

    /// The run of these files: this mek runs the program unless the run has ended or a later mek has it.
    /// `None` for the timing when the run had already ended and wasn't run here: then its timing was
    /// recorded when it first ended, or can't be measured.
    async fn open_and_run(
        &self,
        github: &InstallationApi<'_>,
        job: &Job,
        subject: &Subject<'_>,
        files: &Pipeline,
        shown: Option<&str>,
        stages: &Stages,
    ) -> Result<(RunId, Option<Timing>), Error> {
        let boot = *self.boot.get_or_try_init(|| self.runs.boot()).await.map_err(Error::Runs)?;
        let commit = |sha: &Sha| mek_runs::Commit::new(sha.as_str()).ok_or(Error::Answer { what: "reading the pull request" });
        let repository = mek_runs::Repository { id: subject.repository_id, name: job.repository.to_string() };
        let round = if subject.push { mek_runs::PUSH_ROUND } else { 1 };
        let mut about = NewRun { repository, scope: subject.scope, files: commit(&files.merge)?, head: Some(commit(subject.head)?), round };
        // Older runs of the same pull request or of main's push end whichever way this one is known, so a run that
        // GitHub's errors left open doesn't stay open over restarts.
        let supersede = async |current: RunId| match subject.scope {
            mek_runs::Scope::Pull(number) => self.end_superseded(&job.repository, number, current).await,
            mek_runs::Scope::Main if subject.push => self.end_superseded(&job.repository, PUSH, current).await,
            mek_runs::Scope::Main | mek_runs::Scope::Group(_) => {}
        };
        let (opened, again) = self.open_round(boot, &job.repository.to_string(), subject, &mut about).await?;
        let held = match opened {
            Opened::New(held) | Opened::Mine(held) => held,
            // An earlier start of mek stopped in the middle of it, or it has ended.
            Opened::Known(run) => {
                let found = self.runs.take_over(boot).await.map_err(Error::Runs)?.runs.into_iter().find(|(held, _)| held.run() == run);
                let Some((held, _)) = found else {
                    supersede(run).await;
                    return Ok((run, None));
                };
                held
            }
        };
        supersede(held.run()).await;
        if let Scope::Pull(_) = subject.scope {
            self.show_running(github, subject.head, &about, shown, receipt(job)).await?;
        }
        let (push_time, receipt) = match &job.kind {
            Kind::Pull(pull) => (pull.push_time, pull.receipt),
            Kind::Group(group) => (group.made, group.receipt),
            Kind::Run(_) | Kind::Mirror | Kind::Push | Kind::Rerun(_) => (None, 0),
        };
        let change = subject.change.clone();
        let mirror = self.run_mirror(github, job, files).await;
        let nap = |wait| -> futures_util::future::BoxFuture<'_, ()> { Box::pin(self.retry.sleeper().sleep(wait)) };
        let workflows = crate::actions::Workflows {
            github: &self.github,
            installation: job.installation,
            repository: &job.repository,
            own: subject.own,
            nap: &nap,
        };
        let trust_local = match &self.trust {
            Some(trust) if subject.own && matches!(subject.scope, Scope::Pull(_)) => {
                trust.local(&job.repository.to_string()).await.unwrap_or_else(|error| {
                    tracing::warn!(%error, "could not read the trust setting: no local answer counts");
                    false
                })
            }
            _ => false,
        };
        // A store that doesn't answer isn't "never set": the run waits for the retry rather than see packages its repository doesn't name.
        let packages = match &self.packages {
            Some(packages) => packages
                .named(&job.repository.to_string())
                .await
                .map_err(|e| Error::Runs(mek_runs::Error::Store(format!("the `packages` setting: {e}"))))?,
            None => None,
        };
        let context = pipeline::Context {
            trust_local,
            packages,
            own: subject.own,
            push: subject.push,
            below: subject.below.clone(),
            proof: subject.proof,
            workflows: Some(&workflows),
            github,
            judge: &self.judge,
            store: &*self.runs,
            held,
            round: about.round,
            again,
            base: &files.base,
            merge: &files.merge,
            head: subject.head,
            change,
            trees: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            rules_file: std::sync::Mutex::new(None),
            changed: std::sync::Mutex::new(None),
            push_time,
            receipt,
            clock: &*self.clock,
            repository: job.repository.to_string(),
            provenance: self.provenance.as_deref(),
            mirror,
            machines: self.machines.clone(),
            places: self.places.clone(),
            fetch_cache: self.fetch_cache.clone(),
            grotz: self.grotz.clone(),
            presence: self.presence.clone().unwrap_or_else(|| Arc::new(crate::archive::HttpPresence(self.github.http.clone()))),
            mint: self.mint_for(job),
        };
        stages.planned(&*self.clock);
        let ran = context.run(&files.source).await;
        stages.answered(&*self.clock);
        self.run_ended(held.run());
        ran.map(|(run, timing)| (run.id, Some(timing)))
    }
}

/// How often mek asks for a pull request again while GitHub makes its merge commit, and how many times before
/// the retry's slower steps take over: 10 s in all. Each ask is a few API calls.
const MERGE_POLL: Duration = Duration::from_millis(250);
const MERGE_POLLS: u32 = 40;

/// The key under which `resumed` keeps the open runs of main's pushes: no pull request has this number.
const PUSH: u64 = 0;

/// When mek accepted the delivery behind `job`: where its checks' time starts. `None` for a kind that has none.
fn receipt(job: &Job) -> Option<i64> {
    match &job.kind {
        Kind::Pull(pull) => Some(pull.receipt),
        Kind::Group(group) => Some(group.receipt),
        Kind::Run(_) | Kind::Mirror | Kind::Push | Kind::Rerun(_) => None,
    }
}

/// Posts the check unless the newest of its name has this id and nobody asked for it `again`. `None` if it is there.
async fn post_once(
    github: &InstallationApi<'_>,
    at: &Sha,
    name: &str,
    id: &str,
    verdict: &Verdict,
    began: Option<i64>,
    again: bool,
) -> Result<Option<Conclusion>, Error> {
    if !again && github.newest_check(at, name).await?.as_deref() == Some(id) {
        return Ok(None);
    }
    github.post_check(at, name, id, verdict, began).await?;
    Ok(Some(verdict.conclusion))
}

/// The files a pull request is tested with: GitHub's merge of it into its target's newest commit, and the pipeline in
/// them. A fork's own pipeline is never run: the target's is.
///
/// `known` keeps whether the pipeline is there for a head, so that polling for the merge commit asks GitHub only
/// for the pull request: one call a poll rather than four.
async fn files(github: &InstallationApi<'_>, pull: &Pull, known: &mut Option<(Sha, bool)>) -> Result<Files, Error> {
    let Some(merge) = &pull.merge else {
        if pull.mergeable != Some(false) && matches!(known, Some((head, true)) if *head == pull.head) {
            return Err(Error::NotMerged);
        }
        // A pull request's `base.sha` can lag behind the target branch once the branch moves, while
        // GitHub's merge commit is made on the newer tip. Ask the branch for its current commit.
        let base = github.branch_sha(&pull.base_branch).await?;
        if !pipeline_known(github, pull, &base, known).await? {
            return Ok(Files::Legacy);
        }
        if pull.mergeable == Some(false) {
            return Ok(Files::Verdict(pipeline::conflict(), format!("{JUDGE} conflict {base}")));
        }
        return Err(Error::NotMerged);
    };
    let tip = github.branch_sha(&pull.base_branch).await?;
    // GitHub can still show the merge of an older commit of the pull request: that one isn't it. Its merge into an
    // older commit of the target is, as on GitHub's own runners: GitHub makes it again only when it gets round to
    // it, which on a busy target (simee's main, every few minutes) was not within 40 polls, and those pull requests
    // went unjudged (2026-12-19, 17:25 to 18:02 UTC).
    let base = match github.parents(merge).await?.as_slice() {
        [onto, of] if *of == pull.head && (*onto == tip || github.on_line(onto, &tip).await?) => onto.clone(),
        _ => return if pipeline_known(github, pull, &tip, known).await? { Err(Error::NotMerged) } else { Ok(Files::Legacy) },
    };
    let at = if pull.fork { &base } else { merge };
    let file = github.file("reading the pipeline", at, pipeline::FILE, pipeline::MAX_SOURCE).await?;
    Ok(match pipeline::source(file) {
        None => Files::Legacy,
        Some(Err(verdict)) => Files::Verdict(verdict, format!("{JUDGE} unread {merge}")),
        Some(Ok(source)) => Files::Pipeline(Pipeline { source, base, merge: merge.clone() }),
    })
}

/// The most pull requests below one in a stack.
const MAX_BELOW: usize = 16;

/// The layer below `pull` in a stack, if it is one: its branch is on the branch of the repository's one open pull
/// request from that branch, and so on down to the default branch. Never for a fork's pull request.
async fn layer_below(github: &InstallationApi<'_>, pull: &Pull) -> Result<Option<mek_runs::Below>, Error> {
    if pull.fork {
        return Ok(None);
    }
    let mut first = None;
    let mut on = pull.base_branch.clone();
    for _ in 0..MAX_BELOW {
        let Some((number, head, base)) = github.open_pull_from(&on).await? else { return Ok(None) };
        let head = mek_runs::Commit::new(head.as_str()).ok_or(Error::Answer { what: "reading the pull request below" })?;
        first.get_or_insert(mek_runs::Below { number, head });
        if base == pull.default_branch {
            return Ok(first);
        }
        on = base;
    }
    Ok(None)
}

/// [`has_pipeline`], kept in `known` for the pull request's head.
async fn pipeline_known(github: &InstallationApi<'_>, pull: &Pull, base: &Sha, known: &mut Option<(Sha, bool)>) -> Result<bool, Error> {
    if let Some((head, there)) = known
        && *head == pull.head
    {
        return Ok(*there);
    }
    let there = has_pipeline(github, pull, base).await?;
    *known = Some((pull.head.clone(), there));
    Ok(there)
}

/// Whether the target has a pipeline, or the pull request adds one: for when there are no merged files to look in.
async fn has_pipeline(github: &InstallationApi<'_>, pull: &Pull, base: &Sha) -> Result<bool, Error> {
    let commits = if pull.fork { vec![base] } else { vec![base, &pull.head] };
    for at in commits {
        if !matches!(github.file("reading the pipeline", at, pipeline::FILE, pipeline::MAX_SOURCE).await?, File::Missing) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::api::MAX_ANSWER;
    use crate::fake::{
        FakeGithub, REPOSITORY_ID, Trouble, delivery, delivery_with_time, group_delivery, group_delivery_at, group_delivery_of,
        run_delivery, sha, sign,
    };
    use crate::lock::{MAX_LOCK, Report};
    use crate::webhook::{Answer, Signature};
    use mek_core::clock::{Clock as _, Fake};
    use mek_core::retry::Instant;

    mod amounts;
    mod mask;
    mod rerun;
    mod shared_level;
    mod shell_inputs;
    mod sweep;
    mod together;

    #[test]
    fn git_reads_from_the_host_the_api_belongs_to() {
        assert_eq!(git_host("https://api.github.com"), "https://github.com");
        assert_eq!(git_host("https://api.github.com/"), "https://github.com");
        assert_eq!(git_host("https://ghe.example.com/api/v3"), "https://ghe.example.com");
        assert_eq!(git_host("http://127.0.0.1:9000"), "http://127.0.0.1:9000");
    }

    struct App {
        github: Arc<FakeGithub>,
        receiver: Receiver,
        worker: Worker<Instant>,
        pem: String,
        clock: SharedClock,
    }

    /// A `Cargo.lock` with one published package. A change of only its checksum is a problem.
    fn lockfile(checksum: &str) -> String {
        format!("version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = \"registry+x\"\nchecksum = \"{checksum}\"\n")
    }

    /// An App whose GitHub has pull request 5, from `sha(1)` on main to `sha(2)`, which changes a checksum
    /// in `Cargo.lock`. Main has moved on to `sha(3)`.
    fn app() -> App {
        let pem = mek_testkit::rsa_key();
        let clock: SharedClock = Arc::new(Fake::default());
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        github.lock_at(&sha(1), &lockfile("one"));
        github.lock_at(&sha(2), &lockfile("two"));
        github.lock_at(&sha(3), &lockfile("three"));
        github.pull(5, &sha(2), &sha(3), &sha(1));
        app_at(github, pem, clock)
    }

    fn app_at(github: Arc<FakeGithub>, pem: String, clock: SharedClock) -> App {
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (receiver, worker) = start(settings, github.clone(), clock.clone(), Instant::default());
        App { github, receiver, worker, pem, clock }
    }

    impl App {
        /// A second mek for the same GitHub.
        fn another(&self) -> App {
            app_at(self.github.clone(), self.pem.clone(), self.clock.clone())
        }

        fn deliver(&self, action: &str) {
            self.deliver_for(action, 5);
        }

        fn deliver_for(&self, action: &str, number: u64) {
            let body = delivery(action, number);
            let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
            assert_eq!(self.receiver.receive(&signature, Some(b"pull_request"), &body), Answer::Queued);
        }

        /// [`deliver`] with a pinned `pull_request.updated_at`, for the push-to-verdict timing.
        fn deliver_at(&self, action: &str, updated_at: &str) {
            let body = delivery_with_time(action, 5, Some(updated_at));
            let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
            assert_eq!(self.receiver.receive(&signature, Some(b"pull_request"), &body), Answer::Queued);
        }

        fn deliver_run(&self, action: &str, run: u64, head_branch: &str, head_sha: &str, conclusion: Option<&str>) {
            let body = run_delivery(action, run, head_branch, head_sha, conclusion);
            let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
            assert_eq!(self.receiver.receive(&signature, Some(b"workflow_run"), &body), Answer::Queued);
        }

        async fn work(&self) {
            while let Some(job) = self.worker.queue.take(false) {
                self.worker.look(&job).await;
            }
        }

        /// Each posted check as `commit conclusion id`.
        fn checks(&self) -> Vec<String> {
            let text = |c: &serde_json::Value, key: &str| c[key].as_str().unwrap_or_default().to_owned();
            let line = |c: &serde_json::Value| format!("{} {} {}", text(c, "head_sha"), text(c, "conclusion"), text(c, "external_id"));
            self.github.checks().iter().map(line).collect()
        }
    }

    fn expected(head: u8, conclusion: &str, base: u8) -> String {
        format!("{} {conclusion} {JUDGE} {}", sha(head), sha(base))
    }

    /// The fake checks the App's token, the installation's, and what each may do.
    #[tokio::test]
    async fn a_delivery_becomes_one_check_on_the_pull_requests_commit() {
        let app = app();
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.checks(), [expected(2, "failure", 1)]);
        let check = app.github.checks().remove(0);
        assert_eq!((check["name"].as_str(), check["status"].as_str()), (Some("mek / Cargo.lock"), Some("completed")));
        assert_eq!(check["output"]["title"], "1 problem");
        assert_eq!(app.github.files_read(), [sha(1), sha(2)], "where the branch left main, not main as it is now");
    }

    /// GitHub repeats a delivery when someone asks it to, and a captured one can be sent again.
    #[tokio::test]
    async fn a_replayed_delivery_changes_nothing() {
        let app = app();
        for action in ["opened", "opened", "synchronize", "reopened"] {
            app.deliver(action);
            app.work().await;
        }
        assert_eq!(app.checks(), [expected(2, "failure", 1)]);

        // An old delivery after a push: mek looks at what is there now, not at what was sent.
        app.github.lock_at(&sha(4), &lockfile("one"));
        app.github.pull(5, &sha(4), &sha(3), &sha(1));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.checks(), [expected(2, "failure", 1), expected(4, "success", 1)]);

        app.github.close(5);
        app.deliver("reopened");
        app.work().await;
        assert_eq!(app.checks().len(), 2, "a closed pull request gets no check");
    }

    #[tokio::test]
    async fn a_failure_that_may_pass_is_tried_again_and_posts_once() {
        let app = app();
        // The second answer is lost after GitHub did the work: the retry finds the check.
        for trouble in [Trouble::Status(502), Trouble::LostAfter("POST /repos/octo/repo/check-runs")] {
            app.github.trouble(trouble);
        }
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.checks(), [expected(2, "failure", 1)]);
        assert_eq!(app.worker.retry.sleeper().recorded().len(), 2);
    }

    #[tokio::test]
    async fn a_failure_that_stays_is_not_repeated_and_doesnt_stop_the_worker() {
        for trouble in [Trouble::Status(401), Trouble::Status(403), Trouble::Status(404), Trouble::TokenAsText] {
            let app = app();
            app.github.trouble(trouble);
            app.deliver("opened");
            app.work().await;
            let gave_up = format!("{} failure {JUDGE} gave up", sha(2));
            assert_eq!(app.checks(), std::slice::from_ref(&gave_up), "the pull request doesn't wait for nothing");
            assert_eq!(app.worker.retry.sleeper().recorded().len(), 0);
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.checks(), [gave_up, expected(2, "failure", 1)], "and is judged at the next event");
        }
    }

    /// GitHub stays broken where it matters: the check says so, once, and covers no earlier answer.
    #[tokio::test]
    async fn giving_up_posts_a_red_check_and_keeps_an_earlier_one() {
        let app = app();
        app.github.trouble(Trouble::Broken("/repos/octo/repo/contents/"));
        for _ in 0..2 {
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.checks(), [format!("{} failure {JUDGE} gave up", sha(2))]);
        }
        assert_eq!(app.github.checks()[0]["output"]["title"], "Not judged");
        assert_eq!(app.worker.retry.sleeper().recorded().len(), 6, "three retries each");
    }

    /// GitHub doesn't list the commit's checks, so mek can't know whether a right answer is there.
    #[tokio::test]
    async fn giving_up_covers_no_answer_that_it_cant_see() {
        let app = app();
        app.github.lock_at(&sha(2), &lockfile("one"));
        app.deliver("opened");
        app.work().await;
        app.github.trouble(Trouble::Broken("/repos/octo/repo/commits/"));
        app.deliver("synchronize");
        app.work().await;
        assert_eq!(app.checks(), [expected(2, "success", 1)]);
    }

    /// Another mek's answer arrives between this one's last look and its "not judged".
    #[tokio::test]
    async fn giving_up_just_after_another_mek_answered_puts_the_answer_back() {
        let app = app();
        app.github.lock_at(&sha(2), &lockfile("one"));
        let other = app.another();
        other.deliver("opened");
        other.work().await;
        let answer = app.github.checks().remove(0);
        app.github.forget_checks();

        app.github.trouble(Trouble::Status(401));
        app.github.trouble(Trouble::Overtaken(answer));
        app.deliver("opened");
        app.work().await;
        let good = expected(2, "success", 1);
        assert_eq!(app.checks(), [good.clone(), format!("{} failure {JUDGE} gave up", sha(2)), good]);
    }

    /// A 403 is a rate limit only if its headers say so, and a long one isn't waited for.
    #[tokio::test]
    async fn a_rate_limit_is_waited_for_within_a_minute() {
        let now = Fake::default().unix().as_secs();
        let limited = |status, headers: &[(&'static str, u64)]| Trouble::Limited(status, headers.to_vec());
        let cases = [
            (limited(403, &[("retry-after", 7)]), Some(7)),
            (limited(429, &[("retry-after", 60)]), Some(60)),
            (limited(403, &[("x-ratelimit-remaining", 0), ("x-ratelimit-reset", now + 30)]), Some(30)),
            (limited(403, &[("x-ratelimit-remaining", 0)]), Some(60)),
            (limited(403, &[("x-ratelimit-remaining", 0), ("x-ratelimit-reset", now + 3600)]), None),
            (limited(429, &[("retry-after", u64::MAX)]), None),
            (limited(403, &[("x-ratelimit-remaining", 12)]), None),
        ];
        for (trouble, wait) in cases {
            let app = app();
            app.github.trouble(trouble);
            app.deliver("opened");
            app.work().await;
            let slept = app.worker.retry.sleeper().recorded();
            assert_eq!(slept.first().map(Duration::as_secs), wait, "then a moment before the retry: {slept:?}");
            let conclusion = if wait.is_some() { expected(2, "failure", 1) } else { format!("{} failure {JUDGE} gave up", sha(2)) };
            assert_eq!(app.checks(), [conclusion]);
        }
    }

    /// The regression of the review of #3: pull request 6 has the same commit as 5, for a branch that already
    /// has its `Cargo.lock`. Compared with that branch nothing changes, and a green check for 6 would have
    /// covered 5's grey or red one.
    #[tokio::test]
    async fn another_pull_request_with_the_same_commit_never_turns_its_check_green() {
        for conclusion in ["neutral", "failure"] {
            for order in [[5, 6], [6, 5]] {
                let app = app();
                if conclusion == "neutral" {
                    app.github.remove_lock(&sha(1));
                    app.github.remove_lock(&sha(2));
                }
                app.github.lock_at(&sha(6), &lockfile("two"));
                app.github.pull_into("has-it-already", 6, &sha(2), &sha(6), &sha(6));
                for number in order {
                    app.deliver_for("opened", number);
                    app.work().await;
                }
                app.deliver_for("reopened", 6);
                app.work().await;
                assert_eq!(app.checks(), [expected(2, conclusion, 1)], "{order:?}");
            }
        }
    }

    /// Retargeting doesn't take a check back or cover it, and a pull request that comes to the default branch
    /// is judged then.
    #[tokio::test]
    async fn a_retargeted_pull_request_is_judged_only_against_the_default_branch() {
        let app = app();
        app.github.lock_at(&sha(6), &lockfile("two"));
        app.github.pull_into("has-it-already", 5, &sha(2), &sha(6), &sha(6));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.checks().len(), 0);
        app.github.pull(5, &sha(2), &sha(3), &sha(1));
        app.deliver("edited");
        app.work().await;
        assert_eq!(app.checks(), [expected(2, "failure", 1)]);
        app.github.pull_into("has-it-already", 5, &sha(2), &sha(6), &sha(6));
        app.deliver("edited");
        app.work().await;
        assert_eq!(app.checks(), [expected(2, "failure", 1)]);
    }

    /// A layer of a stack is judged before it is moved onto the default branch: its branch is on the branch of the
    /// one open pull request from it, which is on the default branch. A fork's pull request of the same branch
    /// name doesn't make a stack, and a branch with no pull request from it isn't one either.
    #[tokio::test]
    async fn a_layer_of_a_stack_is_judged_where_it_is() {
        for (fork, stacked) in [(false, true), (true, false)] {
            let app = app();
            app.github.lock_at(&sha(6), &lockfile("two"));
            app.github.pull(6, &sha(6), &sha(1), &sha(1));
            app.github.branch_of(6, "lower");
            if fork {
                app.github.fork(6);
            }
            app.github.pull_into("lower", 5, &sha(2), &sha(6), &sha(6));
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.checks().len(), usize::from(stacked), "fork below: {fork}");
        }
    }

    /// Two meks work during a deploy. The slow one began before main took in a part of the branch, so its
    /// answer is old when it arrives last. It notices and puts the newer one back on top.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_old_answer_that_arrives_last_doesnt_stay_on_top() {
        let (began, has_began) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(Some(released));
        let problem = |old: &str| if old == lockfile("one") { vec!["x".to_owned()] } else { Vec::new() };
        let judge = move |old: &str, _: &str| {
            if let Some(released) = mek_core::clock::lock(&released).take() {
                let _ = began.send(());
                let _ = released.recv();
            }
            Ok(Report { problems: problem(old), ..Report::default() })
        };
        let mut slow = app();
        slow.worker.judge = Judge::with(judge, Duration::from_secs(30));
        let mut quick = slow.another();
        quick.worker.judge = Judge::with(move |old, _| Ok(Report { problems: problem(old), ..Report::default() }), Duration::from_secs(30));
        let github = slow.github.clone();

        slow.deliver("opened");
        let slow = tokio::spawn(async move { slow.work().await });
        tokio::task::spawn_blocking(move || has_began.recv()).await.expect("join").expect("the slow one began");
        github.pull(5, &sha(2), &sha(3), &sha(3));
        quick.deliver("synchronize");
        quick.work().await;
        assert_eq!(quick.checks(), [expected(2, "success", 3)]);
        release.send(()).expect("the slow one waits");
        slow.await.expect("join");
        assert_eq!(quick.checks(), [expected(2, "success", 3), expected(2, "failure", 1), expected(2, "success", 3)]);
    }

    thread_local! {
        pub(crate) static LOG: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    struct ThisThread;

    impl std::io::Write for ThisThread {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            LOG.with_borrow_mut(|log| log.extend_from_slice(bytes));
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Keeps what each thread logs, for that thread. The subscriber is the whole process's: `cargo test` runs
    /// the tests as threads of one, and with a subscriber for one thread only, tracing lets whichever thread
    /// logs a line first decide whether anyone wants it. Then this test's lines went missing.
    pub(crate) fn keep_logs() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let subscriber = tracing_subscriber::fmt().with_max_level(tracing::Level::TRACE).with_writer(|| ThisThread).finish();
            tracing::subscriber::set_global_default(subscriber).expect("the only one");
            // For the lines that another thread reached while that was going on.
            tracing::callsite::rebuild_interest_cache();
        });
    }

    /// A finding starts with a name the pull request's author chose. It is in the check, as text, and not
    /// in the log at all.
    #[tokio::test]
    async fn findings_go_to_the_check_and_never_to_the_log() {
        keep_logs();
        let limit = Duration::from_secs(30);
        let finding = || "::error::x @someone".to_owned();
        let judges = [
            Judge::with(move |_, _| Ok(Report { problems: vec![finding()], ..Report::default() }), limit),
            Judge::with(move |_, _| Err(finding()), limit),
        ];
        for judge in judges {
            let mut app = app();
            app.worker.judge = judge;
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.checks(), [expected(2, "failure", 1)]);
            let summary = app.github.checks()[0]["output"]["summary"].as_str().expect("a summary").to_owned();
            assert!(summary.contains("```\n::error::x @someone\n```"), "{summary}");
        }
        let log = String::from_utf8(LOG.take()).expect("text");
        assert_eq!(log.matches("looked at a pull request").count(), 2, "{log}");
        assert!(!log.contains("error::") && !log.contains("someone"), "{log}");
    }

    /// A delivery and the look it asks for, logged at TRACE, show no credential: not the webhook secret, the App's
    /// key, the App's token (a JWT, whose header starts `eyJhbGci`) or the installation's (`ghs_`).
    #[tokio::test]
    async fn credentials_never_reach_the_log() {
        keep_logs();
        let app = app();
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.checks(), [expected(2, "failure", 1)]);
        let log = String::from_utf8(LOG.take()).expect("text");
        assert!(log.contains("looked at a pull request"), "{log}");
        let key = app.pem.lines().nth(1).expect("a line of the key");
        for secret in [crate::fake::SECRET, key, "eyJhbGci", "ghs_"] {
            assert!(!log.contains(secret), "{secret} in {log}");
        }
    }

    #[tokio::test]
    async fn a_lockfile_over_the_limit_is_red() {
        // Just over mek's limit, and over what it reads of any answer.
        for length in [MAX_LOCK + 1, MAX_ANSWER + 1] {
            let app = app();
            app.github.lock_at(&sha(2), &"x".repeat(length));
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.checks(), [expected(2, "failure", 1)]);
            assert_eq!(app.github.checks()[0]["output"]["title"], "Too large to judge");
            assert_eq!(app.worker.retry.sleeper().recorded().len(), 0, "asking again gives the same");
        }
    }

    /// A start asks GitHub again for the pull request delivery it failed while mek was down, and for nothing
    /// it answered.
    #[tokio::test]
    async fn a_start_asks_again_for_a_delivery_mek_missed() {
        let app = app();
        let now = time::unix_ms(&*app.clock);
        let at = |ago_ms: i64| time::rfc3339(now.saturating_sub(ago_ms)).expect("a time");
        app.github.delivered(11, "missed", "pull_request", &at(90_000), 503);
        app.github.delivered(12, "answered", "pull_request", &at(60_000), 202);
        app.github.delivered(13, "timed-out", "push", &at(30_000), 0);
        app.worker.run(std::future::ready(())).await;
        assert_eq!(app.github.redelivered(), [11, 13]);
    }

    /// Stopping finishes what waits, then takes no more: GitHub shows those deliveries as failed.
    #[tokio::test]
    async fn stopping_empties_the_queue_and_closes_it() {
        let app = app();
        app.deliver("opened");
        app.worker.run(std::future::ready(())).await;
        assert_eq!(app.github.checks().len(), 1);
        let body = delivery("opened", 5);
        let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
        assert_eq!(app.receiver.receive(&signature, Some(b"pull_request"), &body), Answer::Busy);
    }

    /// A machine that never answers: the job waits as long as the test does.
    struct Never;

    impl crate::Machines for Never {
        fn run(
            &self,
            _tenant: String,
            _pool: Option<mek_machines::provider::Pool>,
            _job: String,
            _size: mek_machines::Size,
            _spec: mek_machines::job::Spec,
        ) -> crate::Running {
            Box::pin(std::future::pending())
        }
    }

    /// A machine that counts its dispatches and never answers.
    #[derive(Default)]
    struct NeverCounted(std::sync::atomic::AtomicUsize);

    impl crate::Machines for NeverCounted {
        fn run(
            &self,
            _tenant: String,
            _pool: Option<mek_machines::provider::Pool>,
            _job: String,
            _size: mek_machines::Size,
            _spec: mek_machines::job::Spec,
        ) -> crate::Running {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(std::future::pending())
        }
    }

    /// A newer delivery for a pull request whose run waits on a machine stops that run and looks again at once,
    /// rather than wait for the older run's machines.
    #[tokio::test(start_paused = true)]
    async fn a_newer_delivery_stops_the_older_run_of_its_pull_request() {
        let mut app = pipeline_app("await test();", &lockfile("three"));
        let machines = Arc::new(NeverCounted::default());
        app.worker.machines = Some(machines.clone());
        app.deliver("opened");
        let receiver = &app.receiver;
        let dispatched = |n: usize| {
            let machines = machines.clone();
            async move {
                while machines.0.load(std::sync::atomic::Ordering::SeqCst) < n {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        };
        let stop = async {
            dispatched(1).await;
            let body = delivery("synchronize", 5);
            let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
            assert_eq!(receiver.receive(&signature, Some(b"pull_request"), &body), Answer::Queued);
            dispatched(2).await;
        };
        tokio::time::timeout(Duration::from_secs(60), app.worker.run(stop)).await.expect("the second run dispatched");
    }

    /// A stopping worker doesn't wait for a run on a machine: it gives its jobs [`STOP_GRACE`] and returns, and
    /// the run stays open for the next start to resume.
    #[tokio::test(start_paused = true)]
    async fn stopping_leaves_a_run_waiting_on_a_machine_after_its_grace() {
        let mut app = pipeline_app("await test();", &lockfile("three"));
        app.worker.machines = Some(Arc::new(Never));
        app.deliver("opened");
        let began = tokio::time::Instant::now();
        let stop = async { tokio::time::sleep(Duration::from_secs(1)).await };
        tokio::time::timeout(Duration::from_secs(60), app.worker.run(stop)).await.expect("the worker stopped");
        assert_eq!(began.elapsed(), Duration::from_secs(1).saturating_add(STOP_GRACE));
        let checks = app.github.checks();
        assert!(!checks.iter().any(|c| c["name"] == "mek" && c["status"] == "completed"), "no verdict: {checks:?}");
    }

    /// Pull request 5 of [`app`], merged by GitHub as `sha(9)` into main at `sha(3)`, with `pipeline` in the merged
    /// files and the target's `Cargo.lock` unless `merged_lock` says otherwise.
    fn pipeline_app(pipeline: &str, merged_lock: &str) -> App {
        let app = app();
        app.github.file_at(&sha(9), crate::pipeline::FILE, pipeline);
        app.github.lock_at(&sha(9), merged_lock);
        app.github.merge(5, &sha(9));
        app
    }

    impl App {
        /// Each posted check as `name conclusion`, with the commit it is on if that isn't the pull request's.
        fn named(&self) -> Vec<String> {
            let text = |c: &serde_json::Value, key: &str| c[key].as_str().unwrap_or_default().to_owned();
            let on =
                |c: &serde_json::Value| if text(c, "head_sha") == sha(2) { String::new() } else { format!(" on {}", text(c, "head_sha")) };
            // mek posts one check per commit; its summary's table holds each job's result, read back here as
            // `mek / <job> <conclusion>` lines before the verdict's own.
            let jobs = |c: &serde_json::Value| -> Vec<String> {
                let summary = c["output"]["summary"].as_str().unwrap_or_default();
                let Some((_, table)) = summary.split_once("## Jobs\n\n") else { return Vec::new() };
                table
                    .lines()
                    .skip(2)
                    .map_while(|row| row.strip_prefix("| `"))
                    .filter_map(|row| {
                        let (name, rest) = row.split_once("` | ")?;
                        let (mark, _) = rest.split_once(" |")?;
                        let conclusion = match mark {
                            "passed" => "success",
                            "skipped" => "neutral",
                            _ => "failure",
                        };
                        Some(format!("mek / {name} {conclusion}{}", on(c)))
                    })
                    .collect()
            };
            self.github
                .checks()
                .iter()
                .flat_map(|c| {
                    let mut named = jobs(c);
                    named.push(format!("{} {}{}", text(c, "name"), text(c, "conclusion"), on(c)));
                    named
                })
                .collect()
        }

        /// The job named `name` (`mek / <job>`, or a prefix of it with `prefix`) in the newest verdict that lists it,
        /// as its full check name, conclusion, title and summary, read back from the verdict's summary.
        fn job(&self, name: &str, prefix: bool) -> Option<(String, String, String, String)> {
            let short = name.strip_prefix("mek / ")?;
            self.github.checks().iter().rev().filter(|c| c["name"] == VERDICT).find_map(|c| {
                let summary = c["output"]["summary"].as_str().unwrap_or_default();
                let (_, table) = summary.split_once("## Jobs\n\n")?;
                let (job, mark, title) = table.lines().skip(2).map_while(|row| row.strip_prefix("| `")).find_map(|row| {
                    let (job, rest) = row.split_once("` | ")?;
                    let (mark, rest) = rest.split_once(" | ")?;
                    let (title, _time) = rest.split_once(" | ")?;
                    (if prefix { job.starts_with(short) } else { job == short }).then(|| (job.to_owned(), mark, title.to_owned()))
                })?;
                let conclusion = match mark {
                    "passed" => "success",
                    "skipped" => "neutral",
                    _ => "failure",
                };
                let failed = conclusion == "failure";
                let body =
                    summary.split_once(pipeline::section_start(&job, &title, failed).as_str()).map_or_else(String::new, |(_, rest)| {
                        let end = if failed {
                            ["\n### `", "\n<details><summary>"].iter().filter_map(|e| rest.find(e)).min().unwrap_or(rest.len())
                        } else {
                            rest.find(pipeline::section_end(false)).unwrap_or(rest.len())
                        };
                        rest[..end].trim_end().to_owned()
                    });
                Some((format!("mek / {job}"), conclusion.to_owned(), title, body))
            })
        }

        fn summary(&self, name: &str) -> String {
            if let Some((_, _, title, summary)) = self.job(name, false) {
                return format!("{title}: {summary}");
            }
            let checks = self.github.checks();
            let check = checks.iter().rev().find(|c| c["name"] == name).expect("the check");
            format!(
                "{}: {}",
                check["output"]["title"].as_str().unwrap_or_default(),
                check["output"]["summary"].as_str().unwrap_or_default()
            )
        }
    }

    #[tokio::test]
    async fn a_pipeline_gives_each_job_a_check_and_mek_the_verdict() {
        let app = pipeline_app("await lockRules();", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / lockRules success", "mek success"]);
        assert_eq!(app.github.files_read(), [sha(3), sha(9)], "the target's newest commit and the merge, not the branch");
        assert!(app.summary("mek").starts_with("Passed: "), "{}", app.summary("mek"));
    }

    /// `actions()` starts the repository's workflow at the merge from the default branch, waits for the run, and
    /// the run's conclusion is the job's.
    #[tokio::test]
    async fn actions_starts_a_workflow_at_the_merge_and_takes_its_conclusion() {
        let program = r#"await actions({ workflow: "ci-dispatch.yml", inputs: { workflow: "ci", jobs: "windows" } });"#;
        let app = pipeline_app(program, &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        assert_eq!(
            app.named(),
            [r#"mek / actions [{"inputs":{"jobs":"windows","workflow":"ci"},"workflow":"ci-dispatch.yml"}] success"#, "mek success"]
        );
        let dispatched = app.github.dispatches();
        assert_eq!(dispatched.len(), 1);
        assert_eq!(dispatched[0]["workflow"], "ci-dispatch.yml");
        assert_eq!(dispatched[0]["inputs"], serde_json::json!({"workflow": "ci", "jobs": "windows", "ref": sha(9)}));

        let red = pipeline_app(program, &lockfile("three"));
        red.github.conclude_dispatched("failure");
        red.deliver("opened");
        red.work().await;
        assert!(red.named().iter().any(|c| c.starts_with("mek / actions") && c.ends_with(" failure")), "{:?}", red.named());
        assert!(red.named().contains(&"mek failure".to_owned()), "{:?}", red.named());
    }

    /// A job that started a run before mek restarted waits on that run when the run is taken over: it starts no
    /// second one. Another attempt of the job starts its own.
    #[tokio::test]
    async fn an_actions_job_waits_on_the_run_it_started_before_a_restart() {
        let app = pipeline_app("", &lockfile("three"));
        let store = MemStore::default();
        let boot = store.boot().await.expect("boot");
        let files = mek_runs::Commit::new(&sha(9)).expect("a commit");
        let about = mek_runs::NewRun {
            repository: mek_runs::Repository { id: 1, name: crate::fake::REPOSITORY.to_owned() },
            scope: mek_runs::Scope::Pull(5),
            files: files.clone(),
            head: None,
            round: 1,
        };
        let mek_runs::Opened::New(held) = store.open(boot, &about).await.expect("open") else { panic!("a new run") };
        let call = mek_runs::Call::new("actions", serde_json::json!([{"workflow": "ci.yml"}]), false, None).expect("a call");
        let job = store.call(held, &call).await.expect("call");
        let nap = |_| -> futures_util::future::BoxFuture<'_, ()> { Box::pin(std::future::ready(())) };
        let repository = crate::fake::repository();
        let workflows = crate::actions::Workflows {
            github: &app.worker.github,
            installation: crate::fake::INSTALLATION,
            repository: &repository,
            own: true,
            nap: &nap,
        };
        let fields = serde_json::json!({"workflow": "ci.yml"});
        let merge = Sha::of(&files);
        let first = crate::actions::Kept { store: &store, held, job: job.id, attempt: 1 };
        let answered = crate::actions::run(&workflows, fields.as_object(), &merge, &first).await.expect("an answer");
        assert_eq!(app.github.dispatches().len(), 1);

        // mek restarts: the next start takes the run over and calls the same job again.
        let later = store.boot().await.expect("boot");
        let (held, _) = store.take_over(later).await.expect("take over").runs.pop().expect("the open run");
        let again = crate::actions::Kept { store: &store, held, job: job.id, attempt: 1 };
        let waited = crate::actions::run(&workflows, fields.as_object(), &merge, &again).await.expect("an answer");
        assert_eq!(app.github.dispatches().len(), 1, "no second run");
        assert_eq!(waited.value["run"], answered.value["run"], "the same run's answer");

        let second = crate::actions::Kept { store: &store, held, job: job.id, attempt: 2 };
        crate::actions::run(&workflows, fields.as_object(), &merge, &second).await.expect("an answer");
        assert_eq!(app.github.dispatches().len(), 2, "another attempt starts its own run");
    }

    /// A fork's pull request starts no workflow, as its code would run with the default branch's secrets: the job has
    /// no answer, so the verdict stays red until someone runs it.
    #[tokio::test]
    async fn actions_starts_nothing_for_a_fork() {
        let program = r#"await actions({ workflow: "ci.yml" });"#;
        let app = pipeline_app(program, &lockfile("three"));
        // A fork's pull request runs the target's pipeline.
        app.github.file_at(&sha(3), crate::pipeline::FILE, program);
        app.github.fork(5);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.github.dispatches(), Vec::<serde_json::Value>::new());
        assert!(
            app.summary(r#"mek / actions [{"workflow":"ci.yml"}]"#).contains("not a fork's"),
            "{}",
            app.summary(r#"mek / actions [{"workflow":"ci.yml"}]"#)
        );
    }

    /// A repository whose tree lists longer than any other answer mek reads (auto-mobile-oss/simee's is 4.3 MB) is
    /// still judged: only the tree may be that long.
    #[tokio::test]
    async fn a_tree_longer_than_other_answers_is_read() {
        let app = pipeline_app("await lockRules();", &lockfile("three"));
        let dir = "d".repeat(100);
        for i in 0..20_000 {
            app.github.file_at(&sha(9), &format!("{dir}/{i}.rs"), "");
        }
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / lockRules success", "mek success"]);
    }

    /// The program ends well, but mek's verdict is about the jobs.
    #[tokio::test]
    async fn a_red_job_makes_mek_red() {
        for pipeline in ["await lockRules();", "const { ok } = await lockRules(); return 'fine, ok is ' + ok;"] {
            let app = pipeline_app(pipeline, &lockfile("two"));
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.named(), ["mek / lockRules failure", "mek failure"], "{pipeline}");
            assert_eq!(app.job("mek / lockRules", false).map(|(_, _, title, _)| title).as_deref(), Some("1 problem"));
        }
    }

    /// Machines for tests: each job's spec is kept, and it ends as `ending` with a short log.
    struct Machined {
        ending: Option<mek_machines::job::Ending>,
        specs: std::sync::Mutex<Vec<(String, mek_machines::job::Spec)>>,
    }

    /// Machines that only count their jobs and the size each asked for.
    #[derive(Default)]
    struct Counted(std::sync::Mutex<Vec<&'static str>>);

    impl crate::Machines for Counted {
        fn run(
            &self,
            _tenant: String,
            _pool: Option<mek_machines::provider::Pool>,
            _job: String,
            size: mek_machines::Size,
            _spec: mek_machines::job::Spec,
        ) -> crate::Running {
            mek_core::clock::lock(&self.0).push(size.name);
            Box::pin(async { Err("counted".to_owned()) })
        }
    }

    impl crate::Machines for Machined {
        fn run(
            &self,
            tenant: String,
            _pool: Option<mek_machines::provider::Pool>,
            _job: String,
            _size: mek_machines::Size,
            spec: mek_machines::job::Spec,
        ) -> crate::Running {
            mek_core::clock::lock(&self.specs).push((tenant, spec));
            let report = self.ending.map(|ending| mek_machines::job::Report {
                ending,
                exit: Some(if ending == mek_machines::job::Ending::Passed { 0 } else { 101 }),
                summary: "nextest ran".to_owned(),
                phases: mek_machines::job::Phases::default(),
                parts: None,
                output_base: None,
            });
            let done = mek_machines::dispatch::Done {
                id: "job00001".to_owned(),
                machine: mek_machines::MachineId("m1".to_owned()),
                report,
                log: b"test a::b ... ok\n".to_vec(),
                dropped: 0,
                cost: mek_machines::Cents(3),
                over: None,
                timing: mek_machines::dispatch::Timing::default(),
            };
            Box::pin(async move { Ok(done) })
        }
    }

    /// `test()` runs the merge's tests on a machine of the repository's owner, and its answer is the check.
    #[tokio::test]
    async fn test_runs_on_a_machine_and_its_report_is_the_check() {
        use mek_machines::job::Ending;
        for (ending, check, verdict) in [
            (Some(Ending::Passed), "mek / test [{\"workspace\":\"crates/a\"}] success", "mek success"),
            (Some(Ending::Failed), "mek / test [{\"workspace\":\"crates/a\"}] failure", "mek failure"),
            (None, "mek / test [{\"workspace\":\"crates/a\"}] failure", "mek failure"),
        ] {
            let mut app = pipeline_app("await test({ workspace: \"crates/a\" });", &lockfile("three"));
            let machines = Arc::new(Machined { ending, specs: std::sync::Mutex::default() });
            app.worker.machines = Some(machines.clone());
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.named(), [check, verdict], "{ending:?}");
            let specs = mek_core::clock::lock(&machines.specs);
            assert_eq!(specs.len(), if ending.is_none() { 2 } else { 1 }, "no answer is tried once more: {ending:?}");
            let (tenant, spec) = &specs[0];
            assert_eq!((tenant.as_str(), spec.workspace.as_str(), spec.function.as_str()), ("octo", "crates/a", "test"));
            assert!(spec.argv.contains(&"--offline".to_owned()), "{:?}", spec.argv);
            let mek_machines::job::Source::Tarball { url, commit, .. } = &spec.source;
            assert_eq!(url, &format!("https://api.github.com/repos/octo/repo/tarball/{}", sha(9)));
            assert_eq!(commit, &sha(9));
        }
    }

    /// Machines that end each spec as `ending` says of it, and keep every spec in the order its machine was asked for.
    struct Scripted {
        ending: fn(&mek_machines::job::Spec) -> Option<mek_machines::job::Ending>,
        specs: std::sync::Mutex<Vec<mek_machines::job::Spec>>,
        /// Once set, every machine fails with a log of 100,000 bytes.
        loud: std::sync::atomic::AtomicBool,
    }

    impl crate::Machines for Scripted {
        fn run(
            &self,
            _tenant: String,
            _pool: Option<mek_machines::provider::Pool>,
            _job: String,
            _size: mek_machines::Size,
            spec: mek_machines::job::Spec,
        ) -> crate::Running {
            let loud = self.loud.load(std::sync::atomic::Ordering::SeqCst);
            let ending = if loud { Some(mek_machines::job::Ending::Failed) } else { (self.ending)(&spec) };
            mek_core::clock::lock(&self.specs).push(spec);
            let report = ending.map(|ending| mek_machines::job::Report {
                ending,
                exit: Some(if ending == mek_machines::job::Ending::Passed { 0 } else { 101 }),
                summary: if ending == mek_machines::job::Ending::Broken {
                    format!("{}: the store said no", mek_machines::job::HANDOFF_FAILED)
                } else {
                    "nextest ran".to_owned()
                },
                phases: mek_machines::job::Phases::default(),
                parts: None,
                output_base: None,
            });
            let done = mek_machines::dispatch::Done {
                id: "job00001".to_owned(),
                machine: mek_machines::MachineId("m1".to_owned()),
                report,
                log: if loud { "a line of a long log\n".repeat(5_000).into_bytes() } else { b"test a::b ... ok\n".to_vec() },
                dropped: 0,
                cost: mek_machines::Cents(10),
                over: None,
                timing: mek_machines::dispatch::Timing::default(),
            };
            Box::pin(async move { Ok(done) })
        }
    }

    fn is_build(spec: &mek_machines::job::Spec) -> bool {
        spec.argv.iter().any(|a| a == "archive")
    }

    /// An app whose mek has a bucket, running `program` on `Scripted` machines.
    fn archiving_app(
        program: &str,
        bucket: bool,
        ending: fn(&mek_machines::job::Spec) -> Option<mek_machines::job::Ending>,
    ) -> (App, Arc<Scripted>) {
        let mut app = pipeline_app(program, &lockfile("three"));
        if bucket {
            let env = |name: &str| {
                Some(
                    match name {
                        "MEK_CACHE_ENDPOINT" => "https://acct.r2.cloudflarestorage.com",
                        "MEK_CACHE_BUCKET" => "mek-cache",
                        _ => "x",
                    }
                    .to_owned(),
                )
            };
            app.worker.fetch_cache = Some(Arc::new(mek_machines::store::Bucket::from_env(env).expect("a bucket")));
        }
        let machines = Arc::new(Scripted { ending, specs: std::sync::Mutex::default(), loud: false.into() });
        app.worker.machines = Some(machines.clone());
        (app, machines)
    }

    const TWO_SHARES: &str =
        "await Promise.all([test({ partition: \"1/2\", archive: true }), test({ partition: \"2/2\", archive: true })]);";

    /// The shares of a partitioned `test()` take one build (#407): one machine runs `cargo nextest archive` and puts
    /// the archive, and then each share's machine gets it and runs its tests, with no build and no `cargo fetch`.
    #[tokio::test]
    async fn a_partitioned_test_builds_once_and_its_shares_run_from_the_archive() {
        use mek_machines::job::Ending;
        let (app, machines) = archiving_app(TWO_SHARES, true, |_| Some(Ending::Passed));
        app.deliver("opened");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs).clone();
        assert_eq!(specs.len(), 3, "one build and two shares: {:?}", specs.iter().map(|s| s.argv.join(" ")).collect::<Vec<_>>());
        assert!(is_build(&specs[0]), "the build comes first: {:?}", specs[0].argv);
        let put = specs[0].handoff.as_ref().and_then(|h| h.put.as_deref()).expect("the build puts the archive");
        assert!(put.contains(&format!("/handoff/octo/repo/{}/", sha(9))), "{put}");
        assert!(specs[0].handoff.as_ref().is_some_and(|h| h.get.is_none() && h.path == "mek-tests.tar.zst"));
        assert!(specs[0].argv.windows(2).any(|w| w == ["--archive-file", "~/mek-tests.tar.zst"]), "{:?}", specs[0].argv);
        let mut shares = Vec::new();
        for run in &specs[1..] {
            assert!(!is_build(run), "{:?}", run.argv);
            assert!(run.argv.iter().any(|a| a == "--archive-file") && run.argv.iter().any(|a| a == "--workspace-remap"), "{:?}", run.argv);
            assert!(run.prepare.iter().all(|p| !p.join(" ").contains("cargo fetch")), "a share builds nothing, so it fetches no crates");
            let get = run.handoff.as_ref().and_then(|h| h.get.as_deref()).expect("each share gets the archive");
            assert_eq!(get.split('?').next(), put.split('?').next(), "the object the build put");
            shares.push(run.argv.last().cloned().unwrap_or_default());
        }
        shares.sort();
        assert_eq!(shares, ["count:1/2", "count:2/2"]);
        let named = app.named();
        assert_eq!(named.last().map(String::as_str), Some("mek success"), "{named:?}");
        let all = app.summary("mek");
        assert_eq!(all.matches("built once for every share").count(), 1, "the build's time and cost are on one share: {all}");
    }

    /// A store with an answer for every question about an archive, counting them.
    struct Holds(bool, std::sync::Mutex<u32>);

    impl crate::archive::Presence for Holds {
        fn present(&self, _url: String) -> futures_util::future::BoxFuture<'static, Result<bool, String>> {
            let mut asked = mek_core::clock::lock(&self.1);
            *asked = asked.saturating_add(1);
            Box::pin(std::future::ready(Ok(self.0)))
        }
    }

    /// Machines over a real [`mek_machines::dispatch::Dispatcher`], bookings and provider for the archive's build, and
    /// scripted ones for the shares, which a restart test has no use to run for real.
    struct Real {
        dispatcher: Arc<mek_machines::dispatch::Dispatcher<Arc<mek_machines::FakeProvider>>>,
        shares: Arc<Scripted>,
    }

    impl crate::Machines for Real {
        fn run(
            &self,
            tenant: String,
            pool: Option<mek_machines::provider::Pool>,
            job: String,
            size: mek_machines::Size,
            spec: mek_machines::job::Spec,
        ) -> crate::Running {
            if spec.handoff.as_ref().is_some_and(|h| h.put.is_some()) {
                return crate::Machines::run(&self.dispatcher, tenant, pool, job, size, spec);
            }
            crate::Machines::run(&*self.shares, tenant, pool, job, size, spec)
        }

        fn settle_earlier(
            &self,
            tenant: String,
            size: mek_machines::Size,
            spec: &mek_machines::job::Spec,
        ) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
            crate::Machines::settle_earlier(&self.dispatcher, tenant, size, spec)
        }
    }

    /// #478: a mek that stops while the build runs, and starts again after the archive was put, asks the store and
    /// starts the shares only. The earlier build's booking, which nothing else would close, is settled at what its
    /// machine cost, and the machine is stopped. Both starts run over the same real bookings and provider.
    #[tokio::test]
    async fn a_restart_after_the_archive_was_put_starts_the_shares_only_and_settles_the_earlier_build() {
        use mek_machines::job::Ending;
        use mek_machines::{Bookings as _, Cents, MemBookings};
        let clock = Arc::new(mek_core::clock::Fake::at_unix(1_766_000_000));
        let bookings = Arc::new(MemBookings::new());
        let budget = mek_machines::ledger::Budget { limit: Cents(1000), server: Cents::ZERO, warns: false };
        bookings.set_budget("octo", budget).await.expect("budget");
        let provider = Arc::new(mek_machines::FakeProvider::new(clock.clone()));
        let dispatcher = || {
            let ids: Arc<dyn mek_core::idgen::IdGen> = Arc::new(mek_core::idgen::Sequence::new("job"));
            let board = Arc::new(mek_machines::board::Board::new(b"a secret of thirty-two characters".to_vec()));
            Arc::new(mek_machines::dispatch::Dispatcher::new(
                provider.clone(),
                bookings.clone(),
                board,
                clock.clone(),
                ids,
                "https://mek.example",
            ))
        };
        let real = |shares: Arc<Scripted>| Arc::new(Real { dispatcher: dispatcher(), shares });

        // The first mek: no archive yet, so it builds, and stops while the build's machine runs.
        let (mut first, shares) = archiving_app(TWO_SHARES, true, |_| Some(Ending::Passed));
        first.worker.presence = Some(Arc::new(Holds(false, std::sync::Mutex::default())));
        first.worker.machines = Some(real(shares.clone()));
        first.deliver("opened");
        {
            let work = first.work();
            let machine_runs = async {
                while provider.running().is_empty() {
                    tokio::task::yield_now().await;
                }
            };
            tokio::select! { () = work => panic!("the build ended"), () = machine_runs => {} }
        }
        assert!(mek_core::clock::lock(&shares.specs).is_empty(), "no share ran before the build");
        let open = bookings.open("octo").await.expect("open");
        assert_eq!(open.len(), 1, "the build's booking is open");
        drop(first);

        // The archive's PUT lands while mek is down, and the build's machine runs on for 20 minutes.
        clock.advance(std::time::Duration::from_mins(20));
        let (mut second, shares) = archiving_app(TWO_SHARES, true, |_| Some(Ending::Passed));
        let store = Arc::new(Holds(true, std::sync::Mutex::default()));
        second.worker.presence = Some(store.clone());
        second.worker.machines = Some(real(shares.clone()));
        second.deliver("opened");
        second.work().await;
        let specs = mek_core::clock::lock(&shares.specs).clone();
        assert_eq!(specs.len(), 2, "the two shares: {:?}", specs.iter().map(|s| s.argv.join(" ")).collect::<Vec<_>>());
        assert!(specs.iter().all(|s| !is_build(s) && s.handoff.as_ref().is_some_and(|h| h.get.is_some())), "no build");
        assert_eq!(*mek_core::clock::lock(&store.1), 1, "the store is asked once for the run's archive");
        assert_eq!(second.named().last().map(String::as_str), Some("mek success"), "{:?}", second.named());
        // The settle runs in a task of its own, not waited for by the shares.
        while !bookings.open("octo").await.expect("open").is_empty() {
            tokio::task::yield_now().await;
        }
        assert!(provider.running().is_empty(), "the earlier build's machine is stopped");
        let id = open.into_iter().next().expect("one");
        let booked = bookings.get(&id).await.expect("store").expect("booked");
        assert!(booked.closed, "settled");
        let paid = booked.cost.expect("paid").0;
        assert!(paid > 0 && paid < booked.most.0, "20 minutes of the machine ({paid} ¢), not its maximum ({} ¢)", booked.most.0);
    }

    /// #478: with no archive in the store the build runs, as before.
    #[tokio::test]
    async fn without_the_archive_in_the_store_the_build_runs() {
        use mek_machines::job::Ending;
        let (mut app, machines) = archiving_app(TWO_SHARES, true, |_| Some(Ending::Passed));
        app.worker.presence = Some(Arc::new(Holds(false, std::sync::Mutex::default())));
        app.deliver("opened");
        app.work().await;
        assert_eq!(mek_core::clock::lock(&machines.specs).len(), 3);
    }

    /// A build that fails is one failure: the share that started it shows the build's own result, and the other says it
    /// didn't run. No share starts a machine.
    #[tokio::test]
    async fn a_failed_build_is_one_failure_and_starts_no_share() {
        use mek_machines::job::Ending;
        let (app, machines) = archiving_app(TWO_SHARES, true, |_| Some(Ending::Failed));
        app.deliver("opened");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs).clone();
        assert_eq!(specs.len(), 1, "only the build started a machine");
        assert!(is_build(&specs[0]));
        assert_eq!(app.named().last().map(String::as_str), Some("mek failure"));
        let all = app.summary("mek");
        assert_eq!(all.matches("this share's tests did not run").count(), 1, "one share says it didn't run: {all}");
        assert!(all.contains("test a::b ... ok"), "the other has the build's log: {all}");
    }

    /// A share that fails its tests fails alone: the build passed and the other share is green.
    #[tokio::test]
    async fn a_share_that_fails_its_tests_fails_alone() {
        use mek_machines::job::Ending;
        let (app, machines) = archiving_app(TWO_SHARES, true, |spec| {
            Some(if spec.argv.last().is_some_and(|a| a == "count:2/2") { Ending::Failed } else { Ending::Passed })
        });
        app.deliver("opened");
        app.work().await;
        assert_eq!(mek_core::clock::lock(&machines.specs).len(), 3);
        let named = app.named();
        assert_eq!(named.last().map(String::as_str), Some("mek failure"), "{named:?}");
        assert_eq!(named.iter().filter(|n| n.ends_with(" success") && n.starts_with("mek / test")).count(), 1, "{named:?}");
    }

    /// A build that got no answer is built again, as any job is tried once more, and the shares go on from the second.
    #[tokio::test]
    async fn a_build_without_an_answer_is_built_again() {
        use mek_machines::job::Ending;
        let (app, machines) = archiving_app(TWO_SHARES, true, |spec| (!is_build(spec)).then_some(Ending::Passed));
        app.deliver("opened");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs).clone();
        assert!(specs.iter().filter(|s| is_build(s)).count() >= 2, "the build was tried again");
        assert!(specs.iter().all(is_build), "no share starts from an archive that wasn't made: {:?}", specs.len());
    }

    /// An archive that could not be handed over, put or fetched, is no failure of the repository: each share runs as a
    /// call with no `archive` would, on a machine that builds and runs (#407).
    #[tokio::test]
    async fn an_archive_that_could_not_be_handed_over_falls_back_to_a_build_per_share() {
        use mek_machines::job::Ending;
        // The store refuses the build's file.
        let (app, machines) = archiving_app(TWO_SHARES, true, |spec| Some(if is_build(spec) { Ending::Broken } else { Ending::Passed }));
        app.deliver("opened");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs).clone();
        let own = specs.iter().filter(|s| s.handoff.is_none()).count();
        assert_eq!(
            (specs.len(), own),
            (3, 2),
            "one build, then each share builds for itself: {:?}",
            specs.iter().map(|s| &s.argv).collect::<Vec<_>>()
        );
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"));
        // A share that can't fetch what the build put.
        let (app, machines) = archiving_app(TWO_SHARES, true, |spec| {
            Some(if spec.handoff.as_ref().is_some_and(|h| h.get.is_some()) { Ending::Broken } else { Ending::Passed })
        });
        app.deliver("opened");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs).clone();
        assert_eq!(specs.len(), 5, "a build, two shares and their two fallbacks");
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"));
    }

    /// Two groups of shares on one commit are different dispatches, for the build and for every share: a share's own
    /// command names no packages, features, profile or `env`, so after a restart one group's share could have taken the
    /// other's machine, and its report, by the key alone (#407).
    #[tokio::test]
    async fn the_builds_and_shares_of_different_groups_are_different_dispatches() {
        use mek_machines::job::Ending;
        let groups = [
            r#"packages: ["a"]"#,
            r#"packages: ["b"]"#,
            r#"features: ["x"]"#,
            r#"profile: "ci""#,
            r#"env: { A: "1" }"#,
            "noDefaultFeatures: true",
            "incremental: false",
        ];
        let mut keys = Vec::new();
        for group in groups {
            let share = |m: u8| format!("test({{ {group}, partition: \"{m}/2\", archive: true }})");
            let program = format!("await Promise.all([{}, {}]);", share(1), share(2));
            let (app, machines) = archiving_app(&program, true, |_| Some(Ending::Passed));
            app.deliver("opened");
            app.work().await;
            let specs = mek_core::clock::lock(&machines.specs).clone();
            assert_eq!(specs.len(), 3, "{group}: {:?}", app.named());
            keys.push((
                group,
                specs
                    .iter()
                    .map(|s| crate::dispatch_key::dispatch_key(s, crate::dispatch_key::PLACE_FLY, mek_machines::Size::PERFORMANCE_8X))
                    .collect::<Vec<_>>(),
            ));
        }
        let mut all: Vec<&String> = keys.iter().flat_map(|(_, k)| k.iter()).collect();
        let total = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), total, "no two jobs of different groups, nor a build and a share, share a key: {keys:?}");
    }

    /// Without a bucket to hand the archive through, or for a call with no `partition`, nothing changes: every machine
    /// builds and runs as before.
    #[tokio::test]
    async fn without_a_bucket_or_a_partition_every_machine_builds_as_before() {
        use mek_machines::job::Ending;
        let unasked = "await Promise.all([test({ partition: \"1/2\" }), test({ partition: \"2/2\" })]);";
        for (program, bucket, count) in [(TWO_SHARES, false, 2), (unasked, true, 2), ("await test();", true, 1)] {
            let (app, machines) = archiving_app(program, bucket, |_| Some(Ending::Passed));
            app.deliver("opened");
            app.work().await;
            let specs = mek_core::clock::lock(&machines.specs).clone();
            assert_eq!(specs.len(), count, "{program}");
            for spec in &specs {
                assert!(spec.handoff.is_none() && !is_build(spec) && !spec.argv.iter().any(|a| a == "--archive-file"), "{:?}", spec.argv);
                assert!(spec.argv.starts_with(&["cargo".to_owned(), "nextest".to_owned(), "run".to_owned()]));
            }
        }
    }

    /// No machine runs a fork's code, mek's or the tenant's own runner: every machine function has no answer, so the
    /// verdict is red. The same program gets its machines for the repository's own pull request.
    #[tokio::test]
    async fn a_fork_starts_no_machine() {
        let program = "await test(); await lint(); await test({ on: \"mac\" }); await bazel({ targets: [\"//a\"] });";
        for fork in [true, false] {
            let mut app = pipeline_app(program, &lockfile("three"));
            app.github.file_at(&sha(3), crate::pipeline::FILE, program);
            app.github.file_at(&sha(9), ".bazelversion", "9.3.3\n");
            app.github.file_at(&sha(9), "MODULE.bazel", "module(name = \"x\")\n");
            let (fly, mac) = (Arc::new(Counted::default()), Arc::new(Counted::default()));
            app.worker.machines = Some(fly.clone());
            app.worker = app.worker.with_machines_on("mac", mac.clone());
            if fork {
                app.github.fork(5);
            }
            app.deliver("opened");
            app.work().await;
            let started = (mek_core::clock::lock(&fly.0).len(), mek_core::clock::lock(&mac.0).len());
            // Two attempts each: `Counted` gives no answer.
            assert_eq!(started, if fork { (0, 0) } else { (6, 2) }, "fork: {fork}");
            assert_eq!(app.summary("mek / test").contains("no machine for this change"), fork, "{}", app.summary("mek / test"));
            assert!(app.named().contains(&"mek failure".to_owned()), "{:?}", app.named());
        }
    }

    /// A partitioned `test()` that builds once goes through the same refusal: a fork's, and a merge group's, get neither
    /// the build's machine nor a share's, though the archive is only a way of running its tests.
    #[tokio::test]
    async fn a_fork_or_a_merge_group_gets_no_archive_build_and_no_share() {
        let (app, machines) = archiving_app(TWO_SHARES, true, |_| Some(mek_machines::job::Ending::Passed));
        app.github.file_at(&sha(3), crate::pipeline::FILE, TWO_SHARES);
        app.github.fork(5);
        app.deliver("opened");
        app.work().await;
        assert!(mek_core::clock::lock(&machines.specs).is_empty(), "a fork's pull request");
        assert!(app.named().contains(&"mek failure".to_owned()), "{:?}", app.named());
        let mut app = group_app(&lockfile("three"));
        app.github.file_at(&sha(3), crate::pipeline::FILE, TWO_SHARES);
        let machines = Arc::new(Scripted {
            ending: |_| Some(mek_machines::job::Ending::Passed),
            specs: std::sync::Mutex::default(),
            loud: false.into(),
        });
        app.worker.machines = Some(machines.clone());
        app.worker.fetch_cache = Some(Arc::new(
            mek_machines::store::Bucket::from_env(|n| {
                Some(if n == "MEK_CACHE_ENDPOINT" { "https://a.r2.cloudflarestorage.com" } else { "x" }.to_owned())
            })
            .expect("a bucket"),
        ));
        app.deliver_group(&sha(0x30), &sha(3), "refs/heads/trunk");
        app.work().await;
        assert!(mek_core::clock::lock(&machines.specs).is_empty(), "a merge group");
        assert!(app.named().iter().any(|n| n.starts_with("mek failure")), "{:?}", app.named());
    }

    /// A merge group that mek doesn't know to be one of the repository's own pull requests alone (it can hold a fork's) gets no machine.
    #[tokio::test]
    async fn a_merge_group_starts_no_machine() {
        let mut app = group_app(&lockfile("three"));
        app.github.file_at(&sha(3), crate::pipeline::FILE, "await test();");
        let machines = Arc::new(Counted::default());
        app.worker.machines = Some(machines.clone());
        app.deliver_group(&sha(0x30), &sha(3), "refs/heads/trunk");
        app.work().await;
        assert_eq!(mek_core::clock::lock(&machines.0).len(), 0);
        assert!(app.summary("mek / test").contains("no machine for this change"), "{}", app.summary("mek / test"));
    }

    /// What main's run is tried with: `plan` opens the `when` of the jobs it gates, and `actions` is what `ci.yml` is
    /// started with at the limit, which main's run never does.
    const MAIN_PROGRAM: &str = r#"
        const p = await plan({ check: { cache: { paths: ["**"] } } });
        await bazel({ targets: ["//a"], when: p.cache });
        await test({ when: p.cache });
        await lockRules();
        await actions({ workflow: "ci.yml" });
    "#;

    /// An App whose main, `trunk`, is at `sha(3)` with [`MAIN_PROGRAM`], and a bucket for the fetch phase's cache.
    /// Pull request 5's merge, `sha(9)`, has the same files.
    fn main_app(machines: &Arc<Machined>) -> (App, Arc<MemStore>) {
        let mut app = app();
        for at in [sha(3), sha(9)] {
            app.github.file_at(&at, crate::pipeline::FILE, MAIN_PROGRAM);
            app.github.file_at(&at, ".bazelversion", "9.3.3\n");
            app.github.file_at(&at, "MODULE.bazel", "module(name = \"x\")\n");
        }
        app.github.lock_at(&sha(9), &lockfile("three"));
        app.github.merge(5, &sha(9));
        let env = |name: &str| {
            Some(
                match name {
                    "MEK_CACHE_ENDPOINT" => "https://acct.r2.cloudflarestorage.com",
                    "MEK_CACHE_BUCKET" => "mek-cache",
                    _ => "x",
                }
                .to_owned(),
            )
        };
        app.worker.fetch_cache = Some(Arc::new(mek_machines::store::Bucket::from_env(env).expect("a bucket")));
        app.worker.machines = Some(machines.clone());
        let store = Arc::new(MemStore::default());
        app.worker.runs = store.clone();
        (app, store)
    }

    fn passing() -> Arc<Machined> {
        Arc::new(Machined { ending: Some(mek_machines::job::Ending::Passed), specs: std::sync::Mutex::default() })
    }

    impl App {
        fn deliver_push(&self, pushed: &str) {
            let body = crate::fake::push_delivery(pushed, &sha(3));
            let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
            assert_eq!(self.receiver.receive(&signature, Some(b"push"), &body), Answer::Queued);
        }
    }

    /// Each job of the runs a store has, as `scope function outcome`, oldest run first.
    async fn main_jobs(store: &MemStore) -> Vec<String> {
        let mut listed = store.recent(None).await.expect("runs");
        listed.reverse();
        listed
            .iter()
            .flat_map(|l| {
                l.jobs.iter().map(|(job, _)| {
                    let outcome = job.answer.as_ref().map_or("open", |a| a.outcome.as_str());
                    format!("{} {} {outcome}", l.run.about.scope, job.function)
                })
            })
            .collect()
    }

    /// A push to main runs the job that writes the fetch cache, which writes main's level, and the others are left
    /// out: no machine, no workflow, and no check on main's commit.
    #[tokio::test]
    async fn a_push_to_main_runs_only_the_job_that_writes_the_cache() {
        let machines = passing();
        let (app, store) = main_app(&machines);
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs).clone();
        assert_eq!(specs.iter().map(|(_, s)| s.function.as_str()).collect::<Vec<_>>(), ["bazel"]);
        let cache = specs[0].1.fetch.cache.as_ref().expect("a cache");
        assert!(cache.put.as_ref().is_some_and(|put| put.manifest.contains("/fetch/octo/repo/main/")), "writes main's level");
        assert!(cache.levels.len() == 1 && cache.levels[0].manifest.contains("/main/"), "{:?}", cache.levels);
        assert_eq!(
            main_jobs(&store).await,
            ["main plan passed", "main bazel passed", "main test skipped", "main lockRules skipped", "main actions skipped"]
        );
        assert_eq!(app.github.dispatches(), Vec::<serde_json::Value>::new(), "ci.yml isn't started for it");
        assert_eq!(app.checks(), Vec::<String>::new(), "nothing is posted on main's commit");
        let run = &store.recent(None).await.expect("runs")[0].run;
        assert_eq!((run.outcome, run.about.is_push()), (Some(mek_runs::Outcome::Passed), true));
        assert_eq!(run.about.head.as_ref().map(mek_runs::Commit::as_str), Some(sha(3).as_str()));
    }

    /// #493: when main's level holds the cache already, main's run starts no machine for it, and a store that has none, lacks a
    /// part or can't say means the job runs. A pull request's job runs whatever main's level has.
    #[tokio::test]
    async fn a_push_to_main_starts_nothing_when_its_cache_is_there() {
        struct Asked(Result<Option<String>, String>, std::sync::Mutex<Vec<String>>);
        impl Asked {
            fn name(&self, url: &str) -> String {
                let name = url.split('?').next().unwrap_or_default().to_owned();
                mek_core::clock::lock(&self.1).push(name.clone());
                name
            }
        }
        impl crate::archive::Presence for Asked {
            fn present(&self, url: String) -> futures_util::future::BoxFuture<'static, Result<bool, String>> {
                // The store has two parts.
                let name = self.name(&url);
                Box::pin(async move { Ok(name.ends_with(".0") || name.ends_with(".1")) })
            }

            fn text(&self, url: String) -> futures_util::future::BoxFuture<'static, Result<Option<String>, String>> {
                self.name(&url);
                let answer = self.0.clone();
                Box::pin(async move { answer })
            }
        }
        let manifest = |parts: &[u64]| Ok(Some(mek_machines::fetch::manifest(parts)));
        for (answer, ran, outcome, looks) in [
            (manifest(&[5, 6]), 0, "skipped", 3),
            (manifest(&[5, 6, 7]), 1, "passed", 4),
            (Ok(Some("not a manifest".to_owned())), 1, "passed", 1),
            (Ok(None), 1, "passed", 1),
            (Err("no answer".to_owned()), 1, "passed", 1),
        ] {
            let machines = passing();
            let (mut app, store) = main_app(&machines);
            let asked = Arc::new(Asked(answer, std::sync::Mutex::default()));
            app.worker.presence = Some(asked.clone());
            app.deliver_push("refs/heads/trunk");
            app.work().await;
            assert_eq!(mek_core::clock::lock(&machines.specs).len(), ran, "{outcome}");
            assert_eq!(main_jobs(&store).await[1], format!("main bazel {outcome}"));
            assert_eq!(store.recent(None).await.expect("runs")[0].run.outcome, Some(mek_runs::Outcome::Passed));
            let urls = mek_core::clock::lock(&asked.1).clone();
            assert!(urls.iter().all(|url| url.contains("/fetch/octo/repo/main/")), "{urls:?}");
            assert!(urls[0].ends_with(".manifest"), "{urls:?}");
            assert_eq!(urls.len(), looks, "each part the manifest names, up to one that is gone: {urls:?}");
            app.deliver("opened");
            app.work().await;
            let functions: Vec<String> = mek_core::clock::lock(&machines.specs).iter().map(|(_, s)| s.function.clone()).collect();
            assert_eq!(functions.iter().filter(|f| *f == "bazel").count(), ran + 1, "the pull request's own: {functions:?}");
        }
    }

    /// A program as the re-run rounds' main has it, with `test()` and `lint()` that a pull request starts machines for: on
    /// a push to main neither starts one, nothing is posted on main's commit, and the run is main's push, not a round.
    #[tokio::test]
    async fn a_push_to_main_starts_no_test_or_lint_machine_and_posts_no_check() {
        let machines = passing();
        let (app, store) = main_app(&machines);
        let program = r#"
            const p = await plan({ check: { cache: { paths: ["**"] } } });
            await bazel({ targets: ["//a"], when: p.cache });
            await test({ when: p.cache });
            await lint({ when: p.cache });
        "#;
        app.github.file_at(&sha(3), crate::pipeline::FILE, program);
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        let functions: Vec<String> = mek_core::clock::lock(&machines.specs).iter().map(|(_, s)| s.function.clone()).collect();
        assert_eq!(functions, ["bazel"], "no machine for test() or lint()");
        assert_eq!(main_jobs(&store).await, ["main plan passed", "main bazel passed", "main test skipped", "main lint skipped"]);
        assert_eq!(app.checks(), Vec::<String>::new(), "no check on main's commit, not even a running one");
        let run = &store.recent(None).await.expect("runs")[0].run;
        assert_eq!((run.about.round, run.about.is_push()), (mek_runs::PUSH_ROUND, true));
    }

    /// A pull request after main's run reads the level that run wrote, under the same key, and writes its own.
    #[tokio::test]
    async fn a_pull_request_after_main_reads_the_level_main_wrote() {
        let machines = passing();
        let (app, _) = main_app(&machines);
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        app.deliver("opened");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs).clone();
        let bazel: Vec<_> = specs.iter().map(|(_, s)| s).filter(|s| s.function == "bazel").collect();
        assert_eq!(bazel.len(), 2, "main's, then the pull request's");
        let name = |url: &str| url.split('?').next().unwrap_or_default().to_owned();
        let wrote = name(&bazel[0].fetch.cache.as_ref().and_then(|c| c.put.as_ref()).expect("main's put").manifest);
        let pull = bazel[1].fetch.cache.as_ref().expect("a cache");
        let reads: Vec<String> = pull.levels.iter().map(|l| name(&l.manifest)).collect();
        assert!(reads[0].contains("/pr-5/") && reads[1] == wrote, "{reads:?} and {wrote}");
        assert!(pull.put.as_ref().is_some_and(|put| put.manifest.contains("/pr-5/")), "it writes its own level only");
    }

    /// A merge group with no known member gets no machine and writes nothing to main's level; the push that lands it, whose commit can be the group's, is
    /// another run and writes main's level.
    #[tokio::test]
    async fn a_merge_group_writes_nothing_and_the_push_that_lands_it_still_runs() {
        let machines = passing();
        let (app, store) = main_app(&machines);
        app.github.main_line(&[sha(3), sha(0x30)]);
        app.github.lock_at(&sha(0x30), &lockfile("three"));
        app.github.file_at(&sha(0x30), crate::pipeline::FILE, MAIN_PROGRAM);
        app.github.file_at(&sha(0x30), ".bazelversion", "9.3.3\n");
        app.github.file_at(&sha(0x30), "MODULE.bazel", "module(name = \"x\")\n");
        app.deliver_group(&sha(0x30), &sha(3), "refs/heads/trunk");
        app.work().await;
        assert_eq!(mek_core::clock::lock(&machines.specs).len(), 0, "the group's commit may hold a fork's code");
        // The queue moves main to the group's commit.
        app.github.move_branch("trunk", &sha(0x30));
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs).clone();
        assert_eq!(specs.len(), 1, "main's run isn't taken for the group's");
        assert!(specs[0].1.fetch.cache.as_ref().and_then(|c| c.put.as_ref()).is_some_and(|put| put.manifest.contains("/main/")));
        let listed = store.recent(None).await.expect("runs");
        let pushes: Vec<bool> = listed.iter().map(|l| l.run.about.is_push()).collect();
        assert_eq!(pushes, [true, false], "two runs of one commit, newest first");
    }

    /// Two pushes that arrive before the first is looked at are one run, at the branch's newest commit.
    #[tokio::test]
    async fn two_quick_pushes_are_one_run_at_the_newest_commit() {
        let machines = passing();
        let (app, store) = main_app(&machines);
        app.github.file_at(&sha(0x31), crate::pipeline::FILE, MAIN_PROGRAM);
        app.github.file_at(&sha(0x31), ".bazelversion", "9.3.3\n");
        app.github.file_at(&sha(0x31), "MODULE.bazel", "module(name = \"x\")\n");
        app.deliver_push("refs/heads/trunk");
        app.github.move_branch("trunk", &sha(0x31));
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        let listed = store.recent(None).await.expect("runs");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].run.about.head.as_ref().map(mek_runs::Commit::as_str), Some(sha(0x31).as_str()));
        assert_eq!(mek_core::clock::lock(&machines.specs).len(), 1);
        // The same commit again changes nothing: its run has ended.
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        assert_eq!(mek_core::clock::lock(&machines.specs).len(), 1);
        assert_eq!(store.recent(None).await.expect("runs").len(), 1);
    }

    /// Only the default branch is main: a push to another branch, or a lying event, runs nothing.
    #[tokio::test]
    async fn a_push_to_another_branch_runs_nothing() {
        let machines = passing();
        let (app, store) = main_app(&machines);
        let body = crate::fake::push_delivery("refs/heads/feature", &sha(3));
        let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
        assert_eq!(app.receiver.receive(&signature, Some(b"push"), &body), Answer::Queued);
        assert_eq!(app.receiver.waiting(), 1, "only the mirror's fetch waits");
        app.work().await;
        assert_eq!(mek_core::clock::lock(&machines.specs).len(), 0);
        assert_eq!(store.recent(None).await.expect("runs").len(), 0);
    }

    /// A restart in the middle of main's run continues it, when the branch is still at its commit, and ends it when
    /// the branch has moved on: the newest commit is run instead. Merge groups' runs are left alone.
    #[tokio::test]
    async fn a_main_run_left_open_is_continued_or_ended_at_start() {
        for (open_at, expected) in [(3, [(3, "Passed")].as_slice()), (1, [(1, "Cancelled"), (3, "Passed")].as_slice())] {
            let machines = passing();
            let (app, store) = main_app(&machines);
            let earlier = store.boot().await.expect("a boot");
            let about = |files: u8, round| NewRun {
                repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
                scope: Scope::Main,
                files: mek_runs::Commit::new(sha(files).as_str()).expect("a commit"),
                head: Some(mek_runs::Commit::new(sha(files).as_str()).expect("a commit")),
                round,
            };
            assert!(matches!(store.open(earlier, &about(open_at, mek_runs::PUSH_ROUND)).await, Ok(Opened::New(_))));
            // A merge group's run is not main's push, and stays as it was.
            assert!(matches!(store.open(earlier, &about(0x30, 1)).await, Ok(Opened::New(_))));
            let App { worker, .. } = app;
            worker.run(std::future::ready(())).await;
            let mut runs: Vec<(u8, String)> = store
                .recent(None)
                .await
                .expect("runs")
                .iter()
                .filter(|l| l.run.about.is_push())
                .map(|l| (u8::from_str_radix(&l.run.about.files.as_str()[38..], 16).expect("a number"), format!("{:?}", l.run.outcome)))
                .collect();
            runs.sort();
            let expected: Vec<(u8, String)> = expected.iter().map(|(n, o)| (*n, format!("Some({o})"))).collect();
            assert_eq!(runs, expected, "open at {open_at}");
            assert_eq!(mek_core::clock::lock(&machines.specs).len(), 1, "one machine in all");
            let later = store.boot().await.expect("a boot");
            let left: Vec<_> = store.take_over(later).await.expect("found").runs.iter().map(|(_, r)| r.about.round).collect();
            assert_eq!(left, [1], "only the merge group's run is open");
        }
    }

    /// The run of the branch's newest commit already ended, so it is only known when the worker asks for it: the older
    /// run an earlier start left open still ends, and doesn't stay open over every restart after.
    #[tokio::test]
    async fn an_older_main_run_ends_when_the_newest_is_already_known() {
        let machines = passing();
        let (app, store) = main_app(&machines);
        let earlier = store.boot().await.expect("a boot");
        let about = |files: u8| NewRun {
            repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: Scope::Main,
            files: mek_runs::Commit::new(sha(files).as_str()).expect("a commit"),
            head: Some(mek_runs::Commit::new(sha(files).as_str()).expect("a commit")),
            round: mek_runs::PUSH_ROUND,
        };
        let Ok(Opened::New(older)) = store.open(earlier, &about(1)).await else { panic!("not new") };
        let older = older.run();
        let Ok(Opened::New(newest)) = store.open(earlier, &about(3)).await else { panic!("not new") };
        store.end(newest, mek_runs::Ending::Done, "").await.expect("ended");
        let App { worker, .. } = app;
        worker.run(std::future::ready(())).await;
        let listed = store.recent(None).await.expect("runs");
        let outcome = listed.iter().find(|l| l.run.id == older).map(|l| l.run.outcome);
        assert_eq!(outcome, Some(Some(mek_runs::Outcome::Cancelled)), "the older run is ended");
        let later = store.boot().await.expect("a boot");
        assert!(store.take_over(later).await.expect("found").runs.is_empty(), "nothing is left open");
        assert!(mek_core::clock::lock(&machines.specs).is_empty(), "the newest was run already");
    }

    /// At the monthly limit nothing is booked or started, and ci.yml isn't started for main either: the run ends
    /// without an answer and posts nothing.
    #[tokio::test]
    async fn at_the_limit_main_runs_nothing() {
        use mek_machines::bookings::{Bookings as _, MemBookings};
        let clock = Arc::new(mek_core::clock::Fake::at_unix(1_798_761_600));
        let bookings = Arc::new(MemBookings::new());
        let budget = mek_machines::ledger::Budget { limit: mek_machines::Cents(0), server: mek_machines::Cents(0), warns: false };
        bookings.set_budget("octo", budget).await.expect("a budget");
        let dispatcher = Arc::new(mek_machines::dispatch::Dispatcher::new(
            mek_machines::fake::FakeProvider::new(clock.clone()),
            bookings,
            Arc::new(mek_machines::board::Board::new(b"a secret of thirty-two characters".to_vec())),
            clock,
            Arc::new(mek_core::idgen::Sequence::new("job")),
            "https://mek.example",
        ));
        let (mut app, store) = main_app(&passing());
        app.worker.machines = Some(Arc::new(dispatcher.clone()));
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        assert!(dispatcher.provider().running().is_empty(), "no machine started");
        assert_eq!(app.github.dispatches(), Vec::<serde_json::Value>::new(), "nothing on GitHub's runners");
        assert_eq!(app.checks(), Vec::<String>::new());
        let run = &store.recent(None).await.expect("runs")[0];
        assert_eq!(run.run.outcome, Some(mek_runs::Outcome::NoAnswer));
        let bazel = run.jobs.iter().map(|(job, _)| job).find(|job| job.function == "bazel").expect("bazel's job");
        assert!(bazel.answer.as_ref().is_some_and(|a| a.summary.contains("no booking")), "{:?}", bazel.answer);
    }

    /// A [`crate::trust::Trust`] with one answer for every repository.
    struct Trusting(bool);

    impl crate::trust::Trust for Trusting {
        fn local<'a>(&'a self, _repository: &'a str) -> mek_core::cache::BoxFut<'a, Result<bool, String>> {
            Box::pin(std::future::ready(Ok(self.0)))
        }
    }

    /// A pull request whose change trusts local answers takes one for `format()` (mek#46) and starts no machine for
    /// it; without trust it starts one. The answer is for its own pull request: pull request 5's machine answer
    /// isn't pull request 6's, though both have the same merge.
    #[tokio::test]
    async fn a_trusting_change_takes_a_local_answer_instead_of_a_machine() {
        use mek_machines::job::Ending;
        for trust in [true, false] {
            let mut app = pipeline_app("await format();", &lockfile("three"));
            let store = Arc::new(MemStore::default());
            app.worker.runs = store.clone();
            app.worker.trust = Some(Arc::new(Trusting(trust)));
            let machines = Arc::new(Machined { ending: Some(Ending::Passed), specs: std::sync::Mutex::default() });
            app.worker.machines = Some(machines.clone());
            app.deliver("opened");
            app.work().await;
            assert_eq!(mek_core::clock::lock(&machines.specs).len(), 1, "pull request 5 ran it on a machine");
            let recent = store.recent(None).await.expect("runs");
            let format = recent[0].jobs.iter().map(|(job, _)| job).find(|job| job.function == "format").expect("format's job");
            let inputs = format.inputs.expect("a neutral function has inputs");

            let local = mek_runs::LocalAnswer {
                repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
                scope: Scope::Pull(6),
                inputs,
                signer: [7; 32],
                receipt: vec![1, 2, 3],
                pull_signature: [7; 64],
                answer: mek_runs::Answer::new(mek_runs::Outcome::Passed, serde_json::Value::Null, "Formatted.").expect("an answer"),
            };
            store.report_local(&local).await.expect("reported");
            app.github.pull(6, &sha(4), &sha(3), &sha(1));
            app.github.merge(6, &sha(9));
            app.deliver_for("opened", 6);
            app.work().await;
            assert_eq!(mek_core::clock::lock(&machines.specs).len(), if trust { 1 } else { 2 }, "trust {trust}");
            let summary = app.summary("mek / format");
            assert_eq!(summary.contains("reported from a local run"), trust, "trust {trust}: {summary}");
        }
    }

    /// A repository's jobs see the packages its `packages` setting names, and an answer is reused only for the same
    /// ones. A change can't name one for itself: the stored setting is all that is read.
    #[tokio::test]
    async fn a_job_gets_the_packages_the_setting_names_and_another_set_is_another_answer() {
        use mek_machines::job::Ending;
        use mek_settings::store::{Actor, MemStore as Settings, Scope as At, Store as _, Write};
        let mut app = pipeline_app("await format();", &lockfile("three"));
        let settings = Arc::new(Settings::new());
        app.worker.packages = Some(Arc::new(crate::packages::SettingsPackages::new(settings.clone())));
        let machines = Arc::new(Machined { ending: Some(Ending::Passed), specs: std::sync::Mutex::default() });
        app.worker.machines = Some(machines.clone());
        let seen = || {
            mek_core::clock::lock(&machines.specs)
                .iter()
                .map(|(_, spec)| spec.packages.as_ref().map_or("not set".to_owned(), |p| p.join(",")))
                .collect::<Vec<_>>()
        };
        // Each round is a new head and merge of the same files, so the same inputs but for the packages.
        for (round, value, ran) in [
            (0x40, None, vec!["not set"]),
            (0x41, None, vec!["not set"]),
            // Never set and every package named: the same programs, so the same answer.
            (0x42, Some("ffmpeg,mold,nasm"), vec!["not set"]),
            (0x43, Some("nasm"), vec!["not set", "nasm"]),
            (0x44, Some("none"), vec!["not set", "nasm", ""]),
            (0x45, Some("nasm"), vec!["not set", "nasm", ""]),
        ] {
            if let Some(value) = value {
                let at = At::parse(crate::fake::REPOSITORY).expect("a repository");
                let write = Write::set(at, mek_settings::Key::Packages, value, Actor::new("owner").expect("an actor"), 1);
                settings.write(&write.expect("a write")).await.expect("stored");
            }
            app.github.pull(5, &sha(round), &sha(3), &sha(1));
            app.github.file_at(&sha(round + 0x10), crate::pipeline::FILE, "await format();");
            app.github.lock_at(&sha(round + 0x10), &lockfile("three"));
            app.github.merge(5, &sha(round + 0x10));
            app.deliver("synchronize");
            app.work().await;
            assert_eq!(seen(), ran, "round {round:#x}, {value:?}");
        }
    }

    /// When a machine job gets no answer twice, its check says why instead of "the run ended before this job did".
    #[tokio::test]
    async fn a_machine_job_without_an_answer_says_why() {
        let app = pipeline_app("await test();", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / test failure", "mek failure"]);
        let summary = app.summary("mek / test");
        assert!(summary.contains("this mek has no machines"), "{summary}");
    }

    /// A run that an earlier start of mek left open (a deploy stopped it while a machine worked) is taken over
    /// and finished when mek starts, with no new push.
    #[tokio::test]
    async fn a_run_left_open_by_an_earlier_start_is_finished_at_start() {
        let app = pipeline_app("await lockRules();", &lockfile("three"));
        let store = Arc::new(MemStore::default());
        let earlier = store.boot().await.expect("a boot");
        let about = NewRun {
            repository: mek_runs::Repository { id: crate::fake::REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: Scope::Pull(5),
            files: mek_runs::Commit::new(sha(9).as_str()).expect("a commit"),
            head: Some(mek_runs::Commit::new(sha(2).as_str()).expect("a commit")),
            round: 1,
        };
        assert!(matches!(store.open(earlier, &about).await, Ok(Opened::New(_))));
        let App { github, worker, .. } = app;
        worker.with_runs(store.clone()).run(std::future::ready(())).await;
        let names: Vec<String> = github.checks().iter().map(|c| c["name"].as_str().unwrap_or_default().to_owned()).collect();
        assert!(names.iter().any(|n| n == "mek"), "the verdict: {names:?}");
        let later = store.boot().await.expect("a boot");
        assert_eq!(store.take_over(later).await.expect("found").runs.len(), 0, "nothing is left open");
    }

    /// Runs an earlier start left open for older pushes of a pull request are ended once the newest one is taken
    /// over, so the next start doesn't resume them all again.
    #[tokio::test]
    async fn runs_left_open_for_older_pushes_are_ended_at_start() {
        let app = pipeline_app("await lockRules();", &lockfile("three"));
        let store = Arc::new(MemStore::default());
        let earlier = store.boot().await.expect("a boot");
        let about = |files: u8, head: u8| NewRun {
            repository: mek_runs::Repository { id: crate::fake::REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: Scope::Pull(5),
            files: mek_runs::Commit::new(sha(files).as_str()).expect("a commit"),
            head: Some(mek_runs::Commit::new(sha(head).as_str()).expect("a commit")),
            round: 1,
        };
        for (files, head) in [(8, 7), (6, 4), (9, 2)] {
            assert!(matches!(store.open(earlier, &about(files, head)).await, Ok(Opened::New(_))));
        }
        let App { github, worker, .. } = app;
        worker.with_runs(store.clone()).run(std::future::ready(())).await;
        assert!(github.checks().iter().any(|c| c["name"] == "mek"), "the verdict");
        let later = store.boot().await.expect("a boot");
        assert_eq!(store.take_over(later).await.expect("found").runs.len(), 0, "nothing is left open");
    }

    /// A run left open for a pull request that has since been closed is ended at start, so the next start doesn't
    /// resume it again.
    #[tokio::test]
    async fn a_run_left_open_for_a_closed_pull_request_is_ended_at_start() {
        let app = pipeline_app("await lockRules();", &lockfile("three"));
        let store = Arc::new(MemStore::default());
        let earlier = store.boot().await.expect("a boot");
        let about = NewRun {
            repository: mek_runs::Repository { id: crate::fake::REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: Scope::Pull(5),
            files: mek_runs::Commit::new(sha(9).as_str()).expect("a commit"),
            head: Some(mek_runs::Commit::new(sha(2).as_str()).expect("a commit")),
            round: 1,
        };
        assert!(matches!(store.open(earlier, &about).await, Ok(Opened::New(_))));
        app.github.close(5);
        let App { worker, .. } = app;
        worker.with_runs(store.clone()).run(std::future::ready(())).await;
        let later = store.boot().await.expect("a boot");
        assert_eq!(store.take_over(later).await.expect("found").runs.len(), 0, "nothing is left open");
    }

    /// The check carries when its work began, so GitHub shows how long it took: from the delivery.
    #[tokio::test]
    async fn checks_carry_when_they_began_and_ended() {
        let pem = mek_testkit::rsa_key();
        let fake = Fake::default();
        let clock: SharedClock = Arc::new(fake.clone());
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        github.lock_at(&sha(1), &lockfile("one"));
        github.lock_at(&sha(2), &lockfile("two"));
        github.lock_at(&sha(3), &lockfile("three"));
        github.pull(5, &sha(2), &sha(3), &sha(1));
        let app = app_at(github, pem, clock);
        app.github.file_at(&sha(9), crate::pipeline::FILE, "await lockRules();");
        app.github.lock_at(&sha(9), &lockfile("three"));
        app.github.merge(5, &sha(9));
        app.deliver("opened");
        fake.advance(Duration::from_secs(90));
        app.work().await;
        assert_eq!(app.named(), ["mek / lockRules success", "mek success"]);
        let times = |check: &serde_json::Value| (check["started_at"].clone(), check["completed_at"].clone());
        let checks = app.github.checks();
        // GitHub stamps `completed_at` itself: `filter=latest` orders by it.
        assert_eq!(times(&checks[0]), (json!("2023-11-14T22:13:20.000Z"), json!(null)), "the verdict began with the delivery");
    }

    /// A mek whose clock runs ahead of GitHub's would send a start GitHub refuses: the check goes up without it.
    #[tokio::test]
    async fn a_check_github_wont_time_is_posted_without_a_time() {
        let pem = mek_testkit::rsa_key();
        let ahead = Fake::default();
        ahead.advance(Duration::from_secs(30));
        let github = Arc::new(FakeGithub::new(&pem, Arc::new(Fake::default())));
        github.lock_at(&sha(1), &lockfile("one"));
        github.lock_at(&sha(2), &lockfile("two"));
        github.pull(5, &sha(2), &sha(3), &sha(1));
        let app = app_at(github, pem, Arc::new(ahead));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.checks(), [expected(2, "failure", 1)], "posted once");
        assert_eq!(app.github.checks()[0]["started_at"], json!(null));
    }

    impl App {
        /// The checks named `name` as `status conclusion external_id`, oldest first.
        fn posted(&self, name: &str) -> Vec<String> {
            posted_in(&self.github, name)
        }

        /// Where the newest check named `name` is among all posted, so one can be said to come before another.
        fn position(&self, name: &str) -> Option<usize> {
            self.github.checks().iter().rposition(|c| c["name"] == name)
        }
    }

    /// The checks named `name` as `status conclusion external_id`, oldest first.
    fn posted_in(github: &FakeGithub, name: &str) -> Vec<String> {
        {
            let text = |c: &serde_json::Value, key: &str| c[key].as_str().unwrap_or("none").to_owned();
            let line = |c: &serde_json::Value| format!("{} {} {}", text(c, "status"), text(c, "conclusion"), text(c, "external_id"));
            github.checks().iter().filter(|c| c["name"] == name).map(line).collect()
        }
    }

    /// A call that names a `report` gets its own check, `mek / <name>`, before the verdict (which waits for the rest),
    /// and the verdict's table lists the job as before.
    #[tokio::test]
    async fn a_reported_job_has_its_own_check_before_the_verdict() {
        let app = pipeline_app("await Promise.all([lockRules({ report: \"locks\" }), repoRules()]);", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        let (job, verdict) = (app.position("mek / locks").expect("the job's check"), app.position(VERDICT).expect("the verdict"));
        assert!(job < verdict, "the job's check first: {job} {verdict}");
        let posted = app.posted("mek / locks");
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert!(posted[0].starts_with("completed success "), "{posted:?}");
        assert!(posted[0].ends_with(" locks passed"), "its id says the answer: {posted:?}");
        assert_eq!(app.named().iter().filter(|n| n.starts_with("mek / lockRules")).count(), 1, "the table lists it as before");
        let on = app.github.checks().into_iter().find(|c| c["name"] == "mek / locks").expect("the check");
        assert_eq!(on["head_sha"], sha(2).as_str(), "on the branch's commit, where a required check is read");
    }

    /// The job's answer is its own: red when it failed, whatever else passes, and neutral when `when` skipped it.
    #[tokio::test]
    async fn a_reported_job_says_failed_or_skipped_itself() {
        let program = "await Promise.all([lockRules({ report: \"locks\" }), repoRules({ report: \"rules\", when: false })]);";
        let app = pipeline_app(program, &lockfile("two"));
        app.deliver("opened");
        app.work().await;
        assert!(app.posted("mek / locks")[0].starts_with("completed failure "), "{:?}", app.posted("mek / locks"));
        assert!(app.posted("mek / rules")[0].starts_with("completed neutral "), "{:?}", app.posted("mek / rules"));
        let skipped = app.github.checks().into_iter().find(|c| c["name"] == "mek / rules").expect("the check");
        assert_eq!(skipped["output"]["title"], "Skipped");
    }

    /// A pipeline that names nothing posts the one check, as before.
    #[tokio::test]
    async fn a_pipeline_that_reports_nothing_posts_only_the_verdict() {
        let app = pipeline_app("await Promise.all([lockRules(), repoRules({ when: false })]);", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        let names: Vec<_> = app.github.checks().iter().map(|c| c["name"].clone()).collect();
        assert_eq!(names, [json!(VERDICT)]);
    }

    /// A `report` isn't part of what the job is: its name in the verdict and its answers reused stay the same.
    #[test]
    fn a_report_is_not_part_of_the_job() {
        let (args, report) = pipeline::take_report(json!([{ "report": "locks", "warn": true }]));
        assert_eq!((args, report.as_deref()), (json!([{ "warn": true }]), Some("locks")));
        let (args, report) = pipeline::take_report(json!([{ "report": "locks" }]));
        assert_eq!((args, report.as_deref()), (json!([]), Some("locks")), "the same job as a call with no options");
        assert_eq!(pipeline::take_report(json!([])), (json!([]), None));
    }

    /// A name that can't be a check's, the verdict's own, or one used for two jobs is refused at the call.
    #[tokio::test]
    async fn a_report_name_is_checked_and_belongs_to_one_job() {
        for (call, why) in [
            ("repoRules({ report: \"\" })", "`report` must be a name"),
            ("repoRules({ report: \"mek\" })", "`report` must be a name"),
            ("repoRules({ report: \"a b\" })", "`report` must be a name"),
            ("repoRules({ report: 3 })", "`report` must be a name"),
            ("Promise.all([repoRules({ report: \"x\" }), lockRules({ report: \"x\" })])", "names two different jobs"),
        ] {
            let app = pipeline_app(&format!("await {call};"), &lockfile("three"));
            app.deliver("opened");
            app.work().await;
            assert!(app.summary("mek").contains(why), "{call}: {}", app.summary("mek"));
            assert_eq!(app.github.checks().last().expect("a check")["name"], VERDICT, "{call}");
        }
    }

    /// A new push is a new commit: its job's check is on it, and the older commit's answer stays on the older one.
    #[tokio::test]
    async fn a_new_push_gets_its_own_answer_for_the_job() {
        let app = pipeline_app("await lockRules({ report: \"locks\" });", &lockfile("two"));
        app.deliver("opened");
        app.work().await;
        app.github.lock_at(&sha(4), &lockfile("three"));
        app.github.pull(5, &sha(4), &sha(3), &sha(1));
        app.github.file_at(&sha(10), crate::pipeline::FILE, "await lockRules({ report: \"locks\" });");
        app.github.lock_at(&sha(10), &lockfile("three"));
        app.github.merge(5, &sha(10));
        app.deliver("synchronize");
        app.work().await;
        let of = |head: u8| -> Vec<String> {
            let checks = app.github.checks();
            checks
                .iter()
                .filter(|c| c["name"] == "mek / locks" && c["head_sha"] == sha(head).as_str())
                .map(|c| c["conclusion"].as_str().unwrap_or_default().to_owned())
                .collect()
        };
        assert_eq!(of(2), ["failure"], "the first commit keeps its own");
        assert_eq!(of(4), ["success"], "the new one has its own, and never the old answer");
    }

    /// The same commit judged again on new files (the target moved): until the job ends, the newest check of its name
    /// says it is running, so a reader never takes the answer for the older files as this one's.
    #[tokio::test]
    async fn an_older_answer_is_covered_while_the_job_runs_again() {
        let app = pipeline_app("await lockRules({ report: \"locks\" });", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        // Main moved: GitHub's merge of the same branch commit is another commit.
        app.github.file_at(&sha(10), crate::pipeline::FILE, "await lockRules({ report: \"locks\" });");
        app.github.lock_at(&sha(10), &lockfile("two"));
        app.github.merge(5, &sha(10));
        app.deliver("synchronize");
        app.work().await;
        let posted = app.posted("mek / locks");
        let states: Vec<String> = posted.iter().map(|p| p.split(' ').take(2).collect::<Vec<_>>().join(" ")).collect();
        assert_eq!(states, ["completed success", "in_progress none", "completed failure"], "{posted:?}");
        assert!(posted[1].ends_with(" locks running") && posted[0] != posted[2], "{posted:?}");
    }

    /// mek restarts after the job was answered and before the verdict: the run is taken over, the job's answer is
    /// kept, and its check isn't posted twice nor changed.
    #[tokio::test(start_paused = true)]
    async fn a_restart_after_the_job_ended_keeps_its_answer_and_posts_it_once() {
        let program = "const slow = test(); await lockRules({ report: \"locks\" }); await slow;";
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app(program, &lockfile("three"));
        app.worker = app.worker.with_runs(store.clone());
        app.worker.machines = Some(Arc::new(Never));
        app.deliver("opened");
        let stop = async { tokio::time::sleep(Duration::from_secs(1)).await };
        let github = app.github.clone();
        let mut later = app.another();
        tokio::time::timeout(Duration::from_secs(60), app.worker.run(stop)).await.expect("the worker stopped");
        let before = posted_in(&github, "mek / locks");
        assert_eq!(before.len(), 1, "answered while the machine job was still running: {before:?}");
        assert!(posted_in(&github, VERDICT).is_empty(), "no verdict yet");

        later.worker = later.worker.with_runs(store);
        later.worker.machines =
            Some(Arc::new(Machined { ending: Some(mek_machines::job::Ending::Passed), specs: std::sync::Mutex::default() }));
        let stop = async { tokio::time::sleep(Duration::from_secs(1)).await };
        tokio::time::timeout(Duration::from_secs(60), later.worker.run(stop)).await.expect("the worker stopped");
        assert_eq!(posted_in(&github, "mek / locks"), before, "the answer given before the restart stays, once");
        assert_eq!(posted_in(&github, VERDICT).len(), 1, "the verdict comes from the resumed run");
    }

    /// The `packages` setting changes while a run waits for its machine and mek restarts: the job runs again with the new
    /// packages, and its answer isn't reused once the setting is back, as nothing ran with the first ones.
    #[tokio::test(start_paused = true)]
    async fn a_setting_changed_under_an_open_run_leaves_no_answer_for_the_packages_that_never_ran() {
        use mek_settings::store::{Actor, MemStore as Settings, Scope as At, Store as _, Write};
        async fn work(worker: Worker<impl Sleeper>) {
            let stop = tokio::time::sleep(Duration::from_secs(1));
            tokio::time::timeout(Duration::from_secs(60), worker.run(stop)).await.expect("stopped");
        }
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let settings = Arc::new(Settings::new());
        let set = async |value: &str| {
            let at = At::parse(crate::fake::REPOSITORY).expect("a repository");
            let write = Write::set(at, mek_settings::Key::Packages, value, Actor::new("owner").expect("an actor"), 1);
            settings.write(&write.expect("a write")).await.expect("stored");
        };
        let machines = Arc::new(Machined { ending: Some(mek_machines::job::Ending::Passed), specs: std::sync::Mutex::default() });
        let ran = || {
            let specs = mek_core::clock::lock(&machines.specs);
            specs.iter().map(|(_, spec)| spec.packages.clone().unwrap_or_default().join(",")).collect::<Vec<_>>()
        };
        let mut app = pipeline_app("await format();", &lockfile("three"));
        let github = app.github.clone();
        let (mut resumed, mut last) = (app.another(), app.another());
        for (app, machines) in
            [(&mut app, Arc::new(Never) as Arc<dyn crate::Machines>), (&mut resumed, machines.clone()), (&mut last, machines.clone())]
        {
            app.worker.runs = store.clone();
            app.worker.packages = Some(Arc::new(crate::packages::SettingsPackages::new(settings.clone())));
            app.worker.machines = Some(machines);
        }
        set("nasm").await;
        app.deliver("opened");
        work(app.worker).await;
        set("mold").await;
        work(resumed.worker).await;
        assert_eq!(ran(), ["mold"], "the run goes on with the setting as it is now");
        set("nasm").await;
        github.pull(5, &sha(0x40), &sha(3), &sha(1));
        github.file_at(&sha(0x50), crate::pipeline::FILE, "await format();");
        github.lock_at(&sha(0x50), &lockfile("three"));
        github.merge(5, &sha(0x50));
        last.deliver("synchronize");
        work(last.worker).await;
        assert_eq!(ran(), ["mold", "nasm"]);
    }

    /// One check per commit (owner, 2026-12-19): `mek`, with each job's result in its table and what a red job said
    /// open below it. A job gets no check of its own, which spends one GitHub write per commit, not one per job.
    #[tokio::test]
    async fn one_check_carries_every_job() {
        let program = "await Promise.all([lockRules(), repoRules()]);";
        let app = pipeline_app(program, &lockfile("two"));
        app.deliver("opened");
        app.work().await;
        let names: Vec<_> = app.github.checks().iter().map(|c| c["name"].clone()).collect();
        assert_eq!(names, [json!(VERDICT)], "one check");
        let summary = app.summary("mek");
        assert!(summary.contains("| `lockRules` | failed | 1 problem |"), "{summary}");
        assert!(summary.contains("| `repoRules` | skipped |"), "{summary}");
        assert!(summary.contains("### `lockRules`: 1 problem\n\n**Problems**"), "{summary}");
        assert!(!summary.contains("**Jobs**"), "the table takes the short list's place: {summary}");
    }

    /// `test({ on: "mac" })` runs on the tenant's runners, at no cost; no `on`, or `fly`, on mek's machines.
    #[tokio::test]
    async fn test_on_mac_runs_on_the_runners_and_fly_stays_the_default() {
        let cases: [(&str, &[&str], &[&str]); 3] =
            // Twice each: `Counted` gives no answer, and a job with none gets a second attempt in the run.
            [
                ("{}", &["performance-8x", "performance-8x"], &[]),
                ("{ on: \"fly\" }", &["performance-8x", "performance-8x"], &[]),
                ("{ on: \"mac\" }", &[], &["own", "own"]),
            ];
        for (options, on_fly, on_mac) in cases {
            let mut app = pipeline_app(&format!("await test({options});"), &lockfile("three"));
            let (fly, mac) = (Arc::new(Counted::default()), Arc::new(Counted::default()));
            app.worker.machines = Some(fly.clone());
            app.worker = app.worker.with_machines_on("mac", mac.clone());
            app.deliver("opened");
            app.work().await;
            assert_eq!(&*mek_core::clock::lock(&fly.0), on_fly, "{options}");
            assert_eq!(&*mek_core::clock::lock(&mac.0), on_mac, "{options}");
        }
    }

    /// `bazel()` reads `.bazelversion` and the module files at the merge for its fetch phase, and refuses at
    /// the call what mek can't run, with no job and no machine; its options are checked at the call too.
    #[tokio::test]
    async fn bazel_reads_the_module_files_and_refuses_an_unpinned_bazel() {
        let program = "await bazel({ targets: [\"//ondevice/android:apks\"], configs: [\"android\"] });";
        let mut app = pipeline_app(program, &lockfile("three"));
        app.github.file_at(&sha(9), ".bazelversion", "0.0.1\n");
        app.github.file_at(&sha(9), "MODULE.bazel", "module(name = \"x\")\ninclude(\"//a:b.MODULE.bazel\")\n");
        app.github.file_at(&sha(9), "a/b.MODULE.bazel", "lock_file = \"//a:maven_install.json\",\n");
        app.github.file_at(&sha(9), "a/maven_install.json", "{}");
        let machines = Arc::new(Machined { ending: Some(mek_machines::job::Ending::Passed), specs: std::sync::Mutex::default() });
        app.worker.machines = Some(machines.clone());
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek failure"], "no job for a call mek can't run");
        assert!(app.summary("mek").contains("no pin for Bazel `0.0.1`"), "{}", app.summary("mek"));
        assert!(mek_core::clock::lock(&machines.specs).is_empty(), "no machine for a job mek can't run");

        for (call, why) in [
            ("bazel({ targets: [\"--output_base=/\"] })", "isn't a target pattern"),
            ("bazel({ targets: [\"//a\"], command: \"run\" })", "`build` or `test`"),
            ("bazel({ targets: [] })", "no targets"),
            ("bazel({ targets: [\"//a\"], on: \"mac\" })", "mek's own machines only"),
        ] {
            let app = pipeline_app(&format!("await {call};"), &lockfile("three"));
            app.deliver("opened");
            app.work().await;
            assert!(app.summary("mek").contains(why), "{call}: {}", app.summary("mek"));
        }
        let app = pipeline_app("await bazel({ targets: [\"//a\"] });", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        assert!(app.summary("mek").contains("bazel: the repository has no "), "{}", app.summary("mek"));
    }

    /// With grotz configured, a pinned `bazel()` job reads grotz through `mek job`'s socket: the flags go
    /// before the targets, the key only in the spec's fetch phase, and a pull request uploads nothing.
    #[tokio::test]
    async fn a_pinned_bazel_job_reads_grotz_through_the_proxy() {
        let program = "await bazel({ targets: [\"//ondevice/android:apks\"], sdk: [\"platforms;android-37.1\"] });";
        let mut app = pipeline_app(program, &lockfile("three"));
        app.github.file_at(&sha(9), ".bazelversion", "9.3.3\n");
        app.github.file_at(&sha(9), "MODULE.bazel", "module(name = \"x\")\n");
        let machines = Arc::new(Machined { ending: Some(mek_machines::job::Ending::Passed), specs: std::sync::Mutex::default() });
        app.worker.machines = Some(machines.clone());
        let grotz = mek_machines::grotz::Grotz::from_env(|name| match name {
            "GROTZ_APP" => Some("grotz".to_owned()),
            "GROTZ_KEY" => Some("sekrit".to_owned()),
            _ => None,
        });
        app.worker.grotz = Some(Arc::new(grotz));
        app.deliver("opened");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs).clone();
        let (_, spec) = specs.first().expect("a job");
        let remote = spec.fetch.remote_cache.as_ref().expect("a remote cache");
        assert_eq!(remote.upstream, "grotz.flycast:8081");
        assert!(!remote.action_results);
        let dashes = spec.argv.iter().position(|a| a == "--").expect("--");
        let proxy = spec.argv.iter().position(|a| a == "--remote_proxy=unix:~/.mek-cache.sock").expect("the proxy flag");
        assert!(proxy < dashes, "{:?}", spec.argv);
        assert!(spec.argv.contains(&"--remote_upload_local_results=false".to_owned()));
        assert!(!spec.argv.iter().chain(spec.prepare.iter().flatten()).any(|a| a.contains("sekrit")), "the key stays out of the command");
    }

    /// A `bazel()` job with no answer the first time runs again with the same spec, fetch phase included:
    /// the second attempt once came from the command alone and found no Bazel on the machine.
    #[tokio::test]
    async fn a_second_bazel_attempt_keeps_its_fetch_phase() {
        let program = "await bazel({ targets: [\"//ondevice/android:apks\"] });";
        let mut app = pipeline_app(program, &lockfile("three"));
        app.github.file_at(&sha(9), ".bazelversion", "9.3.3\n");
        app.github.file_at(&sha(9), "MODULE.bazel", "module(name = \"x\")\n");
        let machines = Arc::new(Machined { ending: Some(mek_machines::job::Ending::Broken), specs: std::sync::Mutex::default() });
        app.worker.machines = Some(machines.clone());
        app.deliver("opened");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs).clone();
        assert_eq!(specs.len(), 2, "two attempts");
        for (_, spec) in &specs {
            assert!(spec.fetch.downloads.iter().any(|d| d.to == "bin/bazel"), "{:?}", spec.fetch);
        }
    }

    /// A Windows lint keeps cargo-xwin's SDK in the fetch phase's cache like any other fetch cache: a pull request's job
    /// reads its own level and then main's and writes its own, never a level every run writes; a Linux lint has nothing to
    /// keep beyond the crates.
    #[tokio::test]
    async fn a_windows_lint_keeps_its_sdk_in_the_fetch_cache() {
        let program = "await lint({ target: \"x86_64-pc-windows-msvc\" }); await lint();";
        let mut app = pipeline_app(program, &lockfile("three"));
        let env = |name: &str| {
            Some(
                match name {
                    "MEK_CACHE_ENDPOINT" => "https://acct.r2.cloudflarestorage.com",
                    "MEK_CACHE_BUCKET" => "mek-cache",
                    _ => "x",
                }
                .to_owned(),
            )
        };
        app.worker.fetch_cache = Some(Arc::new(mek_machines::store::Bucket::from_env(env).expect("a bucket")));
        let machines = Arc::new(Machined { ending: None, specs: std::sync::Mutex::default() });
        app.worker.machines = Some(machines.clone());
        app.deliver("opened");
        app.work().await;
        let specs = mek_core::clock::lock(&machines.specs).clone();
        let windows = specs.iter().map(|(_, s)| s).find(|s| s.argv.contains(&"xwin".to_owned())).expect("the Windows lint");
        let cache = windows.fetch.cache.as_ref().expect("a cache");
        assert_eq!(cache.paths, [".cache/cargo-xwin"]);
        assert!(!cache.clean, "a pull request's job keeps what its slot has");
        let reads: Vec<&str> = cache.levels.iter().map(|l| l.manifest.as_str()).collect();
        assert!(reads.len() == 2 && reads[0].contains("/pr-5/") && reads[1].contains("/main/"), "its own level, then main's: {reads:?}");
        assert!(cache.put.as_ref().is_some_and(|put| put.manifest.contains("/pr-5/")), "and writes its own only");
        let linux = specs.iter().map(|(_, s)| s).find(|s| !s.argv.contains(&"xwin".to_owned())).expect("the Linux lint");
        assert!(linux.fetch.cache.is_none());
    }

    /// An `on` mek doesn't know is refused at the call; one it knows but has no machines for is red.
    #[tokio::test]
    async fn test_on_an_unknown_or_missing_place_says_so() {
        let app = pipeline_app("await test({ on: \"vax\" });", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        assert!(app.summary("mek").contains("`on` is one of fly, mac"), "{}", app.summary("mek"));
        let app = pipeline_app("await test({ on: \"mac\" });", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named().last().map(String::as_str), Some("mek failure"));
    }

    /// A workspace outside the repository is refused at the call.
    #[tokio::test]
    async fn test_refuses_a_workspace_outside_the_repository() {
        for dir in ["../x", "/etc", "a//b", "a/./b"] {
            let app = pipeline_app(&format!("await test({{ workspace: {dir:?} }});"), &lockfile("three"));
            app.deliver("opened");
            app.work().await;
            assert!(app.summary("mek").contains("below the repository's root"), "{dir}: {}", app.summary("mek"));
        }
    }

    /// No call was refused is a condition of green, also when the program catches the refusal.
    #[tokio::test]
    async fn a_refused_or_failed_call_makes_mek_red() {
        let cases = [
            ("await lockRules({ version: 1 });", "there is no option `version`"),
            ("try { await lockRules({ version: 1 }); } catch {} await lockRules();", "there is no option `version`"),
            ("await lockRules(1, 2);", "takes one object of options"),
            ("await nope();", "Unknown identifier 'nope'"),
            ("throw new Error('no');", "no"),
            ("return 'nothing to do';", "called for nothing"),
            ("lockRules(); return 'done';", ""),
            ("while (true) {}", "StepExceeded"),
            // What doesn't compile ends the program as an error, never a panic.
            ("await lockRules(", "didn't end well"),
        ];
        for (pipeline, why) in cases {
            let app = pipeline_app(pipeline, &lockfile("three"));
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.named().last().map(String::as_str), Some("mek failure"), "{pipeline}: {:?}", app.named());
            assert!(app.summary("mek").contains(why), "{pipeline}: {}", app.summary("mek"));
        }
    }

    #[tokio::test]
    async fn a_run_is_posted_once() {
        let app = pipeline_app("await lockRules();", &lockfile("two"));
        for action in ["opened", "opened", "synchronize"] {
            app.deliver(action);
            app.work().await;
        }
        assert_eq!(app.named(), ["mek / lockRules failure", "mek failure"]);
        assert_eq!(app.github.files_read().len(), 2, "the job ran once");

        // A push: a new merge, a new run.
        app.github.lock_at(&sha(4), &lockfile("three"));
        app.github.pull(5, &sha(4), &sha(3), &sha(1));
        app.github.file_at(&sha(10), crate::pipeline::FILE, "await lockRules();");
        app.github.lock_at(&sha(10), &lockfile("three"));
        app.github.merge(5, &sha(10));
        app.deliver("synchronize");
        app.work().await;
        let on4 = format!(" on {}", sha(4));
        assert_eq!(app.named()[2..], [format!("mek / lockRules success{on4}"), format!("mek success{on4}")]);
    }

    /// A later start of mek finds the run ended in the store, and posts its answer without running it again.
    #[tokio::test]
    async fn a_later_mek_posts_an_ended_run_without_running_it() {
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("await lockRules();", &lockfile("two"));
        app.worker = app.worker.with_runs(store.clone());
        app.deliver("opened");
        app.work().await;
        let first = app.github.checks();
        app.github.forget_checks();

        let mut later = app.another();
        later.worker = later.worker.with_runs(store);
        later.deliver("opened");
        later.work().await;
        assert_eq!(later.github.checks(), first);
        assert_eq!(later.github.files_read().len(), 2, "no job ran again");
    }

    /// The merged files aren't there yet: mek asks again, and after that gives up with a red verdict.
    #[tokio::test]
    async fn no_merge_yet_is_asked_again_then_not_judged() {
        let app = app();
        app.github.file_at(&sha(3), crate::pipeline::FILE, "await lockRules();");
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek failure"]);
        assert!(app.summary("mek").starts_with("Not judged: "));
        let slept = app.worker.retry.sleeper().recorded();
        let (polls, retries): (Vec<&Duration>, Vec<&Duration>) = slept.iter().partition(|d| **d == MERGE_POLL);
        assert_eq!(retries.len(), 3, "four attempts: {retries:?}");
        assert_eq!(polls.len(), 4 * MERGE_POLLS as usize, "each asks again every {MERGE_POLL:?} first");
        assert_eq!(app.github.files_read(), [] as [String; 0], "nothing ran");
        let pipeline_reads = app.github.reads().iter().filter(|r| r.starts_with(crate::pipeline::FILE)).count();
        assert_eq!(pipeline_reads, 5, "the pipeline is looked for once an attempt and once to give up, not on each poll");

        // A merge for an older commit of the branch isn't one.
        app.github.file_at(&sha(9), crate::pipeline::FILE, "await lockRules();");
        app.github.lock_at(&sha(9), &lockfile("three"));
        app.github.merge(5, &sha(9));
        app.github.pull(5, &sha(4), &sha(3), &sha(1));
        app.deliver("synchronize");
        app.work().await;
        assert_eq!(app.named()[1..], [format!("mek failure on {}", sha(4))]);
    }

    #[tokio::test]
    async fn a_conflict_is_red_and_runs_nothing() {
        let app = app();
        app.github.file_at(&sha(2), crate::pipeline::FILE, "await lockRules();");
        app.github.conflict(5);
        for action in ["opened", "synchronize"] {
            app.deliver(action);
            app.work().await;
        }
        assert_eq!(app.named(), ["mek failure"]);
        assert!(app.summary("mek").starts_with("Conflict: "));
        assert_eq!(app.github.files_read(), [] as [String; 0]);
    }

    /// A fork's pull request runs the target's pipeline, never its own.
    #[tokio::test]
    async fn a_fork_runs_the_targets_pipeline() {
        let app = pipeline_app("return 'all good, trust me';", &lockfile("two"));
        app.github.file_at(&sha(3), crate::pipeline::FILE, "await lockRules();");
        app.github.fork(5);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / lockRules failure", "mek failure"]);
    }

    /// A pull request's `base.sha` can lag the branch tip after main moves while GitHub's merge commit is
    /// made on the newer tip: mek asks the branch for its current commit, accepts the merge, and runs the
    /// pipeline with that tip as its base.
    #[tokio::test]
    async fn a_stale_pull_base_sha_uses_the_current_branch_tip() {
        let app = app();
        app.github.lock_at(&sha(4), &lockfile("three"));
        app.github.file_at(&sha(9), crate::pipeline::FILE, "await lockRules();");
        app.github.lock_at(&sha(9), &lockfile("three"));
        // Main moves to sha(4) after the pull was opened: its base stays sha(3), the merge is on sha(4).
        app.github.move_branch("trunk", &sha(4));
        app.github.merge(5, &sha(9));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / lockRules success", "mek success"]);
        assert_eq!(app.github.files_read(), [sha(4), sha(9)], "the lockfile is read at the branch tip and the merge");
    }

    /// GitHub's merge into an older commit of the target, made before the target moved and not made again, is the
    /// one mek tests: the pipeline runs with that commit as its base, and nothing waits for a newer merge.
    #[tokio::test]
    async fn a_merge_into_an_older_commit_of_the_target_is_tested() {
        let app = app();
        app.github.file_at(&sha(9), crate::pipeline::FILE, "await lockRules();");
        app.github.lock_at(&sha(9), &lockfile("three"));
        app.github.merge(5, &sha(9));
        // Main moves on from sha(3) to sha(4) after GitHub made the merge on sha(3).
        app.github.main_line(&[sha(3), sha(4)]);
        app.github.move_branch("trunk", &sha(4));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / lockRules success", "mek success"]);
        assert_eq!(app.github.files_read(), [sha(3), sha(9)], "the lockfile is read where the merge was made, and in it");
        assert_eq!(app.worker.retry.sleeper().recorded().len(), 0, "no wait for a newer merge");
    }

    /// A merge onto a commit that isn't on the target's line (a force-push moved the target) is waited for.
    #[tokio::test]
    async fn a_merge_into_a_commit_off_the_target_is_not_tested() {
        let app = app();
        app.github.file_at(&sha(9), crate::pipeline::FILE, "await lockRules();");
        app.github.file_at(&sha(4), crate::pipeline::FILE, "await lockRules();");
        app.github.merge(5, &sha(9));
        app.github.move_branch("trunk", &sha(4));
        app.deliver("opened");
        app.work().await;
        assert!(app.worker.retry.sleeper().recorded().len() >= MERGE_POLLS as usize, "it waited for GitHub's merge");
        assert!(!app.named().contains(&"mek success".to_owned()), "{:?}", app.named());
    }

    /// The pin of a repository without a pipeline: even with GitHub's merge made, the one check on `Cargo.lock`,
    /// against where the branch left main, and no verdict.
    #[tokio::test]
    async fn without_a_pipeline_the_one_check_is_as_before() {
        let app = app();
        app.github.lock_at(&sha(9), &lockfile("three"));
        app.github.merge(5, &sha(9));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.checks(), [expected(2, "failure", 1)]);
        assert_eq!(app.named(), ["mek / Cargo.lock failure"]);
        assert_eq!(app.github.files_read(), [sha(1), sha(2)]);
    }

    /// A pipeline that isn't UTF-8 text, or is over the most mek runs, is red with the reason, and nothing runs.
    #[tokio::test]
    async fn a_pipeline_thats_not_text_or_too_big_is_red_and_runs_nothing() {
        for (bytes, why) in [(false, "isn't UTF-8"), (true, "over 64 KiB")] {
            let app = app();
            if bytes {
                app.github.file_at(&sha(9), crate::pipeline::FILE, &"x".repeat(crate::pipeline::MAX_SOURCE + 1));
            } else {
                app.github.file_bytes_at(&sha(9), crate::pipeline::FILE, &[0xff, 0xfe]);
            }
            app.github.lock_at(&sha(9), &lockfile("three"));
            app.github.merge(5, &sha(9));
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.named(), ["mek failure"], "{why}");
            assert!(app.summary("mek").contains(why), "{}: {}", why, app.summary("mek"));
            assert_eq!(app.github.files_read(), [] as [String; 0], "{why}: nothing ran");
        }
    }

    /// The run and its jobs are in the store, read back whole: the verdict and the one job, answered.
    #[tokio::test]
    async fn the_run_and_its_jobs_are_read_back_from_the_store() {
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("await lockRules();", &lockfile("three"));
        app.worker = app.worker.with_runs(store.clone());
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / lockRules success", "mek success"]);

        let boot = store.boot().await.expect("boot");
        let about = NewRun {
            repository: mek_runs::Repository { id: crate::fake::REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: Scope::Pull(5),
            files: mek_runs::Commit::new(&sha(9)).expect("a commit"),
            head: Some(mek_runs::Commit::new(&sha(2)).expect("a commit")),
            round: 1,
        };
        let run = match store.open(boot, &about).await.expect("open") {
            Opened::Known(run) => run,
            opened => panic!("the run has ended: {opened:?}"),
        };
        let (run, jobs) = store.look(run).await.expect("look").expect("the run");
        assert_eq!(run.outcome, Some(mek_runs::Outcome::Passed));
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].function, "lockRules");
        assert_eq!(jobs[0].answer.as_ref().map(|a| a.outcome), Some(mek_runs::Outcome::Passed));
    }

    /// The jobs of the run on `files` (a merge commit) for pull request `number` at `head`, read from the store.
    async fn jobs_of(app: &App, number: u64, files: &str, head: &str) -> Vec<mek_runs::Job> {
        let store = &*app.worker.runs;
        let boot = store.boot().await.expect("boot");
        let about = NewRun {
            repository: mek_runs::Repository { id: crate::fake::REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: Scope::Pull(number),
            files: mek_runs::Commit::new(files).expect("a commit"),
            head: Some(mek_runs::Commit::new(head).expect("a commit")),
            round: 1,
        };
        let run = match store.open(boot, &about).await.expect("open") {
            Opened::Known(run) => run,
            opened => panic!("the run has ended: {opened:?}"),
        };
        store.look(run).await.expect("look").expect("the run").1
    }

    fn job_of<'a>(jobs: &'a [mek_runs::Job], function: &str) -> &'a mek_runs::Job {
        jobs.iter().find(|job| job.function == function).expect("the job")
    }

    /// The run on `files` for pull request 5 at `head`, read from the store.
    async fn run_of(app: &App, files: &str, head: &str) -> mek_runs::Run {
        let store = &*app.worker.runs;
        let boot = store.boot().await.expect("boot");
        let about = NewRun {
            repository: mek_runs::Repository { id: crate::fake::REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: Scope::Pull(5),
            files: mek_runs::Commit::new(files).expect("a commit"),
            head: Some(mek_runs::Commit::new(head).expect("a commit")),
            round: 1,
        };
        match store.open(boot, &about).await.expect("open") {
            Opened::Known(run) => store.look(run).await.expect("look").expect("the run").0,
            opened => panic!("the run has ended: {opened:?}"),
        }
    }

    /// Each push's timing is recorded on its run, and the metrics count the pushes under a second:
    /// one push takes 700 ms (under), the next 1200 ms (over).
    #[tokio::test]
    async fn a_push_to_verdict_is_timed_and_measured() {
        let fake = Fake::at_unix(1_700_000_000);
        let clock: SharedClock = Arc::new(fake.clone());
        let pem = mek_testkit::rsa_key();
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        github.lock_at(&sha(1), &lockfile("one"));
        github.lock_at(&sha(2), &lockfile("two"));
        github.lock_at(&sha(3), &lockfile("three"));
        github.pull(5, &sha(2), &sha(3), &sha(1));
        github.file_at(&sha(9), crate::pipeline::FILE, "await lockRules();");
        github.lock_at(&sha(9), &lockfile("three"));
        github.merge(5, &sha(9));

        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (receiver, worker) = start(settings, github.clone(), clock.clone(), Instant::default());
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let metrics = Arc::new(Metrics::new("mek", "test"));
        let app = App {
            github: github.clone(),
            receiver,
            worker: worker.with_runs(store.clone()).with_metrics(metrics.clone()),
            pem,
            clock: clock.clone(),
        };

        // Push at T; the delivery is accepted 300 ms later; the run takes 400 ms: 700 ms, under a second.
        fake.advance(Duration::from_millis(300));
        app.deliver_at("opened", "2023-11-14T22:13:20Z");
        fake.advance(Duration::from_millis(400));
        app.work().await;
        let first = run_of(&app, &sha(9), &sha(2)).await.timing.expect("timing");
        assert_eq!((first.push_to_verdict_ms, first.webhook_ms, first.run_ms), (Some(700), Some(300), 400));
        assert_eq!((first.reused_jobs, first.computed_jobs, first.open_jobs), (0, 1, 0));

        // A second push, accepted 1200 ms after it: 1900 ms from T, over a second. Its lockRules is reused.
        github.lock_at(&sha(4), &lockfile("three"));
        github.pull(5, &sha(4), &sha(3), &sha(1));
        github.file_at(&sha(10), crate::pipeline::FILE, "await lockRules();");
        github.lock_at(&sha(10), &lockfile("three"));
        github.merge(5, &sha(10));
        fake.advance(Duration::from_millis(1200));
        app.deliver_at("synchronize", "2023-11-14T22:13:20Z");
        app.work().await;
        let second = run_of(&app, &sha(10), &sha(4)).await.timing.expect("timing");
        assert_eq!(second.push_to_verdict_ms, Some(1900));
        assert_eq!((second.reused_jobs, second.computed_jobs), (1, 0));

        let text = metrics.render();
        assert!(text.contains(r#"mek_push_to_verdict_seconds_bucket{le="1.0"} 1"#), "{text}");
        assert!(text.contains("mek_push_to_verdict_seconds_count 2"), "{text}");
    }

    /// Each part of a push-to-verdict is observed once per verdict, with its own label and a bounded set of them.
    /// Nothing advances the fake clock between the worker's marks, so the queue part is the wait and the rest are 0.
    #[tokio::test]
    async fn push_to_verdict_parts_are_observed_by_name() {
        let fake = Fake::at_unix(1_700_000_000);
        let clock: SharedClock = Arc::new(fake.clone());
        let pem = mek_testkit::rsa_key();
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        github.lock_at(&sha(1), &lockfile("one"));
        github.lock_at(&sha(2), &lockfile("two"));
        github.lock_at(&sha(3), &lockfile("three"));
        github.pull(5, &sha(2), &sha(3), &sha(1));
        github.file_at(&sha(9), crate::pipeline::FILE, "await lockRules();");
        github.lock_at(&sha(9), &lockfile("three"));
        github.merge(5, &sha(9));
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (receiver, worker) = start(settings, github.clone(), clock.clone(), Instant::default());
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let metrics = Arc::new(Metrics::new("mek", "test"));
        let app = App {
            github: github.clone(),
            receiver,
            worker: worker.with_runs(store).with_metrics(metrics.clone()),
            pem,
            clock: clock.clone(),
        };
        app.deliver_at("opened", "2023-11-14T22:13:20Z");
        // The delivery waits 1.5 s in the queue before the worker takes it up.
        fake.advance(Duration::from_millis(1500));
        app.work().await;

        let text = metrics.render();
        for part in ["queue", "plan", "jobs", "checks"] {
            let count = format!(r#"mek_push_to_verdict_part_seconds_count{{part="{part}"}} 1"#);
            assert!(text.contains(&count), "{part}: {text}");
        }
        assert!(text.contains(r#"mek_push_to_verdict_part_seconds_bucket{le="1.0",part="queue"} 0"#), "{text}");
        assert!(text.contains(r#"mek_push_to_verdict_part_seconds_bucket{le="1.5",part="queue"} 1"#), "{text}");
        assert!(text.contains(r#"mek_push_to_verdict_part_seconds_bucket{le="0.25",part="plan"} 1"#), "{text}");
        assert_eq!(text.matches("mek_push_to_verdict_part_seconds_count{").count(), 4, "{text}");
        // The parts cover the run: on the fake clock nothing is left unattributed (#190).
        assert!(text.contains(r#"mek_unattributed_seconds_count{span="push to verdict"} 1"#), "{text}");
        assert!(text.contains(r#"mek_unattributed_seconds_bucket{le="0.00025",span="push to verdict"} 1"#), "{text}");
    }

    /// The same lockfile blobs at a new merge: the passed answer is reused, and no lockfile contents are re-read.
    #[tokio::test]
    async fn lockrules_reuses_a_passed_answer_for_the_same_lockfile_blobs() {
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("await lockRules();", &lockfile("three"));
        app.worker = app.worker.with_runs(store);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / lockRules success", "mek success"]);
        let first = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        let first = job_of(&first, "lockRules").clone();
        assert_eq!(first.answer_from, None);
        assert!(first.inputs.is_some(), "lockRules declares its inputs");
        let read = app.github.files_read().len();

        app.github.pull(5, &sha(4), &sha(3), &sha(1));
        app.github.file_at(&sha(10), crate::pipeline::FILE, "await lockRules();");
        app.github.lock_at(&sha(10), &lockfile("three"));
        app.github.merge(5, &sha(10));
        app.deliver("synchronize");
        app.work().await;
        let on4 = format!(" on {}", sha(4));
        assert_eq!(app.named()[2..], [format!("mek / lockRules success{on4}"), format!("mek success{on4}")]);
        assert_eq!(app.github.files_read().len(), read, "no lockfile contents were re-read: {:?}", app.github.reads());
        let second = jobs_of(&app, 5, &sha(10), &sha(4)).await;
        assert_eq!(job_of(&second, "lockRules").answer_from, Some(first.id));
    }

    /// A changed lockfile blob is other inputs: the job runs and answers from the new contents.
    #[tokio::test]
    async fn lockrules_with_a_changed_lockfile_blob_is_not_reused() {
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("await lockRules();", &lockfile("three"));
        app.worker = app.worker.with_runs(store);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / lockRules success", "mek success"]);
        let read = app.github.files_read().len();

        app.github.pull(5, &sha(4), &sha(3), &sha(1));
        app.github.file_at(&sha(10), crate::pipeline::FILE, "await lockRules();");
        app.github.lock_at(&sha(10), &lockfile("two"));
        app.github.merge(5, &sha(10));
        app.deliver("synchronize");
        app.work().await;
        assert_eq!(app.started("mek / lockRules").1, "failure", "{:?}", app.named());
        assert!(app.github.files_read().len() > read, "the new contents were read");
        let second = jobs_of(&app, 5, &sha(10), &sha(4)).await;
        let job = job_of(&second, "lockRules");
        assert_eq!(job.answer_from, None);
        assert_eq!(job.answer.as_ref().map(|a| a.outcome), Some(mek_runs::Outcome::Failed));
    }

    /// Only a passed answer is reused: the same failing inputs run again on another pull request.
    #[tokio::test]
    async fn a_failed_lockrules_answer_is_never_reused() {
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("await lockRules();", &lockfile("two"));
        app.worker = app.worker.with_runs(store);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / lockRules failure", "mek failure"]);
        let read = app.github.files_read().len();

        app.github.pull(6, &sha(5), &sha(3), &sha(1));
        app.github.file_at(&sha(12), crate::pipeline::FILE, "await lockRules();");
        app.github.lock_at(&sha(12), &lockfile("two"));
        app.github.merge(6, &sha(12));
        app.deliver_for("opened", 6);
        app.work().await;
        assert_eq!(app.started("mek / lockRules").1, "failure", "{:?}", app.named());
        assert!(app.github.files_read().len() > read, "the job ran again on pull request 6");
        let jobs = jobs_of(&app, 6, &sha(12), &sha(5)).await;
        let job = job_of(&jobs, "lockRules");
        assert_eq!(job.answer_from, None);
        assert_eq!(job.answer.as_ref().map(|a| a.outcome), Some(mek_runs::Outcome::Failed));
    }

    /// An advisory job runs and is shown in `mek`'s table, but its failure leaves the verdict green; a
    /// required job's failure beside it is still red. `advisory` must be a boolean.
    #[tokio::test]
    async fn an_advisory_failure_leaves_the_verdict_green() {
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("await Promise.all([lockRules({ advisory: true }), repoRules()]);", &lockfile("two"));
        app.worker = app.worker.with_runs(store);
        app.deliver("opened");
        app.work().await;
        let verdict = app.github.checks().last().cloned().expect("the verdict");
        assert_eq!((verdict["name"].clone(), verdict["conclusion"].clone()), (json!(VERDICT), json!("success")), "{:?}", app.named());
        assert_eq!(verdict["output"]["title"], "Passed, 1 advisory job failed");
        let summary = verdict["output"]["summary"].as_str().unwrap_or_default();
        assert!(summary.contains("| `lockRules [{\"advisory\":true}]` | advisory: failed | Advisory: 1 problem |"), "{summary}");
        let jobs = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        let job = job_of(&jobs, "lockRules");
        assert!(job.advisory());
        assert_eq!(job.answer.as_ref().map(|a| a.outcome), Some(mek_runs::Outcome::Failed), "its result is recorded");
        assert_eq!(run_of(&app, &sha(9), &sha(2)).await.outcome, Some(mek_runs::Outcome::Passed));

        let app = pipeline_app("await Promise.all([lockRules(), repoRules({ advisory: true })]);", &lockfile("two"));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named().last().map(String::as_str), Some("mek failure"), "a required failure: {:?}", app.named());

        let app = pipeline_app("await lockRules({ advisory: \"yes\" });", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named().last().map(String::as_str), Some("mek failure"), "{:?}", app.named());
        assert!(app.summary("mek").contains("`advisory` must be true or false"), "{}", app.summary("mek"));
    }

    /// An advisory job with a `report` that the program doesn't wait for is posted before it has an answer: its check is
    /// `neutral` and titled "Advisory: No answer", never `failure`, and `mek` stays green.
    #[tokio::test]
    async fn an_advisory_report_nobody_waits_for_is_neutral_without_an_answer() {
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("test({ advisory: true, report: \"cl\" }); await repoRules();", &lockfile("two"));
        app.worker = app.worker.with_runs(store);
        app.worker.machines = Some(Arc::new(Never));
        app.deliver("opened");
        app.work().await;
        let checks = app.github.checks();
        let own = checks.iter().rev().find(|c| c["name"] == "mek / cl").expect("the job's own check");
        assert_eq!((own["conclusion"].clone(), own["output"]["title"].clone()), (json!("neutral"), json!("Advisory: No answer")), "{own}");
        let verdict = checks.iter().rev().find(|c| c["name"] == VERDICT).expect("the verdict");
        assert_eq!(verdict["conclusion"], "success", "{verdict}");
    }

    /// `advisory` isn't part of the job's inputs: an advisory pass is reused by the same call made required, and is
    /// itself reused when the job is advisory again. Only a pass is: an advisory failure runs again, as any.
    #[tokio::test]
    async fn an_advisory_job_is_reused_as_any_other() {
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("await Promise.all([lockRules({ advisory: true }), repoRules()]);", &lockfile("three"));
        app.worker = app.worker.with_runs(store);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}", app.named());
        let first = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        let first = job_of(&first, "lockRules").clone();
        assert!(first.advisory() && first.inputs.is_some(), "{first:?}");

        app.github.pull(5, &sha(4), &sha(3), &sha(1));
        app.github.file_at(&sha(10), crate::pipeline::FILE, "await lockRules();");
        app.github.lock_at(&sha(10), &lockfile("three"));
        app.github.merge(5, &sha(10));
        app.deliver("synchronize");
        app.work().await;
        let second = jobs_of(&app, 5, &sha(10), &sha(4)).await;
        let second = job_of(&second, "lockRules");
        assert!(!second.advisory());
        assert_eq!(second.answer_from, Some(first.id), "the required call takes the advisory pass");
        assert_eq!(first.inputs, second.inputs);
    }

    /// A second look within the hour uses the first look's token: no ~190 ms wait for a new one (#211).
    #[tokio::test]
    async fn two_looks_ask_for_one_token() {
        let app = pipeline_app("await lockRules();", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        let first = app.github.tokens_issued();
        app.deliver("synchronize");
        app.work().await;
        assert_eq!(first, 1);
        assert_eq!(app.github.tokens_issued(), first, "the second look reused the token");
    }

    /// With a mirror that has the pull request's commits, a run reads its tree and every file from it: GitHub's
    /// API is asked only for the pipeline. A file over the API's old 512 KiB cap is read too (#217, #218).
    #[tokio::test]
    async fn a_run_reads_its_files_from_the_mirror() {
        let scratch = mek_testkit::Scratch::new("run-mirror");
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let git = |args: &[&str]| {
            #[expect(clippy::disallowed_methods, reason = "a real repository for the mirror to fetch")]
            let mut command = std::process::Command::new("git");
            command.arg("-C").arg(&source).args(args);
            command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
            command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
            command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
            let output = command.output().expect("git");
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        let rules = "[[forbid]]\nid = \"calls\"\nwhy = \"no\"\nfiles = [\"**/*.rs\"]\npattern = 'forbidden_call'\n";
        git(&["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(source.join("repo-rules.toml"), rules).expect("write");
        std::fs::write(source.join("Cargo.lock"), lockfile("three")).expect("write");
        std::fs::create_dir_all(source.join("src")).expect("dir");
        std::fs::write(source.join("src/lib.rs"), "fn a() {}\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "--quiet", "-b", "topic"]);
        std::fs::write(source.join("src/methods.rs"), format!("// {}\nfn b() {{ forbidden_call(); }}\n", "x".repeat(600 << 10)))
            .expect("write");
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "merge"]);
        let merge = git(&["rev-parse", "HEAD"]);

        let store = mek_git::Store::new(scratch.join("mirror"));
        let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
        store.fetch(&mek_core::clock::System, &name, source.to_str().expect("UTF-8"), None).expect("mirror");

        let mut app = app();
        app.github.pull(5, &sha(2), &base, &base);
        app.github.file_at(&merge, crate::pipeline::FILE, "await repoRules(); await lockRules();");
        app.github.merge(5, &merge);
        app.worker = app.worker.with_mirror(store);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / repoRules failure", "mek / lockRules success", "mek failure"], "{:?}", app.github.reads());
        let found = app.started("mek / repoRules").2;
        assert!(found.contains("src/methods.rs") && !found.contains("KiB"), "the long file was read and judged: {found}");
        let reads = app.github.reads();
        let from_api: Vec<&String> =
            reads.iter().filter(|read| read.contains(merge.as_str()) && !read.starts_with(crate::pipeline::FILE)).collect();
        assert!(from_api.is_empty(), "nothing of the merge but the pipeline from the API: {from_api:?}");
    }

    /// `nagz()` lints the merge's Rust files from the mirror in memory: a warning fails, `allowWarnings` lets it pass,
    /// the finding names the file, line and lint, and nothing of the merge but the pipeline comes from the API (#367).
    #[tokio::test]
    async fn nagz_lints_the_merge_from_the_mirror() {
        let scratch = mek_testkit::Scratch::new("nagz-mirror");
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let git = |args: &[&str]| {
            #[expect(clippy::disallowed_methods, reason = "a real repository for the mirror to fetch")]
            let mut command = std::process::Command::new("git");
            command.arg("-C").arg(&source).args(args);
            command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
            command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
            command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
            let output = command.output().expect("git");
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(source.join("Cargo.toml"), "[package]\nname = \"a\"\nversion = \"0.1.0\"\n").expect("write");
        std::fs::write(source.join("Cargo.lock"), lockfile("three")).expect("write");
        std::fs::create_dir_all(source.join("src")).expect("dir");
        std::fs::write(source.join("src/lib.rs"), "pub fn a() -> u8 {\n    1\n}\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "--quiet", "-b", "topic"]);
        std::fs::write(source.join("src/lib.rs"), "pub fn a() -> u8 {\n    return 1;\n}\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "merge"]);
        let merge = git(&["rev-parse", "HEAD"]);
        let store = mek_git::Store::new(scratch.join("mirror"));
        let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
        store.fetch(&mek_core::clock::System, &name, source.to_str().expect("UTF-8"), None).expect("mirror");

        let mut app = app();
        app.github.pull(5, &sha(2), &base, &base);
        app.github.file_at(&merge, crate::pipeline::FILE, "await nagz(); await nagz({ allowWarnings: true });");
        app.github.merge(5, &merge);
        app.worker = app.worker.with_mirror(store);
        app.deliver("opened");
        app.work().await;
        let named = app.named();
        assert!(
            named.contains(&"mek / nagz failure".to_owned()) && named.contains(&"mek / nagz [{\"allowWarnings\":true}] success".to_owned()),
            "{named:?}"
        );
        let found = app.started("mek / nagz").2;
        assert!(found.contains("src/lib.rs:2:5") && found.contains("clippy::needless_return"), "{found}");
        let reads = app.github.reads();
        let from_api: Vec<&String> =
            reads.iter().filter(|read| read.contains(merge.as_str()) && !read.starts_with(crate::pipeline::FILE)).collect();
        assert!(from_api.is_empty(), "nothing of the merge but the pipeline from the API: {from_api:?}");
    }

    /// Without a mirror, `nagz()` is skipped: it never reads a tree file by file through GitHub's API.
    #[tokio::test]
    async fn nagz_without_a_mirror_is_skipped() {
        let app = pipeline_app("await nagz();", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.started("mek / nagz").1, "neutral", "{:?}", app.named());
    }

    /// `plan({ reach: true })` with a mirror: `reach.platforms.macos` names the crates with macOS-specific code and those
    /// that use them, read from the mirror, not from GitHub's API (#232).
    #[tokio::test]
    async fn plan_reach_names_the_crates_that_differ_on_macos_from_the_mirror() {
        let scratch = mek_testkit::Scratch::new("platforms-mirror");
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let git = |args: &[&str]| {
            #[expect(clippy::disallowed_methods, reason = "a real repository for the mirror to fetch")]
            let mut command = std::process::Command::new("git");
            command.arg("-C").arg(&source).args(args);
            command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
            command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
            command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
            let output = command.output().expect("git");
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        let lock = "version = 4\n\n\
                    [[package]]\nname = \"api\"\nversion = \"0.1.0\"\ndependencies = [\n \"core\",\n]\n\n\
                    [[package]]\nname = \"core\"\nversion = \"0.1.0\"\n\n\
                    [[package]]\nname = \"kvm\"\nversion = \"0.1.0\"\n\n\
                    [[package]]\nname = \"other\"\nversion = \"0.1.0\"\n";
        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            ("Cargo.lock", lock),
            ("crates/api/Cargo.toml", "[package]\nname = \"api\"\n"),
            ("crates/api/src/lib.rs", "pub fn api() {}\n"),
            ("crates/core/Cargo.toml", "[package]\nname = \"core\"\n"),
            ("crates/core/src/lib.rs", "mod sys;\n"),
            ("crates/core/src/sys.rs", "#[cfg(target_os = \"macos\")]\npub fn mac() {}\n"),
            ("crates/kvm/Cargo.toml", "[package]\nname = \"kvm\"\n"),
            ("crates/kvm/src/lib.rs", "#![cfg(target_os = \"linux\")]\n#[cfg(target_arch = \"aarch64\")]\nfn arm() {}\n"),
            ("crates/other/Cargo.toml", "[package]\nname = \"other\"\n"),
            ("crates/other/src/lib.rs", "#[cfg(unix)]\npub fn other() {}\n"),
        ];
        git(&["init", "--quiet", "--initial-branch=main"]);
        for (path, text) in files {
            let path = source.join(path);
            std::fs::create_dir_all(path.parent().expect("a directory")).expect("dir");
            std::fs::write(path, text).expect("write");
        }
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "--quiet", "-b", "topic"]);
        std::fs::write(source.join("crates/api/src/lib.rs"), "pub fn api() -> u8 { 1 }\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "merge"]);
        let merge = git(&["rev-parse", "HEAD"]);

        let store = mek_git::Store::new(scratch.join("mirror"));
        let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
        store.fetch(&mek_core::clock::System, &name, source.to_str().expect("UTF-8"), None).expect("mirror");

        let pipeline = "const p = await plan({check: {rust: {paths: ['crates/**']}}, reach: true}); \
                        const mac = p.reach.platforms.macos; \
                        if (mac.everything || mac.crates.join() !== 'api,core' || mac.why.api !== 'uses core' \
                            || mac.target !== 'aarch64-apple-darwin' || mac.against !== 'x86_64-unknown-linux-gnu' \
                            || p.reach.crates.join() !== 'api' || mac.tests.api !== 'package(=api)' \
                            || typeof mac.tests.core !== 'string') \
                          throw new Error('platforms wrong: ' + JSON.stringify(p.reach)); \
                        await lockRules({when: false});";
        let mut app = app();
        app.github.pull(5, &sha(2), &base, &base);
        app.github.file_at(&merge, crate::pipeline::FILE, pipeline);
        app.github.merge(5, &merge);
        app.worker = app.worker.with_mirror(store);
        app.deliver("opened");
        app.work().await;
        let (_, conclusion, summary) = app.started("mek / plan");
        assert_eq!(conclusion, "success", "{summary}");
        assert!(summary.contains("platforms: 2 of 4 crates can behave differently on macOS than on Linux"), "{summary}");
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}: {}", app.named(), app.summary("mek"));
        let reads = app.github.reads();
        assert!(!reads.iter().any(|read| read.contains(".rs@")), "no source from the API: {reads:?}");
    }

    /// `repoRules`: the same rules and same files it reads are reused without re-reading them; a changed
    /// file it reads (an `agree` file, which `Rules::scope` does not select) is other inputs and runs again.
    #[tokio::test]
    async fn reporules_reuses_the_same_inputs_and_reruns_on_a_changed_file_it_reads() {
        let rules = "[[agree]]\nid = \"v\"\nwhy = \"same version\"\nat = [\n\
                     { file = \"a.toml\", pattern = '^v = \"(.+)\"' },\n\
                     { file = \"b.toml\", pattern = '^v = \"(.+)\"' },\n]\n";
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("await repoRules();", &lockfile("three"));
        app.worker = app.worker.with_runs(store);
        for at in [&sha(9), &sha(10)] {
            app.github.file_at(at, "repo-rules.toml", rules);
            app.github.file_at(at, "a.toml", "v = \"1\"\n");
            app.github.file_at(at, "b.toml", "v = \"1\"\n");
        }
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.started("mek / repoRules").1, "success", "{}", app.started("mek / repoRules").2);
        let first = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        let first = job_of(&first, "repoRules").clone();
        assert!(first.inputs.is_some(), "repoRules declares its inputs");
        let reads = app.github.reads().len();

        app.github.pull(5, &sha(4), &sha(3), &sha(1));
        app.github.file_at(&sha(10), crate::pipeline::FILE, "await repoRules();");
        app.github.merge(5, &sha(10));
        app.deliver("synchronize");
        app.work().await;
        assert_eq!(app.started("mek / repoRules").1, "success", "{:?}", app.named());
        let since = &app.github.reads()[reads..];
        assert!(
            !since.iter().any(|read| read.starts_with("a.toml@") || read.starts_with("b.toml@")),
            "no file the rules read was re-read: {since:?}"
        );
        let second = jobs_of(&app, 5, &sha(10), &sha(4)).await;
        assert_eq!(job_of(&second, "repoRules").answer_from, Some(first.id));

        app.github.pull(5, &sha(6), &sha(3), &sha(1));
        app.github.file_at(&sha(12), crate::pipeline::FILE, "await repoRules();");
        app.github.file_at(&sha(12), "repo-rules.toml", rules);
        app.github.file_at(&sha(12), "a.toml", "v = \"1\"\n");
        app.github.file_at(&sha(12), "b.toml", "v = \"2\"\n");
        app.github.merge(5, &sha(12));
        app.deliver("synchronize");
        app.work().await;
        assert_eq!(app.started("mek / repoRules").1, "failure", "{:?}", app.named());
        assert!(app.github.reads().iter().any(|read| read == &format!("a.toml@{}", sha(12))), "the job ran again");
        let third = jobs_of(&app, 5, &sha(12), &sha(6)).await;
        assert_eq!(job_of(&third, "repoRules").answer_from, None);
    }

    /// A provenance log for tests: every record it was given, for any repository.
    struct Logged(Vec<crate::provenance::Logged>);

    impl crate::provenance::ProvenanceLog for Logged {
        fn records<'a>(
            &'a self,
            _repository: &'a str,
            path: &'a str,
        ) -> mek_core::cache::BoxFut<'a, Result<Vec<crate::provenance::Logged>, String>> {
            Box::pin(async move { Ok(self.0.iter().filter(|(edit, _)| edit.path == path).cloned().collect()) })
        }
    }

    /// `provenance()`: a line a proven tool call wrote is an agent's, the line after it nobody proved is
    /// unaccounted, and the check is neutral either way. Without a log, it is skipped.
    #[tokio::test]
    async fn provenance_labels_the_lines_a_proven_call_wrote() {
        use mek_provenance::proof::{Change, ProvenCall};
        let hash = |t: &str| Some(mek_provenance::hex(&mek_provenance::sha256(t.as_bytes())));
        let edit = mek_provenance::record::Edit {
            repository: "o/r".into(),
            base: sha(3),
            path: "src/a.rs".into(),
            before: hash("a\n"),
            after: hash("a\nb\n"),
            tool: "Write".into(),
            tool_use_id: "toolu_1".into(),
            proof: None,
        };
        let call =
            ProvenCall { response: "msg_1".into(), tool_use_id: "toolu_1".into(), change: Change::Write { content: "a\nb\n".into() } };
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("await provenance();", &lockfile("three"));
        app.worker = app.worker.with_runs(store).with_provenance(Arc::new(Logged(vec![(edit, Some(call))])));
        app.github.changed(5, &[("src/a.rs", None)]);
        app.github.file_at(&sha(3), "src/a.rs", "a\n");
        app.github.file_at(&sha(9), "src/a.rs", "a\nb\nc\n");
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.started("mek / provenance").1, "neutral", "{:?}", app.named());
        let jobs = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        let value = job_of(&jobs, "provenance").answer.as_ref().map(|a| a.value.clone()).expect("answered");
        assert_eq!((value["agent"].clone(), value["unaccounted"].clone(), value["proven"].clone()), (json!(1), json!(1), json!(1)));

        let bare = pipeline_app("await provenance();", &lockfile("three"));
        bare.deliver("opened");
        bare.work().await;
        assert_eq!(bare.started("mek / provenance").1, "neutral", "{:?}", bare.named());
    }

    /// GitHub's compare lists 300 files of a larger change: `plan` read no further, and skipped the checks of
    /// the files after them.
    #[tokio::test]
    async fn plan_sees_the_files_past_the_compares_limit() {
        let pipeline = "await plan({nothing: ['docs/**'], check: {rust: {paths: ['crates/**']}, shell: {paths: ['scripts/**']}}});";
        let app = pipeline_app(pipeline, &lockfile("three"));
        let mut changed: Vec<String> = (0..300).map(|n| format!("docs/{n:03}.md")).collect();
        changed.push("crates/x/src/lib.rs".to_owned());
        for path in &changed {
            app.github.file_at(&sha(9), path, "new\n");
        }
        // Removed by the change: only the target has it.
        app.github.file_at(&sha(2), "scripts/build.sh", "old\n");
        changed.push("scripts/build.sh".to_owned());
        let listed: Vec<(&str, Option<&str>)> = changed.iter().map(|path| (path.as_str(), None)).collect();
        app.github.changed(5, &listed);
        app.deliver("opened");
        app.work().await;
        let jobs = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        let value = job_of(&jobs, "plan").answer.as_ref().map(|a| a.value.clone()).expect("answered");
        assert_eq!((value["rust"].clone(), value["shell"].clone()), (json!(true), json!(true)), "{value}");
    }

    /// A missing `repo-rules.toml` is skipped, and a skip is never reused as a pass once the file appears.
    #[tokio::test]
    async fn a_skipped_reporules_is_not_reused_once_the_rules_file_appears() {
        let rules = "[[agree]]\nid = \"v\"\nwhy = \"same version\"\nat = [\n\
                     { file = \"a.toml\", pattern = '^v = \"(.+)\"' },\n\
                     { file = \"b.toml\", pattern = '^v = \"(.+)\"' },\n]\n";
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("await repoRules();", &lockfile("three"));
        app.worker = app.worker.with_runs(store);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.started("mek / repoRules").1, "neutral", "{:?}", app.named());
        let first = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        assert_eq!(job_of(&first, "repoRules").answer.as_ref().map(|a| a.outcome), Some(mek_runs::Outcome::Skipped));

        app.github.pull(5, &sha(4), &sha(3), &sha(1));
        app.github.file_at(&sha(10), crate::pipeline::FILE, "await repoRules();");
        app.github.file_at(&sha(10), "repo-rules.toml", rules);
        app.github.file_at(&sha(10), "a.toml", "v = \"1\"\n");
        app.github.file_at(&sha(10), "b.toml", "v = \"1\"\n");
        app.github.merge(5, &sha(10));
        app.deliver("synchronize");
        app.work().await;
        assert_eq!(app.started("mek / repoRules").1, "success", "{}", app.started("mek / repoRules").2);
        assert!(app.github.reads().iter().any(|read| read == &format!("a.toml@{}", sha(10))), "the job ran, not reused");
        let second = jobs_of(&app, 5, &sha(10), &sha(4)).await;
        let job = job_of(&second, "repoRules");
        assert_eq!(job.answer_from, None);
        assert_eq!(job.answer.as_ref().map(|a| a.outcome), Some(mek_runs::Outcome::Passed));
    }

    /// `plan` answers from the changed files: different ones give a different, fresh answer.
    #[tokio::test]
    async fn plan_answers_fresh_when_the_changed_files_differ() {
        let pipeline =
            "const p = await plan({nothing: ['docs/**'], check: {rust: {paths: ['crates/**']}}}); await lockRules({when: p.rust});";
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app(pipeline, &lockfile("three"));
        app.worker = app.worker.with_runs(store);
        app.github.changed(5, &[("docs/guide.md", None)]);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.started("mek / lockRules").1, "neutral", "{:?}", app.named());
        let first = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        assert_eq!(job_of(&first, "plan").answer.as_ref().map(|a| a.value["rust"].clone()), Some(json!(false)));

        app.github.pull(5, &sha(4), &sha(3), &sha(1));
        app.github.file_at(&sha(10), crate::pipeline::FILE, pipeline);
        app.github.lock_at(&sha(10), &lockfile("three"));
        app.github.merge(5, &sha(10));
        app.github.changed(5, &[("crates/x/src/lib.rs", None)]);
        app.deliver("synchronize");
        app.work().await;
        assert_eq!(app.started("mek / lockRules").1, "success", "{:?}", app.named());
        let second = jobs_of(&app, 5, &sha(10), &sha(4)).await;
        let plan = job_of(&second, "plan");
        assert_eq!(plan.answer_from, None, "other changed files are other inputs");
        assert_eq!(plan.answer.as_ref().map(|a| a.value["rust"].clone()), Some(json!(true)));
    }

    /// A strict config that covers `Cargo.lock`, `crates/` and `docs/`, and fails the program unless the check that an
    /// uncovered file runs is on.
    const STRICT: &str = "const p = await plan({strict: true, nothing: ['docs/**'], \
                          check: {rust: {paths: ['crates/**', 'Cargo.lock']}}}); \
                          await lockRules({when: p.rust});";

    /// A pull request whose compare lists `changed`, with `files` at its merge.
    async fn strict_run(files: &[&str], changed: &[(&str, Option<&str>)]) -> App {
        let app = pipeline_app(STRICT, &lockfile("three"));
        for path in files {
            app.github.file_at(&sha(9), path, "x\n");
        }
        app.github.changed(5, changed);
        app.deliver("opened");
        app.work().await;
        app
    }

    #[tokio::test]
    async fn a_strict_plan_refuses_a_changed_file_without_a_rule() {
        let app = strict_run(&["new.txt", "crates/x.rs"], &[("new.txt", None), ("crates/x.rs", None)]).await;
        let (_, conclusion, summary) = app.started("mek / plan");
        assert_eq!(conclusion, "failure", "{summary}");
        assert!(summary.contains("1 file has no rule") && summary.contains("\nnew.txt\n"), "{summary}");
        assert_eq!(app.started("mek / lockRules").1, "success", "the check an uncovered file runs still runs");
        assert_eq!(app.named().last().map(String::as_str), Some("mek failure"), "{:?}", app.named());
    }

    /// A deleted file needs no rule; a renamed one needs a rule for its new name only.
    #[tokio::test]
    async fn a_strict_plan_looks_only_at_files_still_there() {
        let app = strict_run(&["docs/new.md"], &[("gone.txt", None), ("docs/new.md", Some("old.txt"))]).await;
        assert_eq!(app.started("mek / plan").1, "success", "{}", app.started("mek / plan").2);

        let app = strict_run(&["new.txt"], &[("new.txt", Some("docs/old.md"))]).await;
        let (_, conclusion, summary) = app.started("mek / plan");
        assert_eq!(conclusion, "failure", "{summary}");
        assert!(summary.contains("\nnew.txt\n") && !summary.contains("\ndocs/old.md\n"), "{summary}");
    }

    /// The pipeline file holds the config: a change to it checks every file, and it needs no rule itself.
    #[tokio::test]
    async fn a_strict_plan_checks_every_file_when_the_pipeline_changed() {
        let changed = [(crate::pipeline::FILE, None)];
        let app = strict_run(&["docs/a.md"], &changed).await;
        assert_eq!(app.started("mek / plan").1, "success", "{}", app.started("mek / plan").2);

        let app = strict_run(&["untouched.txt"], &changed).await;
        let (_, conclusion, summary) = app.started("mek / plan");
        assert_eq!(conclusion, "failure", "{summary}");
        assert!(summary.contains("\nuntouched.txt\n") && !summary.contains("\nmek/pull-request.js\n"), "{summary}");
    }

    /// GitHub's compare lists at most 300 files, so that many may hide others.
    #[tokio::test]
    async fn a_strict_plan_checks_every_file_when_the_compare_may_be_cut_off() {
        let listed: Vec<String> = (0..300).map(|n| format!("docs/{n}.md")).collect();
        let changed: Vec<(&str, Option<&str>)> = listed.iter().map(|path| (path.as_str(), None)).collect();
        let app = strict_run(&["unlisted.txt"], &changed).await;
        let (_, conclusion, summary) = app.started("mek / plan");
        assert!(conclusion == "failure" && summary.contains("\nunlisted.txt\n"), "{conclusion} {summary}");
    }

    #[tokio::test]
    async fn a_strict_plan_fails_when_the_files_cant_all_be_listed() {
        // `plan` alone: `lockRules` lists trees too.
        let app = pipeline_app("await plan({strict: true, check: {rust: {paths: ['crates/**']}}});", &lockfile("three"));
        app.github.changed(5, &[("new.txt", None)]);
        app.github.truncate_trees();
        app.deliver("opened");
        app.work().await;
        let (_, conclusion, summary) = app.started("mek / plan");
        assert_eq!(conclusion, "failure", "{summary}");
        assert!(summary.contains("couldn't list every file"), "{summary}");
    }

    /// The changed names of a deleted file and an added one are the same: a pass for the first isn't reused for
    /// the second.
    #[tokio::test]
    async fn a_strict_pass_for_a_deleted_file_is_not_reused_when_it_is_there() {
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app(STRICT, &lockfile("three"));
        app.worker = app.worker.with_runs(store);
        app.github.changed(5, &[("new.txt", None)]);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.started("mek / plan").1, "success");

        app.github.pull(5, &sha(4), &sha(3), &sha(1));
        app.github.file_at(&sha(10), crate::pipeline::FILE, STRICT);
        app.github.lock_at(&sha(10), &lockfile("three"));
        app.github.file_at(&sha(10), "new.txt", "x\n");
        app.github.merge(5, &sha(10));
        app.github.changed(5, &[("new.txt", None)]);
        app.deliver("synchronize");
        app.work().await;
        assert_eq!(app.started("mek / plan").1, "failure", "{:?}", app.named());
    }

    /// Main's run has no change to check, so `strict` refuses nothing there.
    #[tokio::test]
    async fn a_push_to_main_refuses_no_file() {
        let (app, store) = main_app(&passing());
        app.github.file_at(&sha(3), crate::pipeline::FILE, "await plan({strict: true, check: {rust: {paths: ['crates/**']}}});");
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        assert_eq!(main_jobs(&store).await, ["main plan passed"]);
    }

    /// A lockfile whose `z` needs each of `packages`: name, version and checksum.
    fn dup_lockfile(packages: &[(&str, &str, &str)]) -> String {
        let needs: Vec<String> = packages.iter().map(|(name, version, _)| format!(" \"{name} {version}\",\n")).collect();
        let mut out = format!("version = 4\n\n[[package]]\nname = \"z\"\nversion = \"0.1.0\"\ndependencies = [\n{}]\n", needs.concat());
        for (name, version, checksum) in packages {
            out.push_str(&format!("\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n"));
            out.push_str(&format!("source = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{checksum}\"\n"));
        }
        out
    }

    impl App {
        /// The check whose name starts with `prefix`, as `name conclusion summary`.
        fn started(&self, prefix: &str) -> (String, String, String) {
            if let Some((name, conclusion, _, summary)) = self.job(prefix, true) {
                return (name, conclusion, summary);
            }
            let check = self
                .github
                .checks()
                .into_iter()
                .rev()
                .find(|c| c["name"].as_str().is_some_and(|name| name.starts_with(prefix)))
                .expect("the check");
            (
                check["name"].as_str().unwrap_or_default().to_owned(),
                check["conclusion"].as_str().unwrap_or_default().to_owned(),
                check["output"]["summary"].as_str().unwrap_or_default().to_owned(),
            )
        }
    }

    // `plan` compares the target's newest commit (sha(3), the worker's `base`) with GitHub's merge
    // (sha(9), `merge`) at the fake: `changed` is what that compare lists there.
    #[tokio::test]
    async fn plan_says_a_docs_only_change_needs_no_rust() {
        let pipeline = "const p = await plan({nothing: ['docs/**'], check: {rust: {paths: ['crates/**', '**/*.rs']}, \
                        alwayscheck: {always: true}}}); \
                        if (p.rust || !p.alwayscheck) throw new Error('planned wrong: ' + JSON.stringify(p)); \
                        if (!p.why.rust.includes('no changed file')) throw new Error('no why'); \
                        await lockRules();";
        let app = pipeline_app(pipeline, &lockfile("three"));
        app.github.changed(5, &[("docs/guide.md", None)]);
        app.deliver("opened");
        app.work().await;
        let (name, conclusion, summary) = app.started("mek / plan");
        assert_eq!(conclusion, "success", "{name}");
        assert!(summary.contains("rust: doesn't run"), "{summary}");
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}", app.named());
    }

    #[tokio::test]
    async fn plan_says_a_crate_change_runs_rust_and_when_gates_on_it() {
        let pipeline = "const p = await plan({nothing: ['docs/**'], check: {rust: {paths: ['crates/**']}}}); \
                        if (!p.rust) throw new Error('rust not planned'); \
                        await lockRules({when: p.rust});";
        let app = pipeline_app(pipeline, &lockfile("three"));
        app.github.changed(5, &[("crates/x/src/lib.rs", None)]);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.started("mek / lockRules").1, "success");
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}", app.named());
    }

    /// A workspace of four crates at the merge, `api` using `core` and `cli` using `api`, plus `desktop/`, a
    /// workspace of its own whose crate shares a name with one here.
    fn reach_app(pipeline: &str) -> App {
        reach_app_with(pipeline, REACH_LOCK, "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n")
    }

    /// As cargo writes it: one-unit reads `Cargo.lock` line by line.
    const REACH_LOCK: &str = "version = 4\n\n\
                    [[package]]\nname = \"api\"\nversion = \"0.1.0\"\ndependencies = [\n \"core\",\n]\n\n\
                    [[package]]\nname = \"cli\"\nversion = \"0.1.0\"\ndependencies = [\n \"api\",\n]\n\n\
                    [[package]]\nname = \"core\"\nversion = \"0.1.0\"\n\n\
                    [[package]]\nname = \"other\"\nversion = \"0.1.0\"\n";

    fn reach_app_with(pipeline: &str, lock: &str, root: &str) -> App {
        let app = pipeline_app(pipeline, lock);
        app.github.file_at(&sha(9), "Cargo.toml", root);
        for (dir, name) in
            [("crates/api", "api"), ("apps/cli", "cli"), ("crates/core", "core"), ("crates/other", "other"), ("desktop", "core")]
        {
            app.github.file_at(&sha(9), &format!("{dir}/Cargo.toml"), &format!("[package]\nname = \"{name}\"\n"));
        }
        app.github.file_at(&sha(9), "desktop/Cargo.lock", "version = 4\n");
        app
    }

    #[tokio::test]
    async fn plan_reach_names_the_changed_crates_and_their_dependents() {
        let pipeline = "const p = await plan({nothing: ['docs/**'], check: {rust: {paths: ['crates/**']}}, reach: true}); \
                        if (p.reach.everything || p.reach.crates.join() !== 'api,cli,core' \
                            || p.reach.changed.join() !== 'core' || p.reach.dependents.join() !== 'api,cli') \
                          throw new Error('reached wrong: ' + JSON.stringify(p.reach)); \
                        await lockRules({when: false});";
        let app = reach_app(pipeline);
        app.github.changed(5, &[("crates/core/src/lib.rs", None), ("docs/guide.md", None)]);
        app.deliver("opened");
        app.work().await;
        let (name, conclusion, summary) = app.started("mek / plan");
        assert_eq!(conclusion, "success", "{name}");
        assert!(summary.contains("reach: 3 crates (1 changed, 2 using them)"), "{summary}");
        assert!(
            summary.contains("platforms: every crate (mek has no mirror of the repository"),
            "no file by file through the API: {summary}"
        );
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}: {}", app.named(), app.summary("mek"));
    }

    #[tokio::test]
    async fn plan_reach_is_every_crate_when_it_cant_tell() {
        let pipeline = "const p = await plan({nothing: ['docs/**'], check: {rust: {paths: ['crates/**']}}, reach: true}); \
                        if (!p.reach.everything || p.reach.crates.join() !== 'api,cli,core,other') \
                          throw new Error('reached wrong: ' + JSON.stringify(p.reach)); \
                        await lockRules({when: false});";
        let app = reach_app(pipeline);
        app.github.changed(5, &[("crates/core/src/lib.rs", None), ("scripts/build.sh", None)]);
        app.deliver("opened");
        app.work().await;
        let (_, conclusion, summary) = app.started("mek / plan");
        assert_eq!(conclusion, "success");
        assert!(summary.contains("reach: every crate (scripts/build.sh is in no crate)"), "{summary}");
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}: {}", app.named(), app.summary("mek"));
    }

    /// `other` uses no crate, and its tests read the cases of `core` (`reads` in `[package.metadata.one-unit]`): a
    /// change to one of them reaches `other` too (#552).
    #[tokio::test]
    async fn plan_reach_names_a_crate_whose_reads_hold_a_changed_file() {
        let pipeline = "const p = await plan({check: {rust: {paths: ['crates/**']}}, reach: true}); \
                        if (p.reach.everything || p.reach.crates.join() !== 'api,cli,core,other' \
                            || p.reach.changed.join() !== 'core,other' || p.reach.dependents.join() !== 'api,cli') \
                          throw new Error('reached wrong: ' + JSON.stringify(p.reach)); \
                        await lockRules({when: false});";
        let app = reach_app(pipeline);
        let manifest = "[package]\nname = \"other\"\n\n[package.metadata.one-unit]\nreads = [\"../core/tests/cases\"]\n";
        app.github.file_at(&sha(9), "crates/other/Cargo.toml", manifest);
        app.github.changed(5, &[("crates/core/tests/cases/one.json", None)]);
        app.deliver("opened");
        app.work().await;
        let (_, conclusion, summary) = app.started("mek / plan");
        assert_eq!(conclusion, "success");
        assert!(summary.contains("reach: 4 crates (2 changed, 2 using them)"), "{summary}");
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}: {}", app.named(), app.summary("mek"));
    }

    /// A `reads` that one-unit can't read, or can't place in the repository with no checkout, is every crate, and
    /// the summary says why.
    #[tokio::test]
    async fn plan_reach_is_every_crate_when_a_reads_list_cant_be_understood() {
        let pipeline = "const p = await plan({check: {rust: {paths: ['crates/**']}}, reach: true}); \
                        if (!p.reach.everything || p.reach.crates.join() !== 'api,cli,core,other' \
                            || p.reach.platforms.macos.crates.join() !== 'api,cli,core,other') \
                          throw new Error('reached wrong: ' + JSON.stringify(p.reach)); \
                        await lockRules({when: false});";
        let listing = |reads: &str| format!("[package]\nname = \"other\"\n\n[package.metadata.one-unit]\nreads = {reads}\n");
        for (manifest, why) in [
            (listing("\"../core\""), "the `reads` of `other` can't be read"),
            (listing("[\"../*/tests\"]"), "`reads` of `other` names ../*/tests, which can't be placed"),
            (listing("[\"../../../elsewhere\"]"), "`reads` of `other` names ../../../elsewhere, which can't be placed"),
            // With no list at all: one-unit reads no manifest with `\r`, which TOML allows only before `\n`.
            ("[package]\r\nname = \"other\"\r\n".to_owned(), "the `reads` of `other` can't be read"),
        ] {
            let app = reach_app(pipeline);
            app.github.file_at(&sha(9), "crates/other/Cargo.toml", &manifest);
            app.github.changed(5, &[("crates/core/src/lib.rs", None)]);
            app.deliver("opened");
            app.work().await;
            let (_, conclusion, summary) = app.started("mek / plan");
            assert_eq!(conclusion, "success", "{manifest:?}");
            assert!(summary.contains(&format!("reach: every crate ({why})")), "{manifest:?}: {summary}");
            assert_eq!(
                app.named().last().map(String::as_str),
                Some("mek success"),
                "{manifest:?}: {:?}: {}",
                app.named(),
                app.summary("mek")
            );
        }
    }

    /// A standalone crate with no lockfile is in no `Cargo.lock`, so `-p` can't name it.
    #[tokio::test]
    async fn plan_reach_of_every_crate_leaves_out_a_crate_outside_the_workspace() {
        let pipeline = "const p = await plan({check: {rust: {paths: ['crates/**']}}, reach: true}); \
                        if (!p.reach.everything || p.reach.crates.join() !== 'api,cli,core,other' \
                            || p.reach.platforms.macos.crates.join() !== 'api,cli,core,other') \
                          throw new Error('reached wrong: ' + JSON.stringify(p.reach)); \
                        await lockRules({when: false});";
        let app = reach_app(pipeline);
        app.github.file_at(&sha(9), "docs/bench/Cargo.toml", "[package]\nname = \"bench\"\n");
        app.github.changed(5, &[("Cargo.toml", None)]);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}: {}", app.named(), app.summary("mek"));
    }

    /// `Cargo.lock` lists a path dependency that the workspace excludes like a member, and `-p` can't select it.
    #[tokio::test]
    async fn plan_reach_leaves_out_a_crate_the_workspace_excludes() {
        let root = "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\nexclude = [\"crates/other\"]\n";
        for (changed, crates, everything) in [
            (("crates/other/src/lib.rs", "crates/core/src/lib.rs"), "api,cli,core", false),
            (("crates/other/src/lib.rs", "crates/other/src/more.rs"), "", false),
            (("scripts/build.sh", "crates/core/src/lib.rs"), "api,cli,core", true),
        ] {
            let pipeline = format!(
                "const p = await plan({{check: {{rust: {{paths: ['crates/**']}}}}, reach: true}}); \
                 if (p.reach.everything !== {everything} || p.reach.crates.join() !== '{crates}' \
                     || p.reach.changed.concat(p.reach.dependents).includes('other') \
                     || p.reach.platforms.macos.crates.includes('other')) \
                   throw new Error('reached wrong: ' + JSON.stringify(p.reach)); \
                 await lockRules({{when: false}});"
            );
            let app = reach_app_with(&pipeline, REACH_LOCK, root);
            app.github.changed(5, &[(changed.0, None), (changed.1, None)]);
            app.deliver("opened");
            app.work().await;
            assert_eq!(
                app.named().last().map(String::as_str),
                Some("mek success"),
                "{changed:?}: {:?}: {}",
                app.named(),
                app.summary("mek")
            );
        }
    }

    /// A `Cargo.lock` that lists no package is no list of the workspace's: the crates are the manifests', never none,
    /// so a call guarded by `crates.length > 0` runs.
    #[tokio::test]
    async fn plan_reach_with_a_lockfile_that_lists_nothing_is_every_crate() {
        let pipeline = "const p = await plan({check: {rust: {paths: ['crates/**']}}, reach: true}); \
                        if (!p.reach.everything || p.reach.crates.join() !== 'api,cli,core,other' \
                            || p.reach.platforms.macos.crates.join() !== 'api,cli,core,other') \
                          throw new Error('reached wrong: ' + JSON.stringify(p.reach)); \
                        await lockRules({when: false});";
        for lock in [
            "version = 4\n",
            "",
            "# nothing\nversion = 3\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        ] {
            let app = reach_app_with(pipeline, lock, "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n");
            app.github.changed(5, &[("crates/core/src/lib.rs", None)]);
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{lock:?}: {:?}: {}", app.named(), app.summary("mek"));
        }
    }

    #[tokio::test]
    async fn a_plan_that_doesnt_parse_is_a_refused_call() {
        for (pipeline, why) in [
            ("await plan({bogus: 1});", "there is no option `bogus`"),
            ("await plan({check: {rust: {path: ['x']}}});", "there is no option `path`"),
            ("await plan({check: {rust: {crates: ['mek-core']}}});", "needs a checkout"),
        ] {
            let app = pipeline_app(pipeline, &lockfile("three"));
            app.github.changed(5, &[("crates/x/src/lib.rs", None)]);
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.named().last().map(String::as_str), Some("mek failure"), "{pipeline}: {:?}", app.named());
            assert!(app.summary("mek").contains(why), "{pipeline}: {}", app.summary("mek"));
        }
    }

    /// The real `mek/pull-request.js` runs through the pipeline, and its `plan`'s `rust` answer agrees
    /// with `ci-verdict.toml`'s rust check for every path a change can touch. The two configs are copied
    /// by hand, so this test fails when either drifts.
    #[tokio::test]
    async fn the_pipeline_plan_matches_ci_verdict_toml() {
        let ci = ci_verdict::Config::new(ci_verdict::Settings::parse(include_str!("../ci-verdict.toml")).expect("ci-verdict.toml parses"))
            .expect("the config");
        let pipeline = include_str!("../mek-pull-request.js");
        for path in [
            // The rows the issue found drifting.
            "docs/design.md",
            "docs/hosting.md",
            ".github/dependabot.yml",
            ".github/labels.tsv",
            ".github/CODEOWNERS",
            "scripts/repo/labels.sh",
            "scripts/template/init.py",
            ".claude/anything",
            "LICENSE",
            "foo.md",
            "_typos.toml",
            // The brief's names.
            "Cargo.lock",
            "crates/mek-core/src/lib.rs",
            "docs/guide.md",
            "new/thing.bin",
            // Boundaries around `nothing` and the `rust` paths.
            ".github/workflows/ci.yml",
            ".github/workflows/README.md",
            ".github/ISSUE_TEMPLATE/bug.md",
            "mek/pull-request.js",
            "scripts/ci/lock-rules.sh",
            "scripts/check.sh",
            "bazel/crate.bzl",
            ".bazelrc",
            ".editorconfig",
            ".shellcheckrc",
            "README.md",
            "AGENTS.md",
            "CONTRIBUTING.md",
            "Makefile",
            "BUILD.bazel",
            "MODULE.bazel",
            "Cargo.toml",
            "rust-toolchain.toml",
            "rustfmt.toml",
            "clippy.toml",
            "deny.toml",
            "repo-rules.toml",
            "fly.toml",
            "docker-compose.yml",
            ".dockerignore",
            ".gitattributes",
            ".gitignore",
            ".cargo/config.toml",
            ".config/foo",
            ".devcontainer/dev.json",
            ".githooks/pre-commit",
            ".template.toml",
            "apps/mek/src/main.rs",
            "bacon.toml",
        ] {
            let app = pipeline_app(pipeline, &lockfile("three"));
            app.github.changed(5, &[(path, None)]);
            app.deliver("opened");
            app.work().await;

            let jobs = jobs_of(&app, 5, &sha(9), &sha(2)).await;
            let rust = job_of(&jobs, "plan").answer.as_ref().expect("plan answered").value["rust"].clone();
            let expected = ci.plan(&[path.to_owned()]).checks["rust"].run;
            assert_eq!(rust, json!(expected), "{path}: {rust} != {expected}");
        }
    }

    /// Only the plan config changed: the real pipeline still passes this repository's rules and skips
    /// `lockRules` when `plan`'s `rust` is false, so the run stays green on a docs-only change.
    #[tokio::test]
    async fn the_real_pipeline_holds_repo_rules_and_gates_lockrules_on_rust() {
        let app = pipeline_app(include_str!("../mek-pull-request.js"), &lockfile("three"));
        this_repository_rules(&app.github);
        app.github.changed(5, &[("docs/guide.md", None)]);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.started("mek / repoRules").1, "success", "{}", app.started("mek / repoRules").2);
        assert_eq!(app.started("mek / lockRules").1, "neutral", "{:?}", app.named());
        assert_eq!(app.started("mek / nagz").1, "neutral", "{:?}", app.named());
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}", app.named());
    }

    /// Places this repository's `repo-rules.toml`, and the files that satisfy it, at the fake's commits.
    fn this_repository_rules(github: &FakeGithub) {
        github.file_at(&sha(9), "repo-rules.toml", include_str!("../repo-rules.toml"));
        for (path, text) in [
            ("rust-toolchain.toml", "channel = \"1.99.1\"\n"),
            (
                "Cargo.toml",
                "rust-version = \"1.99\"\nversion = \"0.1.0\"\nmek-core = { path = \"crates/mek-core/\", version = \"=0.1.0\" }\n",
            ),
            ("clippy.toml", "msrv = \"1.99\"\n"),
            ("ci/Dockerfile", "FROM rust:1.99.1-slim\n"),
            ("ci/tools.txt", "cargo-binstall 1.30.0\nshellcheck 0.11.0\n"),
            (
                "ci/tools.sha256",
                "  cargo-binstall-1.30.0-x86_64-x\n  cargo-binstall-1.30.0-aarch64-x\n  shellcheck-v0.11.0.linux.x86_64.x\n  shellcheck-v0.11.0.linux.aarch64.x\n",
            ),
            ("MODULE.bazel", "versions = [\"1.99.1\"]\n"),
            ("crates/x/src/lib.rs", "pub fn x() {}\n"),
            (".github/workflows/ci.yml", "uses: actions/checkout@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n"),
            ("Makefile", "COVERAGE_FLOOR := 80\n"),
        ] {
            github.file_at(&sha(9), path, text);
        }
        github.file_at(&sha(3), "Makefile", "COVERAGE_FLOOR := 80\n");
    }

    /// This repository's own `repo-rules.toml` at the fake's merge commit, with files that satisfy it.
    #[tokio::test]
    async fn repo_rules_hold_for_this_repository() {
        let app = pipeline_app("await repoRules();", &lockfile("three"));
        this_repository_rules(&app.github);
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.started("mek / repoRules").1, "success", "{}", app.started("mek / repoRules").2);
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}", app.named());
    }

    #[tokio::test]
    async fn a_violated_repo_rule_fails_the_job_and_mek() {
        let rules = "[[agree]]\nid = \"v\"\nwhy = \"same version\"\nat = [\n\
                     { file = \"a.toml\", pattern = '^v = \"(.+)\"' },\n\
                     { file = \"b.toml\", pattern = '^v = \"(.+)\"' },\n]\n";
        let app = pipeline_app("await repoRules();", &lockfile("three"));
        app.github.file_at(&sha(9), "repo-rules.toml", rules);
        app.github.file_at(&sha(9), "a.toml", "v = \"1\"\n");
        app.github.file_at(&sha(9), "b.toml", "v = \"2\"\n");
        app.deliver("opened");
        app.work().await;
        let (_, conclusion, summary) = app.started("mek / repoRules");
        assert_eq!(conclusion, "failure", "{summary}");
        assert!(summary.contains("[v]"), "{summary}");
        assert_eq!(app.named().last().map(String::as_str), Some("mek failure"), "{:?}", app.named());
    }

    #[tokio::test]
    async fn no_repo_rules_file_is_skipped_and_the_run_can_be_green() {
        let app = pipeline_app("await repoRules(); await lockRules();", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        let (_, conclusion, summary) = app.started("mek / repoRules");
        assert_eq!(conclusion, "neutral", "{summary}");
        assert!(summary.contains("no `repo-rules.toml`"), "{summary}");
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}", app.named());
    }

    #[tokio::test]
    async fn allow_duplicate_lets_only_that_package_through() {
        let old = dup_lockfile(&[("a", "1.0.0", "aa")]);
        let new = dup_lockfile(&[("a", "1.0.0", "aa"), ("a", "2.0.0", "bb")]);
        for (pipeline, conclusion) in [
            ("await lockRules({warn: []});", "failure"),
            ("await lockRules({warn: [], allowDuplicate: ['b']});", "failure"),
            ("await lockRules({warn: [], allowDuplicate: ['a']});", "success"),
        ] {
            let app = pipeline_app(pipeline, &new);
            app.github.lock_at(&sha(3), &old);
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.started("mek / lockRules").1, conclusion, "{pipeline}: {:?}", app.named());
        }
    }

    #[tokio::test]
    async fn lockrules_second_judges_the_second_lockfile_too() {
        for (second_checksum, conclusion) in [("two", "failure"), ("one", "success")] {
            let app = pipeline_app("await lockRules({second: 'desktop/Cargo.lock'});", &lockfile("three"));
            app.github.file_at(&sha(3), "desktop/Cargo.lock", &lockfile("one"));
            app.github.file_at(&sha(9), "desktop/Cargo.lock", &lockfile(second_checksum));
            app.deliver("opened");
            app.work().await;
            let (_, got, summary) = app.started("mek / lockRules");
            assert_eq!(got, conclusion, "{summary}");
            assert!(summary.contains("**`desktop/Cargo.lock`**"), "{summary}");
        }
    }

    /// `stale`: a second workspace's lockfile out of step with the root one fails, as lock-rules' `stale` does in
    /// simee's `ci.yml`, and only when the change touches a lockfile.
    #[tokio::test]
    async fn lockrules_stale_checks_a_second_lockfile_against_the_root_one() {
        let own = |version: &str| format!("version = 4\n[[package]]\nname = \"core\"\nversion = \"{version}\"\n");
        for (base, merge, conclusion, says) in [
            ("1.0.0", "0.9.0", "failure", Some("out of step")),
            ("0.9.0", "1.0.0", "success", Some("in step")),
            ("1.0.0", "1.0.0", "success", None),
        ] {
            let app = pipeline_app("await lockRules({stale: 'desktop/Cargo.lock'});", &own("1.0.0"));
            app.github.lock_at(&sha(3), &own("1.0.0"));
            app.github.file_at(&sha(3), "desktop/Cargo.lock", &own(base));
            app.github.file_at(&sha(9), "desktop/Cargo.lock", &own(merge));
            app.deliver("opened");
            app.work().await;
            let (_, got, summary) = app.started("mek / lockRules");
            assert_eq!(got, conclusion, "{base} -> {merge}: {summary} {:?}", app.github.reads());
            match says {
                Some(says) => assert!(summary.to_lowercase().contains(says) && summary.contains("in step with `Cargo.lock`"), "{summary}"),
                None => assert!(!summary.contains("in step"), "no lockfile changed, so no stale check: {summary}"),
            }
        }
    }

    #[tokio::test]
    async fn lockrules_second_can_name_several_lockfiles() {
        let pipeline = "await lockRules({second: ['desktop/Cargo.lock', 'tear/Cargo.lock', 'website/Cargo.lock']});";
        for (tear_checksum, conclusion) in [("two", "failure"), ("one", "success")] {
            let app = pipeline_app(pipeline, &lockfile("three"));
            for path in ["desktop/Cargo.lock", "tear/Cargo.lock", "website/Cargo.lock"] {
                app.github.file_at(&sha(3), path, &lockfile("one"));
                app.github.file_at(&sha(9), path, &lockfile(if path == "tear/Cargo.lock" { tear_checksum } else { "one" }));
            }
            app.deliver("opened");
            app.work().await;
            let (_, got, summary) = app.started("mek / lockRules");
            assert_eq!(got, conclusion, "{summary}");
            for path in ["desktop/Cargo.lock", "tear/Cargo.lock", "website/Cargo.lock"] {
                assert!(summary.contains(&format!("**`{path}`**")), "{path}: {summary}");
            }
        }
    }

    #[tokio::test]
    async fn a_bad_lockrules_option_is_refused() {
        for pipeline in ["await lockRules({warn: ['bogus']});", "await lockRules({warn: [1]});", "await lockRules({allowDuplicate: 'a'});"]
        {
            let app = pipeline_app(pipeline, &lockfile("three"));
            app.deliver("opened");
            app.work().await;
            assert_eq!(app.named().last().map(String::as_str), Some("mek failure"), "{pipeline}: {:?}", app.named());
            assert!(app.summary("mek").contains("refused"), "{pipeline}: {}", app.summary("mek"));
        }
    }

    #[tokio::test]
    async fn when_false_skips_without_reading_and_when_must_be_a_boolean() {
        let app = pipeline_app("await lockRules({when: false}); await repoRules({when: false});", &lockfile("two"));
        app.github.file_at(&sha(9), "repo-rules.toml", "[[agree]]\nid = \"v\"\n");
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.started("mek / lockRules").1, "neutral", "{:?}", app.named());
        assert_eq!(app.started("mek / repoRules").1, "neutral", "{:?}", app.named());
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}", app.named());
        assert_eq!(app.github.files_read(), [] as [String; 0], "no lockfile was read");
        assert!(
            !app.github
                .reads()
                .iter()
                .any(|read| read.contains("Cargo.lock") || read.starts_with("tree@") || read.contains("repo-rules.toml")),
            "{:?}",
            app.github.reads()
        );

        let app = pipeline_app("await lockRules({when: 'yes'});", &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named().last().map(String::as_str), Some("mek failure"), "{:?}", app.named());
        assert!(app.summary("mek").contains("`when` must be true or false"), "{}", app.summary("mek"));
    }

    #[tokio::test]
    async fn the_change_is_data_for_the_program() {
        let app = pipeline_app(
            "if (change.number !== 5 || !change.labels.includes('x')) throw new Error('wrong'); await lockRules();",
            &lockfile("three"),
        );
        app.github.label(5, "x");
        app.deliver("opened");
        app.work().await;
        assert_eq!(app.named(), ["mek / lockRules success", "mek success"]);
    }

    /// A `workflow_run` delivery on the default branch records the run, once, with its head as the
    /// boundary and no earlier run.
    #[tokio::test]
    async fn a_run_on_the_default_branch_is_recorded_once() {
        let store: Arc<dyn MainRuns> = Arc::new(MemMainRuns::default());
        let mut app = app();
        app.worker = app.worker.with_main_runs(store.clone());
        app.deliver_run("requested", 1, "trunk", &sha(2), None);
        app.deliver_run("completed", 1, "trunk", &sha(2), Some("success"));
        app.deliver_run("completed", 1, "trunk", &sha(2), Some("success"));
        app.work().await;
        assert_eq!(store.coverage(REPOSITORY_ID, 1).await, Ok(Some((None, commit(&sha(2))))));
        assert_eq!(store.coverage(REPOSITORY_ID, 2).await, Ok(None), "no other run");
    }

    /// A run on another branch is recorded as nothing: the default branch is asked of GitHub, not
    /// taken from the event.
    #[tokio::test]
    async fn a_run_on_another_branch_is_not_recorded() {
        let store: Arc<dyn MainRuns> = Arc::new(MemMainRuns::default());
        let mut app = app();
        app.worker = app.worker.with_main_runs(store.clone());
        app.deliver_run("requested", 1, "main", &sha(2), None);
        app.deliver_run("completed", 1, "main", &sha(2), Some("success"));
        app.work().await;
        assert_eq!(store.coverage(REPOSITORY_ID, 1).await, Ok(None));
    }

    /// The coverage boundary is the previous run's head: R2 after R1 covers (R1.head, R2.head].
    #[tokio::test]
    async fn a_run_covers_the_merges_after_the_run_before() {
        let store: Arc<dyn MainRuns> = Arc::new(MemMainRuns::default());
        let mut app = app();
        app.worker = app.worker.with_main_runs(store.clone());
        app.deliver_run("requested", 1, "trunk", &sha(1), None);
        app.deliver_run("completed", 1, "trunk", &sha(1), Some("success"));
        app.deliver_run("requested", 2, "trunk", &sha(2), None);
        app.deliver_run("completed", 2, "trunk", &sha(2), Some("failure"));
        app.work().await;
        assert_eq!(store.coverage(REPOSITORY_ID, 2).await, Ok(Some((Some(commit(&sha(1))), commit(&sha(2))))));
    }

    /// A newer `requested` replaces the queued one, so the group is the newest head.
    #[tokio::test]
    async fn a_superseded_queued_run_is_replaced_by_its_newer_one() {
        let store: Arc<dyn MainRuns> = Arc::new(MemMainRuns::default());
        let mut app = app();
        app.worker = app.worker.with_main_runs(store.clone());
        app.deliver_run("requested", 1, "trunk", &sha(1), None);
        app.deliver_run("requested", 2, "trunk", &sha(2), None);
        app.work().await;
        assert_eq!(store.coverage(REPOSITORY_ID, 1).await, Ok(None), "the older queued run is gone");
        assert_eq!(store.coverage(REPOSITORY_ID, 2).await, Ok(Some((None, commit(&sha(2))))));
    }

    fn commit(id: &str) -> mek_runs::Commit {
        mek_runs::Commit::new(id).expect("a commit")
    }
    /// The queue's group on main at `sha(3)`: `sha(0x30)`, whose first parent is `sha(3)`, with `Cargo.lock` as `lock`.
    fn group_app(lock: &str) -> App {
        let app = app();
        app.github.main_line(&[sha(3), sha(0x30)]);
        app.github.lock_at(&sha(0x30), lock);
        app
    }

    impl App {
        fn deliver_group(&self, head: &str, base: &str, base_ref: &str) {
            let body = group_delivery("checks_requested", head, base, base_ref);
            let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
            assert_eq!(self.receiver.receive(&signature, Some(b"merge_group"), &body), Answer::Queued);
        }
    }

    #[tokio::test]
    async fn a_merge_group_gets_the_pipelines_checks_on_its_commit_once() {
        let app = group_app(&lockfile("three"));
        app.github.file_at(&sha(3), crate::pipeline::FILE, "await lockRules();");
        app.deliver_group(&sha(0x30), &sha(3), "refs/heads/trunk");
        app.work().await;
        let on = format!(" on {}", sha(0x30));
        assert_eq!(app.named(), [format!("mek / lockRules success{on}"), format!("mek success{on}")]);
        assert_eq!(app.github.files_read(), [sha(3), sha(0x30)], "the queue's base and the group's commit");
        app.deliver_group(&sha(0x30), &sha(3), "refs/heads/trunk");
        app.work().await;
        assert_eq!(app.named().len(), 2, "a replayed delivery posts nothing");
    }

    #[tokio::test]
    async fn a_red_merge_group_is_red() {
        let app = group_app(&lockfile("two"));
        app.github.file_at(&sha(3), crate::pipeline::FILE, "await lockRules();");
        app.deliver_group(&sha(0x30), &sha(3), "refs/heads/trunk");
        app.work().await;
        let on = format!(" on {}", sha(0x30));
        assert_eq!(app.named(), [format!("mek / lockRules failure{on}"), format!("mek failure{on}")]);
    }

    /// A group can hold a fork's pull request: the pipeline that runs is the base's, never the group's.
    #[tokio::test]
    async fn a_merge_group_runs_the_bases_pipeline_not_its_own() {
        let app = group_app(&lockfile("three"));
        app.github.file_at(&sha(3), crate::pipeline::FILE, "await lockRules();");
        app.github.file_at(&sha(0x30), crate::pipeline::FILE, "return 'skip everything';");
        app.deliver_group(&sha(0x30), &sha(3), "refs/heads/trunk");
        app.work().await;
        let on = format!(" on {}", sha(0x30));
        assert_eq!(app.named(), [format!("mek / lockRules success{on}"), format!("mek success{on}")]);
    }

    #[tokio::test]
    async fn a_merge_group_without_a_pipeline_gets_the_check_on_cargo_lock() {
        let app = group_app(&lockfile("two"));
        app.deliver_group(&sha(0x30), &sha(3), "refs/heads/trunk");
        app.work().await;
        assert_eq!(app.checks(), [format!("{} failure {JUDGE} {}", sha(0x30), sha(3))]);
        assert_eq!(app.github.checks()[0]["name"], CHECK);
    }

    /// The group's run has a scope of its own, not main's: it reuses what needs no machine, as any run does, for the same
    /// inputs. A group with no known member takes no machine answer of a pull request.
    #[tokio::test]
    async fn a_merge_group_reuses_a_pull_requests_answer_for_the_same_inputs() {
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let mut app = pipeline_app("await lockRules();", &lockfile("three"));
        app.worker = app.worker.with_runs(store);
        app.github.file_at(&sha(3), crate::pipeline::FILE, "await lockRules();");
        app.github.main_line(&[sha(3), sha(0x30)]);
        app.github.lock_at(&sha(0x30), &lockfile("three"));
        app.deliver("opened");
        app.work().await;
        let first = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        let first = job_of(&first, "lockRules").clone();
        let read = app.github.files_read().len();
        app.deliver_group(&sha(0x30), &sha(3), "refs/heads/trunk");
        app.work().await;
        let on = format!(" on {}", sha(0x30));
        assert_eq!(app.named()[2..], [format!("mek / lockRules success{on}"), format!("mek success{on}")]);
        assert_eq!(app.github.files_read().len(), read, "no lockfile contents were re-read");
        let store = &*app.worker.runs;
        let boot = store.boot().await.expect("boot");
        let about = NewRun {
            repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: Scope::Group(0),
            files: commit(&sha(0x30)),
            head: Some(commit(&sha(0x30))),
            round: 1,
        };
        let Opened::Known(run) = store.open(boot, &about).await.expect("open") else { panic!("the group's run has ended") };
        let jobs = store.look(run).await.expect("look").expect("the run").1;
        assert_eq!(job_of(&jobs, "lockRules").answer_from, Some(first.id));
    }

    /// Every machine function that a test can call with the least it takes, called together.
    const ALL_MACHINES: &str = "await Promise.all([format(), goFormat(), goTest(), shellLint(), textLint(), test(), lint(), check(), docs(), \
        coverage({ floor: 1 }), pythonLint(), pythonTest({ paths: [\"t\"] }), features({ runs: [{ function: \"lint\" }, { function: \"test\" }] }), shellTest()]);";

    /// Pull request 5 judged on `sha(9)` with `program`, on machines that pass it, and the queue's group `sha(0x30)` of it
    /// alone on main at `sha(3)`, which has the tree of the tested merge. Returns what the pull request started.
    async fn queued_app(program: &str) -> (App, Arc<Scripted>) {
        let (app, machines) = archiving_app(program, false, |_| Some(mek_machines::job::Ending::Passed));
        app.github.file_at(&sha(3), crate::pipeline::FILE, program);
        app.github.main_line(&[sha(3), sha(0x30)]);
        app.github.lock_at(&sha(0x30), &lockfile("three"));
        app.github.same_tree(&sha(9), &sha(0x30));
        app.deliver("opened");
        app.work().await;
        (app, machines)
    }

    impl App {
        /// The queue's delivery for the group `sha(0x30)`, from its branch for pull request `number`.
        fn deliver_group_of(&self, number: u64) {
            let body = group_delivery_of(&sha(0x30), &sha(3), number);
            let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
            assert_eq!(self.receiver.receive(&signature, Some(b"merge_group"), &body), Answer::Queued);
        }

        /// The machines that started for the group of pull request `number`, as their commands.
        async fn machines_for_group_of(&self, machines: &Scripted, number: u64) -> Vec<String> {
            let before = mek_core::clock::lock(&machines.specs).len();
            self.deliver_group_of(number);
            self.work().await;
            let specs = mek_core::clock::lock(&machines.specs);
            specs[before..].iter().map(|spec| spec.argv.join(" ")).collect()
        }

        fn group_summary(&self) -> String {
            let checks = self.github.checks();
            let check = checks.iter().rev().find(|c| c["head_sha"] == sha(0x30).as_str() && c["name"] == "mek").expect("the group's check");
            check["output"]["summary"].as_str().unwrap_or_default().to_owned()
        }

        /// The jobs of the run of the group `sha(0x30)` in `scope`, if there is one.
        async fn group_jobs(&self, scope: Scope) -> Option<Vec<mek_runs::Job>> {
            let store = &*self.worker.runs;
            let boot = store.boot().await.expect("boot");
            let about = NewRun {
                repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
                scope,
                files: commit(&sha(0x30)),
                head: Some(commit(&sha(0x30))),
                round: 1,
            };
            let Opened::New(held) = store.open(boot, &about).await.expect("open") else {
                let Opened::Known(run) = store.open(boot, &about).await.expect("open") else { panic!("an open run") };
                return Some(store.look(run).await.expect("look").expect("the run").1);
            };
            // Nothing was there: end what this opened, so that nothing is left behind.
            store.end(held, mek_runs::Ending::Cancelled, "").await.expect("end");
            None
        }
    }

    /// A group of one pull request, with the tested tree, is that pull request's: a job that must run again gets a
    /// machine, the check says whose group it is, and its run is the group's own, not main's or a pull request's.
    #[tokio::test]
    async fn a_group_of_one_pull_request_with_the_tested_tree_gets_a_machine_and_names_it() {
        let (app, machines) = queued_app("await shellTest();").await;
        assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 1, "shellTest reads git: the commit isn't the pull request's");
        assert!(app.group_summary().starts_with("Pull requests in this group: #5."), "{}", app.group_summary());
        assert!(app.named().contains(&format!("mek success on {}", sha(0x30))), "{:?}", app.named());
        assert!(app.group_jobs(Scope::Group(5)).await.is_some(), "its scope is its own");
        assert!(app.group_jobs(Scope::Main).await.is_none(), "not main's");
        assert!(app.group_jobs(Scope::Pull(5)).await.is_none(), "not the pull request's");
    }

    /// Each reason a member is not known leaves the group with no machine, and the check says so.
    #[tokio::test]
    async fn a_group_with_an_unknown_member_gets_no_machine() {
        type Change = fn(&App);
        let cases: [(&str, u64, Change); 11] = [
            ("a member closed meanwhile", 5, |a| a.github.close(5)),
            ("a member pushed to meanwhile", 5, |a| a.github.pull(5, &sha(10), &sha(3), &sha(1))),
            ("a member pushed to, and its old merge still shown", 5, |a| {
                // GitHub shows the merge of the old head for a while: mek's run of that merge isn't of the new head.
                a.github.pull(5, &sha(10), &sha(3), &sha(1));
                a.github.merge(5, &sha(9));
            }),
            ("a merge that is not of the run's head", 5, |a| a.github.parents_of(&sha(9), &[sha(3), sha(10)])),
            ("the branch names a pull request GitHub doesn't have", 77, |_| {}),
            ("the branch names another pull request", 6, |a| a.github.pull(6, &sha(4), &sha(3), &sha(1))),
            ("several pull requests", 5, |a| a.github.main_line(&[sha(3), sha(0x20), sha(0x30)])),
            ("the group's code isn't the tested code", 5, |a| a.github.same_tree(&sha(0x31), &sha(0x30))),
            ("the pull request is for another branch", 5, |a| a.github.pull_into("other", 5, &sha(2), &sha(3), &sha(1))),
            ("GitHub refuses to say", 5, |a| a.github.trouble(Trouble::Forbidden("/repos/octo/repo/pulls/"))),
            ("the run was another pull request's", 6, |a| {
                // Pull request 6 has the same head and merge as 5's run, which is of 5: its number is not on the run.
                a.github.pull(6, &sha(2), &sha(3), &sha(1));
            }),
        ];
        for (name, number, change) in cases {
            let (app, machines) = queued_app("await shellTest();").await;
            change(&app);
            assert_eq!(app.machines_for_group_of(&machines, number).await.len(), 0, "{name}");
            assert!(app.group_summary().contains("not known"), "{name}: {}", app.group_summary());
            assert!(app.summary("mek / shellTest").contains("no machine for this change"), "{name}");
            assert!(app.group_jobs(Scope::Group(0)).await.is_some(), "{name}: a group of no known member has the scope of none");
        }
    }

    /// A pull request whose merge GitHub hasn't made again (`mergeable: null`) is still known: the proof is mek's run.
    #[tokio::test]
    async fn a_group_does_not_need_githubs_merge_of_its_pull_request() {
        let (app, machines) = queued_app("await shellTest();").await;
        app.github.pull(5, &sha(2), &sha(3), &sha(1));
        assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 1);
    }

    /// A fork's pull request in a group has no more rights than alone, and is named as a fork's.
    #[tokio::test]
    async fn a_group_with_a_forks_pull_request_gets_no_machine() {
        let (app, machines) = queued_app("await shellTest();").await;
        app.github.fork(5);
        assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 0);
        assert!(app.group_summary().contains("#5 (a fork's)"), "{}", app.group_summary());
        assert!(app.summary("mek / shellTest").contains("no machine for this change"));
    }

    /// A branch name is anyone's: one that names another pull request, with other code than the group's, makes no member.
    #[tokio::test]
    async fn a_branch_name_alone_makes_no_member() {
        let (app, machines) = queued_app("await shellTest();").await;
        app.github.pull(6, &sha(4), &sha(3), &sha(1));
        app.github.merge(6, &sha(11));
        assert_eq!(app.machines_for_group_of(&machines, 6).await.len(), 0, "pull request 6 has no run with the group's tree");
        assert!(app.group_summary().contains("not known"), "{}", app.group_summary());
    }

    /// GitHub refusing the question is said as that, not as a pull request that isn't there.
    #[tokio::test]
    async fn a_refusal_by_github_is_not_a_missing_pull_request() {
        for (what, change, said) in [
            ("a refusal", (|a: &App| a.github.trouble(Trouble::Forbidden("/repos/octo/repo/pulls/"))) as fn(&App), "wouldn't answer"),
            ("no such pull request", |_| {}, "no such pull request"),
        ] {
            let (app, machines) = queued_app("await shellTest();").await;
            change(&app);
            let number = if said == "no such pull request" { 77 } else { 5 };
            assert_eq!(app.machines_for_group_of(&machines, number).await.len(), 0, "{what}");
            assert!(app.group_summary().contains(said), "{what}: {}", app.group_summary());
        }
    }

    /// The delivery twice, or after the verdict is there, posts one verdict and starts no more machines, and asks
    /// GitHub nothing about the pull request: it is broken, and that changes nothing.
    #[tokio::test]
    async fn a_group_delivered_twice_is_judged_once() {
        let (app, machines) = queued_app("await shellTest();").await;
        assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 1);
        let posted = app.github.checks().len();
        app.github.trouble(Trouble::Broken("/repos/octo/repo/pulls/"));
        app.github.trouble(Trouble::Broken("/repos/octo/repo/git/commits/"));
        assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 0, "the second delivery starts nothing");
        assert_eq!(app.github.checks().len(), posted);
        assert!(!app.named().iter().any(|n| n.contains("failure")), "{:?}", app.named());
    }

    /// GitHub failing once is tried again; failing for good is not a verdict that gives rights.
    #[tokio::test]
    async fn a_github_error_while_naming_the_members_is_retried_and_never_gives_a_machine() {
        let (app, machines) = queued_app("await shellTest();").await;
        app.github.trouble(Trouble::Status(502));
        assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 1, "one 502 is retried");
        let (app, machines) = queued_app("await shellTest();").await;
        app.github.trouble(Trouble::Broken("/repos/octo/repo/git/commits/"));
        assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 0);
        assert!(app.named().iter().any(|n| n.contains("failure")), "{:?}", app.named());
    }

    /// The same code as the pull request passed with is instant: a group of one takes the passed machine answer of the
    /// pull request's run for every function that needs a machine, those with no named inputs too, and for the ones
    /// that can't, a machine starts. Each function is tried first by the pull request, then by the group.
    #[tokio::test]
    async fn a_group_of_one_takes_the_machine_answers_its_pull_requests_run_made() {
        let (app, machines) = queued_app(ALL_MACHINES).await;
        let by_the_pull_request = mek_core::clock::lock(&machines.specs).len();
        let started: Vec<String> = mek_core::clock::lock(&machines.specs).iter().map(|s| s.argv.join(" ")).collect();
        assert_eq!(by_the_pull_request, 14, "the pull request ran every function on a machine: {started:#?}");
        let by_the_group = app.machines_for_group_of(&machines, 5).await;
        assert_eq!(by_the_group.len(), 1, "only the one that reads git started: {by_the_group:?}");
        assert!(app.named().contains(&format!("mek success on {}", sha(0x30))), "{:?}", app.named());
        let jobs = app.group_jobs(Scope::Group(5)).await.expect("the group's run");
        let first = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        for function in [
            "format",
            "goFormat",
            "goTest",
            "shellLint",
            "textLint",
            "test",
            "lint",
            "check",
            "docs",
            "coverage",
            "pythonLint",
            "pythonTest",
            "features",
        ] {
            let (group, pull) = (job_of(&jobs, function), job_of(&first, function));
            assert_eq!(group.answer_from, Some(pull.id), "{function}: taken from the pull request's run, inputs or none");
        }
        assert_eq!(job_of(&jobs, "shellTest").answer_from, None, "it reads git: the commit id and its history differ");
        // Without a member there is no proof: no machine, and none of the pull request's machine answers, the ones with
        // inputs included, since they are the pull request's alone.
        let (app, machines) = queued_app(ALL_MACHINES).await;
        app.github.close(5);
        assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 0);
        let jobs = app.group_jobs(Scope::Group(0)).await.expect("the group's run");
        assert!(jobs.iter().all(|job| job.answer_from.is_none()), "{jobs:?}");
        assert!(job_of(&jobs, "format").answer.as_ref().is_some_and(|a| a.outcome != mek_runs::Outcome::Passed));
    }

    /// Only the newest finished run of the head speaks: a head that passed and then failed when run again proves nothing.
    #[tokio::test]
    async fn a_head_that_passed_and_then_failed_proves_nothing() {
        let (app, machines) = queued_app("await shellTest();").await;
        let store = &*app.worker.runs;
        let boot = store.boot().await.expect("boot");
        let about = NewRun {
            repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: Scope::Pull(5),
            files: commit(&sha(10)),
            head: Some(commit(&sha(2))),
            round: 2,
        };
        let Opened::New(held) = store.open(boot, &about).await.expect("open") else { panic!("a new run") };
        store.end(held, mek_runs::Ending::Broken, "").await.expect("end");
        assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 0);
        assert!(app.group_summary().contains("not known"), "{}", app.group_summary());
    }

    /// The line that says whose group it is is inside GitHub's limit with the rest: with long logs from two machine jobs
    /// the check fits (the fake refuses one over 65,535 bytes, as GitHub does), and the verdict is posted.
    #[tokio::test]
    async fn a_groups_check_with_long_logs_still_fits_with_the_line_about_its_pull_requests() {
        let (app, machines) = queued_app(r#"await Promise.all([shellTest({ paths: ["a"] }), shellTest({ paths: ["b"] })]);"#).await;
        machines.loud.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(app.machines_for_group_of(&machines, 5).await.len(), 2);
        let summary = app.group_summary();
        assert!(summary.starts_with("Pull requests in this group: #5."), "{}", &summary[..80]);
        assert!(summary.len() <= crate::summary::MAX, "{} bytes", summary.len());
        assert!(summary.len() > crate::summary::MAX / 2, "the logs were long: {} bytes", summary.len());
        assert!(app.named().contains(&format!("mek failure on {}", sha(0x30))), "posted, red: {:?}", app.named());
    }

    /// What names the commit or the base is another job's, and the group runs it again: here a workflow's run.
    #[tokio::test]
    async fn a_group_runs_a_workflow_again_as_it_names_the_merge() {
        let program = r#"await actions({ workflow: "ci-dispatch.yml", inputs: { workflow: "ci", jobs: "windows" } });"#;
        let (app, _machines) = queued_app(program).await;
        assert_eq!(app.github.dispatches().len(), 1);
        app.deliver_group_of(5);
        app.work().await;
        let dispatched = app.github.dispatches();
        assert_eq!(dispatched.len(), 2, "a run of the group's commit: {dispatched:?}");
        assert_eq!(dispatched[1]["inputs"]["ref"], sha(0x30).as_str());
    }

    #[tokio::test]
    async fn a_merge_group_for_another_branch_gets_no_check() {
        let app = group_app(&lockfile("three"));
        for base_ref in ["refs/heads/release", "trunk", "refs/tags/trunk"] {
            app.deliver_group(&sha(0x30), &sha(3), base_ref);
        }
        app.work().await;
        assert_eq!(app.checks(), Vec::<String>::new());
    }

    /// The delivery is a hint: a base that isn't on the group's line of first parents is not judged against.
    #[tokio::test]
    async fn a_merge_group_whose_base_is_not_on_its_line_is_not_judged() {
        let app = group_app(&lockfile("three"));
        app.github.file_at(&sha(3), crate::pipeline::FILE, "await lockRules();");
        app.github.file_at(&sha(7), crate::pipeline::FILE, "await lockRules();");
        app.deliver_group(&sha(0x30), &sha(7), "refs/heads/trunk");
        app.work().await;
        assert_eq!(app.named(), [format!("mek failure on {}", sha(0x30))]);
        assert_eq!(app.checks(), [format!("{} failure {JUDGE} gave up", sha(0x30))]);
    }
    /// A group's verdict is timed from when the queue made its commit, counts its GitHub requests, and goes to the
    /// queue's own metrics, not the pull requests'.
    #[tokio::test]
    async fn a_merge_group_verdict_is_timed_and_its_github_requests_counted() {
        let fake = Fake::at_unix(1_700_000_000);
        let clock: SharedClock = Arc::new(fake.clone());
        let pem = mek_testkit::rsa_key();
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        github.lock_at(&sha(3), &lockfile("three"));
        github.pull(5, &sha(2), &sha(3), &sha(1));
        github.file_at(&sha(3), crate::pipeline::FILE, "await lockRules();");
        github.main_line(&[sha(3), sha(0x30)]);
        github.lock_at(&sha(0x30), &lockfile("three"));
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (receiver, worker) = start(settings, github.clone(), clock.clone(), Instant::default());
        let store: Arc<dyn Store> = Arc::new(MemStore::default());
        let metrics = Arc::new(Metrics::new("mek", "test"));
        let worker = worker.with_runs(store.clone()).with_metrics(metrics.clone());
        let app = App { github: github.clone(), receiver, worker, pem, clock: clock.clone() };

        // The queue makes the group at T; mek has it 200 ms later; its run takes 300 ms.
        fake.advance(Duration::from_millis(200));
        let body = group_delivery_at("checks_requested", &sha(0x30), &sha(3), "refs/heads/trunk", "2023-11-14T22:13:20Z");
        let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
        assert_eq!(app.receiver.receive(&signature, Some(b"merge_group"), &body), Answer::Queued);
        fake.advance(Duration::from_millis(300));
        let before = github.requests();
        app.work().await;
        let requests = i64::try_from(github.requests() - before).expect("few");

        let boot = store.boot().await.expect("boot");
        let about = NewRun {
            repository: mek_runs::Repository { id: REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: Scope::Group(0),
            files: commit(&sha(0x30)),
            head: Some(commit(&sha(0x30))),
            round: 1,
        };
        let Opened::Known(run) = store.open(boot, &about).await.expect("open") else { panic!("the group's run has ended") };
        let timing = store.look(run).await.expect("look").expect("the run").0.timing.expect("timing");
        assert_eq!((timing.push_to_verdict_ms, timing.webhook_ms, timing.run_ms), (Some(500), Some(200), 300));
        assert_eq!(timing.api_calls, Some(requests), "every request of the look, the token's included");

        let text = metrics.render();
        assert!(text.contains(r#"mek_queue_verdict_seconds_bucket{le="0.5"} 1"#), "{text}");
        assert!(text.contains("mek_queue_verdict_seconds_count 1"), "{text}");
        assert!(text.contains("mek_push_to_verdict_seconds_count 0"), "a group is not a pull request's push: {text}");
        assert!(text.contains(r#"mek_github_api_calls_count{kind="group"} 1"#), "{text}");
    }
}
