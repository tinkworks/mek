//! Looks at the waiting pull requests, one at a time.
//!
//! A repository with a pipeline ([`pipeline::FILE`]) gets a run of it on the files as they would be after the merge,
//! a check for each job and mek's verdict, [`VERDICT`]. One without gets the check on `Cargo.lock` alone, as before
//! pipelines.

use self::files::{files, layer_below};
use self::post::{On, Records};
use crate::api::{Error, Github, Http, InstallationApi, MAX_WAIT, Sha};
use crate::lock::{Conclusion, Judge, Verdict};
use crate::pipeline::{self, VERDICT};
use crate::queue::{Job, Kind, PullJob, Queue};
use crate::settings::Settings;
use crate::stages::{Apart, Stages};
use crate::time;
use crate::webhook::Receiver;
use mek_core::clock::SharedClock;
use mek_core::retry::{Executor, Policy, Sleeper, Verdict as Retry};
use mek_core::span;
use mek_runs::{Boot, MainRuns, MemMainRuns, MemStore, NewRun, Opened, Posted, RunId, Scope, Store, Timing, Traced};
use mek_telemetry::metrics::Metrics;
use serde_json::json;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

mod files;
mod group;
mod local;
mod main_runs;
mod mirror;
mod post;
mod push;
mod rerun;
mod split;
#[cfg(test)]
pub(crate) mod tests;
mod unpushed;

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
    let github = Arc::new(Github::new(http, settings.api, settings.app_id, settings.key, clock.clone()));
    let unpushed = crate::unpushed::ReadOnly::new(&github);
    let pulls = Arc::new(crate::pulls::PullReads::new(github.clone(), settings.repositories.clone()));
    let receiver = Receiver {
        secret: settings.webhook_secret,
        checks: settings.checks,
        repositories: settings.repositories.clone(),
        queue: queue.clone(),
        clock: clock.clone(),
        app_id: settings.app_id,
        suites: suites.clone(),
        mirrors: mek_git::status::Watch::default(),
        founding: None,
        github: github.clone(),
        pulls,
        queues: crate::group::queues::queues(),
    };
    let policy = Policy { max_attempts: 4, initial: Duration::from_secs(1), max_delay: Duration::from_secs(30), ..Policy::default() };
    let runs: Arc<dyn Store> = Arc::new(Traced(Arc::new(MemStore::default()) as Arc<dyn Store>));
    let main_runs: Arc<dyn MainRuns> = Arc::new(Traced(Arc::new(MemMainRuns::default()) as Arc<dyn MainRuns>));
    let firsts = Arc::new(mek_runs::MemFirsts::new(clock.clone(), runs.clone()));
    let worker = Worker {
        queue,
        checks: settings.checks,
        repositories: settings.repositories,
        github,
        retry: Executor::new(policy, sleeper),
        judge: Judge::new(),
        runs,
        main_runs,
        posted: None,
        firsts,
        boot: tokio::sync::OnceCell::new(),
        clock,
        metrics: None,
        provenance: None,
        mirror: None,
        mirror_remote: None,
        machines: None,
        places: std::collections::BTreeMap::new(),
        fetch_cache: None,
        crate_cache: std::collections::BTreeSet::new(),
        crates_tried: crate::crate_cache::Tried::default(),
        muztazh: std::collections::BTreeSet::new(),
        built_deps: std::collections::BTreeSet::new(),
        built_known: Arc::default(),
        presence: None,
        grotz: None,
        nagz: Arc::default(),
        trees: Arc::default(),
        trust: None,
        packages: None,
        reruns: crate::rerun::Reruns::default(),
        suites,
        sweeping: crate::sweep::Sweeping::default(),
        unpushed,
        reporting: tokio::sync::Mutex::default(),
        app: None,
    };
    (receiver, worker)
}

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
    /// Where the app is served, for the link in a check: `https://<host>/app`.
    app: Option<String>,
    queue: Arc<Queue>,
    /// Whether mek judges changes ([`Settings::checks`]): without, no run is resumed and no red main is bisected.
    checks: bool,
    /// The repositories mek acts on: a run left open by an earlier start is resumed only for these.
    repositories: Vec<crate::settings::Repository>,
    github: Arc<Github>,
    retry: Executor<S>,
    judge: Judge,
    runs: Arc<dyn Store>,
    main_runs: Arc<dyn MainRuns>,
    /// Which checks mek posted; `None`: GitHub is asked each time.
    posted: Option<Records>,
    /// What is decided once for a commit, such as how a partitioned `test()`'s tests are split (#407).
    firsts: Arc<dyn mek_runs::Firsts>,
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
    /// The repositories whose crates and git dependencies are kept there, `owner/name` in lower case.
    crate_cache: std::collections::BTreeSet<String>,
    crates_tried: crate::crate_cache::Tried,
    /// The repositories whose crates come through muztazh, `owner/name` in lower case.
    muztazh: std::collections::BTreeSet<String>,
    /// The repositories whose compiled dependencies main keeps there and pull requests try, as `crate_cache` has them.
    built_deps: std::collections::BTreeSet<String>,
    built_known: Arc<crate::built_deps::Known>,
    /// How a partitioned `test()` asks the store for its archive; `None`: over `github`'s HTTP client.
    presence: Option<Arc<dyn crate::archive::Presence>>,
    /// What `nagz()` found before, for each repository.
    nagz: Arc<crate::nagz_cache::NagzCache>,
    /// The files of the commits its runs look at.
    trees: Arc<crate::trees::Trees>,
    /// grotz, `bazel()`'s remote cache over Fly's private network, when it is configured.
    grotz: Option<Arc<mek_machines::grotz::Grotz>>,
    /// Where the `trust` setting is read; `None`: no change takes an answer from the owner's machine.
    trust: Option<Arc<dyn crate::trust::Trust>>,
    /// Where the `packages` setting is read; `None`: jobs see every package of mek's list.
    packages: Option<Arc<crate::packages::SettingsPackages>>,
    /// What someone asked to run again.
    reruns: crate::rerun::Reruns,
    /// The events for all checks that the receiver ignores when they come again.
    suites: Arc<crate::rerun::Remembered>,
    /// The sweep of machines nobody waits for (#505).
    sweeping: crate::sweep::Sweeping,
    /// GitHub as a run of work that isn't pushed has it (#45).
    unpushed: crate::unpushed::ReadOnly,
    /// Held while main's red run is reported, so that two at once open one issue (#41).
    reporting: tokio::sync::Mutex<()>,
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
    /// Whether this is a part of a red group, run to find who broke it ([`split`]), or a pull request's jobs that had local
    /// answers ([`local`]): nothing is posted on the commit.
    part: Option<&'a split::Part>,
}

