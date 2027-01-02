use crate::accounts::AccountsApi;
use crate::bodies::Bodies;
use crate::checks::ChecksApi;
use crate::daemon::Daemon;
use crate::health::{Probe, ProbeResult, run_all};
use crate::limits::LimitsApi;
use crate::people::PeopleApi;
use crate::provenance::Provenance;
use crate::requests::RequestsApi;
use crate::sessions::SessionsApi;
use crate::settings::SettingsApi;
use mek_core::clock::{SharedClock, System};
use mek_core::idgen::{IdGen, Random};
use mek_telemetry::metrics::Metrics;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub struct Config {
    /// Cloudflare Access in front of `/`, `/app/`, `/admin/`, `/limits/`, `/runs/` and `/api/app/` (`access`). `None`: those pages are
    /// public, and `/admin/` is a 404.
    pub access: Option<Arc<crate::access::Access>>,
    pub clock: SharedClock,
    pub ids: Arc<dyn IdGen>,
    pub probe_timeout: Duration,
    pub request_timeout: Duration,
    /// What `/readyz` asks, such as the database.
    pub probes: Vec<Arc<dyn Probe>>,
    /// Takes GitHub's deliveries. `None`: there is no webhook, and its path is a 404 as any other.
    pub github: Option<mek_github::Receiver>,
    /// Prometheus registry served at `/metrics`; share it to add process-wide metrics.
    pub metrics: Arc<Metrics>,
    /// Adds jobs for this process's runner (`mek serve --jobs`), which it wakes in memory.
    /// `None`: there is no runner, and `/jobs/ping` is a 404 as any other path.
    pub jobs: Option<mek_jobs::Client>,
    /// The daemon intake (token, store and rate limiter). `None`: the daemon routes are a 404.
    pub daemon: Option<Daemon>,
    /// The provenance intake (needs the daemon's token too). `None`: its routes are a 404.
    pub provenance: Option<Arc<Provenance>>,
    /// Answers from the owner's machine (`MEK_LOCAL_SIGNERS`, the daemon's token and a run store). `None`: its
    /// route is a 404.
    pub local: Option<crate::local::LocalIntake>,
    /// The settings API (`MEK_API_TOKENS` and the store). `None`: its routes are a 404.
    pub settings: Option<SettingsApi>,
    /// The limits API (`MEK_API_TOKENS` and the bookings). `None`: its routes are a 404.
    pub limits: Option<LimitsApi>,
    /// Every tenant's limit and month, listed at `/limits/` for an admin (with Cloudflare Access). `None`: no `/limits/`.
    pub bookings: Option<Arc<dyn mek_machines::Bookings>>,
    /// The trust ladder and vouches (`MEK_API_TOKENS` and the stores). `None`: their routes are a 404.
    pub people: Option<PeopleApi>,
    /// Strangers' requests (`MEK_API_TOKENS` names the tenants that take them, and their maintainers).
    /// `None`: their routes are a 404.
    pub requests: Option<RequestsApi>,
    /// What agents post and read (`MEK_API_TOKENS` and the store). `None`: their routes are a 404.
    pub agents: Option<crate::agent_api::AgentsApi>,
    /// The app's sessions (`MEK_API_TOKENS` and the store). `None`: their routes are a 404.
    pub sessions: Option<SessionsApi>,
    /// GitHub's check-runs and status routes over mek's runs (`MEK_API_TOKENS` and a run store).
    /// `None`: their paths answer 501, as every unserved GitHub API shape.
    pub checks: Option<ChecksApi>,
    /// mek's runs, listed at `/runs/` and `/api/app/` for an admin (a run store and Cloudflare Access). `None`: no such routes.
    pub runs: Option<Arc<dyn mek_runs::Store>>,
    /// The configured repositories' git mirrors, read under `/api/app/repositories/` for an admin (`MEK_GIT_DIR` and
    /// Cloudflare Access). `None`: no such routes.
    pub code: Option<Arc<crate::code_api::CodeApi>>,
    /// `git clone` and `git fetch` of the configured repositories, from their mirrors (`MEK_GIT_DIR` and
    /// `MEK_API_TOKENS`). `None`: their routes are a 404.
    pub git: Option<Arc<crate::git_http::GitHttp>>,
    /// The configured repositories' issues, kept in step with GitHub's when an admin reads them (the GitHub App and
    /// Cloudflare Access). `None`: no such routes.
    pub issues: Option<Arc<crate::issues_api::IssuesApi>>,
    /// Signing admins in to GitHub, to act there as themselves (`MEK_GITHUB_ACTIONS_CLIENT_ID` and
    /// `MEK_GITHUB_ACTIONS_CLIENT_SECRET`, with Cloudflare Access). `None`: no such routes.
    pub act: Option<Arc<crate::act::ActApi>>,
    /// People's accounts and their sessions (`MEK_ACCOUNTS`). `None`: their routes are a 404.
    pub accounts: Option<AccountsApi>,
    /// The app's web build, served under `/app/`. `None`: those paths are a 404 (`mek serve --app-dir`).
    pub app: Option<std::path::PathBuf>,
    /// The routes a machine's `mek job` calls (`/machine/jobs/*`, `MEK_MACHINE_SECRET`). `None`: off.
    pub machine_jobs: Option<Arc<crate::machine_jobs::Board>>,
    /// The route a runner on someone's own computer claims jobs on (`/runner/claim`, `MEK_RUNNER_SECRET`
    /// and `MEK_RUNNERS`). `None`: off.
    pub runners: Option<Arc<crate::runners::Runners>>,
    /// Box runs (`/api/v1/box/*`, `MEK_BOXES`, the daemon's token and machines). `None`: off.
    pub boxes: Option<Arc<crate::boxes::BoxApi>>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            access: None,
            clock: Arc::new(System),
            ids: Arc::new(Random::default()),
            probe_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(10),
            probes: Vec::new(),
            github: None,
            metrics: Arc::new(Metrics::new("mek", env!("CARGO_PKG_VERSION"))),
            jobs: None,
            daemon: None,
            provenance: None,
            local: None,
            settings: None,
            limits: None,
            bookings: None,
            people: None,
            requests: None,
            agents: None,
            sessions: None,
            checks: None,
            runs: None,
            code: None,
            git: None,
            issues: None,
            act: None,
            accounts: None,
            app: None,
            machine_jobs: None,
            runners: None,
            boxes: None,
        }
    }
}

