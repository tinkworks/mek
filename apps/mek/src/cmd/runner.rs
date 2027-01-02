//! `mek runner`: a machine someone keeps themselves, such as the owner's Mac, asking mek for work (#231,
//! `mek_machines::runner`). It holds one outgoing request open (`POST /runner/claim`) and, for each job
//! it gets, runs `mek job` once: the same program and protocol as a Fly machine.
//!
//! What keeps a job in:
//! - **Whose code.** Only the repositories named with `--repo`. The runner reads the job's spec before
//!   it starts anything and reports a job from any other repository as broken, whatever mek asked.
//! - **Which user.** With `--user-prefix`, slot `n` runs as the macOS user `<prefix><n>` through
//!   `sudo -n` (docs/runners.md sets the users and the one sudoers line up), so a job can't read the
//!   owner's files or another slot's. Its directory and its cache are `<root>/<n>/`.
//! - **No network.** `mek job` cuts the command's network on Linux. A Mac has no safe way to
//!   (docs/runners.md), so there the runner takes no jobs unless `--host-network` lets them have it.
//! - **The owner first.** While the host's load per CPU is over `--max-load`, the runner asks for
//!   nothing new; mek keeps the job queued.
//!
//! The token is `MEK_RUNNER_TOKEN`, or on macOS the Keychain's generic password for service
//! `mek-runner` and account `<name>`. It is never logged.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, header};
use mek_client::{ClientOptions, HttpClient};
use mek_core::clock::lock;
use mek_machines::job::{Ending, Phases, Report, Source, Spec};
use mek_machines::runner::{Assignment, Claim, Claimed, valid_name};

#[derive(clap::Subcommand)]
pub(crate) enum RunnerCommand {
    /// Ask mek for jobs and run each with `mek job`, until stopped.
    Run(RunArgs),
    /// Print runner `NAME`'s token from `MEK_RUNNER_SECRET`, for mek's operator to hand over once.
    Token {
        /// The runner's name, as `MEK_RUNNERS` lists it.
        name: String,
    },
}

#[derive(clap::Args)]
pub(crate) struct RunArgs {
    /// This runner's name, as mek's `MEK_RUNNERS` lists it.
    #[arg(long)]
    name: String,
    /// A repository whose jobs this runner takes, `OWNER/NAME`; repeat for more. Any other is refused.
    #[arg(long = "repo", required = true)]
    repos: Vec<String>,
    /// mek's server. Default: `MEK_URL`, else <https://mek.fly.dev>.
    #[arg(long, env = "MEK_URL")]
    server: Option<String>,
    /// How many jobs at once.
    #[arg(long, default_value_t = 1)]
    slots: u32,
    /// Where each slot's directory and cache are: `<root>/<n>/job`, `<root>/<n>/cache`.
    #[arg(long, default_value = "/var/mek")]
    root: PathBuf,
    /// Run slot `n` as the user `<prefix><n>` through `sudo -n`. Without it, jobs run as this user.
    #[arg(long)]
    user_prefix: Option<String>,
    /// Ask for no new job while the host's 1-minute load per CPU is above this.
    #[arg(long, default_value_t = 0.7)]
    max_load: f64,
    /// On a Mac, run jobs with this Mac's network: nothing here can cut it off, so without this a Mac's
    /// runner takes no jobs. Changes nothing elsewhere.
    #[arg(long)]
    host_network: bool,
}

pub(crate) async fn run(c: RunnerCommand) -> anyhow::Result<()> {
    match c {
        RunnerCommand::Token { name } => {
            anyhow::ensure!(valid_name(&name), "a runner's name is a-z, 0-9 and -");
            let secret = std::env::var("MEK_RUNNER_SECRET").context("MEK_RUNNER_SECRET is mek's runner secret")?;
            println!("{}", mek_machines::runner::token(secret.trim().as_bytes(), &name));
            Ok(())
        }
        RunnerCommand::Run(a) => serve(a).await,
    }
}

/// How often a host whose claims fail tries again.
const RETRY: Duration = Duration::from_secs(5);