impl Subject<'_> {
    /// The round its run begins with.
    fn round(&self) -> i32 {
        match self.part {
            Some(part) => part.round,
            None if self.push => mek_runs::PUSH_ROUND,
            None => 1,
        }
    }
}

impl<S: Sleeper> Worker<S> {
    /// Links each verdict to its run in the app, which is served under `/app/` of `address`: `https://host`, which may have
    /// a port. Any other address gives no link, and the log says so.
    #[must_use]
    pub fn with_app(mut self, address: &str) -> Self {
        let address = address.trim_end_matches('/');
        let host = address.strip_prefix("https://").or_else(|| address.strip_prefix("http://")).unwrap_or_default();
        let (name, port) = host.split_once(':').map_or((host, None), |(name, port)| (name, Some(port)));
        let good = !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            && port.is_none_or(|port| port.parse::<u16>().is_ok_and(|port| port > 0));
        if !good {
            // Not the address: it could hold a password.
            tracing::warn!("mek's public address isn't https://host, so its checks have no link to the app");
        }
        self.app = good.then(|| format!("{address}/app"));
        self
    }

    /// The app's page of a run of `repository`.
    fn run_page(&self, repository: &str, run: RunId) -> Option<String> {
        Some(format!("{}/{repository}/runs/{run}", self.app.as_ref()?))
    }

    /// Keeps the runs in `store`, the database's when mek has one. What is decided once for a commit is then in memory, until
    /// [`Worker::with_firsts`] is called after this.
    #[must_use]
    pub fn with_runs(mut self, store: Arc<dyn Store>) -> Self {
        self.runs = Arc::new(Traced(store));
        self.firsts = Arc::new(mek_runs::MemFirsts::new(self.clock.clone(), self.runs.clone()));
        self
    }

    /// Keeps main's runs in `store`, the database's when mek has one.
    #[must_use]
    pub fn with_main_runs(mut self, store: Arc<dyn MainRuns>) -> Self {
        self.main_runs = Arc::new(Traced(store));
        self
    }

    /// Finds the checks mek posted in `store`, and asks GitHub only when it doesn't know (#447). Every mek that posts to
    /// these repositories must share it: one of a mek's own doesn't see what another posts during a deploy.
    #[must_use]
    pub fn with_posted(mut self, store: Arc<dyn Posted>) -> Self {
        self.posted = Some(Records::new(Arc::new(Traced(store))));
        self
    }

