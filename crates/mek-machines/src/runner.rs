//! Runners: machines that someone keeps themselves, such as the owner's Mac, and that ask mek for
//! work (#231). mek never reaches into their network: a runner holds one outgoing request open
//! (`POST /runner/claim`, a long poll) and gets a job's id and environment, then runs `mek job` with
//! them, which speaks the same protocol as a Fly machine ([`crate::job`]).
//!
//! - [`Runners`]: who may claim (a name and the tenant it serves, from the server's settings), what
//!   each claimed last, and the jobs queued for each tenant. In memory, like the
//!   [`Board`](crate::board::Board). A mek that restarts asks for its jobs again, with the same ids when
//!   they are keyed ([`RunnerDispatcher::run`]): a job a runner still names as running is adopted, not
//!   handed out again, and its log and report reach the new board.
//! - [`RunnerProvider`]: the [`Provider`] for one tenant's runners. `start` queues the job and is
//!   refused when none of the tenant's runners has asked for work within [`ONLINE`], so the
//!   dispatcher answers at once instead of waiting a job's limit for a Mac that is asleep. A runner
//!   costs mek nothing: its status's cost is always zero.
//!
//! A runner's token is an HMAC of `runner/<name>` under a secret only mek holds (`MEK_RUNNER_SECRET`),
//! so mek keeps no list of tokens and a job's token never opens the runner routes.
//!
//! A claim says how many jobs the runner can take now (none while its host is busy: the owner's own
//! work comes first) and which jobs it is running. A claimed job the runner no longer names has ended;
//! a job mek wants stopped is in the answer's `stop`.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use mek_core::clock::{SharedClock, lock};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::job;
use crate::money::Cents;
use crate::provider::{Job, MachineId, Provider, ProviderError, State, Status};

/// How recently a runner must have claimed to count as online.
pub const ONLINE: Duration = Duration::from_secs(90);

/// The longest a claim is held open waiting for a job. Below the usual 100 s idle timeout of proxies
/// between the runner and mek.
pub const LONG_POLL: Duration = Duration::from_secs(25);

/// How long a mek that has just started to act waits for the first claims of a tenant's runners before it queues a job or
/// answers that none is online: a runner whose claim the mek before held or cut off asks again only after that claim's end and, when it failed,
/// another 5 s.
pub const FIRST_CLAIM: Duration = Duration::from_secs(15);

/// How long a finished job is remembered, for the dispatcher's last `status`.
const KEEP_DONE: Duration = Duration::from_secs(3600);

/// The most jobs one claim may say it is running.
pub const MAX_RUNNING: usize = 64;

/// What a runner says when it asks for work: `POST /runner/claim`'s body.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// How many jobs it can start now; zero while its host is busy or full.
    pub free: u32,
    /// The jobs it is running.
    #[serde(default)]
    pub running: Vec<String>,
}

/// A job handed to a runner: what to start `mek job` with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    /// The job, as `MEK_JOB`.
    pub id: String,
    /// `MEK_URL`, `MEK_JOB_TOKEN` and whatever else the dispatcher gives a machine.
    pub env: Vec<(String, String)>,
}

/// mek's answer to a claim.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claimed {
    /// A job to start, when one was waiting or came within the poll.
    pub job: Option<Assignment>,
    /// Running jobs mek wants stopped.
    #[serde(default)]
    pub stop: Vec<String>,
}

/// The token runner `name` presents, under `secret`.
pub fn token(secret: &[u8], name: &str) -> String {
    job::token(secret, &format!("runner/{name}"))
}

/// Whether `name` may be a runner's name: lowercase letters, digits and `-`, 1 to 63 of them.
pub fn valid_name(name: &str) -> bool {
    (1..=63).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Parses `MEK_RUNNERS`: `name=tenant` pairs separated by commas, such as `owner-mac=auto-mobile-oss`.
/// A malformed entry is an error naming it, so a typo doesn't quietly leave a runner out.
pub fn parse_registry(s: &str) -> Result<Vec<(String, String)>, String> {
    s.split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|e| match e.split_once('=') {
            Some((name, tenant)) if valid_name(name.trim()) && !tenant.trim().is_empty() => {
                Ok((name.trim().to_owned(), tenant.trim().to_ascii_lowercase()))
            }
            _ => Err(format!("{e:?} isn't name=tenant with a name of a-z, 0-9 and -")),
        })
        .collect()
}

#[derive(Debug)]
enum Stage {
    Queued,
    Claimed { runner: String },
    Stopping { runner: String },
    Done { at: Duration },
}

#[derive(Debug)]
struct Queued {
    tenant: String,
    env: Vec<(String, String)>,
    stage: Stage,
    /// Order of arrival, so the oldest job is claimed first.
    seq: u64,
}