async fn serve(a: RunArgs) -> anyhow::Result<()> {
    anyhow::ensure!(valid_name(&a.name), "a runner's name is a-z, 0-9 and -");
    anyhow::ensure!((1..=16).contains(&a.slots), "--slots is 1 to 16");
    for r in &a.repos {
        anyhow::ensure!(parse_repo(r).is_some(), "--repo {r:?} isn't OWNER/NAME");
    }
    may_run(cfg!(target_os = "macos"), a.host_network)?;
    let token = runner_token(&a.name)?;
    let server = a.server.clone().unwrap_or_else(|| "https://mek.fly.dev".to_owned());
    let mek = Mek::new(&server, &a.name, &token)?;
    let exe = std::env::current_exe().context("this program's path")?;
    let slots: Arc<Mutex<Vec<Option<Slot>>>> = Arc::new(Mutex::new((0..a.slots).map(|_| None).collect()));
    let (ended_tx, mut ended_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tracing::info!(name = a.name, slots = a.slots, repos = ?a.repos, %server, "runner asking for work");
    loop {
        let running: Vec<String> = lock(&slots).iter().flatten().map(|s| s.id.clone()).collect();
        let busy = host_load().is_some_and(|l| l > a.max_load);
        let room = u32::try_from(lock(&slots).iter().filter(|s| s.is_none()).count()).unwrap_or(0);
        let claim = Claim { free: if busy { 0 } else { room }, running };
        // A job that ends frees its slot at once: the held claim is dropped and a new one says so.
        let claimed = tokio::select! {
            r = mek.claim(&claim) => r,
            Some(id) = ended_rx.recv() => {
                tracing::info!(job = id, "job ended");
                continue;
            }
        };
        let claimed = match claimed {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "claim failed; trying again");
                tokio::time::sleep(RETRY).await;
                continue;
            }
        };
        for id in &claimed.stop {
            if let Some(slot) = lock(&slots).iter().flatten().find(|s| &s.id == id) {
                tracing::info!(job = id, "mek asked to stop it");
                terminate(slot.pid);
            }
        }
        if let Some(job) = claimed.job {
            start(&a, &exe, &mek, &slots, job, ended_tx.clone()).await;
        }
    }
}

/// Whether a runner may take jobs on this host: not on a Mac, which can't cut a job's network, unless the
/// owner lets jobs have it. Asked before the first claim, so mek counts no runner that would refuse its jobs.
fn may_run(mac: bool, host_network: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        !mac || host_network,
        "a Mac has no safe way to cut a job's network (docs/runners.md): `--host-network` runs jobs with this Mac's"
    );
    Ok(())
}

/// A job running in a slot.
struct Slot {
    id: String,
    pid: u32,
}

/// Starts `job` in a free slot, or reports it broken when its repository isn't one of ours.
async fn start(
    a: &RunArgs,
    exe: &Path,
    mek: &Mek,
    slots: &Arc<Mutex<Vec<Option<Slot>>>>,
    job: Assignment,
    ended: tokio::sync::mpsc::UnboundedSender<String>,
) {
    let env: BTreeMap<String, String> = job.env.iter().filter(|(k, _)| k.starts_with("MEK_")).cloned().collect();
    let Some(job_token) = env.get("MEK_JOB_TOKEN").cloned() else {
        tracing::warn!(job = job.id, "a job with no token");
        return;
    };
    let job_url = env.get("MEK_URL").cloned().unwrap_or_else(|| mek.server.clone());
    let spec = match mek.spec(&job_url, &job.id, &job_token).await {
        Ok(spec) => spec,
        Err(e) => {
            tracing::warn!(job = job.id, error = %format!("{e:#}"), "no spec");
            return;
        }
    };
    if let Some(refusal) = refuse(&spec, &a.repos) {
        tracing::warn!(job = job.id, refusal, "refused");
        let report = Report {
            ending: Ending::Broken,
            exit: None,
            summary: refusal,
            phases: Phases::default(),
            parts: None,
            output_base: None,
            compared: false,
        };
        if let Err(e) = mek.report(&job_url, &job.id, &job_token, &report).await {
            tracing::warn!(job = job.id, error = %format!("{e:#}"), "the refusal wasn't taken");
        }
        return;
    }
    let mut held = lock(slots);
    let Some(n) = held.iter().position(Option::is_none) else {
        tracing::warn!(job = job.id, "no free slot");
        return;
    };
    let number = n.saturating_add(1);
    let dir = a.root.join(number.to_string());
    let argv = job_command(exe, &dir, a.user_prefix.as_deref().map(|p| format!("{p}{number}")).as_deref(), a.host_network);
    let mut env = env;
    env.insert("MEK_JOB".to_owned(), job.id.clone());
    env.insert("MEK_JOB_CACHE".to_owned(), dir.join("cache").display().to_string());
    let mut child = match spawn(&argv, &env) {
        Ok(child) => child,
        Err(e) => {
            tracing::warn!(job = job.id, error = %format!("{e:#}"), "mek job didn't start");
            return;
        }
    };
    tracing::info!(job = job.id, function = spec.function, slot = number, "started");
    held[n] = Some(Slot { id: job.id.clone(), pid: child.id() });
    drop(held);
    let slots = slots.clone();
    tokio::task::spawn_blocking(move || {
        match child.wait() {
            Ok(status) if status.success() => tracing::info!(job = job.id, "mek job exited"),
            Ok(status) => tracing::warn!(job = job.id, %status, "mek job failed"),
            Err(e) => tracing::warn!(job = job.id, error = %e, "mek job couldn't be waited on"),
        }
        if let Some(s) = lock(&slots).get_mut(n) {
            *s = None;
        }
        let _ = ended.send(job.id);
    });
}