    /// Keeps what is decided once for a commit in `store`, which must outlive a restart as the runs do (#407).
    #[must_use]
    pub fn with_firsts(mut self, store: Arc<dyn mek_runs::Firsts>) -> Self {
        self.firsts = store;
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

    /// Keeps what `nagz()` found where `cache` says; in memory only without this.
    #[must_use]
    pub fn with_nagz_cache(mut self, cache: crate::nagz_cache::NagzCache) -> Self {
        self.nagz = Arc::new(cache);
        self
    }

    /// Keeps what cargo downloads for these repositories (`crate_cache::parse`) in the fetch cache's bucket too.
    #[must_use]
    pub fn with_crate_cache(mut self, repositories: std::collections::BTreeSet<String>) -> Self {
        self.crate_cache = repositories;
        self
    }

    /// Has the jobs of these repositories (`crate_cache::parse`) fetch their crates through muztazh. The board their machines
    /// ask needs mek's secret for it (`Board::with_muztazh`).
    #[must_use]
    pub fn with_muztazh(mut self, repositories: std::collections::BTreeSet<String>) -> Self {
        self.muztazh = repositories;
        self
    }

    /// Keeps the dependencies main compiles for these repositories (`crate_cache::parse`) in the fetch cache's bucket, and
    /// tries them beside their pull requests' jobs.
    #[must_use]
    pub fn with_built_deps_trial(mut self, repositories: std::collections::BTreeSet<String>) -> Self {
        self.built_deps = repositories;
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
        let apart = self.apart();
        let start = async {
            self.clear_unpushed().await;
            self.resume().await;
            self.redeliver_missed().await;
            self.seed_mirrors().await;
        };
        // Boxed: it is done before the first look.
        apart.run("start", Box::pin(start)).await;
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
        let mut sweeps = std::pin::pin!(me.sweeping.run(me.machines.as_deref(), &*me.runs, &me.retry, &apart));
        loop {
            if busy.len() < MAX_LOOKING
                && let Some(job) = self.queue.take_except(stopping, &busy, MAX_LOOKING_FOR_ONE)
            {
                let (handle, registration) = futures_util::future::AbortHandle::new_pair();
                busy.push(job.clone());
                handles.push(handle);
                looking.push(async move {
                    // A bug that one look meets must not end the worker: nothing would be looked at until the next start.
                    let look = std::panic::AssertUnwindSafe(me.look_until(&job, registration));
                    if futures_util::FutureExt::catch_unwind(look).await.is_err() {
                        // Nor may the same bug met again.
                        let _ = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(me.panicked(&job))).await;
                    }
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
                    // the new one wait for its machines. The next look ends the run in the store, and with it its jobs'
                    // machines, unless it goes on with it.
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
    /// waiting for another push. One that no look will go on with is ended here, or it would stay open for good, and
    /// with it its machines' bookings. Once, at start: an idle mek asks the store nothing after this.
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
        // Asked once for each repository, however many runs it has.
        let mut installations = std::collections::BTreeMap::new();
        for (held, run) in found.runs {
            let number = match run.about.scope {
                mek_runs::Scope::Pull(number) => number,
                // Main's own push: its run is resumed by a look at the branch's newest commit, which ends this one if
                // it is for an older commit. A merge group's run isn't resumed: its queue asks again, and gets a new one.
                mek_runs::Scope::Main if run.about.is_push() => PUSH,
                mek_runs::Scope::Main | mek_runs::Scope::Group(_) => {
                    self.end_left(held, "mek restarted before the run's end.").await;
                    continue;
                }
                // Its files went with the start that had them, and its push is judged anyway.
                mek_runs::Scope::Unpushed(_) => {
                    self.end_unpushed(held).await;
                    continue;
                }
            };
            if !self.checks {
                self.end_left(held, "mek's checks were turned off before the run's end.").await;
                continue;
            }
            let Some(repository) = self.repositories.iter().find(|r| r.is(&run.about.repository.name)) else {
                self.end_left(held, "mek no longer acts on this repository.").await;
                continue;
            };
            let name = repository.to_string();
            if !installations.contains_key(&name) {
                let found = self
                    .retry
                    .run(|_| self.github.installation_of(repository), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop })
                    .await;
                installations.insert(name.clone(), found);
            }
            let installation = match installations.get(&name) {
                Some(Ok(id)) => *id,
                Some(Err(Error::Status { status: http::StatusCode::NOT_FOUND, .. })) => {
                    self.end_left(held, "The App is no longer installed on this repository.").await;
                    continue;
                }
                // GitHub doesn't say: the run stays open with its machines, and the next event, or the next start, goes
                // on with it.
                Some(Err(error)) => {
                    tracing::warn!(%repository, number, run = run.id, %error, "couldn't find the App's installation: a run waits for the next event");
                    continue;
                }
                None => continue,
            };
            let kind = match run.about.checks() {
                Some(checked) => Kind::Local(checked),
                None if number == PUSH => Kind::Push,
                None => Kind::Pull(PullJob { number, push_time: None, receipt }),
            };
            let queued = self.queue.push(Job { repository: repository.clone(), kind, installation });
            tracing::info!(%repository, number, run = run.id, queued, "resuming a run an earlier start left open");
            if !queued {
                self.end_left(held, "mek restarted with too much to do. The next event runs it again.").await;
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

    /// Looks at one job until it is done or `stop` says so, and keeps the trace of the run it was about, if any (#190).
    async fn look_until(&self, job: &Job, stop: futures_util::future::AbortRegistration) {
        let root = match &job.kind {
            Kind::Pull(_) | Kind::Group(_) => "push to verdict",
            Kind::Push => "main",
            Kind::Run(_) => return self.look_apart("main's Actions", job, stop).await,
            Kind::Mirror => return self.look_apart("mirror", job, stop).await,
            Kind::Rerun(_) => return self.look_apart("re-run", job, stop).await,
            Kind::Unpushed(_) => return self.look_apart("unpushed", job, stop).await,
            Kind::Local(_) => return self.look_apart("local answers", job, stop).await,
        };
        let stages = Arc::new(Stages::picked(root, receipt(job), &*self.clock));
        // Boxed by the scope: a look is a large future, and this one is a part of others.
        let look = stages.scope(&self.clock, self.look(job, &stages));
        let _ = futures_util::future::Abortable::new(look, stop).await;
        // A look that came to no verdict ends its trace here.
        stages.finish(&*self.clock);
        self.keep_traces(&stages).await;
    }

    /// Looks at a job that is about no run, or keeps no trace with it.
    async fn look_apart(&self, name: &'static str, job: &Job, stop: futures_util::future::AbortRegistration) {
        // No stage of it is ever read.
        let stages = Stages::picked(name, None, &*self.clock);
        let look = Box::pin(self.look(job, &stages));
        let _ = self.apart().run(name, futures_util::future::Abortable::new(look, stop)).await;
    }

    fn apart(&self) -> Apart {
        Apart { clock: self.clock.clone(), metrics: self.metrics.clone() }
    }

    /// Looks at one job and logs what came of it. The log has nothing the delivery's author wrote:
    /// what was found is in the check only.
    async fn look(&self, job: &Job, stages: &Stages) {
        match &job.kind {
            Kind::Pull(pull) => self.look_pull(job, pull, stages).await,
            Kind::Run(run) => self.look_run(job, run).await,
            Kind::Group(group) => self.look_group(job, group, stages).await,
            Kind::Mirror => self.look_mirror(job).await,
            Kind::Push => self.look_push(job, stages).await,
            Kind::Rerun(rerun) => self.look_rerun(job, rerun).await,
            Kind::Unpushed(unpushed) => self.look_unpushed(job, unpushed).await,
            Kind::Local(run) => self.look_local(job, *run).await,
        }
    }

    async fn look_pull(&self, job: &Job, pull: &PullJob, stages: &Stages) {
        let repository = &job.repository;
        let number = pull.number;
        let look = self.reruns.look(&repository.to_string(), number);
        let tried = self.attempts(job, number, stages).await;
        let outcome = tried.as_ref().ok().copied();
        match tried {
            Ok(outcome) => {
                tracing::info!(%repository, number, ?outcome, "looked at a pull request");
                let why = match outcome {
                    Outcome::Closed => "The pull request was closed.",
                    Outcome::OtherTarget => "The pull request no longer goes into the default branch.",
                    _ => "",
                };
                if !why.is_empty() {
                    self.end_others(repository, Scope::Pull(number), None, why).await;
                }
            }
            Err(error) => {
                tracing::error!(%repository, number, %error, "could not check a pull request");
                stages.answered(&*self.clock);
                match self.give_up(job, number, stages).await {
                    Ok(posted) => tracing::warn!(%repository, number, posted, "gave up on a pull request"),
                    Err(error) => tracing::error!(%repository, number, %error, "could not settle what the pull request shows"),
                }
                // A later round stays open: the next event goes on with it, as only it knows what was asked.
                if !self.reruns.in_later_round(&repository.to_string(), number) {
                    self.end_others(repository, Scope::Pull(number), None, GAVE_UP).await;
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

    /// A look at `job` panicked: its run ends, as nobody works on it, and the commit gets the red check of a look that gave
    /// up, which a merge queue would otherwise wait for.
    async fn panicked(&self, job: &Job) {
        let repository = &job.repository;
        tracing::error!(%repository, "a look panicked: this is a bug in mek");
        let give_up = async {
            match &job.kind {
                Kind::Pull(pull) => {
                    let stages = Stages::picked("gave up", None, &*self.clock);
                    self.give_up(job, pull.number, &stages).await
                }
                Kind::Group(group) => self.give_up_group(job, group).await,
                _ => Ok(false),
            }
        };
        // The same bug may be met here too.
        match futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(Box::pin(give_up))).await {
            Ok(Ok(posted)) => tracing::warn!(%repository, posted, "gave up after a panic"),
            Ok(Err(error)) => tracing::error!(%repository, %error, "could not settle what the commit shows after a panic"),
            Err(_) => tracing::error!(%repository, "giving up after a panic panicked too"),
        }
        match &job.kind {
            Kind::Pull(pull) => self.end_others(repository, Scope::Pull(pull.number), None, GAVE_UP).await,
            Kind::Push => self.end_others(repository, Scope::Main, None, GAVE_UP).await,
            Kind::Group(group) => self.end_group(repository, &group.candidate.head, GAVE_UP).await,
            Kind::Unpushed(unpushed) => self.end_others(repository, unpushed.change.scope(), None, GAVE_UP).await,
            Kind::Local(run) => self.end_check(*run, GAVE_UP).await,
            Kind::Run(_) | Kind::Mirror | Kind::Rerun(_) => {}
        }
    }

    /// Ends a run of this start of mek that no look goes on with.
    async fn end_left(&self, held: mek_runs::Held, why: &str) {
        if let Err(error) = self.runs.end(held, mek_runs::Ending::Cancelled, why).await {
            tracing::warn!(run = held.run(), %error, "couldn't end a run no look goes on with");
        }
        self.run_ended(held.run());
    }

    /// Ends the open runs of the merge group `head`, which no look goes on with: its own, and those of its parts ([`split`]).
    async fn end_group(&self, repository: &crate::settings::Repository, head: &mek_runs::Commit, why: &str) {
        let name = repository.to_string();
        let ended = async {
            let boot = *self.boot.get_or_try_init(|| self.runs.boot()).await?;
            let mut left: Vec<NewRun> = Vec::new();
            let mut parts: Vec<i32> = Vec::new();
            for run in self.runs.at_head(&name, head).await?.into_iter().map(|listed| listed.run) {
                match (run.about.scope, run.outcome) {
                    (Scope::Group(_), None) => left.push(run.about),
                    (Scope::Group(_), Some(_)) => parts.extend(split::rounds(run.id).into_iter().flat_map(|(one, two)| [one, two])),
                    _ => {}
                }
            }
            if !parts.is_empty() {
                let recent = self.runs.recent(Some(&name)).await?.into_iter().map(|listed| listed.run);
                let part = |run: &mek_runs::Run| {
                    let about = &run.about;
                    run.outcome.is_none() && about.scope == Scope::Group(0) && about.head.is_none() && parts.contains(&about.round)
                };
                left.extend(recent.filter(part).map(|run| run.about));
            }
            for about in &left {
                if let Opened::Mine(held) = self.runs.open(boot, about).await? {
                    self.end_left(held, why).await;
                    self.sweeping.nobody_waits();
                }
            }
            Ok::<_, mek_runs::Error>(())
        };
        if let Err(error) = ended.await {
            tracing::warn!(%repository, head = head.as_str(), %error, "couldn't end the runs of a merge group");
        }
    }

    /// Ends the open runs of `scope` but those about the files `current`, whichever start of mek opened them: a look that
    /// a newer delivery stopped leaves its run open, and so do an error and a deploy. Left open, a run shows as running
    /// though nobody works on it, keeps its machines' bookings, and is resumed at every start. Best effort: what is
    /// left, the next look or the next start ends.
    async fn end_others(&self, repository: &crate::settings::Repository, scope: Scope, current: Option<&mek_runs::Commit>, why: &str) {
        let ended = async {
            let boot = *self.boot.get_or_try_init(|| self.runs.boot()).await?;
            self.runs.end_others(boot, &repository.to_string(), scope, current, why).await
        };
        match ended.await {
            Ok(runs) => {
                for run in runs {
                    tracing::info!(%repository, %scope, run, why, "ended a run nobody waits for");
                    self.run_ended(run);
                    self.sweeping.nobody_waits();
                }
            }
            Err(error) => tracing::warn!(%repository, %scope, %error, "couldn't end the runs nobody waits for"),
        }
    }

    /// [`Worker::end_others`] for a look at `head`, whose files are `files` if they get a run.
    async fn end_superseded(&self, repository: &crate::settings::Repository, scope: Scope, head: &Sha, files: Option<&Sha>) {
        let why = match files {
            Some(files) if files != head => format!("Superseded by {head}, merged as {files}."),
            _ => format!("Superseded by {head}."),
        };
        let current = files.and_then(|files| mek_runs::Commit::new(files.as_str()));
        self.end_others(repository, scope, current.as_ref(), &why).await;
    }

    async fn attempts(&self, job: &Job, number: u64, stages: &Stages) -> Result<Outcome, Error> {
        self.retry.run(|_| self.try_once(job, number, stages), |e: &Error| if e.is_transient() { Retry::Retry } else { Retry::Stop }).await
    }

    /// [`Worker::check`], and after a rate limit that ends soon, the wait for its end.
    async fn try_once(&self, job: &Job, number: u64, stages: &Stages) -> Result<Outcome, Error> {
        self.timed(self.check(job, number, stages), stages).await
    }

    /// One try, and after a rate limit that ends soon, the wait for its end. A try that fails ends its stage.
    async fn timed<T>(&self, tried: impl Future<Output = Result<T, Error>>, stages: &Stages) -> Result<T, Error> {
        stages.tries(&*self.clock);
        let outcome = tried.await;
        if outcome.is_err() {
            stages.failed(&*self.clock);
        }
        if let Err(Error::RateLimited { wait, .. }) = &outcome
            && *wait <= MAX_WAIT
        {
            self.retry.sleeper().sleep(*wait).await;
        }
        outcome
    }

    /// Posts the checks unless they are there. Safe to repeat from the start, after any failure.
    ///
    /// After posting it looks again: another mek (two run during a deploy) may have posted a newer answer
    /// meanwhile, which this one just covered. Whoever posts last looks last, so the newest check is right.
    async fn check(&self, job: &Job, number: u64, stages: &Stages) -> Result<Outcome, Error> {
        let github = self.github.installation(job.installation, &job.repository).await?;
        let mut posted = None;
        // The head and files that the runs of others were ended for.
        let mut newest = None;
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
                        span::traced("github.merge_wait", async { self.retry.sleeper().sleep(MERGE_POLL).await }).await;
                    }
                    found => break (pull, found?, below),
                }
            };
            if polls > 0 {
                stages.note("merge_polls", polls);
                tracing::info!(repository = %job.repository, number, polls, "waited for GitHub's merge commit");
            }
            let again = self.wanted(job, &pull.head);
            let now = (pull.head.clone(), if let Files::Pipeline(files) = &found { Some(files.merge.clone()) } else { None });
            let superseded = async {
                if newest.as_ref() != Some(&now) {
                    self.end_superseded(&job.repository, Scope::Pull(number), &now.0, now.1.as_ref()).await;
                }
            };
            let judged = async {
                Ok::<_, Error>(match found {
                    Files::Legacy => self.legacy(&github, job, &pull, again).await?,
                    Files::Verdict(verdict, id) => {
                        let on = On { repository: pull.repository_id, at: &pull.head, name: VERDICT };
                        self.post_once(&github, job, on, &id, &verdict, again).await?
                    }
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
                            part: None,
                        };
                        self.pipeline(&github, job, &subject, &files, stages).await?
                    }
                })
            };
            // Beside each other: the verdict doesn't wait for the older runs' end.
            let ((), conclusion) = tokio::join!(superseded, judged);
            let conclusion = conclusion?;
            newest = Some(now);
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
        let on = On { repository: subject.repository_id, at: subject.head, name: VERDICT };
        let newest = async { if subject.push { Ok(None) } else { self.newest_check(github, on).await } };
        // Side by side: the fetch of the run's commits doesn't need the answer, and is seldom for nothing.
        let (newest, mirror) = tokio::join!(newest, self.run_mirror(github, job, files));
        let newest = newest?;
        let shown = newest.as_deref();
        if let Some(shown) = shown.filter(|shown| crate::rerun::without_round(shown) == id)
            && !self.wanted(job, subject.head)
            // Only a pull request's files have rounds, and the newest one speaks, also when GitHub has only an earlier one's.
            && (!matches!(subject.scope, Scope::Pull(_)) || self.answers_now(job, subject.head, &[shown.to_owned()]).await?)
        {
            return Ok(None);
        }
        let gone = |id| Error::Runs(mek_runs::Error::Store(format!("run {id} is gone")));
        let (mut run_id, mut timing, mut fell_back) = self.open_and_run(github, job, subject, (files, &mirror), shown, stages).await?;
        let (mut run, mut jobs) = self.runs.look(run_id).await.map_err(Error::Runs)?.ok_or_else(|| gone(run_id))?;
        // A run that a deploy interrupted can end with the old judge's answer. Its verdict isn't posted, not even for a
        // moment, as a green one could merge the pull request: the round that judges again comes first. The same where a
        // local answer was taken back meanwhile.
        let stale = jobs.iter().any(crate::rerun::outdated);
        if stale && run.outcome.is_some() && matches!(subject.scope, Scope::Pull(_)) {
            (run_id, timing, fell_back) = self.open_and_run(github, job, subject, (files, &mirror), shown, stages).await?;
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
        let note: Vec<&str> = subject.note.as_deref().into_iter().chain(fell_back).collect();
        let note = (!note.is_empty()).then(|| note.join("\n\n"));
        let mut verdict = pipeline::run_verdict_with_jobs(&run, &jobs, note.as_deref());
        verdict.details = self.run_page(&job.repository.to_string(), run_id);
        let id = crate::rerun::with_round(&id, run.about.round);
        stages.opened(run_id);
        stages.answered(&*self.clock);
        // Beside each other: the verdict doesn't wait for the store.
        let (posted, ()) = tokio::join!(self.post(github, job, on, &id, &verdict), self.check_later(job, &run, &jobs));
        posted?;
        let traced = stages.finish(&*self.clock);
        if let Some(mut timing) = timing {
            timing.api_calls = Some(i64::try_from(github.calls()).unwrap_or(i64::MAX));
            self.record_verdict(job, run_id, timing, traced.as_ref()).await;
        }
        self.keep_traces(stages).await;
        Ok(Some(verdict.conclusion))
    }

    /// The packages that `job`'s repository names; `None`: it never set any. A store that doesn't answer isn't "never
    /// set": the run waits for the retry rather than see packages its repository doesn't name.
    async fn named_packages(&self, job: &Job) -> Result<Option<Vec<&'static mek_core::packages::Package>>, Error> {
        let Some(packages) = &self.packages else { return Ok(None) };
        let named = span::traced("settings.packages", packages.named(&job.repository.to_string())).await;
        named.map_err(|e| Error::Runs(mek_runs::Error::Store(format!("the `packages` setting: {e}"))))
    }

    /// Makes a source token for `job`'s repository whenever it is called: a machine job's, as it is dispatched.
    fn mint_for(&self, job: &Job) -> crate::archive::Mint {
        let (github, installation, repository) = (self.github.clone(), job.installation, job.repository.clone());
        // A machine job is a task of its own, which is a part of this look's trace all the same.
        let context = span::Context::current();
        Arc::new(move || {
            let (github, repository) = (github.clone(), repository.clone());
            let minted = async move {
                let api = github.installation(installation, &repository).await.map_err(|e| e.to_string())?;
                api.machine_token().await.map_err(|e| e.to_string())
            };
            match context.clone() {
                Some(context) => Box::pin(context.scope(minted)),
                None => Box::pin(minted),
            }
        })
    }

    /// The compiled dependencies of one run, when main keeps those of a job's repository.
    fn built_deps_of(&self, job: &Job) -> Option<crate::built_deps::BuiltDeps> {
        let named = self.built_deps.contains(&job.repository.to_string().to_ascii_lowercase());
        named.then(|| crate::built_deps::BuiltDeps::new(self.built_known.clone()))
    }

    /// How long run `id` took by the store's times: one that an earlier start of mek left open began then, not when this
    /// start queued it again.
    async fn took(&self, id: RunId) -> Option<i64> {
        let times = self.runs.one(id).await.ok()??.times;
        Some(times.ended_ms?.saturating_sub(times.started_ms?))
    }

    /// The cache of crates of a job's repository, where it has one.
    fn crates_of(&self, job: &Job) -> Option<crate::crate_cache::Crates> {
        let has = self.crate_cache.contains(&job.repository.to_string().to_ascii_lowercase());
        has.then(|| crate::crate_cache::Crates::new(self.crates_tried.clone()))
    }

    /// Whether a job of `subject` may take a local answer: the repository's `trust` says so, and it is a pull request's own run
    /// of a change from the repository itself.
    async fn trusts_local(&self, job: &Job, subject: &Subject<'_>) -> bool {
        match &self.trust {
            Some(trust) if subject.own && matches!(subject.scope, Scope::Pull(_)) && subject.part.is_none() => {
                span::traced("settings.trust", trust.local(&job.repository.to_string())).await.unwrap_or_else(|error| {
                    tracing::warn!(%error, "could not read the trust setting: no local answer counts");
                    false
                })
            }
            _ => false,
        }
    }

    /// The run of these files: this mek runs the program unless the run has ended or a later mek has it.
    /// `None` for the timing when the run had already ended and wasn't run here: then its timing was
    /// recorded when it first ended, or can't be measured. Last, why it read from GitHub's API although mek keeps
    /// mirrors, for its check.
    async fn open_and_run(
        &self,
        github: &InstallationApi<'_>,
        job: &Job,
        subject: &Subject<'_>,
        (files, mirror): (&Pipeline, &mirror::RunMirror),
        shown: Option<&str>,
        stages: &Stages,
    ) -> Result<(RunId, Option<Timing>, Option<&'static str>), Error> {
        let boot = *self.boot.get_or_try_init(|| self.runs.boot()).await.map_err(Error::Runs)?;
        let commit = |sha: &Sha| mek_runs::Commit::new(sha.as_str()).ok_or(Error::Answer { what: "reading the pull request" });
        let repository = mek_runs::Repository { id: subject.repository_id, name: job.repository.to_string() };
        let round = subject.round();
        // A part gets no checks.
        let head = if subject.part.is_some() { None } else { Some(commit(subject.head)?) };
        let mut about = NewRun { repository, scope: subject.scope, files: commit(&files.merge)?, head, round };
        let (opened, again) = self.open_round(boot, &job.repository.to_string(), subject, &mut about).await?;
        let began_here = matches!(opened, Opened::New(_));
        let held = match opened {
            Opened::New(held) | Opened::Mine(held) => held,
            // An earlier start of mek stopped in the middle of it, or it has ended.
            Opened::Known(run) => {
                let found = self.runs.take_over(boot).await.map_err(Error::Runs)?.runs.into_iter().find(|(held, _)| held.run() == run);
                let Some((held, _)) = found else { return Ok((run, None, None)) };
                held
            }
        };
        stages.opened(held.run());
        if matches!(subject.scope, Scope::Pull(_)) && subject.part.is_none() {
            self.show_running(github, subject.head, (held.run(), &about), shown, receipt(job)).await?;
        }
        let (push_time, receipt) = match &job.kind {
            Kind::Pull(pull) => (pull.push_time, pull.receipt),
            Kind::Group(group) => (group.candidate.made, group.receipt),
            Kind::Run(_) | Kind::Mirror | Kind::Push | Kind::Rerun(_) | Kind::Unpushed(_) | Kind::Local(_) => (None, 0),
        };
        let nap = |wait| -> futures_util::future::BoxFuture<'_, ()> { Box::pin(self.retry.sleeper().sleep(wait)) };
        let workflows = crate::actions::Workflows {
            github: &self.github,
            installation: job.installation,
            repository: &job.repository,
            own: subject.own,
            nap: &nap,
        };
        let trust_local = self.trusts_local(job, subject).await;
        let packages = self.named_packages(job).await?;
        let context = pipeline::Context {
            trust_local,
            packages,
            own: subject.own,
            push: subject.push,
            unpushed: false,
            silent: subject.part.is_some(),
            fresh: subject.part.is_some_and(|part| part.fresh),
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
            change: subject.change.clone(),
            trees: self.trees.clone(),
            unlisted: std::sync::Mutex::default(),
            rules_file: std::sync::Mutex::new(None),
            tree: std::sync::OnceLock::new(),
            released: crate::release::Gathered::default(),
            changed: std::sync::Mutex::new(subject.part.map(|part| part.changed.clone())),
            push_time,
            receipt,
            clock: &*self.clock,
            repository: job.repository.to_string(),
            provenance: self.provenance.as_deref(),
            mirror: mirror.clone().ok().flatten(),
            machines: self.machines.clone(),
            places: self.places.clone(),
            fetch_cache: self.fetch_cache.clone(),
            crates: self.crates_of(job),
            muztazh: self.muztazh.contains(&job.repository.to_string().to_ascii_lowercase()),
            grotz: self.grotz.clone(),
            built_deps: self.built_deps_of(job),
            nagz: self.nagz.clone(),
            presence: self.presence.clone().unwrap_or_else(|| Arc::new(crate::archive::HttpPresence(self.github.http.clone()))),
            mint: self.mint_for(job),
            firsts: self.firsts.clone(),
            repository_id: subject.repository_id,
            local: pipeline::AgainstLocal::only(subject.part.map_or_else(Vec::new, |part| part.only.clone())),
        };
        stages.planned(&*self.clock);
        let ran = Box::pin(context.run(&files.source)).await;
        // The run that this one checks is looked at by whoever checks it.
        for run in context.contradicted_runs().into_iter().filter(|run| about.checks() != Some(*run)) {
            self.look_at_local(job, run);
        }
        let fell_back = mirror::note_fallback(mirror.clone(), stages);
        stages.answered(&*self.clock);
        self.run_ended(held.run());
        let (run, mut timing) = ran?;
        if !began_here {
            timing.run_ms = timing.run_ms.max(self.took(run.id).await.unwrap_or(0));
        }
        Ok((run.id, Some(timing), fell_back))
    }
}

/// How often mek asks for a pull request again while GitHub makes its merge commit, and how many times before
/// the retry's slower steps take over: 10 s in all. Each ask is a few API calls.
const MERGE_POLL: Duration = Duration::from_millis(250);
const MERGE_POLLS: u32 = 40;

/// Why a run ended that a look failed on.
const GAVE_UP: &str = "mek gave up on it: GitHub, the store or a machine failed too often. The next event runs it again.";

/// Stands for main's push where a pull request's number would be: none has this one.
const PUSH: u64 = 0;

/// When mek accepted the delivery behind `job`: where its checks' time starts. `None` for a kind that has none.
fn receipt(job: &Job) -> Option<i64> {
    match &job.kind {
        Kind::Pull(pull) => Some(pull.receipt),
        Kind::Group(group) => Some(group.receipt),
        Kind::Run(_) | Kind::Mirror | Kind::Push | Kind::Rerun(_) | Kind::Unpushed(_) | Kind::Local(_) => None,
    }
}