#[derive(Debug, Default)]
struct Inner {
    /// Each runner's last claim, by name.
    seen: BTreeMap<String, Duration>,
    /// The jobs each runner named as running in its last claim, by name: after a restart, what it may adopt.
    running: BTreeMap<String, Vec<String>>,
    /// Until when a job waits for the first claims of a tenant's runners, by tenant: [`FIRST_CLAIM`] after its first job.
    first: BTreeMap<String, tokio::time::Instant>,
    jobs: BTreeMap<String, Queued>,
    seq: u64,
}

/// The registered runners and the jobs queued for them.
pub struct Runners {
    secret: Vec<u8>,
    /// Runner name to tenant.
    registry: BTreeMap<String, String>,
    clock: SharedClock,
    inner: Mutex<Inner>,
    /// Woken when a job is queued or asked to stop, so a held claim answers at once.
    wake: Notify,
}

impl std::fmt::Debug for Runners {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runners").field("registry", &self.registry).field("inner", &self.inner).finish_non_exhaustive()
    }
}

/// Why a claim was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unknown;

impl Runners {
    /// Runners `registry` (name, tenant), whose tokens are HMACs under `secret`.
    pub fn new(secret: Vec<u8>, registry: Vec<(String, String)>, clock: SharedClock) -> Self {
        Runners { secret, registry: registry.into_iter().collect(), clock, inner: Mutex::default(), wake: Notify::new() }
    }

    /// The runner a bearer value `name:token` names, when the token is its own. The token is checked
    /// in constant time; an unknown name and a wrong token answer alike.
    pub fn authenticate(&self, presented: &str) -> Option<String> {
        let (name, tag) = presented.split_once(':')?;
        let known = self.registry.contains_key(name);
        let good = job::verify(&self.secret, &format!("runner/{name}"), tag);
        (known && good).then(|| name.to_owned())
    }

    /// Whether any runner of `tenant` claimed within [`ONLINE`].
    pub fn online(&self, tenant: &str) -> bool {
        let now = self.clock.unix();
        let inner = lock(&self.inner);
        self.registry
            .iter()
            .filter(|(_, t)| t.as_str() == tenant)
            .any(|(name, _)| inner.seen.get(name).is_some_and(|at| now.saturating_sub(*at) <= ONLINE))
    }

    /// Waits until each of `tenant`'s runners has claimed since this mek started, at most [`FIRST_CLAIM`] from the tenant's first job: after a
    /// deploy a run is resumed at once, and the runner that still works for it may not have asked yet (#415). Each, as another
    /// one would be given the job a second time.
    async fn first_claim(&self, tenant: &str) {
        let names: Vec<&String> = self.registry.iter().filter(|(_, t)| t.as_str() == tenant).map(|(name, _)| name).collect();
        if names.is_empty() {
            return;
        }
        let now = tokio::time::Instant::now();
        let until = *lock(&self.inner).first.entry(tenant.to_owned()).or_insert_with(|| now.checked_add(FIRST_CLAIM).unwrap_or(now));
        loop {
            // Registered before looking, as in `claim`.
            let woken = self.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let claimed = {
                let inner = lock(&self.inner);
                names.iter().all(|name| inner.seen.contains_key(*name))
            };
            if claimed || tokio::time::timeout_at(until, woken).await.is_err() {
                return;
            }
        }
    }

    /// Queues job `id` for `tenant`'s runners, or, when one of them named it as running in its last claim
    /// (an earlier start of mek handed it out), gives it to that runner without handing it out again.
    fn enqueue(&self, id: &str, tenant: &str, env: Vec<(String, String)>) {
        let now = self.clock.unix();
        let mut inner = lock(&self.inner);
        inner.jobs.retain(|_, j| !matches!(j.stage, Stage::Done { at } if now.saturating_sub(at) > KEEP_DONE));
        let seq = inner.seq;
        inner.seq = seq.saturating_add(1);
        let holder = self.holder(&inner, id, tenant);
        let stage = match holder {
            Some(runner) => Stage::Claimed { runner },
            None => Stage::Queued,
        };
        inner.jobs.insert(id.to_owned(), Queued { tenant: tenant.to_owned(), env, stage, seq });
        drop(inner);
        self.wake.notify_waiters();
    }

    /// Runner `name`'s claim: notes what it runs, and answers with a job for it, waiting up to `wait`
    /// for one when it has room and none is queued. `name` must be authenticated already.
    pub async fn claim(&self, name: &str, claim: &Claim, wait: Duration) -> Claimed {
        let Some(tenant) = self.registry.get(name) else { return Claimed::default() };
        self.settle(name, &claim.running);
        let deadline = tokio::time::Instant::now().checked_add(wait).unwrap_or_else(tokio::time::Instant::now);
        loop {
            // Registered before looking, so a job queued between the look and the wait still wakes it.
            let woken = self.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let answer = self.take(name, tenant, claim);
            if answer.job.is_some() || !answer.stop.is_empty() {
                return answer;
            }
            if tokio::time::timeout_at(deadline, woken).await.is_err() {
                return answer;
            }
        }
    }