/// Shared, cheaply cloneable application state.
#[derive(Clone)]
pub struct AppState(pub(crate) Arc<Inner>);

pub(crate) struct Inner {
    pub access: Option<Arc<crate::access::Access>>,
    pub clock: SharedClock,
    pub ids: Arc<dyn IdGen>,
    pub probes: Vec<Arc<dyn Probe>>,
    pub github: Option<mek_github::Receiver>,
    pub webhook_bodies: Bodies,
    pub metrics: Arc<Metrics>,
    pub jobs: Option<mek_jobs::Client>,
    pub daemon: Option<Daemon>,
    pub provenance: Option<Arc<Provenance>>,
    pub local: Option<crate::local::LocalIntake>,
    pub settings: Option<SettingsApi>,
    pub limits: Option<LimitsApi>,
    pub bookings: Option<Arc<dyn mek_machines::Bookings>>,
    pub people: Option<PeopleApi>,
    pub requests: Option<RequestsApi>,
    pub agents: Option<crate::agent_api::AgentsApi>,
    pub sessions: Option<SessionsApi>,
    pub checks: Option<ChecksApi>,
    pub runs: Option<Arc<dyn mek_runs::Store>>,
    pub code: Option<Arc<crate::code_api::CodeApi>>,
    pub git: Option<Arc<crate::git_http::GitHttp>>,
    pub issues: Option<Arc<crate::issues_api::IssuesApi>>,
    /// The turns of the app's reads of GitHub (`pulls_api`).
    pub pull_turns: tokio::sync::Semaphore,
    /// The turns of the GitHub-shaped API's reads of GitHub (`github_api`): its callers can't use up the app's.
    pub github_turns: tokio::sync::Semaphore,
    pub act: Option<Arc<crate::act::ActApi>>,
    pub accounts: Option<AccountsApi>,
    pub app: Option<std::path::PathBuf>,
    pub machine_jobs: Option<Arc<crate::machine_jobs::Board>>,
    pub runners: Option<Arc<crate::runners::Runners>>,
    pub boxes: Option<Arc<crate::boxes::BoxApi>>,
    pub shutting_down: AtomicBool,
    pub warming: AtomicBool,
    pub probe_timeout: Duration,
    pub request_timeout: Duration,
}

impl AppState {
    pub fn new(cfg: Config) -> Self {
        AppState(Arc::new(Inner {
            access: cfg.access,
            clock: cfg.clock,
            ids: cfg.ids,
            probes: cfg.probes,
            github: cfg.github,
            webhook_bodies: Bodies::new(),
            metrics: cfg.metrics,
            jobs: cfg.jobs,
            daemon: cfg.daemon,
            provenance: cfg.provenance,
            local: cfg.local,
            settings: cfg.settings,
            limits: cfg.limits,
            bookings: cfg.bookings,
            people: cfg.people,
            requests: cfg.requests,
            agents: cfg.agents,
            sessions: cfg.sessions,
            checks: cfg.checks,
            runs: cfg.runs,
            code: cfg.code,
            git: cfg.git,
            issues: cfg.issues,
            act: cfg.act,
            pull_turns: tokio::sync::Semaphore::new(crate::pulls_api::AT_ONCE),
            github_turns: tokio::sync::Semaphore::new(crate::github_api::AT_ONCE),
            accounts: cfg.accounts,
            app: cfg.app,
            machine_jobs: cfg.machine_jobs,
            runners: cfg.runners,
            boxes: cfg.boxes,
            shutting_down: AtomicBool::new(false),
            warming: AtomicBool::new(false),
            probe_timeout: cfg.probe_timeout,
            request_timeout: cfg.request_timeout,
        }))
    }

    /// Flips readiness to failing so load balancers drain before the listener closes.
    pub fn set_shutting_down(&self) {
        self.0.shutting_down.store(true, Ordering::SeqCst);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.0.shutting_down.load(Ordering::SeqCst)
    }

    /// While set, `/healthz` fails: another mek acts until this one is healthy, and this one isn't ready to follow it.
    pub fn set_warming(&self, warming: bool) {
        self.0.warming.store(warming, Ordering::SeqCst);
    }

    pub fn is_warming(&self) -> bool {
        self.0.warming.load(Ordering::SeqCst)
    }

    pub fn metrics(&self) -> &Arc<Metrics> {
        &self.0.metrics
    }

    /// Deliveries mek accepted and hasn't acted on yet.
    pub fn github_waiting(&self) -> usize {
        self.0.github.as_ref().map_or(0, mek_github::Receiver::waiting)
    }

    /// Asks every probe, in parallel.
    pub async fn probe_all(&self) -> Vec<ProbeResult> {
        run_all(&self.0.probes, self.0.probe_timeout).await
    }
}