/// Why this runner won't run `spec`, or `None` when its repository is one of `repos`.
fn refuse(spec: &Spec, repos: &[String]) -> Option<String> {
    let Source::Tarball { url, .. } = &spec.source;
    match tarball_repo(url) {
        Some(repo) if repos.iter().any(|r| r.eq_ignore_ascii_case(&repo)) => None,
        Some(repo) => Some(format!("this runner doesn't run {repo}'s jobs")),
        None => Some("this runner runs only GitHub tarballs of the repositories it names".to_owned()),
    }
}

/// `OWNER/NAME` of a GitHub tarball URL, `https://api.github.com/repos/OWNER/NAME/tarball/SHA`.
fn tarball_repo(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://api.github.com/repos/")?;
    let mut parts = rest.split('/');
    let (owner, name, kind) = (parts.next()?, parts.next()?, parts.next()?);
    let repo = format!("{owner}/{name}");
    (kind == "tarball" && parse_repo(&repo).is_some()).then_some(repo)
}

/// Whether `s` is `OWNER/NAME` of GitHub's characters.
fn parse_repo(s: &str) -> Option<(&str, &str)> {
    let (owner, name) = s.split_once('/')?;
    let ok = |p: &str| !p.is_empty() && p != "." && p != ".." && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    (ok(owner) && ok(name)).then_some((owner, name))
}

/// The command that runs a job in slot directory `dir`: `mek job` as this user, or as `user` through
/// `sudo -n`, passing on only the variables `mek job` reads.
fn job_command(exe: &Path, dir: &Path, user: Option<&str>, host_network: bool) -> Vec<String> {
    let mut job =
        vec![exe.display().to_string(), "job".to_owned(), "--dir".to_owned(), dir.join("job").display().to_string(), "--clean".to_owned()];
    if host_network {
        job.push("--host-network".to_owned());
    }
    let Some(user) = user else { return job };
    let mut argv =
        vec!["sudo".to_owned(), "-n".to_owned(), "-u".to_owned(), user.to_owned(), format!("--preserve-env={}", PASSED.join(","))];
    argv.extend(job);
    argv
}

/// What a slot's `mek job` gets of this process's environment, besides the job's own `MEK_*`.
const PASSED: &[&str] = &["MEK_JOB", "MEK_JOB_TOKEN", "MEK_URL", "MEK_JOB_CACHE", "PATH", "RUSTUP_HOME", "DEVELOPER_DIR"];