    /// Notes runner `name`'s claim: when it was seen, that its claimed jobs it no longer runs ended, and that a
    /// queued job it already runs is its own (handed out before mek restarted).
    fn settle(&self, name: &str, running: &[String]) {
        let now = self.clock.unix();
        let tenant = self.registry.get(name);
        let mut inner = lock(&self.inner);
        let first = inner.seen.insert(name.to_owned(), now).is_none();
        inner.running.insert(name.to_owned(), running.iter().take(MAX_RUNNING).cloned().collect());
        for id in running.iter().take(MAX_RUNNING) {
            if let Some(j) = inner.jobs.get_mut(id)
                && matches!(j.stage, Stage::Queued)
                && Some(&j.tenant) == tenant
            {
                j.stage = Stage::Claimed { runner: name.to_owned() };
            }
        }
        let ended: Vec<String> = inner
            .jobs
            .iter()
            .filter(|(id, j)| {
                matches!(&j.stage, Stage::Claimed { runner } | Stage::Stopping { runner } if runner == name) && !running.contains(id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in ended {
            if let Some(j) = inner.jobs.get_mut(&id) {
                j.stage = Stage::Done { at: now };
            }
        }
        drop(inner);
        if first {
            self.wake.notify_waiters();
        }
    }

    /// The oldest job queued for `tenant` when the claim has room, and the jobs `name` should stop.
    fn take(&self, name: &str, tenant: &str, claim: &Claim) -> Claimed {
        let mut inner = lock(&self.inner);
        let stop = inner
            .jobs
            .iter()
            .filter(|(id, j)| matches!(&j.stage, Stage::Stopping { runner } if runner == name) && claim.running.contains(id))
            .map(|(id, _)| id.clone())
            .collect();
        let mut job = None;
        if claim.free > 0 {
            let oldest = inner
                .jobs
                .iter()
                .filter(|(_, j)| matches!(j.stage, Stage::Queued) && j.tenant == tenant)
                .min_by_key(|(_, j)| j.seq)
                .map(|(id, _)| id.clone());
            if let Some(id) = oldest
                && let Some(j) = inner.jobs.get_mut(&id)
            {
                j.stage = Stage::Claimed { runner: name.to_owned() };
                job = Some(Assignment { id, env: j.env.clone() });
            }
        }
        Claimed { job, stop }
    }

    /// The runner of `tenant` that named job `id` as running in its last claim.
    fn holder(&self, inner: &Inner, id: &str, tenant: &str) -> Option<String> {
        let holds = |(name, ids): &(&String, &Vec<String>)| {
            self.registry.get(name.as_str()).is_some_and(|t| t == tenant) && ids.iter().any(|r| r == id)
        };
        inner.running.iter().find(holds).map(|(name, _)| name.clone())
    }

    /// Whether a runner of `tenant` runs job `id` already: an earlier start of mek handed it out.
    fn holds(&self, id: &str, tenant: &str) -> bool {
        self.holder(&lock(&self.inner), id, tenant).is_some()
    }

    /// Has `tenant`'s runner that named job `id` as running in its last claim stop it, when this mek knows no such job:
    /// an earlier version of mek handed it out under a key this one no longer asks for, so nothing here waits for its
    /// report. Whether it was told to stop; a job this mek queued itself is left to its own dispatch.
    fn stop_unowned(&self, id: &str, tenant: &str) -> bool {
        let mut inner = lock(&self.inner);
        if inner.jobs.contains_key(id) {
            return false;
        }
        let holder = self.holder(&inner, id, tenant);
        let Some(runner) = holder else { return false };
        let seq = inner.seq;
        inner.seq = seq.saturating_add(1);
        inner.jobs.insert(id.to_owned(), Queued { tenant: tenant.to_owned(), env: Vec::new(), stage: Stage::Stopping { runner }, seq });
        drop(inner);
        self.wake.notify_waiters();
        true
    }

    fn stop(&self, id: &str) -> Result<(), ProviderError> {
        let now = self.clock.unix();
        let mut inner = lock(&self.inner);
        let j = inner.jobs.get_mut(id).ok_or_else(|| ProviderError::Unknown(MachineId(id.to_owned())))?;
        j.stage = match std::mem::replace(&mut j.stage, Stage::Done { at: now }) {
            Stage::Queued => Stage::Done { at: now },
            Stage::Claimed { runner } | Stage::Stopping { runner } => Stage::Stopping { runner },
            done @ Stage::Done { .. } => done,
        };
        drop(inner);
        self.wake.notify_waiters();
        Ok(())
    }

    fn status(&self, id: &str) -> Result<Status, ProviderError> {
        let inner = lock(&self.inner);
        let j = inner.jobs.get(id).ok_or_else(|| ProviderError::Unknown(MachineId(id.to_owned())))?;
        let state = match j.stage {
            Stage::Queued => State::Starting,
            Stage::Claimed { .. } => State::Running,
            Stage::Stopping { .. } => State::Stopping,
            Stage::Done { .. } => State::Stopped,
        };
        Ok(Status { state, cost: Cents(0) })
    }
}

/// Runs jobs on runners: posts the spec on the [`Board`](crate::board::Board), queues it for the tenant's
/// runners and waits for the report. Unlike [`Dispatcher`](crate::dispatch::Dispatcher) it books nothing:
/// a runner costs mek nothing, so no job of one is ever refused for money.
pub struct RunnerDispatcher {
    runners: std::sync::Arc<Runners>,
    board: std::sync::Arc<crate::board::Board>,
    ids: std::sync::Arc<dyn mek_core::idgen::IdGen>,
    /// The address `mek job` reaches mek at, as `MEK_URL`.
    server: String,
}

impl RunnerDispatcher {
    /// Jobs for `runners`, whose `mek job` calls mek back at `server`.
    pub fn new(
        runners: std::sync::Arc<Runners>,
        board: std::sync::Arc<crate::board::Board>,
        ids: std::sync::Arc<dyn mek_core::idgen::IdGen>,
        server: &str,
    ) -> Self {
        RunnerDispatcher { runners, board, ids, server: server.to_owned() }
    }

    /// Has the runner that still runs the job `key` of `tenant` stop it, when nothing here waits for it: an earlier version
    /// of mek keyed it differently, so this one asks for the job under another id and never adopts it. Nothing is
    /// booked for a runner, so nothing is settled. Whether a runner was told to stop.
    pub fn stop_earlier(&self, tenant: &str, key: &str) -> bool {
        self.runners.stop_unowned(&crate::dispatch::stable_id(tenant, key), tenant)
    }

    /// Runs `spec` on one of `tenant`'s runners, to its report or its limit and [`crate::dispatch::GRACE`].
    ///
    /// With a `key` ([`crate::dispatch::Request::key`]) the job's id is [`crate::dispatch::stable_id`] of it: a mek
    /// that starts again in the middle of the job asks for it under the same id, the runner that still runs it
    /// keeps it (its claim names it), and its log and report, under the same token, reach this board.
    pub async fn run(&self, tenant: &str, mut spec: crate::job::Spec, key: Option<&str>) -> Result<crate::dispatch::Done, ProviderError> {
        let id = key.map_or_else(|| self.ids.next_id(), |key| crate::dispatch::stable_id(tenant, key));
        let limit = Duration::from_secs(spec.time_limit_secs).saturating_add(crate::dispatch::GRACE);
        spec.id.clone_from(&id);
        // One with a key may run already, and its runner says so only in its next claim.
        let posted = if key.is_some() { self.board.post_again(spec) } else { self.board.post(spec) };
        let env = vec![("MEK_URL".to_owned(), self.server.clone()), ("MEK_JOB_TOKEN".to_owned(), posted.token.clone())];
        let provider = RunnerProvider::new(self.runners.clone(), tenant);
        let job = Job { id: id.clone(), size: crate::money::Size::OWN, time_limit: limit, env, pool: None };
        self.runners.first_claim(tenant).await;
        let taken_over = self.runners.holds(&id, tenant).then_some(crate::dispatch::TakenOver::Unknown);
        let machine = match provider.start(&job).await {
            Ok(machine) => machine,
            Err(e) => {
                self.board.forget(&id);
                return Err(e);
            }
        };
        let waiting = self.runners.clock.now();
        let report = posted.report(limit).await;
        let report_ms = u64::try_from(self.runners.clock.now().saturating_duration_since(waiting).as_millis()).unwrap_or(u64::MAX);
        // No booking says when a job began that a runner had already: no less than its phases took.
        let on_machine = report.as_ref().filter(|_| taken_over.is_some()).map_or(0, |r| r.phases.on_machine_ms());
        let (log, dropped) = self.board.log(&id).unwrap_or_default();
        self.board.forget(&id);
        // A runner that never reported is told to stop its job.
        if report.is_none() {
            let _ = provider.stop(&machine).await;
        }
        let timing = crate::dispatch::Timing { report_ms: report_ms.max(on_machine), taken_over, ..crate::dispatch::Timing::default() };
        Ok(crate::dispatch::Done { id, machine, report, log, dropped, cost: Cents(0), over: None, timing })
    }
}

/// The [`Provider`] for one tenant's runners: a job's machine is the job itself, named by its id.
#[derive(Clone, Debug)]
pub struct RunnerProvider {
    runners: std::sync::Arc<Runners>,
    tenant: String,
}

impl RunnerProvider {
    /// `tenant`'s runners among `runners`.
    pub fn new(runners: std::sync::Arc<Runners>, tenant: &str) -> Self {
        RunnerProvider { runners, tenant: tenant.to_owned() }
    }
}

impl Provider for RunnerProvider {
    fn start(&self, job: &Job) -> impl Future<Output = Result<MachineId, ProviderError>> + Send {
        let answer = if self.runners.online(&self.tenant) {
            let mut env = job.env.clone();
            env.retain(|(k, _)| k != "MEK_JOB");
            env.push(("MEK_JOB".to_owned(), job.id.clone()));
            self.runners.enqueue(&job.id, &self.tenant, env);
            Ok(MachineId(job.id.clone()))
        } else {
            Err(ProviderError::Refused(format!("no runner of {} asked for work in the last {} s", self.tenant, ONLINE.as_secs())))
        };
        std::future::ready(answer)
    }

    fn stop(&self, id: &MachineId) -> impl Future<Output = Result<(), ProviderError>> + Send {
        std::future::ready(self.runners.stop(&id.0))
    }

    fn status(&self, id: &MachineId) -> impl Future<Output = Result<Status, ProviderError>> + Send {
        std::future::ready(self.runners.status(&id.0))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mek_core::clock::Fake;

    use super::*;
    use crate::money::Size;

    const T0: u64 = 1_766_000_000;

    fn world() -> (Arc<Fake>, Arc<Runners>, RunnerProvider) {
        let clock = Arc::new(Fake::at_unix(T0));
        let registry = vec![("mac".to_owned(), "acme".to_owned()), ("other".to_owned(), "else".to_owned())];
        let runners = Arc::new(Runners::new(b"secret".to_vec(), registry, clock.clone()));
        let provider = RunnerProvider::new(runners.clone(), "acme");
        (clock, runners, provider)
    }

    fn job(id: &str) -> Job {
        Job {
            id: id.to_owned(),
            size: Size::OWN,
            time_limit: Duration::from_secs(600),
            env: vec![("MEK_JOB_TOKEN".to_owned(), "t".to_owned()), ("MEK_JOB".to_owned(), "forged".to_owned())],
            pool: None,
        }
    }

    fn free(n: u32, running: &[&str]) -> Claim {
        Claim { free: n, running: running.iter().map(|s| (*s).to_owned()).collect() }
    }

    #[test]
    fn a_runner_opens_with_its_own_token_only() {
        let (_, runners, _) = world();
        let t = token(b"secret", "mac");
        assert_eq!(runners.authenticate(&format!("mac:{t}")).as_deref(), Some("mac"));
        assert_eq!(runners.authenticate(&format!("other:{t}")), None);
        assert_eq!(runners.authenticate(&format!("stranger:{}", token(b"secret", "stranger"))), None);
        assert_eq!(runners.authenticate(&format!("mac:{}", job::token(b"secret", "mac"))), None, "a job's token isn't a runner's");
        assert_eq!(runners.authenticate(&t), None);
    }

    #[test]
    fn the_registry_reads_pairs_and_names_a_bad_entry() {
        assert_eq!(
            parse_registry(" mac=acme, pc-2=else ,").expect("ok"),
            vec![("mac".into(), "acme".into()), ("pc-2".into(), "else".into())]
        );
        assert!(parse_registry("Mac=acme").expect_err("bad").contains("Mac=acme"));
        assert!(parse_registry("mac").is_err());
        assert!(parse_registry("mac=").is_err());
        assert_eq!(parse_registry("").expect("empty"), vec![]);
    }

    #[tokio::test(start_paused = true)]
    async fn no_runner_online_refuses_at_once() {
        let (clock, runners, provider) = world();
        assert!(matches!(provider.start(&job("j1")).await, Err(ProviderError::Refused(_))));
        let _ = runners.claim("mac", &free(0, &[]), LONG_POLL).await;
        assert!(provider.start(&job("j1")).await.is_ok());
        clock.advance(ONLINE + Duration::from_secs(1));
        assert!(matches!(provider.start(&job("j2")).await, Err(ProviderError::Refused(_))));
        // Another tenant's runner doesn't count.
        let _ = runners.claim("other", &free(1, &[]), Duration::ZERO).await;
        assert!(provider.start(&job("j3")).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_goes_to_its_tenants_runner_with_its_own_id() {
        let (_, runners, provider) = world();
        let _ = runners.claim("mac", &free(0, &[]), Duration::ZERO).await;
        let id = provider.start(&job("j1")).await.expect("queued");
        assert_eq!(provider.status(&id).await.expect("status").state, State::Starting);
        assert_eq!(runners.claim("other", &free(1, &[]), Duration::ZERO).await, Claimed::default(), "not its tenant's");
        assert_eq!(runners.claim("mac", &free(0, &[]), Duration::ZERO).await, Claimed::default(), "no room, no job");
        let got = runners.claim("mac", &free(1, &[]), Duration::ZERO).await.job.expect("job");
        assert_eq!(got.id, "j1");
        assert!(got.env.contains(&("MEK_JOB".to_owned(), "j1".to_owned())));
        assert!(!got.env.contains(&("MEK_JOB".to_owned(), "forged".to_owned())));
        let status = provider.status(&id).await.expect("status");
        assert_eq!((status.state, status.cost), (State::Running, Cents(0)));
        // Still running: still running. Gone from the claim: ended.
        let _ = runners.claim("mac", &free(0, &["j1"]), Duration::ZERO).await;
        assert_eq!(provider.status(&id).await.expect("status").state, State::Running);
        let _ = runners.claim("mac", &free(1, &[]), Duration::ZERO).await;
        assert_eq!(provider.status(&id).await.expect("status").state, State::Stopped);
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_claim_answers_when_a_job_comes() {
        let (_, runners, provider) = world();
        let _ = runners.claim("mac", &free(0, &[]), Duration::ZERO).await;
        let held = {
            let runners = runners.clone();
            tokio::spawn(async move { runners.claim("mac", &free(1, &[]), LONG_POLL).await })
        };
        tokio::time::sleep(Duration::from_secs(3)).await;
        let _ = provider.start(&job("j1")).await.expect("queued");
        let got = held.await.expect("join");
        assert_eq!(got.job.map(|a| a.id).as_deref(), Some("j1"));
        // With nothing queued, the claim ends empty at its wait.
        let began = tokio::time::Instant::now();
        assert_eq!(runners.claim("mac", &free(1, &["j1"]), LONG_POLL).await, Claimed::default());
        assert_eq!(began.elapsed(), LONG_POLL);
    }

    #[tokio::test(start_paused = true)]
    async fn the_oldest_job_goes_first_and_stops_reach_the_runner() {
        let (_, runners, provider) = world();
        let _ = runners.claim("mac", &free(0, &[]), Duration::ZERO).await;
        for id in ["j3", "j1", "j2"] {
            let _ = provider.start(&job(id)).await.expect("queued");
        }
        let first = runners.claim("mac", &free(1, &[]), Duration::ZERO).await.job.expect("job").id;
        assert_eq!(first, "j3");
        // A queued job stopped never starts; a running one is named in `stop` until the runner ends it.
        provider.stop(&MachineId("j1".to_owned())).await.expect("stop");
        assert_eq!(provider.status(&MachineId("j1".to_owned())).await.expect("s").state, State::Stopped);
        provider.stop(&MachineId("j3".to_owned())).await.expect("stop");
        assert_eq!(provider.status(&MachineId("j3".to_owned())).await.expect("s").state, State::Stopping);
        let answer = runners.claim("mac", &free(0, &["j3"]), LONG_POLL).await;
        assert_eq!(answer.stop, vec!["j3".to_owned()]);
        let answer = runners.claim("mac", &free(1, &[]), Duration::ZERO).await;
        assert_eq!(answer.job.map(|a| a.id).as_deref(), Some("j2"));
        assert_eq!(provider.status(&MachineId("j3".to_owned())).await.expect("s").state, State::Stopped);
        assert!(matches!(provider.stop(&MachineId("nope".to_owned())).await, Err(ProviderError::Unknown(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_its_runner_still_runs_is_adopted_after_a_restart() {
        // Before the restart: mek handed j1 out to the Mac and forgot it.
        let (_, runners, provider) = world();
        let _ = runners.claim("mac", &free(1, &[]), Duration::ZERO).await;
        let _ = provider.start(&job("j1")).await.expect("queued");
        assert_eq!(runners.claim("mac", &free(1, &[]), Duration::ZERO).await.job.map(|a| a.id).as_deref(), Some("j1"));
        // A new mek: the runner claims first, naming j1, then the resumed run asks for j1 again.
        let (_, runners, provider) = world();
        let _ = runners.claim("mac", &free(0, &["j1"]), Duration::ZERO).await;
        let id = provider.start(&job("j1")).await.expect("adopted");
        assert_eq!(provider.status(&id).await.expect("status").state, State::Running, "the Mac's, not queued");
        assert_eq!(runners.claim("mac", &free(1, &["j1"]), Duration::ZERO).await, Claimed::default(), "not handed out again");
        // Or the run asks first and the runner's claim names it after.
        let (_, runners, provider) = world();
        let _ = runners.claim("mac", &free(0, &[]), Duration::ZERO).await;
        let id = provider.start(&job("j2")).await.expect("queued");
        assert_eq!(runners.claim("mac", &free(1, &["j2"]), Duration::ZERO).await, Claimed::default(), "its own already");
        assert_eq!(provider.status(&id).await.expect("status").state, State::Running);
        // Another tenant's runner naming a job adopts nothing.
        let _ = runners.claim("other", &free(0, &["j3"]), Duration::ZERO).await;
        let id = provider.start(&job("j3")).await.expect("queued");
        assert_eq!(provider.status(&id).await.expect("status").state, State::Starting);
    }

    /// A deploy: a job the version before handed out under its own key is told to stop, and never taken for the new
    /// version's call, which asks under another id.
    #[tokio::test(start_paused = true)]
    async fn a_job_an_earlier_version_started_under_another_key_is_stopped_not_adopted() {
        let (_, runners, _) = world();
        let dispatcher = RunnerDispatcher::new(
            runners.clone(),
            Arc::new(crate::board::Board::new(b"jobs".to_vec())),
            Arc::new(mek_core::idgen::Sequence::new("job")),
            "https://mek.example",
        );
        let old = crate::dispatch::stable_id("acme", "old key");
        let _ = runners.claim("mac", &free(0, std::slice::from_ref(&old.as_str())), Duration::ZERO).await;
        assert!(!dispatcher.stop_earlier("acme", "another key"), "a job nobody runs");
        assert!(!dispatcher.stop_earlier("other", "old key"), "another tenant's runner is none of its");
        assert!(dispatcher.stop_earlier("acme", "old key"));
        let answer = runners.claim("mac", &free(0, std::slice::from_ref(&old.as_str())), Duration::ZERO).await;
        assert_eq!(answer.stop, vec![old.clone()], "the runner is told to stop it");
        assert_eq!(answer.job, None);
        // Once it has ended it is done, and the new version's call under the new key is a job of its own.
        let _ = runners.claim("mac", &free(1, &[]), Duration::ZERO).await;
        assert!(!dispatcher.stop_earlier("acme", "old key"), "nothing runs now");
    }

    #[tokio::test(start_paused = true)]
    async fn a_keyed_runner_job_keeps_its_id_and_token_across_a_restart() {
        let board = || Arc::new(crate::board::Board::new(b"jobs".to_vec()));
        let ids = || Arc::new(mek_core::idgen::Sequence::new("job"));
        let (_, runners, _) = world();
        let first = Arc::new(RunnerDispatcher::new(runners.clone(), board(), ids(), "https://mek.example"));
        let _ = runners.claim("mac", &free(0, &[]), Duration::ZERO).await;
        let gone = {
            let first = first.clone();
            tokio::spawn(async move { first.run("acme", spec(), Some("c test")).await })
        };
        let got = runners.claim("mac", &free(1, &[]), LONG_POLL).await.job.expect("a job");
        assert_eq!(got.id, crate::dispatch::stable_id("acme", "c test"));
        let token = got.env.iter().find(|(k, _)| k == "MEK_JOB_TOKEN").map(|(_, v)| v.clone()).expect("token");
        gone.abort();
        // mek restarts with an empty board and runners; the Mac still runs the job.
        let (_, runners, _) = world();
        let board = board();
        let again = Arc::new(RunnerDispatcher::new(runners.clone(), board.clone(), ids(), "https://mek.example"));
        let _ = runners.claim("mac", &free(0, std::slice::from_ref(&got.id.as_str())), Duration::ZERO).await;
        let running = {
            let again = again.clone();
            tokio::spawn(async move { again.run("acme", spec(), Some("c test")).await })
        };
        while board.spec(&got.id).is_none() {
            tokio::task::yield_now().await;
        }
        assert!(board.known(&got.id, &token), "the job's old token opens the new board");
        assert!(board.append(&got.id, b"half a line\ntests\n"));
        let report = crate::job::Report {
            ending: crate::job::Ending::Passed,
            exit: Some(0),
            summary: "test passed".to_owned(),
            phases: crate::job::Phases { fetch_ms: 2_000, run_ms: 23_000, ..crate::job::Phases::default() },
            parts: None,
            output_base: None,
            compared: true,
        };
        assert!(board.finish(&got.id, report.clone()));
        let done = running.await.expect("join").expect("done");
        assert_eq!((done.id, done.report), (got.id, Some(report)));
        let timing = crate::dispatch::Timing {
            report_ms: 25_000,
            taken_over: Some(crate::dispatch::TakenOver::Unknown),
            ..crate::dispatch::Timing::default()
        };
        assert_eq!(done.timing, timing, "nothing says when it began: no less than its phases");
        assert_eq!(done.log, b"tests\n", "from the first whole line on, as the log's start is lost");
    }

    /// A deploy: the run is resumed before the runner, whose last claim failed, asks the new mek for the first time.
    #[tokio::test(start_paused = true)]
    async fn a_resumed_job_waits_for_its_runners_first_claim() {
        let (_, runners, _) = world();
        let board = Arc::new(crate::board::Board::new(b"jobs".to_vec()));
        let ids = Arc::new(mek_core::idgen::Sequence::new("job"));
        let dispatcher = Arc::new(RunnerDispatcher::new(runners.clone(), board.clone(), ids, "https://mek.example"));
        let id = crate::dispatch::stable_id("acme", "c test");
        let resumed = {
            let dispatcher = dispatcher.clone();
            tokio::spawn(async move { dispatcher.run("acme", spec(), Some("c test")).await })
        };
        tokio::time::sleep(Duration::from_secs(13)).await;
        assert!(!resumed.is_finished(), "it isn't refused while the Mac still runs it");
        let claim = runners.claim("mac", &free(1, std::slice::from_ref(&id.as_str())), Duration::from_secs(1)).await;
        assert_eq!(claim, Claimed::default(), "the Mac's own already");
        let report = crate::job::Report {
            ending: crate::job::Ending::Passed,
            exit: Some(0),
            summary: String::new(),
            phases: crate::job::Phases::default(),
            parts: None,
            output_base: None,
            compared: true,
        };
        assert!(board.finish(&id, report.clone()));
        assert_eq!(resumed.await.expect("joined").expect("adopted").report, Some(report.clone()));

        // With two runners, the one that has nothing to do asks first: it isn't given the other's job.
        let registry = ["busy", "idle"].map(|name| (name.to_owned(), "acme".to_owned())).to_vec();
        let two = Arc::new(Runners::new(b"secret".to_vec(), registry, Arc::new(Fake::at_unix(T0))));
        let board_of_two = Arc::new(crate::board::Board::new(b"jobs".to_vec()));
        let ids = Arc::new(mek_core::idgen::Sequence::new("job"));
        let dispatcher = RunnerDispatcher::new(two.clone(), board_of_two.clone(), ids, "https://mek.example");
        let resumed = tokio::spawn(async move { dispatcher.run("acme", spec(), Some("c test")).await });
        assert_eq!(two.claim("idle", &free(1, &[]), Duration::from_secs(5)).await, Claimed::default(), "the other may run it");
        let claim = two.claim("busy", &free(0, std::slice::from_ref(&id.as_str())), Duration::from_secs(1)).await;
        assert_eq!(claim, Claimed::default());
        assert_eq!(two.claim("idle", &free(1, &[]), Duration::from_secs(1)).await, Claimed::default(), "and does");
        assert!(board_of_two.finish(&id, report.clone()));
        assert_eq!(resumed.await.expect("joined").expect("adopted").report, Some(report));

        // A Mac that is asleep costs its first job that time, and the next ones none.
        let (_, asleep, _) = world();
        let ids = Arc::new(mek_core::idgen::Sequence::new("job"));
        let dispatcher = RunnerDispatcher::new(asleep, board, ids, "https://mek.example");
        for waited in [FIRST_CLAIM, Duration::ZERO] {
            let began = tokio::time::Instant::now();
            assert!(matches!(dispatcher.run("acme", spec(), None).await, Err(ProviderError::Refused(_))));
            assert_eq!(began.elapsed(), waited);
        }
    }

    fn spec() -> crate::job::Spec {
        crate::job::Spec {
            id: String::new(),
            function: "test".to_owned(),
            source: crate::job::Source::Tarball { url: "u".to_owned(), token: "t".to_owned(), commit: "c".to_owned() },
            workspace: String::new(),
            prepare: vec![],
            fetch: crate::fetch::Fetch::default(),
            argv: vec!["true".to_owned()],
            env: std::collections::BTreeMap::new(),
            time_limit_secs: 60,
            overlay: Vec::new(),
            git: false,
            tree: None,
            packages: None,
            network: crate::job::Network::None,
            handoff: None,
            round: 0,
            parts: Vec::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_runner_job_runs_to_its_report_and_costs_nothing() {
        let (_, runners, _) = world();
        let board = Arc::new(crate::board::Board::new(b"jobs".to_vec()));
        let ids = Arc::new(mek_core::idgen::Sequence::new("job"));
        let dispatcher = Arc::new(RunnerDispatcher::new(runners.clone(), board.clone(), ids, "https://mek.example"));
        assert!(matches!(dispatcher.run("acme", spec(), None).await, Err(ProviderError::Refused(_))), "no runner online");
        let _ = runners.claim("mac", &free(0, &[]), Duration::ZERO).await;
        let running = {
            let dispatcher = dispatcher.clone();
            tokio::spawn(async move { dispatcher.run("acme", spec(), None).await })
        };
        let got = runners.claim("mac", &free(1, &[]), LONG_POLL).await.job.expect("a job");
        let token = got.env.iter().find(|(k, _)| k == "MEK_JOB_TOKEN").map(|(_, v)| v.clone()).expect("token");
        assert!(got.env.contains(&("MEK_URL".to_owned(), "https://mek.example".to_owned())));
        assert!(board.known(&got.id, &token));
        assert_eq!(board.spec(&got.id).map(|s| s.id), Some(got.id.clone()));
        board.append(&got.id, b"ok\n");
        let report = crate::job::Report {
            ending: crate::job::Ending::Passed,
            exit: Some(0),
            summary: "test passed".to_owned(),
            phases: crate::job::Phases::default(),
            parts: None,
            output_base: None,
            compared: true,
        };
        board.finish(&got.id, report.clone());
        let done = running.await.expect("join").expect("done");
        assert_eq!((done.report, done.log, done.cost), (Some(report), b"ok\n".to_vec(), Cents(0)));
        assert!(board.spec(&got.id).is_none(), "forgotten");
    }
}