#[expect(clippy::disallowed_methods, reason = "once per job: the job's own program")]
fn spawn(argv: &[String], env: &BTreeMap<String, String>) -> anyhow::Result<Child> {
    let (program, args) = argv.split_first().context("an empty command")?;
    let mut cmd = Command::new(program);
    // `/`: the runner's own directory may be one the slot's user can't read, and some tools (bsdtar) open
    // their working directory before anything else.
    cmd.args(args).current_dir("/").env_clear().stdin(Stdio::null()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
    for name in ["PATH", "RUSTUP_HOME", "DEVELOPER_DIR", "HOME", "RUST_LOG"] {
        if let Some(v) = std::env::var_os(name) {
            cmd.env(name, v);
        }
    }
    cmd.envs(env);
    cmd.spawn().with_context(|| format!("starting {program}"))
}

/// Asks a job to end: SIGTERM, which `sudo` passes on to `mek job`.
#[expect(clippy::disallowed_methods, reason = "only when mek stops a job: a signal by pid without unsafe")]
fn terminate(pid: u32) {
    let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
}

/// The host's 1-minute load average per CPU, when it can be read.
fn host_load() -> Option<f64> {
    let cpus = std::thread::available_parallelism().ok()?.get();
    let load = load_text().as_deref().and_then(parse_load)?;
    #[expect(clippy::cast_precision_loss, reason = "a CPU count")]
    Some(load / cpus as f64)
}

#[cfg(target_os = "linux")]
fn load_text() -> Option<String> {
    std::fs::read_to_string("/proc/loadavg").ok()
}

/// macOS has no file for it, and `getloadavg` needs `unsafe`, which this crate forbids.
#[cfg(not(target_os = "linux"))]
#[expect(clippy::disallowed_methods, reason = "once per claim, at most one every few seconds: the load needs `unsafe` otherwise")]
fn load_text() -> Option<String> {
    let out = Command::new("/usr/sbin/sysctl").args(["-n", "vm.loadavg"]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The first number of `/proc/loadavg` (`0.52 0.58 0.59 1/389 12345`) or of macOS's `vm.loadavg`
/// (`{ 2.10 2.30 2.40 }`).
fn parse_load(s: &str) -> Option<f64> {
    s.trim().trim_start_matches('{').split_whitespace().next()?.parse().ok().filter(|l: &f64| l.is_finite() && *l >= 0.0)
}

/// The runner's token: `MEK_RUNNER_TOKEN`, else the macOS Keychain's.
fn runner_token(name: &str) -> anyhow::Result<String> {
    if let Ok(t) = std::env::var("MEK_RUNNER_TOKEN") {
        return Ok(t.trim().to_owned());
    }
    keychain(name).context("set MEK_RUNNER_TOKEN, or on macOS keep it in the Keychain: service mek-runner, account the runner's name")
}

#[cfg(target_os = "macos")]
#[expect(clippy::disallowed_methods, reason = "once at start: the Keychain's own tool")]
fn keychain(name: &str) -> anyhow::Result<String> {
    let out = Command::new("/usr/bin/security").args(["find-generic-password", "-s", "mek-runner", "-a", name, "-w"]).output()?;
    anyhow::ensure!(out.status.success(), "no Keychain item for service mek-runner, account {name}");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

#[cfg(not(target_os = "macos"))]
fn keychain(_name: &str) -> anyhow::Result<String> {
    anyhow::bail!("no Keychain here")
}

/// mek's runner and job routes, for this runner.
struct Mek {
    http: HttpClient,
    server: String,
    auth: HeaderValue,
}

impl Mek {
    fn new(server: &str, name: &str, token: &str) -> anyhow::Result<Self> {
        // Longer than mek holds a claim.
        let http =
            HttpClient::new(ClientOptions { timeout: Duration::from_secs(40), max_body: Some(1 << 20), ..ClientOptions::default() })?;
        let mut auth = HeaderValue::from_str(&format!("Bearer {name}:{token}")).context("the token isn't a header value")?;
        auth.set_sensitive(true);
        Ok(Mek { http, server: server.trim_end_matches('/').to_owned(), auth })
    }

    async fn claim(&self, claim: &Claim) -> anyhow::Result<Claimed> {
        let url = format!("{}/runner/claim", self.server);
        let headers: [(HeaderName, HeaderValue); 2] =
            [(header::AUTHORIZATION, self.auth.clone()), (header::CONTENT_TYPE, HeaderValue::from_static("application/json"))];
        let r = self.http.send(Method::POST, &url, &headers, Some(Bytes::from(serde_json::to_vec(claim)?))).await?;
        anyhow::ensure!(r.status.is_success(), "mek answered {} for the claim", r.status);
        Ok(r.json()?)
    }

    fn job_auth(token: &str) -> anyhow::Result<HeaderValue> {
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}")).context("the job's token isn't a header value")?;
        auth.set_sensitive(true);
        Ok(auth)
    }

    async fn spec(&self, server: &str, id: &str, token: &str) -> anyhow::Result<Spec> {
        let url = format!("{}/machine/jobs/{id}", server.trim_end_matches('/'));
        let r = self.http.send(Method::GET, &url, &[(header::AUTHORIZATION, Self::job_auth(token)?)], None).await?;
        anyhow::ensure!(r.status.is_success(), "mek answered {} for the spec", r.status);
        Ok(r.json()?)
    }

    async fn report(&self, server: &str, id: &str, token: &str, report: &Report) -> anyhow::Result<()> {
        let url = format!("{}/machine/jobs/{id}/report", server.trim_end_matches('/'));
        let headers: [(HeaderName, HeaderValue); 2] =
            [(header::AUTHORIZATION, Self::job_auth(token)?), (header::CONTENT_TYPE, HeaderValue::from_static("application/json"))];
        let r = self.http.send(Method::POST, &url, &headers, Some(Bytes::from(serde_json::to_vec(report)?))).await?;
        anyhow::ensure!(r.status.is_success(), "mek answered {} for the report", r.status);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(url: &str) -> Spec {
        Spec {
            id: "j1".to_owned(),
            function: "test".to_owned(),
            source: Source::Tarball { url: url.to_owned(), token: "t".to_owned(), commit: "abc".to_owned() },
            workspace: String::new(),
            prepare: vec![],
            fetch: mek_machines::fetch::Fetch::default(),
            argv: vec!["true".to_owned()],
            env: BTreeMap::new(),
            time_limit_secs: 60,
            overlay: Vec::new(),
            git: false,
            tree: None,
            packages: None,
            network: mek_machines::job::Network::None,
            handoff: None,
            round: 0,
            parts: Vec::new(),
        }
    }

    #[test]
    fn only_the_named_repositories_run() {
        let ours = vec!["acme/app".to_owned()];
        assert_eq!(refuse(&spec("https://api.github.com/repos/acme/app/tarball/abc"), &ours), None);
        assert_eq!(refuse(&spec("https://api.github.com/repos/ACME/App/tarball/abc"), &ours), None);
        assert!(refuse(&spec("https://api.github.com/repos/stranger/app/tarball/abc"), &ours).expect("no").contains("stranger/app"));
        for url in [
            "https://example.com/repos/acme/app/tarball/abc",
            "https://api.github.com/repos/acme/app/zipball/abc",
            "https://api.github.com/repos/acme/../tarball/abc",
            "http://api.github.com/repos/acme/app/tarball/abc",
        ] {
            assert!(refuse(&spec(url), &ours).is_some(), "{url}");
        }
    }

    #[test]
    fn a_slot_runs_as_its_own_user_with_only_mek_jobs_variables() {
        let argv = job_command(Path::new("/usr/local/bin/mek"), Path::new("/var/mek/2"), Some("_mekjob2"), false);
        assert_eq!(argv[..4], ["sudo", "-n", "-u", "_mekjob2"]);
        assert_eq!(argv[4], format!("--preserve-env={}", PASSED.join(",")));
        assert_eq!(argv[5..], ["/usr/local/bin/mek", "job", "--dir", "/var/mek/2/job", "--clean"]);
        let argv = job_command(Path::new("/usr/local/bin/mek"), Path::new("/var/mek/1"), None, true);
        assert_eq!(argv, ["/usr/local/bin/mek", "job", "--dir", "/var/mek/1/job", "--clean", "--host-network"]);
    }

    #[test]
    fn a_macs_runner_takes_no_jobs_unless_they_may_have_its_network() {
        assert!(may_run(true, false).is_err());
        assert!(may_run(true, true).is_ok());
        assert!(may_run(false, false).is_ok());
    }

    #[test]
    fn the_load_reads_on_linux_and_macos() {
        assert_eq!(parse_load("0.52 0.58 0.59 1/389 12345\n"), Some(0.52));
        assert_eq!(parse_load("{ 2.10 2.30 2.40 }\n"), Some(2.10));
        assert_eq!(parse_load(""), None);
        assert_eq!(parse_load("{ nan 1 1 }"), None);
        assert_eq!(parse_load("-1 0 0"), None);
    }
}
