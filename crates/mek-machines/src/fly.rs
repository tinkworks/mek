//! [`FlyProvider`]: machines on [Fly Machines](https://fly.io/docs/machines/api/), in one Fly app.
//!
//! A machine is made for one job and started at once, with the job's id in its metadata
//! (`mek_job`), `auto_destroy` on and `restart` set to `no`, as docs/design.md says ("No machine
//! lost or doubled"). Stopping it therefore removes it too. What it cost is its size's price for
//! the time between its `start` event and its `exit`, or until now while it runs: Fly bills a
//! performance machine by the second while it runs, and a machine mek starts runs once.
//!
//! A job of a repository with warm slots ([`crate::slots`]) runs on a free slot's machine instead: one made once
//! with its volume mounted at [`slots::MOUNT`], `auto_destroy` off, and stopped, not removed, after each job. Its
//! next job updates its config (the job's environment, with `skip_launch`) and starts it: no image to pull and a
//! warm build. Its cost for a job is from that job's `start` event, its last, to the `exit` after it.
//!
//! Any other job takes a free **spare** when mek keeps some (`MEK_MACHINE_SPARES`): a machine with no volume,
//! stopped between jobs like a slot's, whose host already has the machine image. A clean machine lands on any
//! host, and on one that never pulled the image it waits about 20 s for it (simee, 2026-12-19); a spare's
//! update to a newer image pulls only the changed layer, about 1 s. [`FlyProvider::prewarm`] makes the spares
//! at start and moves them to the new image, so no job waits for either. A spare's root filesystem is the
//! image's again at each start, so nothing of one job is left for the next.
//!
//! Each call is one request to `api.machines.dev`: start is a create, stop a stop, status a get
//! (which carries the events). [`FlyProvider::machines_for`] is one list call, filtered by the
//! job's id, for the sweep. The token goes in the `Authorization` header and nowhere else: it is
//! not in [`FlyProvider`]'s `Debug`, and no error carries a response body that could echo it.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeSet;
use std::future::Future;
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, header};
use mek_core::clock::SharedClock;
use serde::Deserialize;
use serde_json::json;

use crate::money::{Cents, Size};
use crate::provider::{Job, List, Listed, MachineId, Provider, ProviderError, State, Status, Wait, Work, wanted, while_wanted};
use crate::slots::{self, Slots, Taken};

/// Fly's Machines API.
pub const API: &str = "https://api.machines.dev";

/// The metadata key that names a machine's job.
pub const JOB_KEY: &str = "mek_job";

/// The most of a response mek reads from Fly; a machine with its events is a few KiB.
pub const MAX_BODY: usize = 1 << 20;

/// A request's answer: the status and the body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    /// The HTTP status.
    pub status: u16,
    /// The body.
    pub body: Bytes,
}

/// Sends a request to Fly: [`mek_client::HttpClient`], or a fake in tests. An `Err` means no answer
/// came, such as a timeout: the request may or may not have taken effect.
pub trait Http: Send + Sync {
    /// Sends `method` to `url` with `headers` and `body`.
    fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(HeaderName, HeaderValue)],
        body: Option<Bytes>,
    ) -> impl Future<Output = Result<Answer, String>> + Send;
}

impl Http for mek_client::HttpClient {
    async fn send(&self, method: Method, url: &str, headers: &[(HeaderName, HeaderValue)], body: Option<Bytes>) -> Result<Answer, String> {
        let r = mek_client::HttpClient::send(self, method, url, headers, body).await.map_err(|e| e.to_string())?;
        Ok(Answer { status: r.status.as_u16(), body: r.body })
    }
}

/// What every machine of a [`FlyProvider`] runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    /// The image, pinned by digest: `registry.fly.io/<app>@sha256:…`.
    pub image: String,
    /// The region, such as `iad`.
    pub region: String,
    /// The program the machine runs, in place of the image's own `ENTRYPOINT`; empty keeps the image's.
    /// Naming it means an image that isn't the machine image (the server's, which would serve and idle
    /// until the job's limit) fails at once instead.
    pub entrypoint: Vec<String>,
    /// The command, with `MEK_JOB` in its environment naming the job.
    pub cmd: Vec<String>,
}

/// Machines in one Fly app, with a token that may manage it.
pub struct FlyProvider<H> {
    http: H,
    clock: SharedClock,
    app: String,
    auth: HeaderValue,
    template: Template,
    api: String,
    slots: Option<std::sync::Arc<Slots>>,
    /// The spare machines, as slots with no volume of the one pool [`SPARE_POOL`].
    spares: Option<Slots>,
    /// Where a reused machine learns its job ([`FlyProvider::with_seats`]); `None`: each job updates its config.
    seats: Option<(std::sync::Arc<crate::board::Board>, String)>,
    /// One lock for each reused machine: no job starts on it while the sweep reads its label and stops it.
    gates: std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    /// The most GB of slot volumes mek keeps on Fly (`MEK_MACHINE_VOLUME_GB_MAX`); `None`: no cap.
    volume_gb_max: Option<u64>,
    /// The slots of the plan whose volume on Fly is of another size, as the reconcile at start found them: no job
    /// starts on their machine ([`FlyProvider::reconcile`]).
    wrong_size: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

mod reconcile;
pub use reconcile::Reconciled;

/// The pool every spare machine is a slot of.
pub const SPARE_POOL: &str = "mek/spare";

/// The longest a job that must have a slot ([`Wait::Always`]) waits for one, all its tries together: mek's own limit,
/// well under the 900 s a repository's own check may wait for the answer (a choice, not a measurement). Past it the job
/// gets no machine, and its check says so.
pub const SLOT_LIMIT: Duration = Duration::from_mins(5);

/// How long a job that must have a slot waits for its machine to stop, where another waits [`BUSY_WAIT_SECS`], before it
/// looks for a free slot again: under the 30 s `mek serve` gives a call to Fly, or the answer is lost.
const MUST_WAIT_SECS: u32 = 25;

/// How long a job that may take another machine waits for its slot's machine to stop.
const BUSY_WAIT_SECS: u32 = 15;

/// What a job that must have a slot waits before it tries again after a refusal, so Fly isn't asked in a loop.
const RETRY_PAUSE: Duration = Duration::from_secs(5);

/// The longest a job waits for a slot or a spare when Fly makes no new machine for now. Past it the job
/// gets no machine, and its repository's check runs it elsewhere. A choice, not a measurement: a job with no answer is
/// tried once more, and both tries together must end well before the 900 s simee's own check waits.
pub const LIMIT_WAIT: Duration = Duration::from_mins(2);

/// How often such a job asks Fly again for a new machine: another job's may have gone. Fly takes about one such call a
/// second, so jobs refused together ask at different moments ([`first_ask`]).
const LIMIT_RETRY: Duration = Duration::from_secs(30);

/// How long a job's start waits for an update to its slot or spare machine to be applied: an update to a newer
/// image pulls its changed layers, about 1 s; a host's first pull, about 20 s.
/// Under the 30 s `mek serve` gives a call to Fly, or the answer is lost.
const UPDATE_WAIT_SECS: u32 = 25;

/// How often a seated start that Fly answers 412 is made again, with a pause of [`SETTLE_PAUSE`] before each but the first.
/// Fly can call a machine stopped and still refuse its start for a moment; two jobs of tot took a clean machine and its
/// 30 s boot after one more try (checks of 2026-12-29).
const SETTLE_TRIES: u32 = 5;
/// Fly takes about one call a second of a kind for a machine.
const SETTLE_PAUSE: Duration = Duration::from_secs(1);
/// How long all those tries together may wait: they hold the machine's gate, and a job's [`SLOT_LIMIT`] has room for more
/// than one machine that never settles.
const SETTLE_LIMIT: Duration = Duration::from_secs(30);
/// How long the sweep waits for a machine it stopped: well under the 30 s `mek serve` gives a call to Fly.
const END_WAIT_SECS: u32 = 20;
/// How long a prewarm waits for a spare to have pulled the image and stopped: under the same 30 s. Past it, as when a pull
/// takes longer, the spare is free all the same. A job that finds one just made still running may wait its share of
/// [`BUSY_WAIT_SECS`] for it before it takes another machine.
const PREWARM_WAIT_SECS: u32 = 25;

/// The most spare machines mek keeps: a choice, about three runs of simee's pipeline with no slot free.
const MAX_SPARES: u8 = 32;

/// What a prewarm runs: nothing. Starting it pulls the image onto the spare's host, and it stops at once.
const PREWARM: &str = "/bin/true";

impl<H> std::fmt::Debug for FlyProvider<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlyProvider").field("app", &self.app).field("template", &self.template).finish_non_exhaustive()
    }
}

/// Why a [`FlyProvider`] can't be made. Neither says anything of the token but that it is wrong.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// An app name is lowercase letters, digits and `-`.
    #[error("not a Fly app name: {0:?}")]
    App(String),
    /// The token isn't a header value.
    #[error("the Fly token is malformed")]
    Token,
}

impl<H: Http> FlyProvider<H> {
    /// Machines in `app`, managed with `token` (a deploy token, `FlyV1 …`, or a bare one sent as
    /// `Bearer`), each made from `template`.
    pub fn new(http: H, clock: SharedClock, app: &str, token: &str, template: Template) -> Result<Self, ConfigError> {
        if !is_name(app) {
            return Err(ConfigError::App(app.to_owned()));
        }
        let token = token.trim();
        let scheme = if token.starts_with("FlyV1 ") || token.starts_with("Bearer ") { "" } else { "Bearer " };
        let mut auth = HeaderValue::from_str(&format!("{scheme}{token}")).map_err(|_| ConfigError::Token)?;
        auth.set_sensitive(true);
        Ok(FlyProvider {
            http,
            clock,
            app: app.to_owned(),
            auth,
            template,
            api: API.to_owned(),
            slots: None,
            spares: None,
            seats: None,
            gates: std::sync::Mutex::default(),
            volume_gb_max: None,
            wrong_size: std::sync::Mutex::default(),
        })
    }

    /// Keeps `count` spare machines for jobs with no slot (none when 0).
    #[must_use]
    pub fn with_spares(mut self, count: u8) -> Self {
        if count > 0 {
            let plan = slots::Plan { count: count.min(MAX_SPARES), gb: 0 };
            self.spares = Some(Slots::new(std::iter::once((SPARE_POOL.to_owned(), plan)).collect()));
        }
        self
    }

    /// Makes the spares Fly doesn't have yet and moves the stopped ones to the template's image, each by starting
    /// it on a command that does nothing: its host pulls the image now, not when a job is waiting. Best effort,
    /// once at start: a spare that can't be made or moved is left, and a job takes it or a clean machine. It holds
    /// every spare it hasn't come to and frees each as it is done, three at a time (Fly takes bursts of three calls
    /// that change a machine), so jobs get the first ones while the last still pull. Gives how many it warmed and what failed.
    pub async fn prewarm(&self) -> (u32, Vec<(String, ProviderError)>) {
        let Some(spares) = &self.spares else { return (0, Vec::new()) };
        // All of them first: one that is freed below isn't taken again.
        let held: Vec<slots::Taken> = std::iter::from_fn(|| spares.take(SPARE_POOL)).collect();
        let left = std::sync::Mutex::new(held.into_iter());
        let ended = std::sync::Mutex::new((0_u32, Vec::new()));
        let work = || async {
            loop {
                let Some(taken) = mek_core::clock::lock(&left).next() else { break };
                let name = taken.name();
                let one = self.prewarm_one(&name).await;
                if let Ok(Some(id)) = &one {
                    spares.placed(&taken, &id.0);
                }
                spares.release(&taken, false);
                let mut ended = mek_core::clock::lock(&ended);
                match one {
                    Ok(Some(_)) => ended.0 = ended.0.saturating_add(1),
                    Ok(None) => {}
                    Err(e) => ended.1.push((name, e)),
                }
            }
        };
        tokio::join!(work(), work(), work());
        ended.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Prewarms spare `name`: `Some` with its machine when it was made or moved, `None` when it is already on the
    /// image or busy.
    async fn prewarm_one(&self, name: &str) -> Result<Option<MachineId>, ProviderError> {
        let job = Job {
            id: format!("prewarm-{name}"),
            size: Size::PERFORMANCE_8X,
            time_limit: Duration::from_mins(1),
            env: Vec::new(),
            pool: None,
        };
        let mut config = self.config(&job, Some((name, None)))?;
        config["init"] = json!({ "entrypoint": [PREWARM], "cmd": [] });
        match self.slot_machine(name).await? {
            None => {
                let id = self.create(json!({ "region": self.template.region, "config": config })).await?;
                // Fly may answer before the image is there: a job that took the spare now would only wait for it.
                if let Ok(Some(m)) = self.slot_machine(name).await
                    && !m.instance_id.is_empty()
                    && m.instance_id.bytes().all(|b| b.is_ascii_alphanumeric())
                {
                    let wait = format!("/{id}/wait?state=stopped&timeout={PREWARM_WAIT_SECS}&instance_id={}", m.instance_id);
                    // It is made either way: a job that finds it busy takes another machine.
                    let _ = self.call(Method::GET, &wait, None).await;
                }
                Ok(Some(id))
            }
            // With seats, the spare gets a job's config now, so its first job needs no update: started for no job,
            // `mek job` finds no seat and ends.
            Some(m) if m.state() == State::Stopped && self.seats.is_some() => {
                let id = MachineId(m.id.clone());
                check_id(&id)?;
                let config = self.seat_config(&job, (name, None), &id.0)?;
                if seatable(&m, &config) {
                    return Ok(None);
                }
                let a = self.call(Method::POST, &format!("/{id}"), Some(json!({ "config": config, "skip_launch": true }))).await?;
                if a.status != 200 {
                    return Err(ProviderError::Failed(format!("updating spare {id} answered {}", a.status)));
                }
                if let Some((board, _)) = &self.seats {
                    board.spare(&id.0);
                }
                let a = self.start_updated(&id, &a, PREWARM_WAIT_SECS).await?;
                if a.status != 200 {
                    return Err(ProviderError::Failed(format!("starting spare {id} answered {}", a.status)));
                }
                Ok(Some(id))
            }
            Some(m) if m.state() == State::Stopped && m.image() != Some(self.template.image.as_str()) => {
                let id = MachineId(m.id.clone());
                check_id(&id)?;
                let a = self.call(Method::POST, &format!("/{id}"), Some(json!({ "config": config, "skip_launch": true }))).await?;
                if a.status != 200 {
                    return Err(ProviderError::Failed(format!("updating spare {id} answered {}", a.status)));
                }
                let a = self.start_updated(&id, &a, PREWARM_WAIT_SECS).await?;
                if a.status != 200 {
                    return Err(ProviderError::Failed(format!("starting spare {id} answered {}", a.status)));
                }
                Ok(Some(id))
            }
            Some(_) => Ok(None),
        }
    }

    /// Starts a reused machine (a slot or a spare) without a config update when its config is already what a job
    /// needs: the image, the size, the volume, and an environment with no job in it, only the machine's own token
    /// (`MEK_MACHINE_TOKEN`). `mek job` asks `board` which job it was started for (`GET /machine/seats/{id}`).
    /// Fly applies an update before it will start the machine: 2.5 s of a 3.6 s start on simee's warm slot
    /// (2026-12-19). The job's token stays out of the machine's config, where the app's readers could see it.
    #[must_use]
    pub fn with_seats(mut self, board: std::sync::Arc<crate::board::Board>, server: &str) -> Self {
        self.seats = Some((board, server.to_owned()));
        self
    }

    /// The config of reused machine `id` for `job`: [`Self::config`] with the job's id and token taken out of the
    /// environment and the machine's token and mek's address put in, so the same config serves each job after it.
    fn seat_config(&self, job: &Job, slot: (&str, Option<&str>), id: &str) -> Result<serde_json::Value, ProviderError> {
        let Some((board, server)) = &self.seats else { return self.config(job, Some(slot)) };
        let mut config = self.config(job, Some(slot))?;
        if let Some(env) = config["env"].as_object_mut() {
            for name in ["MEK_JOB", "MEK_JOB_TOKEN", "MEK_TIME_LIMIT"] {
                env.remove(name);
            }
            env.insert("MEK_URL".to_owned(), json!(server));
            env.insert("MEK_MACHINE_TOKEN".to_owned(), json!(board.machine_token(id)));
        }
        Ok(config)
    }

    /// Gives the repositories of `slots` warm slots.
    #[must_use]
    pub fn with_slots(mut self, slots: std::sync::Arc<Slots>) -> Self {
        self.slots = Some(slots);
        self
    }

    /// Makes no slot volume that would take the GB of slot volumes on Fly past `gb_max` (`MEK_MACHINE_VOLUME_GB_MAX`).
    #[must_use]
    pub fn with_volume_cap(mut self, gb_max: Option<u64>) -> Self {
        self.volume_gb_max = gb_max;
        self
    }

    /// The app's volumes that aren't being destroyed.
    async fn volumes(&self) -> Result<Vec<Volume>, ProviderError> {
        let a = self.send(Method::GET, "volumes", None).await?;
        if a.status != 200 {
            return Err(ProviderError::Failed(format!("listing volumes answered {}", a.status)));
        }
        let list: Vec<Volume> = parse(&a.body)?;
        Ok(list.into_iter().filter(|v| !v.state.contains("destroy")).collect())
    }

    /// Sends to `base` instead of [`API`], for a fake Fly.
    #[must_use]
    pub fn with_api(mut self, base: &str) -> Self {
        base.trim_end_matches('/').clone_into(&mut self.api);
        self
    }

    /// The app's machines that were made for `job_id`, destroyed ones included: what the sweep
    /// asks for a booking that names no machine.
    pub async fn machines_for(&self, job_id: &str) -> Result<Vec<MachineId>, ProviderError> {
        if !is_job_id(job_id) {
            return Err(ProviderError::Refused(format!("not a job id: {job_id:?}")));
        }
        let path = format!("?include_deleted=true&metadata.{JOB_KEY}={job_id}");
        let a = self.call(Method::GET, &path, None).await?;
        if a.status != 200 {
            return Err(ProviderError::Failed(format!("listing machines answered {}", a.status)));
        }
        let list: Vec<Machine> = parse(&a.body)?;
        Ok(list.into_iter().filter(|m| m.metadata(JOB_KEY) == Some(job_id)).map(|m| MachineId(m.id)).collect())
    }

    async fn call(&self, method: Method, path: &str, body: Option<serde_json::Value>) -> Result<Answer, ProviderError> {
        self.send(method, &format!("machines{path}"), body).await
    }

    async fn send(&self, method: Method, path: &str, body: Option<serde_json::Value>) -> Result<Answer, ProviderError> {
        let url = format!("{}/v1/apps/{}/{path}", self.api, self.app);
        let mut headers = vec![(header::AUTHORIZATION, self.auth.clone())];
        let body = match body {
            Some(v) => {
                headers.push((header::CONTENT_TYPE, HeaderValue::from_static("application/json")));
                Some(Bytes::from(v.to_string()))
            }
            None => None,
        };
        let what = step_name(&method, path);
        let began = self.clock.now();
        let sent = self.http.send(method, &url, &headers, body).await.map_err(ProviderError::Failed);
        crate::provider::note_step(what, u64::try_from(self.clock.now().saturating_duration_since(began).as_millis()).unwrap_or(u64::MAX));
        sent
    }

    /// Machine `id`'s lock ([`FlyProvider::gates`]).
    fn gate(&self, id: &MachineId) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        mek_core::clock::lock(&self.gates).entry(id.0.clone()).or_default().clone()
    }

    /// Frees the slot or the spare whose machine is `id`.
    fn free(&self, id: &MachineId) {
        if let Some((slots, taken)) = self.slots.as_ref().and_then(|s| Some((s, s.of_machine(&id.0)?))) {
            slots.release(&taken, false);
        }
        if let Some((spares, taken)) = self.spares.as_ref().and_then(|s| Some((s, s.of_machine(&id.0)?))) {
            spares.release(&taken, false);
        }
    }

    /// What `m` is doing about `job`.
    fn work(&self, m: &Machine, job: &str) -> Result<Work, ProviderError> {
        let state = m.state();
        // The seat is taken before the start, and the label can fail to go on (`start_seated`).
        let seat = self.seats.as_ref().and_then(|(board, _)| board.seat_of(&m.id));
        if m.metadata(JOB_KEY) != Some(job) || seat.is_some_and(|seat| seat != job) {
            return Ok(Work::Another { running: state != State::Stopped });
        }
        if state != State::Stopped {
            return Ok(Work::Going { stopping: state == State::Stopping });
        }
        Ok(Work::Over { cost: self.cost_so_far(m)?, stopped: false })
    }

    /// What `m`'s last run has cost by now; final once it is stopped.
    fn cost_so_far(&self, m: &Machine) -> Result<Cents, ProviderError> {
        let now = u64::try_from(self.clock.unix().as_millis()).unwrap_or(u64::MAX);
        let size = m.size().ok_or_else(|| ProviderError::Failed(format!("machine {} is of a size mek has no price for", m.id)))?;
        Ok(m.cost(size, m.state(), now))
    }

    async fn get(&self, id: &MachineId) -> Result<Machine, ProviderError> {
        check_id(id)?;
        let a = self.call(Method::GET, &format!("/{id}"), None).await?;
        match a.status {
            200 => parse(&a.body),
            404 => Err(ProviderError::Unknown(id.clone())),
            s => Err(ProviderError::Failed(format!("getting machine {id} answered {s}"))),
        }
    }

    fn create_body(&self, job: &Job, slot: Option<(&str, Option<&str>)>) -> Result<serde_json::Value, ProviderError> {
        Ok(json!({ "region": self.template.region, "config": self.config(job, slot)? }))
    }

    /// A machine's whole config for `job`; on a slot (its name and volume id), kept between jobs, with the volume
    /// mounted when it has one (a spare has none).
    fn config(&self, job: &Job, slot: Option<(&str, Option<&str>)>) -> Result<serde_json::Value, ProviderError> {
        let guest = guest(job.size).ok_or_else(|| ProviderError::Refused(format!("no Fly size {}", job.size.name)))?;
        let mut env = serde_json::Map::new();
        for (name, value) in &job.env {
            env.insert(name.clone(), json!(value));
        }
        env.insert("MEK_JOB".to_owned(), json!(job.id));
        env.insert("MEK_TIME_LIMIT".to_owned(), json!(job.time_limit.as_secs().to_string()));
        let mut config = json!({
            "image": self.template.image,
            "guest": guest,
            "auto_destroy": true,
            "restart": { "policy": "no" },
            "metadata": { JOB_KEY: job.id },
            "env": env,
            "init": { "cmd": self.template.cmd },
        });
        if !self.template.entrypoint.is_empty() {
            config["init"]["entrypoint"] = json!(self.template.entrypoint);
        }
        if let Some((name, volume)) = slot {
            config["auto_destroy"] = json!(false);
            config["metadata"][slots::SLOT_KEY] = json!(name);
            // An update replaces the metadata, so what is known of the slot's output base goes on again.
            if let Some(holds) = self.output_base_of(job, name) {
                config["metadata"][slots::BAZEL_KEY] = json!(label_of(holds));
            }
            if let Some(volume) = volume {
                config["env"]["MEK_JOB_CACHE"] = json!(slots::MOUNT);
                if let Some((_, n)) = slots::parse_name(name) {
                    config["env"][slots::SLOT_ENV] = json!(n.to_string());
                }
                config["mounts"] = json!([{ "volume": volume, "path": slots::MOUNT }]);
            }
        }
        Ok(config)
    }

    /// Whether slot `name` holds Bazel's output base once `job` has started on it; `None` when that isn't known.
    fn output_base_of(&self, job: &Job, name: &str) -> Option<bool> {
        let slots = self.slots.as_ref()?;
        let (_, n) = slots::parse_name(name)?;
        let repo = slots.plans().keys().find(|repo| slots::name(repo, n) == name)?;
        let pool = job.pool.as_ref();
        if pool.is_some_and(|p| slots::is_bazel(&p.kind)) {
            return Some(true);
        }
        slots.holds_bazel(repo, n)
    }

    /// Makes a machine from `body` and starts it.
    async fn create(&self, body: serde_json::Value) -> Result<MachineId, ProviderError> {
        let a = self.call(Method::POST, "", Some(body)).await?;
        match a.status {
            200 | 201 => {
                let m: Machine = parse(&a.body)?;
                let id = MachineId(m.id);
                check_id(&id).map_err(|_| ProviderError::Failed("Fly answered an odd machine id".to_owned()))?;
                Ok(id)
            }
            // A gateway that timed out or an error of Fly's own may have made the machine.
            s if s >= 500 || s == 408 => Err(ProviderError::Failed(format!("creating a machine answered {s}{}", reason(&a.body)))),
            s => Err(ProviderError::Refused(format!("creating a machine answered {s}{}", reason(&a.body)))),
        }
    }

    /// A slot for `job`'s pool, waiting as its [`Wait`] says; `None` when it gets none and takes another machine.
    ///
    /// # Errors
    /// [`ProviderError::Refused`] when a job that must have a slot ([`Wait::Always`]) has waited until `deadline`:
    /// nothing was started.
    /// It never takes a slot in `skip` ([`Slots::take_for_except`]).
    async fn take_slot(
        &self,
        job: &Job,
        deadline: Option<tokio::time::Instant>,
        skip: &BTreeSet<u8>,
    ) -> Result<Option<Taken>, ProviderError> {
        let Some((slots, pool)) = self.slots.as_ref().zip(job.pool.as_ref()) else { return Ok(None) };
        wanted()?;
        if let Some(taken) = slots.take_for_except(&pool.repo, &pool.kind, skip) {
            slots.acquired(&pool.repo, Duration::ZERO);
            return Ok(Some(taken));
        }
        let began = self.clock.now();
        let taken = match pool.wait {
            Wait::Never => return Ok(None),
            Wait::For(cap) => {
                // As long as a slot has usually taken to come, and a second more (`Slots::patience`).
                let patience = slots.patience(&pool.repo, cap);
                tracing::info!(job = %job.id, ?patience, "every slot is busy; waiting for one, then a clean machine");
                let waiting = tokio::time::timeout(patience, slots.take_waiting_except(&pool.repo, &pool.kind, skip));
                while_wanted(waiting).await?.ok().flatten()
            }
            Wait::Always => {
                tracing::info!(job = %job.id, "every slot is busy; waiting for one");
                let waiting = slots.take_waiting_except(&pool.repo, &pool.kind, skip);
                match deadline {
                    Some(deadline) => while_wanted(tokio::time::timeout_at(deadline, waiting)).await?.map_err(|_| no_slot_came())?,
                    None => while_wanted(waiting).await?,
                }
            }
        };
        if taken.is_some() {
            slots.acquired(&pool.repo, self.clock.now().saturating_duration_since(began));
        }
        Ok(taken)
    }

    /// Runs `job` on `taken`'s machine: the one mek knows, else the one named for it, else a new one on the
    /// slot's volume. Refused, and nothing started, when it can't: the job then gets a clean machine. A machine that
    /// still runs is waited for `busy_secs`, not at all when 0, and is then [`ProviderError::NotStopped`]: nothing was
    /// started either.
    async fn start_slot(&self, job: &Job, taken: &Taken, busy_secs: u32) -> Result<MachineId, ProviderError> {
        let name = taken.name();
        let known = match &taken.machine {
            Some(id) => match self.get(&MachineId(id.clone())).await {
                Ok(m) => Some(m),
                Err(ProviderError::Unknown(_)) => None,
                Err(e) => return Err(refused(e)),
            },
            None => None,
        };
        let found = match known {
            Some(m) => Some(m),
            None => self.slot_machine(&name).await.map_err(refused)?,
        };
        let Some(m) = found else {
            wanted()?;
            if taken.gb == 0 {
                return self.create(self.create_body(job, Some((&name, None)))?).await;
            }
            let volume = self.slot_volume(&name, taken.gb, job.size).await.map_err(refused)?;
            wanted()?;
            return self.create(self.create_body(job, Some((&name, Some(&volume))))?).await;
        };
        let id = MachineId(m.id.clone());
        check_id(&id).map_err(refused)?;
        // A job placed before this mek read the slots' machines: what the machine says stands, not nothing.
        if let Some((slots, holds)) = self.slots.as_ref().zip(m.output_base()) {
            slots.restore(&taken.repo, taken.n, holds);
        }
        let volume = match taken.gb {
            0 => None,
            _ => Some(m.volume().ok_or_else(|| ProviderError::Refused(format!("slot machine {id} has no volume")))?.to_owned()),
        };
        if volume.is_some() && mek_core::clock::lock(&self.wrong_size).contains(&name) {
            tracing::warn!(slot = %name, machine = %id, "the slot's machine is on a volume that isn't the plan's size: no job on it until mek's next start replaces it");
            return Err(ProviderError::Refused(format!("slot {name}'s volume isn't the plan's size")));
        }
        if m.state() != State::Stopped {
            // The last job's machine stops once `mek job` has sent its report: wait for it, a little.
            if busy_secs == 0 {
                return Err(ProviderError::NotStopped(id));
            }
            let began = self.clock.now();
            let wait = format!("/{id}/wait?state=stopped&timeout={busy_secs}&instance_id={}", m.instance_id);
            // A job nobody wants any more leaves the machine as one that still runs, so the next job waits for it in turn.
            let waited = while_wanted(self.call(Method::GET, &wait, None)).await.map_err(|_| ProviderError::NotStopped(id.clone()))?;
            let waited_ms = u64::try_from(self.clock.now().saturating_duration_since(began).as_millis()).unwrap_or(u64::MAX);
            let status = waited.as_ref().map_or(0, |a| a.status);
            if status != 200 {
                tracing::warn!(job = %job.id, slot = %name, machine = %id, state = ?m.state, waited_ms, status, "the slot's machine was still running");
                return Err(ProviderError::NotStopped(id));
            }
            tracing::info!(job = %job.id, slot = %name, machine = %id, state = ?m.state, waited_ms, "waited for the slot's machine to stop");
        }
        // To the end of the start: the sweep doesn't stop this machine for its last job while this one begins.
        // A sweep's stop can hold it for minutes when Fly hangs: the slot is busy, then.
        let gate = self.gate(&id);
        let _gate = match gate.clone().try_lock_owned() {
            Ok(held) => held,
            Err(_) => tokio::time::timeout(Duration::from_secs(u64::from(BUSY_WAIT_SECS)), gate.lock_owned())
                .await
                .map_err(|_| ProviderError::Refused(format!("slot machine {id} is being stopped")))?,
        };
        wanted()?;
        let mut config = self.config(job, Some((&name, volume.as_deref())))?;
        if let Some((board, _)) = &self.seats {
            config = self.seat_config(job, (&name, volume.as_deref()), &id.0)?;
            // Before the start: the machine's first question has its answer.
            board.seat(&id.0, &job.id);
            if seatable(&m, &config) {
                let started = self.start_seated(&id, &m.instance_id, job).await?;
                // Before the job ends, which may be in a later mek: this start updates no config. After the job's label,
                // never beside it: both write the machine's metadata.
                if config["metadata"][slots::BAZEL_KEY] == label_of(true) && m.output_base() != Some(true) {
                    self.record_output_base(&id, true).await;
                }
                return Ok(started);
            }
        }
        let update = json!({ "config": config, "skip_launch": true });
        // With `skip_launch`, an update that got no answer started nothing.
        let a = self.call(Method::POST, &format!("/{id}"), Some(update)).await.map_err(refused)?;
        if a.status != 200 {
            return Err(ProviderError::Refused(format!("updating slot machine {id} answered {}", a.status)));
        }
        let a = self.start_updated(&id, &a, UPDATE_WAIT_SECS).await?;
        match a.status {
            200 => Ok(id),
            s if s >= 500 || s == 408 => Err(ProviderError::Failed(format!("starting slot machine {id} answered {s}"))),
            s => Err(ProviderError::Refused(format!("starting slot machine {id} answered {s}"))),
        }
    }

    /// Starts `job` on `taken`, a slot or a spare of `pool`. `None`, and it is free again, when that was refused: nothing
    /// was started.
    async fn start_reused(&self, job: &Job, pool: &Slots, taken: &Taken) -> Result<Option<MachineId>, ProviderError> {
        match self.start_slot(job, taken, BUSY_WAIT_SECS).await {
            Ok(id) => {
                pool.placed(taken, &id.0);
                tracing::info!(job = %job.id, pool = %taken.repo, slot = %taken.name(), machine = %id, "placed on a reused machine");
                Ok(Some(id))
            }
            Err(e @ (ProviderError::Refused(_) | ProviderError::Unknown(_) | ProviderError::NotStopped(_))) => {
                tracing::warn!(job = %job.id, pool = %taken.repo, slot = %taken.name(), error = %e, "the reused machine didn't start");
                pool.release(taken, !matches!(e, ProviderError::NotStopped(_)));
                Ok(None)
            }
            Err(e) => {
                pool.release(taken, true);
                Err(e)
            }
        }
    }

    /// Starts `job` on a spare that has stopped, else on one whose last job here has just ended, once it stops. Spares are
    /// all alike, so none is waited for while another is ready, and [`BUSY_WAIT_SECS`] is for all of them together. One that runs and had no job of this mek's works for a job
    /// of the mek before, or is being made ready by it, for who knows how long: it is left. `None` when no spare started
    /// it; `tried` then has those that can't for now, and not those that still stop. Refused when nobody wants the job any more.
    async fn start_spare(&self, job: &Job, tried: &mut BTreeSet<u8>) -> Result<Option<MachineId>, ProviderError> {
        let Some(spares) = &self.spares else { return Ok(None) };
        let (mut looked, mut stopping) = (BTreeSet::new(), Vec::new());
        while let Some(taken) = spares.take_for_except(SPARE_POOL, "", &looked) {
            looked.insert(taken.n);
            match self.on_spare(job, spares, &taken, 0).await {
                Ok(id) => return Ok(Some(id)),
                Err(ProviderError::NotStopped(_)) if taken.machine.is_some() => stopping.push(taken.n),
                Err(ProviderError::NotStopped(_)) => _ = tried.insert(taken.n),
                Err(ProviderError::Refused(_) | ProviderError::Unknown(_)) => {
                    tried.insert(taken.n);
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
        // Each gets its share of what is left of one wait; one that another job holds by now leaves its share to the rest.
        // Then one more look at each with no wait: another may have stopped since its share ended, or come free.
        let (mut left, mut more) = (BUSY_WAIT_SECS, u32::try_from(stopping.len()).unwrap_or(u32::MAX));
        let looks = stopping.iter().map(|n| (*n, true)).chain(stopping.iter().map(|n| (*n, false)));
        for (n, waits) in looks {
            let share = if waits { left.div_ceil(more.max(1)) } else { 0 };
            more = more.saturating_sub(1);
            let Some(taken) = spares.hold(SPARE_POOL, n) else { continue };
            match self.on_spare(job, spares, &taken, share).await {
                Ok(id) => return Ok(Some(id)),
                Err(ProviderError::NotStopped(_)) => {
                    wanted()?;
                    left = left.saturating_sub(share);
                }
                Err(ProviderError::Refused(_) | ProviderError::Unknown(_)) => {
                    tried.insert(n);
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    /// [`FlyProvider::start_slot`] on spare `taken`, which is free again when that fails.
    async fn on_spare(&self, job: &Job, spares: &Slots, taken: &Taken, busy_secs: u32) -> Result<MachineId, ProviderError> {
        let started = self.start_slot(job, taken, busy_secs).await;
        match &started {
            Ok(id) => {
                spares.placed(taken, &id.0);
                tracing::info!(job = %job.id, slot = %taken.name(), machine = %id, "placed on a spare");
            }
            Err(ProviderError::NotStopped(_)) => spares.release(taken, false),
            Err(e) => {
                tracing::warn!(job = %job.id, slot = %taken.name(), error = %e, "the spare didn't start");
                spares.release(taken, true);
            }
        }
        started
    }

    /// Starts `job` on a new machine of its own.
    async fn start_clean(&self, job: &Job) -> Result<MachineId, ProviderError> {
        wanted()?;
        let id = self.create(self.create_body(job, None)?).await?;
        tracing::info!(job = %job.id, machine = %id, "placed on a clean machine");
        Ok(id)
    }

    /// Starts `job` when Fly has just refused it a new machine for now ([`none_for_now`]): on the first of its
    /// repository's slots (none in `wrong`) or the spares to come free, or on a new machine once Fly makes one.
    /// `tried` has the slots and the spares that were refused already: each waits for the next ask. `refusal`, Fly's
    /// own, when nothing came in [`LIMIT_WAIT`].
    async fn start_later(
        &self,
        job: &Job,
        wrong: &BTreeSet<u8>,
        tried: (BTreeSet<u8>, BTreeSet<u8>),
        refusal: ProviderError,
    ) -> Result<MachineId, ProviderError> {
        tracing::warn!(job = %job.id, error = %refusal, "Fly makes no machine for now: waiting for a slot, a spare or another machine's end");
        let slot = self.slots.as_ref().zip(job.pool.as_ref());
        let (mut slots_tried, mut spares_tried) = tried;
        // Only the waits end at the deadline, never a start: one given up on halfway may be running the job.
        let began = tokio::time::Instant::now();
        let deadline = began.checked_add(LIMIT_WAIT).unwrap_or(began);
        let mut ask = began.checked_add(first_ask(&job.id)).unwrap_or(began);
        loop {
            // `None` from `take_waiting_except` is a repository with no slots: no wait, so it never comes.
            let a_slot = async {
                match slot {
                    Some((slots, pool)) => {
                        slots.take_waiting_except(&pool.repo, &pool.kind, &slots_tried).await.map(|taken| (&**slots, taken))
                    }
                    None => None,
                }
            };
            let a_spare = async {
                match &self.spares {
                    Some(spares) => spares.take_waiting_except(SPARE_POOL, "", &spares_tried).await.map(|taken| (spares, taken)),
                    None => None,
                }
            };
            let came = while_wanted(async {
                tokio::select! {
                    biased;
                    () = tokio::time::sleep_until(ask) => None,
                    Some(came) = a_slot => Some(came),
                    Some(came) = a_spare => Some(came),
                }
            })
            .await?;
            if let Some((pool, taken)) = came {
                if let Some(id) = self.start_reused(job, pool, &taken).await? {
                    return Ok(id);
                }
                if taken.repo == SPARE_POOL {
                    spares_tried.insert(taken.n)
                } else {
                    slots_tried.insert(taken.n)
                };
                continue;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(refusal);
            }
            match self.start_clean(job).await {
                // Any refusal made nothing, one for too many requests too.
                Err(ProviderError::Refused(_)) => {}
                done => return done,
            }
            ask = tokio::time::Instant::now().checked_add(LIMIT_RETRY).unwrap_or(deadline).min(deadline);
            slots_tried.clone_from(wrong);
            spares_tried.clear();
        }
    }

    /// Starts reused machine `id`, whose config is already the job's, with no update: the job's label goes on with
    /// Fly's metadata call, which neither updates nor restarts the machine, at the same time as the start. A label
    /// that didn't go on is only logged: the machine runs its job, and this mek's sweep knows its seat. Another mek's
    /// doesn't, but leaves a reused machine alone while an open booking names it, or has no machine yet.
    ///
    /// Fly can answer 412 to a start just after the last job's stop, while that stop is still settling (seen on a
    /// spare at 12:45 UTC on 2026-12-19): then it waits up to [`UPDATE_WAIT_SECS`] for `instance` to be stopped and
    /// starts it again, at most [`SETTLE_TRIES`] times and for [`SETTLE_LIMIT`].
    async fn start_seated(&self, id: &MachineId, instance: &str, job: &Job) -> Result<MachineId, ProviderError> {
        let (label_path, start_path) = (format!("/{id}/metadata/{JOB_KEY}"), format!("/{id}/start"));
        let label = self.call(Method::POST, &label_path, Some(json!({ "value": job.id })));
        let start = self.call(Method::POST, &start_path, None);
        let (labeled, started) = tokio::join!(label, start);
        match labeled {
            Ok(a) if (200..300).contains(&a.status) => {}
            Ok(a) => tracing::warn!(machine = %id, job = %job.id, status = a.status, "the job's label didn't go on the machine"),
            Err(e) => tracing::warn!(machine = %id, job = %job.id, error = %e, "the job's label didn't go on the machine"),
        }
        // No answer is no refusal: the job may be running here.
        let mut a = started?;
        let waitable = !instance.is_empty() && instance.bytes().all(|b| b.is_ascii_alphanumeric());
        let began = tokio::time::Instant::now();
        for again in 0..SETTLE_TRIES {
            if a.status != 412 || !waitable {
                break;
            }
            if again > 0 {
                tokio::time::sleep(SETTLE_PAUSE).await;
            }
            let left = SETTLE_LIMIT.saturating_sub(began.elapsed()).as_secs().min(u64::from(UPDATE_WAIT_SECS));
            if left == 0 {
                break;
            }
            let wait = format!("/{id}/wait?state=stopped&timeout={left}&instance_id={instance}");
            if !matches!(while_wanted(self.call(Method::GET, &wait, None)).await, Ok(Ok(w)) if w.status == 200) {
                break;
            }
            tracing::info!(machine = %id, job = %job.id, again, "a start answered 412; started again once stopped");
            a = self.call(Method::POST, &start_path, None).await?;
        }
        match a.status {
            200 => Ok(id.clone()),
            s if s >= 500 || s == 408 => Err(ProviderError::Failed(format!("starting slot machine {id} answered {s}"))),
            s => Err(ProviderError::Refused(format!("starting slot machine {id} answered {s}"))),
        }
    }

    /// Puts on machine `id` whether its slot holds Bazel's output base. One that didn't go on is only logged: a later
    /// mek then places its jobs without knowing.
    async fn record_output_base(&self, id: &MachineId, holds: bool) {
        let path = format!("/{id}/metadata/{}", slots::BAZEL_KEY);
        match self.call(Method::POST, &path, Some(json!({ "value": label_of(holds) }))).await {
            Ok(a) if (200..300).contains(&a.status) => {}
            Ok(a) => tracing::warn!(machine = %id, status = a.status, "what the slot holds didn't go on the machine"),
            Err(e) => tracing::warn!(machine = %id, error = %e, "what the slot holds didn't go on the machine"),
        }
    }

    /// Starts machine `id` after an update that answered `updated`. Fly answers 412 to a start while the update
    /// is still being applied (a new image is pulled then, which takes seconds): this waits up to `timeout_secs`
    /// for the updated machine to be stopped, by its new instance id, and starts it once more.
    async fn start_updated(&self, id: &MachineId, updated: &Answer, timeout_secs: u32) -> Result<Answer, ProviderError> {
        let start = format!("/{id}/start");
        let a = self.call(Method::POST, &start, None).await?;
        if a.status != 412 {
            return Ok(a);
        }
        let Ok(m) = parse::<Machine>(&updated.body) else { return Ok(a) };
        if m.instance_id.is_empty() || !m.instance_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Ok(a);
        }
        let wait = format!("/{id}/wait?state=stopped&timeout={timeout_secs}&instance_id={}", m.instance_id);
        // No answer to the wait started nothing: the start's 412 stands. So it does once nobody wants the job.
        match while_wanted(self.call(Method::GET, &wait, None)).await {
            Ok(Ok(w)) if w.status == 200 => {}
            _ => return Ok(a),
        }
        self.call(Method::POST, &start, None).await
    }

    /// The machine named for slot `name`, if Fly has one that isn't destroyed.
    async fn slot_machine(&self, name: &str) -> Result<Option<Machine>, ProviderError> {
        let a = self.call(Method::GET, &format!("?metadata.{}={name}", slots::SLOT_KEY), None).await?;
        if a.status != 200 {
            return Err(ProviderError::Failed(format!("listing machines answered {}", a.status)));
        }
        let list: Vec<Machine> = parse(&a.body)?;
        Ok(list.into_iter().find(|m| m.metadata(slots::SLOT_KEY) == Some(name) && m.state != "destroyed" && m.state != "destroying"))
    }

    /// The id of slot `name`'s volume, made now if Fly has none: in the template's region, placed for `size`,
    /// with no snapshots (what it holds is a cache). Refused when Fly's is of another size than the plan's `gb`, which
    /// the reconcile at start replaces ([`FlyProvider::reconcile`]), or when a new one would pass the cap.
    async fn slot_volume(&self, name: &str, gb: u32, size: Size) -> Result<String, ProviderError> {
        let named = slots::volume(name);
        let list = self.volumes().await?;
        if let Some(v) = list.iter().find(|v| v.name == named) {
            if v.size_gb != gb {
                tracing::warn!(slot = name, volume = %v.id, size_gb = v.size_gb, plan_gb = gb, "the slot's volume isn't the plan's size: no job on it until mek's next start replaces it");
                // So a job that must have a slot takes another rather than this one again (`Provider::start`).
                mek_core::clock::lock(&self.wrong_size).insert(name.to_owned());
                return Err(ProviderError::Refused(format!("slot volume {} isn't the plan's size", v.id)));
            }
            return Ok(v.id.clone());
        }
        if let Some(max) = self.volume_gb_max {
            let kept =
                list.iter().filter(|v| slots::of_volume(&v.name).is_some()).map(|v| u64::from(v.size_gb)).fold(0, u64::saturating_add);
            if kept.saturating_add(u64::from(gb)) > max {
                tracing::warn!(
                    slot = name,
                    kept_gb = kept,
                    gb,
                    max_gb = max,
                    "a new slot volume would pass MEK_MACHINE_VOLUME_GB_MAX: not made"
                );
                // Not the sizes, which are in the log: with Fly's price they are what the volumes cost (#560).
                return Err(ProviderError::Refused("a new slot volume would pass mek's cap on volumes".to_owned()));
            }
        }
        let compute = guest(size).ok_or_else(|| ProviderError::Refused(format!("no Fly size {}", size.name)))?;
        let body = json!({
            "name": named,
            "region": self.template.region,
            "size_gb": gb,
            "encrypted": true,
            "require_unique_zone": false,
            "auto_backup_enabled": false,
            "compute": compute,
        });
        wanted()?;
        let a = self.send(Method::POST, "volumes", Some(body)).await?;
        match a.status {
            200 | 201 => Ok(parse::<Volume>(&a.body)?.id),
            s => Err(ProviderError::Failed(format!("creating a volume answered {s}"))),
        }
    }
}

impl<H: Http> Provider for FlyProvider<H> {
    fn note_output_base(&self, machine: &MachineId, holds: bool) {
        if let Some(slots) = &self.slots {
            slots.note(&machine.0, holds);
        }
    }

    fn keeps_volume(&self, machine: &MachineId) -> bool {
        self.slots.as_ref().is_some_and(|slots| slots.of_machine(&machine.0).is_some())
    }

    async fn start(&self, job: &Job) -> Result<MachineId, ProviderError> {
        if !is_job_id(&job.id) {
            return Err(ProviderError::Refused(format!("not a job id: {:?}", job.id)));
        }
        // A job that must have a slot never takes a spare or a clean machine, whatever the slot's refusal: it goes
        // back to waiting for a slot, until `deadline`. A start that got no answer may be running the job, and is
        // no refusal: that error is returned as it is.
        let must = matches!(job.pool.as_ref().map(|p| p.wait), Some(Wait::Always)) && self.slots.is_some();
        let deadline = must.then(|| tokio::time::Instant::now().checked_add(SLOT_LIMIT)).flatten();
        // The slots refused for a volume of another size: none of this job's tries takes them again. And those
        // refused since the last pause: another free slot is tried before a pause, a spare or a clean machine.
        let mut wrong = BTreeSet::new();
        let mut tried = BTreeSet::new();
        let mut spares_tried = BTreeSet::new();
        let mut next = self.take_slot(job, deadline, &wrong).await?;
        while let Some(taken) = next
            && let Some(slots) = self.slots.as_ref()
        {
            match self.start_slot(job, &taken, if must { MUST_WAIT_SECS } else { BUSY_WAIT_SECS }).await {
                Ok(id) => {
                    slots.placed(&taken, &id.0);
                    tracing::info!(job = %job.id, slot = %taken.name(), machine = %id, "placed on a slot");
                    return Ok(id);
                }
                // Nothing started: a spare, else a clean machine; for a job that must have a slot, another try.
                Err(e @ (ProviderError::Refused(_) | ProviderError::Unknown(_) | ProviderError::NotStopped(_))) => {
                    tracing::warn!(job = %job.id, slot = %taken.name(), error = %e, "the slot's machine didn't start");
                    slots.release(&taken, !matches!(e, ProviderError::NotStopped(_)));
                    if mek_core::clock::lock(&self.wrong_size).contains(&taken.name()) {
                        wrong.insert(taken.n);
                    }
                    wanted()?;
                    tried.insert(taken.n);
                    let other = job.pool.as_ref().and_then(|pool| slots.take_for_except(&pool.repo, &pool.kind, &tried));
                    if other.is_some() {
                        next = other;
                        continue;
                    }
                    let Some(deadline) = deadline else { break };
                    match tokio::time::Instant::now().checked_add(RETRY_PAUSE) {
                        Some(pause) if pause < deadline => tokio::time::sleep_until(pause).await,
                        _ => return Err(no_slot_came()),
                    }
                    tried.clone_from(&wrong);
                    next = self.take_slot(job, Some(deadline), &wrong).await?;
                }
                Err(e) => {
                    slots.release(&taken, true);
                    return Err(e);
                }
            }
        }
        if let Some(id) = self.start_spare(job, &mut spares_tried).await? {
            return Ok(id);
        }
        match self.start_clean(job).await {
            Err(e) if none_for_now(&e) => {
                tried.extend(&wrong);
                self.start_later(job, &wrong, (tried, spares_tried), e).await
            }
            done => done,
        }
    }

    async fn stop(&self, id: &MachineId) -> Result<(), ProviderError> {
        check_id(id)?;
        // A slot's machine stops itself after its job; the slot is free for the next one, which waits for it.
        let record = self.slots.as_ref().and_then(|s| s.to_record(&id.0));
        self.free(id);
        let path = format!("/{id}/stop");
        let stop = self.call(Method::POST, &path, None);
        let recorded = async {
            if let Some(holds) = record {
                self.record_output_base(id, holds).await;
            }
        };
        let (a, ()) = tokio::join!(stop, recorded);
        let a = a?;
        match a.status {
            200 => Ok(()),
            404 => Err(ProviderError::Unknown(id.clone())),
            // Fly refuses to stop a machine that isn't running: if it is stopped or gone, so be it.
            s => match self.get(id).await?.state() {
                State::Stopped => Ok(()),
                _ => Err(ProviderError::Failed(format!("stopping machine {id} answered {s}"))),
            },
        }
    }

    async fn status(&self, id: &MachineId) -> Result<Status, ProviderError> {
        let m = self.get(id).await?;
        Ok(Status { state: m.state(), cost: self.cost_so_far(&m)? })
    }
}

impl<H: Http> List for FlyProvider<H> {
    /// One list call: the app's machines that aren't destroyed, each with its `mek_job` if it has one.
    async fn list(&self) -> Result<Vec<Listed>, ProviderError> {
        let a = self.call(Method::GET, "", None).await?;
        if a.status != 200 {
            return Err(ProviderError::Failed(format!("listing machines answered {}", a.status)));
        }
        let list: Vec<Machine> = parse(&a.body)?;
        let listed = list.into_iter().map(|m| {
            let job = m.metadata(JOB_KEY).map(str::to_owned);
            Listed { state: m.state(), reused: m.metadata(slots::SLOT_KEY).is_some(), job, id: MachineId(m.id) }
        });
        Ok(listed.collect())
    }

    async fn made_for(&self, job: &str) -> Result<Vec<MachineId>, ProviderError> {
        self.machines_for(job).await
    }

    async fn look(&self, id: &MachineId, job: &str) -> Result<Work, ProviderError> {
        self.work(&self.get(id).await?, job)
    }

    /// A get, then for a machine that still works for `job` a stop, one wait of `END_WAIT_SECS` and another get.
    /// It doesn't free the machine's slot: if one is held here, it is for a job that waits for this machine to stop.
    async fn end(&self, id: &MachineId, job: &str) -> Result<Work, ProviderError> {
        check_id(id)?;
        let _gate = self.gate(id).lock_owned().await;
        let m = self.get(id).await?;
        let work = self.work(&m, job)?;
        if !matches!(work, Work::Going { .. }) {
            return Ok(work);
        }
        // If Fly forgets the machine once it has stopped, this is its cost, to a moment before.
        let so_far = Work::Over { cost: self.cost_so_far(&m)?, stopped: true };
        // Whatever it answers, the get below says what came of it.
        self.call(Method::POST, &format!("/{id}/stop"), None).await?;
        // One made for a single job removes itself as it stops.
        let state = if m.metadata(slots::SLOT_KEY).is_some() { "stopped" } else { "destroyed" };
        let mut wait = format!("/{id}/wait?state={state}&timeout={END_WAIT_SECS}");
        if !m.instance_id.is_empty() && m.instance_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            wait.push_str("&instance_id=");
            wait.push_str(&m.instance_id);
        }
        let _ = self.call(Method::GET, &wait, None).await;
        match self.get(id).await {
            Ok(m) if m.state() == State::Stopped => Ok(Work::Over { cost: self.cost_so_far(&m)?, stopped: true }),
            Ok(_) => Err(ProviderError::NotStopped(id.clone())),
            Err(ProviderError::Unknown(_)) => Ok(so_far),
            Err(e) => Err(e),
        }
    }

    /// The slot is free before the stop, so that the next job waits for nothing but the machine. Behind the gate no job of
    /// this mek starts on it between the look and the stop, nor before its cost is read.
    async fn leave(&self, id: &MachineId, job: &str) -> Result<Option<Cents>, ProviderError> {
        check_id(id)?;
        let reused = [self.slots.as_deref(), self.spares.as_ref()].into_iter().flatten().any(|pool| pool.of_machine(&id.0).is_some());
        self.free(id);
        let _gate = self.gate(id).lock_owned().await;
        let path = format!("/{id}/stop");
        let m = match self.get(id).await {
            Ok(m) => m,
            Err(e) => {
                // One made for this job alone can work for no other. A reused one can: the sweep tells whose it is.
                if !reused && !matches!(e, ProviderError::Unknown(_)) {
                    let _ = self.call(Method::POST, &path, None).await;
                }
                return Err(e);
            }
        };
        // The seat is the last job mek started there; a label can fail to go on, and then names the job before.
        let seat = self.seats.as_ref().and_then(|(board, _)| board.seat_of(&m.id));
        if seat.as_deref().or(m.metadata(JOB_KEY)) != Some(job) {
            return Ok(None);
        }
        let record = async {
            if let Some(holds) = self.slots.as_ref().and_then(|s| s.to_record(&id.0)) {
                self.record_output_base(id, holds).await;
            }
        };
        if m.state() == State::Stopped {
            record.await;
            return Ok(Some(self.cost_so_far(&m)?));
        }
        let (stop, ()) = tokio::join!(self.call(Method::POST, &path, None), record);
        let m = self.get(id).await?;
        // A refused stop is fine if the machine is on its way to stopped by itself; else the sweep has to stop it.
        if !matches!(&stop, Ok(a) if a.status == 200) && matches!(m.state(), State::Starting | State::Running) {
            return Err(ProviderError::NotStopped(id.clone()));
        }
        Ok(Some(self.cost_so_far(&m)?))
    }
}

/// What [`slots::BAZEL_KEY`] says.
fn label_of(holds: bool) -> &'static str {
    if holds { "1" } else { "0" }
}

/// Whether machine `m` already has what `config` asks for, so it can start for a job without an update: the same
/// image, size, volume, program and environment.
fn seatable(m: &Machine, config: &serde_json::Value) -> bool {
    let Some(c) = m.config.as_ref() else { return false };
    let env: Option<std::collections::BTreeMap<String, String>> = serde_json::from_value(config["env"].clone()).ok();
    let guest = c.guest.as_ref().map(|g| (g.cpu_kind.as_str(), u64::from(g.cpus), g.memory_mb));
    let wanted = (
        config["guest"]["cpu_kind"].as_str().unwrap_or_default(),
        config["guest"]["cpus"].as_u64().unwrap_or(0),
        config["guest"]["memory_mb"].as_u64().unwrap_or(0),
    );
    let volume = config["mounts"][0]["volume"].as_str();
    config["image"].as_str() == Some(c.image.as_str())
        && guest == Some(wanted)
        && env.as_ref() == Some(&c.env)
        && m.volume() == volume
        && c.init
            .as_ref()
            .is_some_and(|init| ["entrypoint", "cmd"].iter().all(|k| empty_as_null(&init[k]) == empty_as_null(&config["init"][k])))
}

/// A config value, with an empty list or a missing one as the same: Fly may answer either for what wasn't set.
fn empty_as_null(v: &serde_json::Value) -> Option<&serde_json::Value> {
    match v {
        serde_json::Value::Null => None,
        serde_json::Value::Array(a) if a.is_empty() => None,
        other => Some(other),
    }
}

/// What a call to Fly's API is, by its method and path below the app: a start's steps are named by it.
fn step_name(method: &Method, path: &str) -> &'static str {
    let path = path.split('?').next().unwrap_or_default();
    let mut parts = path.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("volumes"), _, _) => "volume",
        (Some("machines"), Some(_), None) if *method == Method::DELETE => "destroy",
        (Some("machines"), None | Some(""), _) if *method == Method::POST => "create",
        (Some("machines"), None | Some(""), _) => "list",
        (Some("machines"), Some(_), None) if *method == Method::POST => "update",
        (Some("machines"), Some(_), None) => "get",
        (Some("machines"), Some(_), Some("start")) => "start",
        (Some("machines"), Some(_), Some("wait")) => "wait",
        (Some("machines"), Some(_), Some("stop")) => "stop",
        (Some("machines"), Some(_), Some("metadata")) => "label",
        _ => "other",
    }
}

/// The guest Fly gives `size`, or `None` for a size Fly doesn't have.
pub fn guest(size: Size) -> Option<serde_json::Value> {
    let (cpus, memory_mb) = match size.name {
        "performance-2x" => (2, 4096),
        "performance-8x" => (8, 16384),
        "performance-16x" => (16, 32768),
        "performance-16x-64gb" => (16, 65536),
        "performance-16x-128gb" => (16, 131_072),
        _ => return None,
    };
    Some(json!({ "cpu_kind": "performance", "cpus": cpus, "memory_mb": memory_mb }))
}

/// The size that Fly's guest is, if it is one mek prices.
fn size_of(cpu_kind: &str, cpus: u32, memory_mb: u64) -> Option<Size> {
    match (cpu_kind, cpus, memory_mb) {
        ("performance", 2, _) => Some(Size::PERFORMANCE_2X),
        ("performance", 8, _) => Some(Size::PERFORMANCE_8X),
        ("performance", 16, ..=32768) => Some(Size::PERFORMANCE_16X),
        ("performance", 16, ..=65536) => Some(Size::PERFORMANCE_16X_64GB),
        ("performance", 16, _) => Some(Size::PERFORMANCE_16X_128GB),
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct Machine {
    id: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    instance_id: String,
    #[serde(default)]
    config: Option<Config>,
    #[serde(default)]
    events: Vec<Event>,
}

#[derive(Debug, Default, Deserialize)]
struct Config {
    #[serde(default)]
    image: String,
    #[serde(default)]
    metadata: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    guest: Option<Guest>,
    #[serde(default)]
    mounts: Vec<Mount>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    init: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Mount {
    #[serde(default)]
    volume: String,
}

#[derive(Clone, Debug, Deserialize)]
struct Volume {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: String,
    /// Its provisioned size, what Fly bills.
    #[serde(default)]
    size_gb: u32,
    /// The machine it is attached to, if any.
    #[serde(default)]
    attached_machine_id: Option<String>,
}

/// `e` as a refusal: nothing was started, so the job may have a clean machine.
fn refused(e: ProviderError) -> ProviderError {
    match e {
        ProviderError::Failed(why) => ProviderError::Refused(why),
        other => other,
    }
}

#[derive(Debug, Deserialize)]
struct Guest {
    #[serde(default)]
    cpu_kind: String,
    #[serde(default)]
    cpus: u32,
    #[serde(default)]
    memory_mb: u64,
}

#[derive(Debug, Deserialize)]
struct Event {
    #[serde(rename = "type", default)]
    kind: String,
    /// Milliseconds since the Unix epoch.
    #[serde(default)]
    timestamp: u64,
}

impl Machine {
    /// What [`slots::BAZEL_KEY`] says of its slot; `None` when it doesn't.
    fn output_base(&self) -> Option<bool> {
        self.metadata(slots::BAZEL_KEY).map(|v| v == label_of(true))
    }

    fn metadata(&self, key: &str) -> Option<&str> {
        self.config.as_ref()?.metadata.get(key).map(String::as_str)
    }

    /// The image its config names.
    fn image(&self) -> Option<&str> {
        self.config.as_ref().map(|c| c.image.as_str()).filter(|i| !i.is_empty())
    }

    fn volume(&self) -> Option<&str> {
        self.config.as_ref()?.mounts.first().map(|m| m.volume.as_str()).filter(|v| !v.is_empty())
    }

    fn size(&self) -> Option<Size> {
        let g = self.config.as_ref()?.guest.as_ref()?;
        size_of(&g.cpu_kind, g.cpus, g.memory_mb)
    }

    /// Fly's states: `created`, `starting`, `started`, `stopping`, `stopped`, `suspended`,
    /// `replacing`, `destroying`, `destroyed`. One Fly doesn't name yet counts as still costing.
    fn state(&self) -> State {
        match self.state.as_str() {
            "created" | "starting" | "replacing" => State::Starting,
            "started" => State::Running,
            "stopped" | "suspended" | "destroyed" => State::Stopped,
            _ => State::Stopping,
        }
    }

    /// What its last run has cost by `now_ms`: `size`'s price from its last `start` event to the `exit` after
    /// it once stopped, or to `now_ms` while it may still run. A machine mek makes for one job runs once; a
    /// slot's runs once per job, and each job pays for its own. A machine with no `start` cost nothing.
    fn cost(&self, size: Size, state: State, now_ms: u64) -> Cents {
        let Some(start) = self.events.iter().filter(|e| e.kind == "start").map(|e| e.timestamp).max() else {
            return Cents::ZERO;
        };
        let exit =
            self.events.iter().filter(|e| (e.kind == "exit" || e.kind == "destroy") && e.timestamp >= start).map(|e| e.timestamp).max();
        let end = match (state, exit) {
            (State::Stopped, Some(exit)) => exit,
            _ => now_ms,
        };
        let ran = Duration::from_millis(end.saturating_sub(start));
        size.cost(ran).unwrap_or(Cents(u64::MAX))
    }
}

/// Fly's own words for a refusal (`{"error": "..."}`), as `: <words>`, so that a check says why: at most
/// [`MAX_REASON`] characters, control characters dropped. Empty when Fly gave none.
fn reason(body: &[u8]) -> String {
    #[derive(Deserialize)]
    struct Refusal {
        error: String,
    }
    let Ok(refusal) = serde_json::from_slice::<Refusal>(body) else {
        return String::new();
    };
    let words: String = refusal.error.chars().filter(|c| !c.is_control()).take(MAX_REASON).collect();
    if words.trim().is_empty() { String::new() } else { format!(": {}", words.trim()) }
}

/// The most of Fly's words a refusal carries.
const MAX_REASON: usize = 200;

fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ProviderError> {
    serde_json::from_slice(body).map_err(|e| ProviderError::Failed(format!("Fly's answer didn't parse: {e}")))
}

/// Whether Fly refused a new machine only for now: the organization has as many as it may ("Your organization has
/// reached its machine limit", a 422 told from others by its words, 2026-12-27), or too many were asked for at once.
fn none_for_now(error: &ProviderError) -> bool {
    matches!(error, ProviderError::Refused(why) if why.contains("machine limit") || why.contains("answered 429"))
}

/// When, in its first [`LIMIT_RETRY`], job `id` first asks Fly again: always the same for a job, spread over jobs.
fn first_ask(id: &str) -> Duration {
    let hash = id.bytes().fold(0_u64, |hash, b| hash.wrapping_mul(31).wrapping_add(u64::from(b)));
    let span = u64::try_from(LIMIT_RETRY.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(hash.checked_rem(span).unwrap_or(0))
}

/// What a job that must have a slot is told when none came in [`SLOT_LIMIT`].
fn no_slot_came() -> ProviderError {
    ProviderError::Refused(format!(
        "no slot came in {} minutes: mek's own limit on how long a job that needs a slot waits for one, not a failure of the repository",
        SLOT_LIMIT.as_secs() / 60
    ))
}

fn is_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 63 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A job id goes in a query and in metadata as it is, so it is letters, digits, `-` and `_`.
fn is_job_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn check_id(id: &MachineId) -> Result<(), ProviderError> {
    let ok = !id.0.is_empty() && id.0.len() <= 64 && id.0.bytes().all(|b| b.is_ascii_alphanumeric());
    if ok { Ok(()) } else { Err(ProviderError::Unknown(id.clone())) }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn a_timed_start_notes_its_calls() {
        let (fly, _clock, p) = provider();
        fly.answer(200, machine("created", json!([])));
        let steps = crate::provider::START_STEPS
            .scope(std::cell::RefCell::new(Vec::new()), async {
                p.start(&job()).await.expect("started");
                crate::provider::START_STEPS.with(std::cell::RefCell::take)
            })
            .await;
        assert_eq!(steps.iter().map(|(w, _)| *w).collect::<Vec<_>>(), ["create"]);
    }

    #[test]
    fn a_start_names_each_call_to_flys_api_by_what_it_does() {
        let cases = [
            (Method::GET, "machines/abc", "get"),
            (Method::POST, "machines/abc", "update"),
            (Method::POST, "machines/abc/start", "start"),
            (Method::GET, "machines/abc/wait?state=stopped&timeout=15", "wait"),
            (Method::POST, "machines/abc/stop", "stop"),
            (Method::POST, "machines", "create"),
            (Method::GET, "machines?include_deleted=true", "list"),
            (Method::POST, "volumes", "volume"),
        ];
        for (method, path, name) in cases {
            assert_eq!(step_name(&method, path), name, "{method} {path}");
        }
        let steps = [("get", 120), ("update", 400), ("start", 650), ("start", 55)];
        assert_eq!(crate::provider::steps_text(&steps), "get 0.12 s, update 0.40 s, start 0.70 s");
    }

    use mek_core::clock::{Fake, lock};

    use super::*;
    use crate::fake::ready;

    /// A request: its method, URL, `Authorization` and body.
    type Sent = (Method, String, Option<String>, Option<String>);

    /// A fake Fly: answers from a queue, and keeps what it was sent.
    #[derive(Default)]
    struct Fly {
        answers: Mutex<Vec<Result<Answer, String>>>,
        sent: Mutex<Vec<Sent>>,
    }

    impl Fly {
        fn answer(&self, status: u16, body: serde_json::Value) {
            lock(&self.answers).push(Ok(Answer { status, body: Bytes::from(body.to_string()) }));
        }

        fn no_answer(&self) {
            lock(&self.answers).push(Err("timed out".to_owned()));
        }
    }

    impl Http for Arc<Fly> {
        fn send(
            &self,
            method: Method,
            url: &str,
            headers: &[(HeaderName, HeaderValue)],
            body: Option<Bytes>,
        ) -> impl Future<Output = Result<Answer, String>> + Send {
            let auth = headers.iter().find(|(k, _)| k == header::AUTHORIZATION).map(|(_, v)| v.to_str().unwrap_or_default().to_owned());
            let body = body.map(|b| String::from_utf8_lossy(&b).into_owned());
            lock(&self.sent).push((method, url.to_owned(), auth, body));
            let mut answers = lock(&self.answers);
            let a = if answers.is_empty() { Err("no answer queued".to_owned()) } else { answers.remove(0) };
            std::future::ready(a)
        }
    }

    const T0: u64 = 1_766_000_000;

    fn provider() -> (Arc<Fly>, Arc<Fake>, FlyProvider<Arc<Fly>>) {
        let fly = Arc::new(Fly::default());
        let clock = Arc::new(Fake::at_unix(T0));
        let template = Template {
            image: "registry.fly.io/simee-runners@sha256:ab".to_owned(),
            region: "iad".to_owned(),
            entrypoint: vec!["/usr/local/bin/mek".to_owned(), "job".to_owned()],
            cmd: vec!["--dir".to_owned(), "/work".to_owned()],
        };
        let p = FlyProvider::new(fly.clone(), clock.clone(), "simee-runners", "FlyV1 fm2_secret", template).expect("config");
        (fly, clock, p)
    }

    fn job() -> Job {
        let env = [("MEK_URL", "https://mek.example"), ("MEK_JOB_TOKEN", "t0ken"), ("MEK_JOB", "another")];
        let env = env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        Job { id: "run1-linux".to_owned(), size: Size::PERFORMANCE_8X, time_limit: Duration::from_mins(30), env, pool: None }
    }

    fn machine(state: &str, events: serde_json::Value) -> serde_json::Value {
        json!({
            "id": "148e21ea7e5089",
            "state": state,
            "config": { "guest": { "cpu_kind": "performance", "cpus": 8, "memory_mb": 16384 }, "metadata": { JOB_KEY: "run1-linux" } },
            "events": events,
        })
    }

    #[test]
    fn a_start_creates_one_machine_that_removes_itself_and_never_restarts() {
        let (fly, _, p) = provider();
        fly.answer(200, machine("created", json!([])));
        assert_eq!(ready(p.start(&job())), Ok(MachineId("148e21ea7e5089".to_owned())));
        let sent = lock(&fly.sent);
        let (method, url, auth, body) = &sent[0];
        assert_eq!(*method, Method::POST);
        assert_eq!(url, "https://api.machines.dev/v1/apps/simee-runners/machines");
        assert_eq!(auth.as_deref(), Some("FlyV1 fm2_secret"));
        let body: serde_json::Value = serde_json::from_str(body.as_deref().expect("body")).expect("json");
        assert_eq!(body["region"], "iad");
        assert_eq!(body["config"]["auto_destroy"], true);
        assert_eq!(body["config"]["restart"]["policy"], "no");
        assert_eq!(body["config"]["metadata"][JOB_KEY], "run1-linux");
        assert_eq!(body["config"]["env"]["MEK_JOB"], "run1-linux", "the job's own id, whatever its env says");
        assert_eq!(body["config"]["env"]["MEK_URL"], "https://mek.example");
        assert_eq!(body["config"]["env"]["MEK_JOB_TOKEN"], "t0ken");
        assert_eq!(body["config"]["env"]["MEK_TIME_LIMIT"], "1800");
        assert_eq!(body["config"]["guest"], json!({ "cpu_kind": "performance", "cpus": 8, "memory_mb": 16384 }));
        // The job's program, whatever the image's own entrypoint: the server's image fails instead of serving.
        assert_eq!(body["config"]["init"], json!({ "entrypoint": ["/usr/local/bin/mek", "job"], "cmd": ["--dir", "/work"] }));
        assert_eq!(sent.len(), 1, "one request");
    }

    #[test]
    fn a_start_that_got_no_answer_or_a_5xx_may_have_made_a_machine_a_4xx_did_not() {
        let (fly, _, p) = provider();
        fly.no_answer();
        fly.answer(502, json!({}));
        fly.answer(422, json!({ "error": "invalid image" }));
        assert!(matches!(ready(p.start(&job())), Err(ProviderError::Failed(_))));
        assert!(matches!(ready(p.start(&job())), Err(ProviderError::Failed(_))));
        let refused = ready(p.start(&job()));
        assert_eq!(refused, Err(ProviderError::Refused("creating a machine answered 422: invalid image".to_owned())));
    }

    #[test]
    fn a_refusal_carries_flys_words_short_and_without_control_characters() {
        assert_eq!(reason(br#"{"error":"insufficient resources"}"#), ": insufficient resources");
        assert_eq!(reason(br#"{"error":"a\nb"}"#), ": ab");
        assert_eq!(reason(br#"{"error":"  "}"#), "");
        assert_eq!(reason(b"<html>"), "");
        let long = format!(r#"{{"error":"{}"}}"#, "x".repeat(500));
        assert_eq!(reason(long.as_bytes()).len(), 2 + MAX_REASON);
    }

    #[test]
    fn odd_job_ids_and_sizes_are_refused_before_any_request() {
        let (fly, _, p) = provider();
        let mut j = job();
        j.id = "a&b=c".to_owned();
        assert!(matches!(ready(p.start(&j)), Err(ProviderError::Refused(_))));
        let mut j = job();
        j.size = Size { name: "shared-cpu-1x", cents_per_hour: 1 };
        assert!(matches!(ready(p.start(&j)), Err(ProviderError::Refused(_))));
        assert!(matches!(ready(p.machines_for("x y")), Err(ProviderError::Refused(_))));
        assert!(lock(&fly.sent).is_empty());
    }

    #[test]
    fn a_running_machine_costs_from_its_start_until_now_and_a_stopped_one_until_its_exit() {
        let (fly, clock, p) = provider();
        let start = T0 * 1000;
        let id = MachineId("148e21ea7e5089".to_owned());
        // 10 minutes of performance-8x at 37 cents an hour: 6.17, so 7 cents.
        clock.advance(Duration::from_secs(600));
        fly.answer(
            200,
            machine("started", json!([{ "type": "launch", "timestamp": start - 2000 }, { "type": "start", "timestamp": start }])),
        );
        assert_eq!(ready(p.status(&id)), Ok(Status { state: State::Running, cost: Cents(7) }));
        // It exited after 5 minutes; the clock has moved on, the cost has not.
        let events = json!([{ "type": "start", "timestamp": start }, { "type": "exit", "timestamp": start + 300_000 }, { "type": "destroy", "timestamp": start + 301_000 }]);
        fly.answer(200, machine("destroyed", events));
        assert_eq!(ready(p.status(&id)), Ok(Status { state: State::Stopped, cost: Cents(4) }));
        fly.answer(200, machine("created", json!([])));
        assert_eq!(ready(p.status(&id)), Ok(Status { state: State::Starting, cost: Cents::ZERO }));
    }

    #[test]
    fn stopping_a_stopped_machine_succeeds_and_an_unknown_one_says_so() {
        let (fly, _, p) = provider();
        let id = MachineId("148e21ea7e5089".to_owned());
        fly.answer(200, json!({ "ok": true }));
        assert_eq!(ready(p.stop(&id)), Ok(()));
        fly.answer(412, json!({ "error": "machine not in a state to stop" }));
        fly.answer(200, machine("destroyed", json!([])));
        assert_eq!(ready(p.stop(&id)), Ok(()));
        fly.answer(404, json!({}));
        assert_eq!(ready(p.stop(&id)), Err(ProviderError::Unknown(id.clone())));
        assert_eq!(lock(&fly.sent)[0].1, "https://api.machines.dev/v1/apps/simee-runners/machines/148e21ea7e5089/stop");
        let odd = MachineId("../apps".to_owned());
        assert_eq!(ready(p.stop(&odd)), Err(ProviderError::Unknown(odd.clone())));
    }

    #[test]
    fn the_sweep_finds_a_jobs_machines_by_metadata_and_ignores_others() {
        let (fly, _, p) = provider();
        let other = json!({ "id": "e2865013", "state": "started", "config": { "metadata": { "fly_process_group": "app" } } });
        fly.answer(200, json!([machine("destroyed", json!([])), other]));
        assert_eq!(ready(p.machines_for("run1-linux")), Ok(vec![MachineId("148e21ea7e5089".to_owned())]));
        let url = &lock(&fly.sent)[0].1;
        assert_eq!(url, "https://api.machines.dev/v1/apps/simee-runners/machines?include_deleted=true&metadata.mek_job=run1-linux");
    }

    #[test]
    fn a_listing_names_each_machines_job_and_leaves_others_without_one() {
        let (fly, _, p) = provider();
        let other = json!({ "id": "e2865013", "state": "started", "config": { "metadata": { "fly_process_group": "app" } } });
        fly.answer(200, json!([machine("started", json!([])), other]));
        let listed = ready(p.list()).expect("list");
        assert_eq!(
            listed,
            vec![
                Listed {
                    id: MachineId("148e21ea7e5089".to_owned()),
                    job: Some("run1-linux".to_owned()),
                    state: State::Running,
                    reused: false
                },
                Listed { id: MachineId("e2865013".to_owned()), job: None, state: State::Running, reused: false },
            ]
        );
        assert_eq!(lock(&fly.sent)[0].1, "https://api.machines.dev/v1/apps/simee-runners/machines");
    }

    /// The requests so far, as `METHOD path` below the app's machines.
    fn paths(fly: &Arc<Fly>) -> Vec<String> {
        let base = "https://api.machines.dev/v1/apps/simee-runners/machines";
        lock(&fly.sent).iter().map(|s| format!("{} {}", s.0, s.1.strip_prefix(base).unwrap_or(&s.1))).collect()
    }

    #[test]
    fn ending_a_jobs_machine_stops_it_waits_and_gives_its_final_cost() {
        let (fly, _, p) = provider();
        let id = MachineId("148e21ea7e5089".to_owned());
        let start = (T0 - 300) * 1000;
        fly.answer(200, machine("started", json!([{ "type": "start", "timestamp": start }])));
        fly.answer(200, json!({ "ok": true }));
        fly.answer(200, json!({ "ok": true }));
        let events = json!([{ "type": "start", "timestamp": start }, { "type": "exit", "timestamp": start + 300_000 }]);
        fly.answer(200, machine("destroyed", events));
        assert_eq!(ready(p.end(&id, "run1-linux")), Ok(Work::Over { cost: Cents(4), stopped: true }));
        let expected = ["GET /148e21ea7e5089", "POST /148e21ea7e5089/stop", "GET /148e21ea7e5089/wait?state=destroyed&timeout=20"];
        assert_eq!(paths(&fly)[..3], expected);
        // One that has ended already gets no stop, and neither does a look.
        let events = json!([{ "type": "start", "timestamp": start }, { "type": "exit", "timestamp": start + 300_000 }]);
        fly.answer(200, machine("destroyed", events.clone()));
        fly.answer(200, machine("destroyed", events));
        assert_eq!(ready(p.end(&id, "run1-linux")), Ok(Work::Over { cost: Cents(4), stopped: false }));
        assert_eq!(ready(p.look(&id, "run1-linux")), Ok(Work::Over { cost: Cents(4), stopped: false }));
        fly.answer(200, machine("started", json!([])));
        assert_eq!(ready(p.look(&id, "run1-linux")), Ok(Work::Going { stopping: false }));
        assert_eq!(paths(&fly).len(), 7);
    }

    #[test]
    fn a_machine_that_is_still_stopping_or_gone_has_no_made_up_cost() {
        let (fly, _, p) = provider();
        let id = MachineId("148e21ea7e5089".to_owned());
        let events = json!([{ "type": "start", "timestamp": (T0 - 300) * 1000 }]);
        fly.answer(200, machine("started", events.clone()));
        fly.answer(200, json!({ "ok": true }));
        fly.answer(408, json!({}));
        fly.answer(200, machine("stopping", events.clone()));
        assert_eq!(ready(p.end(&id, "run1-linux")), Err(ProviderError::NotStopped(id.clone())));
        // Forgotten as it stopped: what it had cost a moment before.
        fly.answer(200, machine("started", events));
        fly.answer(200, json!({ "ok": true }));
        fly.answer(404, json!({}));
        fly.answer(404, json!({}));
        assert_eq!(ready(p.end(&id, "run1-linux")), Ok(Work::Over { cost: Cents(4), stopped: true }));
        fly.answer(404, json!({}));
        assert_eq!(ready(p.end(&id, "run1-linux")), Err(ProviderError::Unknown(id)));
    }

    /// A slot's machine whose label names another job, or that this mek has just started for one, gets no stop.
    #[test]
    fn a_reused_machine_is_ended_only_for_the_job_it_works_for() {
        let (fly, _, p) = provider();
        let board = Arc::new(crate::board::Board::new(b"a secret of thirty-two characters".to_vec()));
        let p = p.with_seats(board.clone(), "https://mek.example");
        let id = MachineId("148e21ea7e5089".to_owned());
        fly.answer(200, machine("started", json!([])));
        assert_eq!(ready(p.end(&id, "another")), Ok(Work::Another { running: true }));
        fly.answer(200, machine("stopped", json!([])));
        assert_eq!(ready(p.end(&id, "another")), Ok(Work::Another { running: false }));
        // The new job's label isn't on yet.
        board.seat(&id.0, "run2-linux");
        fly.answer(200, machine("started", json!([])));
        assert_eq!(ready(p.end(&id, "run1-linux")), Ok(Work::Another { running: true }));
        assert!(paths(&fly).iter().all(|p| p == "GET /148e21ea7e5089"), "{:?}", paths(&fly));
    }

    /// While a job starts on a reused machine, the sweep waits with its look and its stop.
    #[tokio::test]
    async fn ending_a_machine_waits_for_a_start_on_it() {
        let (fly, _, p) = provider();
        let id = MachineId("148e21ea7e5089".to_owned());
        let starting = p.gate(&id).lock_owned().await;
        let mut end = std::pin::pin!(p.end(&id, "run1-linux"));
        assert!(futures_now(end.as_mut()).is_none());
        assert_eq!(paths(&fly), Vec::<String>::new());
        drop(starting);
        fly.answer(200, machine("stopped", json!([])));
        assert_eq!(end.await, Ok(Work::Over { cost: Cents::ZERO, stopped: false }));
    }

    /// A machine of the slot, in `state`, labeled for `job`, that started 30 minutes ago.
    fn slot_of(state: &str, job: &str) -> serde_json::Value {
        let mut m = slot_machine(state);
        m["config"]["metadata"][JOB_KEY] = json!(job);
        m["config"]["guest"] = json!({ "cpu_kind": "performance", "cpus": 2, "memory_mb": 4096 });
        m["events"] = json!([{ "type": "start", "timestamp": (T0 - 1_800) * 1_000 }]);
        m
    }

    struct Seated {
        fly: Arc<Fly>,
        p: FlyProvider<Arc<Fly>>,
        slots: Arc<Slots>,
        board: Arc<crate::board::Board>,
        id: MachineId,
    }

    /// The slot with job `run1-linux` on its machine, and the board whose seats say so.
    fn seated_slot() -> Seated {
        let (fly, _, p, slots) = slotted();
        let board = Arc::new(crate::board::Board::new(b"a secret of thirty-two characters".to_vec()));
        let p = p.with_seats(board.clone(), "https://mek.example");
        let taken = slots.take("o/r").expect("free");
        let id = MachineId("5683d920b1e08e".to_owned());
        slots.placed(&taken, &id.0);
        board.seat(&id.0, "run1-linux");
        Seated { fly, p, slots, board, id }
    }

    /// #408: a job's slot is free before its machine has stopped, so the run's next job can start there first. The stop
    /// that comes late is not for that job, and its run is not the old job's to pay.
    #[tokio::test]
    async fn leaving_a_slot_the_next_job_has_taken_neither_stops_nor_prices_it() {
        let Seated { fly, p, slots, board, id } = seated_slot();
        let gate = p.gate(&id).lock_owned().await;
        let mut leave = std::pin::pin!(p.leave(&id, "run1-linux"));
        assert!(futures_now(leave.as_mut()).is_none());
        assert!(slots.of_machine(&id.0).is_none(), "the slot is free at once");
        assert_eq!(paths(&fly), Vec::<String>::new(), "no stop while a job starts there");
        // The next job starts; its label isn't on yet.
        board.seat(&id.0, "run1-test");
        drop(gate);
        fly.answer(200, slot_of("started", "run1-linux"));
        assert_eq!(leave.await, Ok(None));
        assert_eq!(paths(&fly), ["GET /5683d920b1e08e"]);
    }

    /// Its own machine is asked to stop and priced, also when the job's label never went on.
    #[tokio::test]
    async fn leaving_a_jobs_own_machine_stops_and_prices_it() {
        for label in ["run1-linux", "run0-linux"] {
            let Seated { fly, p, slots, board: _board, id } = seated_slot();
            fly.answer(200, slot_of("started", label));
            fly.answer(200, json!({}));
            fly.answer(200, slot_of("stopping", label));
            assert_eq!(p.leave(&id, "run1-linux").await, Ok(Some(Cents(5))), "{label}");
            assert_eq!(paths(&fly), ["GET /5683d920b1e08e", "POST /5683d920b1e08e/stop", "GET /5683d920b1e08e"]);
            assert!(slots.of_machine(&id.0).is_none());
        }
    }

    #[test]
    fn a_slots_machine_keeps_a_volume_and_another_does_not() {
        let Seated { fly: _fly, p, slots: _slots, board: _board, id } = seated_slot();
        assert!(p.keeps_volume(&id));
        assert!(!p.keeps_volume(&MachineId("148e21ea7e5089".to_owned())));
    }

    /// A look that fails doesn't leave a job's own machine running; a reused one may be another job's by now.
    #[tokio::test]
    async fn leaving_a_machine_fly_says_nothing_of_stops_it_unless_it_is_reused() {
        let (fly, _, p) = provider();
        fly.no_answer();
        fly.answer(200, json!({}));
        let id = MachineId("148e21ea7e5089".to_owned());
        assert!(matches!(p.leave(&id, "run1-linux").await, Err(ProviderError::Failed(_))));
        assert_eq!(paths(&fly), ["GET /148e21ea7e5089", "POST /148e21ea7e5089/stop"]);

        let Seated { fly, p, slots, board: _board, id } = seated_slot();
        fly.no_answer();
        assert!(matches!(p.leave(&id, "run1-linux").await, Err(ProviderError::Failed(_))));
        assert_eq!(paths(&fly), ["GET /5683d920b1e08e"]);
        assert!(slots.of_machine(&id.0).is_none(), "the slot is free all the same");
    }

    /// A stop that failed on a machine that still runs is the sweep's to do again.
    #[tokio::test]
    async fn leaving_a_machine_that_did_not_take_its_stop_says_so() {
        let (fly, _, p) = provider();
        fly.answer(200, machine("started", json!([])));
        fly.answer(500, json!({}));
        fly.answer(200, machine("started", json!([])));
        let id = MachineId("148e21ea7e5089".to_owned());
        assert_eq!(p.leave(&id, "run1-linux").await, Err(ProviderError::NotStopped(id)));
    }

    /// #461: a spare that still stops is passed over for one that is ready, with no wait.
    #[tokio::test]
    async fn a_job_takes_a_spare_that_has_stopped_before_one_that_still_runs() {
        let (fly, _, p) = provider();
        let p = p.with_spares(2);
        fly.answer(200, json!([spare(0, "started", "old")]));
        fly.answer(200, json!([spare(1, "stopped", "old")]));
        fly.answer(200, json!({}));
        fly.answer(200, json!({}));
        assert_eq!(p.start(&job()).await, Ok(MachineId("4d891de2f66581".to_owned())));
        assert!(!paths(&fly).iter().any(|p| p.contains("/wait")), "{:?}", paths(&fly));
        let spares = p.spares.as_ref().expect("spares");
        assert_eq!(spares.take(SPARE_POOL).map(|t| t.n), Some(0), "the other is free");
    }

    /// #461: after a deploy a spare can run a job of the mek before. Nobody waits 15 s for that.
    #[tokio::test]
    async fn a_running_spare_of_an_earlier_mek_is_not_waited_for() {
        let (fly, _, p) = provider();
        let p = p.with_spares(1);
        fly.answer(200, json!([spare(0, "started", "old")]));
        fly.answer(200, json!({ "id": "148e21ea7e5089", "state": "created" }));
        assert_eq!(p.start(&job()).await, Ok(MachineId("148e21ea7e5089".to_owned())));
        assert_eq!(paths(&fly).len(), 2, "{:?}", paths(&fly));
    }

    /// When every spare still stops, the job waits for one that had a job of this mek's rather than boot a new machine.
    #[tokio::test]
    async fn a_job_waits_for_a_spare_whose_last_job_has_just_ended() {
        let (fly, _, p) = provider();
        let p = p.with_spares(1);
        let spares = p.spares.as_ref().expect("spares");
        let taken = spares.take(SPARE_POOL).expect("free");
        spares.placed(&taken, "4d891de2f66580");
        spares.release(&taken, false);
        fly.answer(200, spare(0, "stopping", "old"));
        fly.answer(200, spare(0, "stopping", "old"));
        fly.answer(200, json!({ "ok": true }));
        fly.answer(200, json!({}));
        fly.answer(200, json!({}));
        assert_eq!(p.start(&job()).await, Ok(MachineId("4d891de2f66580".to_owned())));
        assert_eq!(creates(&fly), 0);
        assert!(paths(&fly)[2].contains("/wait?state=stopped&timeout=15"), "{:?}", paths(&fly));
    }

    /// Fly with spares that stop at their time, where each call takes 10 ms. No new machine is made.
    struct Stops {
        began: tokio::time::Instant,
        /// When each spare stops, by its number.
        at: Vec<Duration>,
        /// Starts answer 412, and each wait takes this long.
        unsettled: Option<Duration>,
        sent: Mutex<Vec<(Method, String)>>,
    }

    impl Stops {
        fn provider(at: &[u64], unsettled: Option<Duration>) -> (Arc<Stops>, FlyProvider<Arc<Stops>>) {
            let at = at.iter().map(|s| Duration::from_secs(*s)).collect::<Vec<_>>();
            let count = u8::try_from(at.len()).expect("a few");
            let fly = Arc::new(Stops { began: tokio::time::Instant::now(), at, unsettled, sent: Mutex::default() });
            let (_, clock, p) = provider();
            let p =
                FlyProvider::new(fly.clone(), clock, "simee-runners", "FlyV1 fm2_secret", p.template).expect("config").with_spares(count);
            // Each has had a job of this mek's.
            let spares = p.spares.as_ref().expect("spares");
            for taken in std::iter::from_fn(|| spares.take(SPARE_POOL)).collect::<Vec<_>>() {
                spares.placed(&taken, &format!("4d891de2f6658{}", taken.n));
                spares.release(&taken, false);
            }
            (fly, p)
        }

        fn creates(&self) -> usize {
            lock(&self.sent).iter().filter(|(method, url)| *method == Method::POST && url.ends_with("/machines")).count()
        }
    }

    impl Http for Arc<Stops> {
        async fn send(&self, method: Method, url: &str, _: &[(HeaderName, HeaderValue)], _: Option<Bytes>) -> Result<Answer, String> {
            lock(&self.sent).push((method.clone(), url.to_owned()));
            tokio::time::sleep(Duration::from_millis(10)).await;
            let answer = |status: u16, body: serde_json::Value| Ok(Answer { status, body: Bytes::from(body.to_string()) });
            let Some((_, rest)) = url.split_once("/machines/4d891de2f6658") else {
                return answer(422, json!({ "error": "Your organization has reached its machine limit." }));
            };
            let n: u8 = rest[..1].parse().expect("a spare");
            let left = self.at[usize::from(n)].saturating_sub(self.began.elapsed());
            if let Some((_, asked)) = url.split_once("timeout=") {
                let most = Duration::from_secs(asked.split('&').next().and_then(|s| s.parse().ok()).expect("seconds"));
                tokio::time::sleep(self.unsettled.unwrap_or(left).min(most)).await;
                return answer(if left <= most { 200 } else { 408 }, json!({}));
            }
            if url.ends_with("/start") && self.unsettled.is_some() {
                return answer(412, json!({}));
            }
            answer(
                200,
                if method == Method::GET {
                    spare(n, if left.is_zero() { "stopped" } else { "stopping" }, "old")
                } else {
                    json!({ "id": format!("4d891de2f6658{n}"), "instance_id": "01HUPD" })
                },
            )
        }
    }

    /// The second job looks at the first spare just as the first one comes back for it: the first takes the other spare.
    #[tokio::test(start_paused = true)]
    async fn two_jobs_that_want_stopping_spares_get_one_each() {
        let (fly, p) = Stops::provider(&[3, 5], None);
        let second = async {
            tokio::time::sleep(Duration::from_millis(12)).await;
            p.start(&Job { id: "run1-other".to_owned(), ..job() }).await
        };
        let first = job();
        let (a, b) = tokio::join!(p.start(&first), second);
        let got = BTreeSet::from([a.expect("a spare"), b.expect("a spare")]);
        assert_eq!(got.len(), 2);
        assert_eq!(fly.creates(), 0);
    }

    /// A spare that doesn't stop leaves time for another, and all waits together stay within the one limit.
    #[tokio::test(start_paused = true)]
    async fn stopping_spares_share_one_wait() {
        let (_fly, p) = Stops::provider(&[600, 10], None);
        assert_eq!(p.start(&job()).await, Ok(MachineId("4d891de2f66581".to_owned())));
        let (fly, p) = Stops::provider(&[600, 600, 600], None);
        let began = tokio::time::Instant::now();
        assert_eq!(p.start_spare(&job(), &mut BTreeSet::new()).await, Ok(None));
        let waited = began.elapsed();
        assert!((15..16).contains(&waited.as_secs()), "{waited:?}");
        assert_eq!(fly.creates(), 0);
    }

    /// The first spare stops while the job waits for the second, which doesn't: a last look finds it, and no machine is made.
    #[tokio::test(start_paused = true)]
    async fn a_spare_that_stops_during_the_wait_for_another_is_taken() {
        let (fly, p) = Stops::provider(&[12, 600], None);
        let began = tokio::time::Instant::now();
        assert_eq!(p.start(&job()).await, Ok(MachineId("4d891de2f66580".to_owned())));
        assert_eq!(began.elapsed().as_secs(), 15, "after the one wait for both");
        assert_eq!(fly.creates(), 0);
    }

    /// A job whose run ends while it waits for stopping spares starts nowhere, and the spares stay known: the next job waits
    /// for them as this one did.
    #[tokio::test(start_paused = true)]
    async fn a_job_nobody_wants_stops_waiting_for_a_spare() {
        let (fly, p) = Stops::provider(&[10, 600], None);
        let (tell, told) = tokio::sync::watch::channel(false);
        let began = tokio::time::Instant::now();
        let first = job();
        let start = crate::provider::UNWANTED.scope(told, p.start(&first));
        let (started, ()) = tokio::join!(start, async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            tell.send_replace(true);
        });
        assert!(matches!(started, Err(ProviderError::Refused(_))), "{started:?}");
        assert_eq!(began.elapsed(), Duration::from_secs(3), "at once");
        assert!(!lock(&fly.sent).iter().any(|(method, _)| *method == Method::POST), "nothing was started or made");
        let next = Job { id: "run1-other".to_owned(), ..job() };
        assert_eq!(p.start(&next).await, Ok(MachineId("4d891de2f66580".to_owned())));
        assert_eq!(fly.creates(), 0);
    }

    /// A start that Fly keeps answering 412 isn't made again for a job nobody wants any more.
    #[tokio::test(start_paused = true)]
    async fn a_job_nobody_wants_is_not_started_again_once_the_stop_settles() {
        let (fly, p) = Stops::provider(&[0], Some(Duration::from_secs(12)));
        let (tell, told) = tokio::sync::watch::channel(false);
        let id = MachineId("4d891de2f66580".to_owned());
        let first = job();
        let start = crate::provider::UNWANTED.scope(told, p.start_seated(&id, "01HSPR", &first));
        let (started, ()) = tokio::join!(start, async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            tell.send_replace(true);
        });
        assert!(matches!(started, Err(ProviderError::Refused(_))), "{started:?}");
        assert_eq!(lock(&fly.sent).iter().filter(|(_, url)| url.ends_with("/start")).count(), 1);
    }

    /// The same after an update, as each reused machine's first start after a deploy has.
    #[tokio::test(start_paused = true)]
    async fn a_job_nobody_wants_is_not_started_once_an_update_is_applied() {
        let (fly, p) = Stops::provider(&[0], Some(Duration::from_secs(12)));
        let (tell, told) = tokio::sync::watch::channel(false);
        let began = tokio::time::Instant::now();
        let first = job();
        let start = crate::provider::UNWANTED.scope(told, p.start(&first));
        let (started, ()) = tokio::join!(start, async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            tell.send_replace(true);
        });
        assert!(matches!(started, Err(ProviderError::Refused(_))), "{started:?}");
        assert_eq!(began.elapsed(), Duration::from_secs(3), "at once");
        let sent = lock(&fly.sent).clone();
        assert!(sent.iter().any(|(_, url)| url.contains("/wait?")), "it waited for the update: {sent:?}");
        assert_eq!(sent.iter().filter(|(_, url)| url.ends_with("/start")).count(), 1);
        assert_eq!(fly.creates(), 0);
    }

    /// At Fly's machine limit a spare that stops too late for the first wait is taken as it stops, not after the next ask.
    #[tokio::test(start_paused = true)]
    async fn a_job_at_flys_machine_limit_takes_the_spare_that_was_still_stopping() {
        let (fly, p) = Stops::provider(&[17], None);
        let id = (0..100).map(|n| format!("run{n}")).find(|id| first_ask(id) > Duration::from_secs(3)).expect("one that asks late");
        let began = tokio::time::Instant::now();
        assert_eq!(p.start(&Job { id, ..job() }).await, Ok(MachineId("4d891de2f66580".to_owned())));
        assert_eq!(began.elapsed().as_secs(), 17);
        assert_eq!(fly.creates(), 1, "no second ask");
    }

    #[tokio::test(start_paused = true)]
    async fn a_seated_start_that_never_settles_ends_within_its_limit() {
        let (fly, p) = Stops::provider(&[0], Some(Duration::from_secs(12)));
        let id = MachineId("4d891de2f66580".to_owned());
        let began = tokio::time::Instant::now();
        assert!(matches!(p.start_seated(&id, "01HSPR", &job()).await, Err(ProviderError::Refused(_))));
        assert!(began.elapsed() <= SETTLE_LIMIT + Duration::from_secs(1), "{:?}", began.elapsed());
        let waits = lock(&fly.sent).iter().filter(|(_, url)| url.contains("/wait?")).count();
        assert_eq!(waits, 3);
    }

    /// #461: Fly calls the machine stopped and refuses its start a few times more.
    #[tokio::test(start_paused = true)]
    async fn a_seated_start_is_made_again_while_fly_settles_the_stop() {
        let Seated { fly, p, slots: _slots, board: _board, id } = seated_slot();
        fly.answer(200, json!({}));
        fly.answer(412, json!({}));
        for _ in 0..2 {
            fly.answer(200, json!({ "ok": true }));
            fly.answer(412, json!({}));
        }
        fly.answer(200, json!({ "ok": true }));
        fly.answer(200, json!({}));
        let began = tokio::time::Instant::now();
        assert_eq!(p.start_seated(&id, "01HMVX", &job()).await, Ok(id.clone()));
        assert_eq!(began.elapsed(), SETTLE_PAUSE * 2, "the first try again is at once");

        // It ends: the job goes elsewhere.
        fly.answer(200, json!({}));
        fly.answer(412, json!({}));
        for _ in 0..SETTLE_TRIES {
            fly.answer(200, json!({ "ok": true }));
            fly.answer(412, json!({}));
        }
        assert!(matches!(p.start_seated(&id, "01HMVX", &job()).await, Err(ProviderError::Refused(_))));
    }

    /// What `f` gives if it needn't wait.
    fn futures_now<F: Future>(f: std::pin::Pin<&mut F>) -> Option<F::Output> {
        match f.poll(&mut std::task::Context::from_waker(std::task::Waker::noop())) {
            std::task::Poll::Ready(v) => Some(v),
            std::task::Poll::Pending => None,
        }
    }

    #[test]
    fn the_token_is_never_in_debug_and_a_bare_one_is_sent_as_bearer() {
        let (_, clock, p) = provider();
        assert!(!format!("{p:?}").contains("fm2_secret"));
        let fly = Arc::new(Fly::default());
        let template = Template { image: "i".to_owned(), region: "iad".to_owned(), entrypoint: vec![], cmd: vec![] };
        let p = FlyProvider::new(fly.clone(), clock, "mek", "tok", template.clone()).expect("config").with_api("http://127.0.0.1:9/");
        fly.answer(404, json!({}));
        let _ = ready(p.status(&MachineId("abc".to_owned())));
        let sent = lock(&fly.sent);
        assert_eq!(sent[0].1, "http://127.0.0.1:9/v1/apps/mek/machines/abc");
        assert_eq!(sent[0].2.as_deref(), Some("Bearer tok"));
        let bad = FlyProvider::new(fly.clone(), Arc::new(Fake::at_unix(T0)), "Mek!", "tok", template.clone());
        assert_eq!(bad.err(), Some(ConfigError::App("Mek!".to_owned())));
        let bad = FlyProvider::new(fly.clone(), Arc::new(Fake::at_unix(T0)), "mek", "a\nb", template);
        assert_eq!(bad.err(), Some(ConfigError::Token));
    }

    fn slotted() -> (Arc<Fly>, Arc<Fake>, FlyProvider<Arc<Fly>>, Arc<Slots>) {
        let (fly, clock, p) = provider();
        let slots = Arc::new(Slots::new(slots::parse("o/r=1:100").expect("plan")));
        (fly, clock, p.with_slots(slots.clone()), slots)
    }

    fn pooled(id: &str) -> Job {
        Job {
            id: id.to_owned(),
            pool: Some(crate::provider::Pool { repo: "o/r".to_owned(), kind: String::new(), wait: Wait::Never }),
            ..job()
        }
    }

    fn slot_machine(state: &str) -> serde_json::Value {
        json!({
            "id": "5683d920b1e08e", "state": state, "instance_id": "01HMVX",
            "config": { "mounts": [{ "volume": "vol_slot", "path": "/cache" }], "metadata": { "mek_slot": slots::name("o/r", 0) } },
        })
    }

    fn body(sent: &Sent) -> serde_json::Value {
        serde_json::from_str(sent.3.as_deref().expect("a body")).expect("json")
    }

    #[test]
    fn a_slots_first_job_makes_its_volume_and_a_machine_that_keeps_it() {
        let (fly, _, p, slots) = slotted();
        fly.answer(200, json!([]));
        fly.answer(200, json!([{ "id": "vol_old", "name": "mek_other_0", "state": "created" }]));
        fly.answer(200, json!({ "id": "vol_slot", "name": slots::volume(&slots::name("o/r", 0)), "state": "created" }));
        fly.answer(200, json!({ "id": "5683d920b1e08e", "state": "created" }));
        assert_eq!(ready(p.start(&pooled("job1"))), Ok(MachineId("5683d920b1e08e".to_owned())));
        let sent = lock(&fly.sent).clone();
        let name = slots::name("o/r", 0);
        assert_eq!(sent[0].1, format!("https://api.machines.dev/v1/apps/simee-runners/machines?metadata.mek_slot={name}"));
        assert_eq!((&sent[1].0, sent[1].1.as_str()), (&Method::GET, "https://api.machines.dev/v1/apps/simee-runners/volumes"));
        let volume = body(&sent[2]);
        assert_eq!(volume["name"], json!(slots::volume(&name)));
        assert_eq!((volume["size_gb"].clone(), volume["auto_backup_enabled"].clone()), (json!(100), json!(false)));
        assert_eq!(volume["compute"]["cpus"], json!(8), "placed where a performance-8x fits");
        let config = &body(&sent[3])["config"];
        assert_eq!(config["auto_destroy"], json!(false));
        assert_eq!(config["mounts"], json!([{ "volume": "vol_slot", "path": "/cache" }]));
        assert_eq!(config["metadata"], json!({ "mek_job": "job1", "mek_slot": name }));
        assert_eq!((&config["env"]["MEK_JOB_CACHE"], &config["env"]["MEK_SLOT"]), (&json!("/cache"), &json!("0")));
        assert_eq!(slots.take("o/r"), None, "the slot is busy until its machine is stopped");
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_waits_a_while_for_a_busy_slot_then_takes_a_clean_machine() {
        let (fly, _, p, slots) = slotted();
        let held = slots.take("o/r").expect("the only slot");
        let patient = Job {
            pool: Some(crate::provider::Pool { repo: "o/r".to_owned(), kind: "lint".to_owned(), wait: Wait::For(Duration::from_secs(90)) }),
            ..pooled("job2")
        };
        fly.answer(200, machine("created", json!([])));
        let began = tokio::time::Instant::now();
        p.start(&patient).await.expect("a clean machine");
        assert_eq!(began.elapsed(), Duration::from_secs(90), "nothing seen yet: it waited the cap out");
        assert_eq!(lock(&fly.sent).len(), 1, "one call: the clean machine's create");
        assert_eq!(lock(&fly.sent)[0].1, "https://api.machines.dev/v1/apps/simee-runners/machines");
        slots.release(&held, false);
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_waits_a_second_over_how_long_slots_have_taken_to_come() {
        let (fly, _, p, slots) = slotted();
        for _ in 0..9 {
            slots.acquired("o/r", Duration::ZERO);
        }
        slots.acquired("o/r", Duration::from_secs(4));
        let held = slots.take("o/r").expect("the only slot");
        let patient = Job {
            pool: Some(crate::provider::Pool { repo: "o/r".to_owned(), kind: "lint".to_owned(), wait: Wait::For(Duration::from_secs(90)) }),
            ..pooled("job3")
        };
        fly.answer(200, machine("created", json!([])));
        let began = tokio::time::Instant::now();
        p.start(&patient).await.expect("a clean machine");
        assert_eq!(began.elapsed(), Duration::from_secs(1), "9 of 10 came at once: a clean machine after a second");
        slots.release(&held, false);
    }

    fn spare(n: u8, state: &str, image: &str) -> serde_json::Value {
        json!({
            "id": format!("4d891de2f6658{n}"), "state": state, "instance_id": "01HSPR",
            "config": { "image": image, "metadata": { "mek_slot": slots::name(SPARE_POOL, n) } },
        })
    }

    #[test]
    fn a_job_with_no_slot_takes_a_spare_with_no_volume_and_a_busy_spare_means_a_new_machine() {
        let (fly, _, p) = provider();
        let p = p.with_spares(1);
        // The spare's first job: no spare on Fly yet, so one is made, kept after its job, with no volume.
        fly.answer(200, json!([]));
        fly.answer(200, json!({ "id": "4d891de2f66587", "state": "created" }));
        assert_eq!(ready(p.start(&job())), Ok(MachineId("4d891de2f66587".to_owned())));
        let sent = lock(&fly.sent).clone();
        let config = &body(&sent[1])["config"];
        assert_eq!(config["auto_destroy"], json!(false));
        assert_eq!(config["metadata"]["mek_slot"], json!(slots::name(SPARE_POOL, 0)));
        assert!(config.get("mounts").is_none() && config["env"].get("MEK_JOB_CACHE").is_none(), "{config}");
        // Busy: the next job gets a new machine, which removes itself.
        fly.answer(200, json!({ "id": "148e21ea7e5089", "state": "created" }));
        assert_eq!(ready(p.start(&Job { id: "run1-other".to_owned(), ..job() })), Ok(MachineId("148e21ea7e5089".to_owned())));
        assert_eq!(body(&lock(&fly.sent)[2])["config"]["auto_destroy"], json!(true));
        // Stopped, the spare is free again: its next job updates it and starts it.
        fly.answer(200, json!({}));
        ready(p.stop(&MachineId("4d891de2f66587".to_owned()))).expect("stop");
        fly.answer(200, spare(7, "stopped", "old"));
        fly.answer(200, json!({}));
        fly.answer(200, json!({}));
        assert_eq!(ready(p.start(&Job { id: "run2-linux".to_owned(), ..job() })), Ok(MachineId("4d891de2f66587".to_owned())));
        let sent = lock(&fly.sent).clone();
        assert_eq!(sent[5].1, "https://api.machines.dev/v1/apps/simee-runners/machines/4d891de2f66587");
        assert_eq!(body(&sent[5])["config"]["env"]["MEK_JOB"], json!("run2-linux"));
        assert_eq!(sent[6].1, "https://api.machines.dev/v1/apps/simee-runners/machines/4d891de2f66587/start");
    }

    #[test]
    fn prewarm_makes_missing_spares_moves_stopped_ones_to_the_image_and_leaves_the_rest() {
        let (fly, _, p) = provider();
        let p = p.with_spares(3);
        let image = "registry.fly.io/simee-runners@sha256:ab";
        // Spare 0 is missing; 1 is stopped on an older image; 2 is on the image already.
        fly.answer(200, json!([]));
        fly.answer(200, json!({ "id": "4d891de2f66580", "state": "created" }));
        let mut made = spare(0, "starting", image);
        made["instance_id"] = json!("01HNEW");
        fly.answer(200, json!([made]));
        fly.answer(200, json!({ "ok": true }));
        fly.answer(200, json!([spare(1, "stopped", "old")]));
        fly.answer(200, json!({}));
        fly.answer(200, json!({}));
        fly.answer(200, json!([spare(2, "stopped", image)]));
        let (warmed, failed) = ready(p.prewarm());
        assert_eq!((warmed, failed.len()), (2, 0));
        let sent = lock(&fly.sent).clone();
        assert_eq!(sent.len(), 8, "{:?}", sent.iter().map(|s| &s.1).collect::<Vec<_>>());
        assert!(
            sent[3].1.ends_with("/4d891de2f66580/wait?state=stopped&timeout=25&instance_id=01HNEW"),
            "a new one is free once it is ready"
        );
        let made = &body(&sent[1])["config"];
        assert_eq!(made["init"], json!({ "entrypoint": ["/bin/true"], "cmd": [] }), "it does nothing but pull");
        assert_eq!(made["image"], json!(image));
        assert_eq!(body(&sent[5])["skip_launch"], json!(true));
        assert_eq!(sent[6].1, "https://api.machines.dev/v1/apps/simee-runners/machines/4d891de2f66581/start");
        // All free again for jobs.
        let spares = p.spares.as_ref().expect("spares");
        assert!((0..3).all(|_| spares.take(SPARE_POOL).is_some()));
    }

    /// Fly with every spare on the image, but for the first, about which it never answers.
    struct SlowFirst;

    impl Http for SlowFirst {
        async fn send(&self, _: Method, url: &str, _: &[(HeaderName, HeaderValue)], _: Option<Bytes>) -> Result<Answer, String> {
            let n = (0..MAX_SPARES).find(|n| url.ends_with(&format!("={}", slots::name(SPARE_POOL, *n))));
            let n = n.ok_or("not a look at a spare")?;
            if n == 0 {
                std::future::pending::<()>().await;
            }
            let body = json!([spare(n, "stopped", "registry.fly.io/simee-runners@sha256:ab")]).to_string();
            Ok(Answer { status: 200, body: Bytes::from(body) })
        }
    }

    /// A spare is a job's as soon as it is ready: one that Fly is slow with holds up only itself. There may be more
    /// spares than a repository may have slots.
    #[test]
    fn a_spare_that_is_ready_serves_a_job_while_another_still_warms() {
        let (_, clock, p) = provider();
        let p = FlyProvider::new(SlowFirst, clock, "simee-runners", "FlyV1 fm2_secret", p.template).expect("config").with_spares(20);
        let mut warming = std::pin::pin!(p.prewarm());
        assert!(futures_now(warming.as_mut()).is_none(), "the first is on its way");
        let spares = p.spares.as_ref().expect("spares");
        let free: Vec<u8> = std::iter::from_fn(|| spares.take(SPARE_POOL)).map(|t| t.n).collect();
        assert_eq!(free, (1..20).collect::<Vec<_>>());
    }

    #[test]
    fn a_start_refused_while_an_update_applies_waits_for_it_and_starts_again() {
        let (fly, _, p) = provider();
        let p = p.with_spares(1);
        fly.answer(200, json!([spare(0, "stopped", "old")]));
        fly.answer(200, json!({ "id": "4d891de2f66580", "instance_id": "01HUPD" }));
        fly.answer(412, json!({ "error": "machine still updating" }));
        fly.answer(200, json!({ "ok": true }));
        fly.answer(200, json!({}));
        let (warmed, failed) = ready(p.prewarm());
        assert_eq!((warmed, failed.len()), (1, 0), "{failed:?}");
        let sent = lock(&fly.sent).clone();
        assert_eq!(
            sent[3].1,
            "https://api.machines.dev/v1/apps/simee-runners/machines/4d891de2f66580/wait?state=stopped&timeout=25&instance_id=01HUPD"
        );
        assert_eq!(sent[4].1, "https://api.machines.dev/v1/apps/simee-runners/machines/4d891de2f66580/start");

        // A wait that runs out leaves the 412: the spare stays for the next prewarm.
        lock(&fly.sent).clear();
        fly.answer(200, json!([spare(0, "stopped", "older")]));
        fly.answer(200, json!({ "id": "4d891de2f66580", "instance_id": "01HUPE" }));
        fly.answer(412, json!({}));
        fly.answer(408, json!({}));
        let (warmed, failed) = ready(p.prewarm());
        assert_eq!((warmed, failed.len()), (0, 1));
        let sent: Vec<String> = lock(&fly.sent).iter().map(|s| s.1.clone()).collect();
        assert_eq!(sent.len(), 4, "no second start: {sent:?} {failed:?}");
    }

    #[test]
    fn a_seated_slot_starts_its_next_job_with_no_update() {
        let (fly, _, p, _slots) = slotted();
        let board = Arc::new(crate::board::Board::new(b"a secret of thirty-two characters".to_vec()));
        let p = p.with_seats(board.clone(), "https://mek.example");
        let id = "5683d920b1e08e";
        let spec = |job: &str| crate::job::Spec {
            id: job.to_owned(),
            function: "lint".to_owned(),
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
        };

        // Its config names an older job: one update, to a config with no job in it.
        let _job2 = board.post(spec("job2"));
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({ "id": id }));
        fly.answer(200, json!({ "ok": true }));
        assert_eq!(ready(p.start(&pooled("job2"))), Ok(MachineId(id.to_owned())));
        let sent = lock(&fly.sent).clone();
        let config = body(&sent[1])["config"].clone();
        let env = config["env"].as_object().expect("env");
        assert!(!env.contains_key("MEK_JOB") && !env.contains_key("MEK_JOB_TOKEN"), "{env:?}");
        assert_eq!(env["MEK_MACHINE_TOKEN"], json!(board.machine_token(id)));
        assert_eq!(env["MEK_URL"], json!("https://mek.example"));
        assert_eq!(board.seated(id, &board.machine_token(id)).map(|s| s.job), Some("job2".to_owned()));

        // The next job: the config is already right, so only the label and the start.
        board.forget("job2");
        fly.answer(200, json!({}));
        ready(p.stop(&MachineId(id.to_owned()))).expect("stop");
        let _job3 = board.post(spec("job3"));
        let mut stopped = slot_machine("stopped");
        stopped["config"] = config;
        fly.answer(200, stopped);
        fly.answer(204, json!({}));
        fly.answer(200, json!({ "ok": true }));
        assert_eq!(ready(p.start(&pooled("job3"))), Ok(MachineId(id.to_owned())));
        let sent = lock(&fly.sent).clone();
        let after: Vec<(String, String)> = sent[4..].iter().map(|s| (s.0.to_string(), s.1.clone())).collect();
        let base = format!("https://api.machines.dev/v1/apps/simee-runners/machines/{id}");
        assert_eq!(
            after,
            [
                ("GET".to_owned(), base.clone()),
                ("POST".to_owned(), format!("{base}/metadata/mek_job")),
                ("POST".to_owned(), format!("{base}/start")),
            ]
        );
        assert_eq!(body(&sent[5]), json!({ "value": "job3" }));
        assert_eq!(board.seated(id, &board.machine_token(id)).map(|s| s.job), Some("job3".to_owned()));
    }

    #[test]
    fn a_seated_start_that_fly_answers_412_waits_for_the_stop_and_starts_again() {
        let (fly, _, p, _slots) = slotted();
        let board = Arc::new(crate::board::Board::new(b"a secret of thirty-two characters".to_vec()));
        let p = p.with_seats(board.clone(), "https://mek.example");
        let id = "5683d920b1e08e";
        let spec = |job: &str| crate::job::Spec {
            id: job.to_owned(),
            function: "lint".to_owned(),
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
        };

        // Its config names an older job: one update, to a config with no job in it.
        let _job2 = board.post(spec("job2"));
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({ "id": id }));
        fly.answer(200, json!({ "ok": true }));
        assert_eq!(ready(p.start(&pooled("job2"))), Ok(MachineId(id.to_owned())));
        let sent = lock(&fly.sent).clone();
        let config = body(&sent[1])["config"].clone();
        let env = config["env"].as_object().expect("env");
        assert!(!env.contains_key("MEK_JOB") && !env.contains_key("MEK_JOB_TOKEN"), "{env:?}");
        assert_eq!(env["MEK_MACHINE_TOKEN"], json!(board.machine_token(id)));
        assert_eq!(env["MEK_URL"], json!("https://mek.example"));
        assert_eq!(board.seated(id, &board.machine_token(id)).map(|s| s.job), Some("job2".to_owned()));

        // The next job: the config is already right, so only the label and the start.
        board.forget("job2");
        fly.answer(200, json!({}));
        ready(p.stop(&MachineId(id.to_owned()))).expect("stop");
        let _job3 = board.post(spec("job3"));
        let mut stopped = slot_machine("stopped");
        stopped["config"] = config;
        fly.answer(200, stopped);
        fly.answer(204, json!({}));
        fly.answer(412, json!({ "error": "failed_precondition" }));
        fly.answer(200, json!({ "ok": true }));
        fly.answer(200, json!({ "ok": true }));
        assert_eq!(ready(p.start(&pooled("job3"))), Ok(MachineId(id.to_owned())));
        let sent = lock(&fly.sent).clone();
        let base = format!("https://api.machines.dev/v1/apps/simee-runners/machines/{id}");
        let tail: Vec<String> = sent[sent.len() - 2..].iter().map(|s| s.1.clone()).collect();
        assert_eq!(tail, [format!("{base}/wait?state=stopped&timeout={UPDATE_WAIT_SECS}&instance_id=01HMVX"), format!("{base}/start")]);
    }

    /// A seated start updates no config, so it says on the machine itself that a `bazel` job's slot holds an output base.
    #[test]
    fn a_seated_bazel_start_says_on_the_machine_what_the_slot_will_hold() {
        let (fly, _, p, _slots) = slotted();
        let board = Arc::new(crate::board::Board::new(b"a secret of thirty-two characters".to_vec()));
        let p = p.with_seats(board.clone(), "https://mek.example");
        let id = "5683d920b1e08e";
        let spec = |job: &str| crate::job::Spec {
            id: job.to_owned(),
            function: "lint".to_owned(),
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
        };
        let _job = board.post(spec("job2"));
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({ "id": id }));
        fly.answer(200, json!({ "ok": true }));
        ready(p.start(&pooled("job2"))).expect("started");
        let mut stopped = slot_machine("stopped");
        stopped["config"] = body(&lock(&fly.sent)[1])["config"].clone();
        fly.answer(200, json!({}));
        ready(p.stop(&MachineId(id.to_owned()))).expect("stop");

        let _job = board.post(spec("job3"));
        let mut job = pooled("job3");
        job.pool.as_mut().expect("a pool").kind = "bazel".to_owned();
        fly.answer(200, stopped);
        for _ in 0..3 {
            fly.answer(200, json!({}));
        }
        let before = lock(&fly.sent).len();
        assert_eq!(ready(p.start(&job)), Ok(MachineId(id.to_owned())));
        let sent = lock(&fly.sent).clone();
        let calls: Vec<&str> =
            sent[before..].iter().filter(|s| s.0 == Method::POST).filter_map(|s| s.1.rsplit_once(id)).map(|s| s.1).collect();
        assert_eq!(calls, ["/metadata/mek_job", "/start", "/metadata/mek_bazel"], "one write of the metadata after the other");
        assert_eq!(body(sent.last().expect("sent")), json!({ "value": "1" }));
        assert!(sent[before..].iter().all(|s| s.0 != Method::POST || !s.1.ends_with(&format!("/machines/{id}"))), "still no update");
    }

    #[test]
    fn a_slots_next_job_updates_its_stopped_machine_and_starts_it() {
        let (fly, _, p, slots) = slotted();
        // A machine mek made before a restart is found by its slot's name.
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({ "id": "5683d920b1e08e" }));
        fly.answer(200, json!({ "ok": true }));
        assert_eq!(ready(p.start(&pooled("job2"))), Ok(MachineId("5683d920b1e08e".to_owned())));
        let sent = lock(&fly.sent).clone();
        assert_eq!(sent[1].1, "https://api.machines.dev/v1/apps/simee-runners/machines/5683d920b1e08e");
        let update = body(&sent[1]);
        assert_eq!(update["skip_launch"], json!(true));
        assert_eq!(update["config"]["env"]["MEK_JOB"], json!("job2"));
        assert_eq!(update["config"]["mounts"][0]["volume"], json!("vol_slot"));
        assert_eq!(sent[2].1, "https://api.machines.dev/v1/apps/simee-runners/machines/5683d920b1e08e/start");

        // Stopped, the slot is free and its machine known: no lookup, but a wait while it still stops.
        fly.answer(200, json!({}));
        ready(p.stop(&MachineId("5683d920b1e08e".to_owned()))).expect("stop");
        fly.answer(200, slot_machine("stopping"));
        fly.answer(200, json!({ "ok": true }));
        fly.answer(200, json!({}));
        fly.answer(200, json!({}));
        assert_eq!(ready(p.start(&pooled("job3"))), Ok(MachineId("5683d920b1e08e".to_owned())));
        let sent = lock(&fly.sent).clone();
        assert_eq!(sent[4].1, "https://api.machines.dev/v1/apps/simee-runners/machines/5683d920b1e08e");
        assert_eq!(
            sent[5].1,
            "https://api.machines.dev/v1/apps/simee-runners/machines/5683d920b1e08e/wait?state=stopped&timeout=15&instance_id=01HMVX"
        );
        assert_eq!(body(&sent[6])["config"]["env"]["MEK_JOB"], json!("job3"));
        assert!(slots.take("o/r").is_none());
    }

    #[test]
    fn a_job_gets_a_clean_machine_when_its_slot_is_busy_or_refused() {
        let (fly, _, p, slots) = slotted();
        let held = slots.take("o/r").expect("the only slot");
        fly.answer(200, json!({ "id": "148e21ea7e5089" }));
        assert_eq!(ready(p.start(&pooled("job4"))), Ok(MachineId("148e21ea7e5089".to_owned())));
        assert_eq!(body(&lock(&fly.sent)[0])["config"]["auto_destroy"], json!(true), "a clean machine");
        slots.release(&held, false);

        // An update Fly refuses started nothing: a clean machine, and the slot is looked up again next time.
        lock(&fly.sent).clear();
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(412, json!({}));
        fly.answer(200, json!({ "id": "148e21ea7e5089" }));
        assert_eq!(ready(p.start(&pooled("job5"))), Ok(MachineId("148e21ea7e5089".to_owned())));
        assert_eq!(body(&lock(&fly.sent)[2])["config"]["auto_destroy"], json!(true));
        assert_eq!(slots.take("o/r").map(|t| t.machine), Some(None));
    }

    /// Fly's refusal of a new machine, as it came on 2026-12-27.
    fn at_limit(fly: &Fly) {
        fly.answer(422, json!({ "error": "Your organization has reached its machine limit." }));
    }

    /// 40 jobs of simee got no machine on 2026-12-27, while its slots and the spares were about to come free.
    #[tokio::test(start_paused = true)]
    async fn a_job_refused_for_flys_machine_limit_takes_the_slot_that_comes_free() {
        let (fly, _, p, slots) = slotted();
        let held = slots.take("o/r").expect("the only slot");
        // At the start, and once more before the slot comes.
        at_limit(&fly);
        at_limit(&fly);
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({ "id": "5683d920b1e08e" }));
        fly.answer(200, json!({ "ok": true }));
        let began = tokio::time::Instant::now();
        let comes = first_ask("job1").saturating_add(Duration::from_secs(20));
        let free = async {
            tokio::time::sleep(comes).await;
            slots.release(&held, false);
        };
        let job = pooled("job1");
        let (started, ()) = tokio::join!(p.start(&job), free);
        assert_eq!(started, Ok(MachineId("5683d920b1e08e".to_owned())));
        assert_eq!((began.elapsed(), creates(&fly)), (comes, 2), "as soon as it was free");
        assert!(slots.take("o/r").is_none(), "the job holds the slot");
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_with_no_slots_takes_the_spare_that_comes_free_at_flys_machine_limit() {
        let (fly, _, p) = provider();
        let p = p.with_spares(1);
        let spares = p.spares.as_ref().expect("a spare");
        let held = spares.take(SPARE_POOL).expect("the only spare");
        at_limit(&fly);
        at_limit(&fly);
        fly.answer(200, json!([spare(0, "stopped", "registry.fly.io/mek@sha256:0")]));
        fly.answer(200, json!({ "id": "d8d9d3b2c1a0e5" }));
        fly.answer(200, json!({ "ok": true }));
        let free = async {
            tokio::time::sleep(first_ask(&job().id).saturating_add(Duration::from_secs(5))).await;
            spares.release(&held, false);
        };
        let job = job();
        let (started, ()) = tokio::join!(p.start(&job), free);
        started.expect("the spare");
        assert_eq!(creates(&fly), 2);
        assert!(spares.take(SPARE_POOL).is_none(), "the job holds the spare");
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_at_flys_machine_limit_gets_a_new_machine_once_another_has_gone() {
        let (fly, _, p) = provider();
        at_limit(&fly);
        fly.answer(429, json!({}));
        fly.answer(200, json!({ "id": "148e21ea7e5089" }));
        let began = tokio::time::Instant::now();
        assert_eq!(p.start(&job()).await, Ok(MachineId("148e21ea7e5089".to_owned())));
        assert_eq!(began.elapsed(), first_ask(&job().id).saturating_add(LIMIT_RETRY));
    }

    /// A free spare that never starts is tried once between two asks for a new machine, and the wait still ends.
    #[tokio::test(start_paused = true)]
    async fn a_job_at_flys_machine_limit_gets_flys_refusal_when_nothing_comes() {
        let (fly, _, p) = provider();
        let p = p.with_spares(1);
        // The spare has no machine, so it needs a new one too: when the job starts, then after each of the four asks.
        fly.answer(200, json!([]));
        at_limit(&fly);
        at_limit(&fly);
        for _ in 0..4 {
            at_limit(&fly);
            fly.answer(200, json!([]));
            at_limit(&fly);
        }
        let began = tokio::time::Instant::now();
        let Err(ProviderError::Refused(why)) = p.start(&job()).await else { panic!("expected Fly's refusal") };
        assert!(why.contains("machine limit"), "{why}");
        assert_eq!((began.elapsed(), creates(&fly)), (LIMIT_WAIT, 10));
        assert!(lock(&fly.answers).is_empty(), "every answer was asked for");
        assert!(p.spares.as_ref().is_some_and(|s| s.take(SPARE_POOL).is_some()), "the spare is free");
    }

    /// The wait's end gives up no start: one that is under way then goes on, as it may be running the job.
    #[tokio::test(start_paused = true)]
    async fn a_start_under_way_when_the_wait_at_flys_machine_limit_ends_is_kept() {
        let (fly, _, p, slots) = slotted();
        let held = slots.take("o/r").expect("the only slot");
        // At the start, then at each ask.
        for _ in 0..5 {
            at_limit(&fly);
        }
        // After the last ask, before the wait's end.
        let left = LIMIT_RETRY.saturating_sub(first_ask("job1")).min(Duration::from_secs(5)).checked_div(2).unwrap_or_default();
        let gate = p.gate(&MachineId("5683d920b1e08e".to_owned()));
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({ "id": "5683d920b1e08e" }));
        fly.answer(200, json!({ "ok": true }));
        let began = tokio::time::Instant::now();
        let free = async {
            // A sweep has the slot's machine from just before the wait's end until after it.
            let sweep = gate.lock_owned().await;
            tokio::time::sleep(LIMIT_WAIT.saturating_sub(left)).await;
            slots.release(&held, false);
            tokio::time::sleep(left.saturating_add(Duration::from_secs(5))).await;
            drop(sweep);
        };
        let job = pooled("job1");
        let (started, ()) = tokio::join!(p.start(&job), free);
        assert_eq!(started, Ok(MachineId("5683d920b1e08e".to_owned())));
        assert_eq!(began.elapsed(), LIMIT_WAIT.saturating_add(Duration::from_secs(5)));
    }

    /// Any other refusal is no wait: the job hears at once.
    #[tokio::test(start_paused = true)]
    async fn another_refusal_of_a_new_machine_is_not_waited_for() {
        let (fly, _, p) = provider();
        fly.answer(422, json!({ "error": "invalid config" }));
        let began = tokio::time::Instant::now();
        assert!(matches!(p.start(&job()).await, Err(ProviderError::Refused(_))));
        assert_eq!((began.elapsed(), creates(&fly)), (Duration::ZERO, 1));
    }

    fn needing(id: &str) -> Job {
        Job { pool: Some(crate::provider::Pool { repo: "o/r".to_owned(), kind: "bazel".to_owned(), wait: Wait::Always }), ..pooled(id) }
    }

    /// Calls that made a machine: a create, which is a POST to the machines' own path.
    fn creates(fly: &Fly) -> usize {
        lock(&fly.sent).iter().filter(|s| s.0 == Method::POST && s.1.ends_with("/machines")).count()
    }

    /// Fly that answers as if nothing had been made yet, and the job's run ends during its call number `ends`.
    struct EndsAt {
        ends: usize,
        tell: tokio::sync::watch::Sender<bool>,
        sent: Mutex<Vec<String>>,
    }

    impl Http for Arc<EndsAt> {
        async fn send(&self, method: Method, url: &str, _: &[(HeaderName, HeaderValue)], _: Option<Bytes>) -> Result<Answer, String> {
            tokio::task::yield_now().await;
            let mut sent = lock(&self.sent);
            sent.push(format!("{method} {}", url.rsplit_once('/').map_or(url, |(_, last)| last)));
            if sent.len() == self.ends {
                self.tell.send_replace(true);
            }
            let body = if method == Method::GET { json!([]) } else { json!({ "id": "vol_slot", "name": "v", "state": "created" }) };
            Ok(Answer { status: 200, body: Bytes::from(body.to_string()) })
        }
    }

    /// Neither a slot's nor a spare's first machine is made for a job whose run has ended, and no volume either.
    #[tokio::test]
    async fn a_job_nobody_wants_makes_no_first_machine_of_a_slot_or_a_spare() {
        for (slot, ends, calls) in [(false, 1, 1), (true, 1, 1), (true, 2, 2), (true, 3, 3)] {
            let (tell, told) = tokio::sync::watch::channel(false);
            let fly = Arc::new(EndsAt { ends, tell, sent: Mutex::default() });
            let (_, clock, p) = provider();
            let slots = Arc::new(Slots::new(slots::parse("o/r=1:100").expect("plan")));
            let p = FlyProvider::new(fly.clone(), clock, "simee-runners", "FlyV1 fm2_secret", p.template).expect("config");
            let p = p.with_slots(slots.clone()).with_spares(1);
            let job = if slot { pooled("job1") } else { job() };
            let started = crate::provider::UNWANTED.scope(told, p.start(&job)).await;
            assert!(matches!(started, Err(ProviderError::Refused(_))), "{started:?}");
            let sent = lock(&fly.sent).clone();
            assert_eq!(sent.len(), calls, "{sent:?}");
            assert!(!sent.contains(&"POST machines".to_owned()), "{sent:?}");
            assert!(slots.take("o/r").is_some() && p.spares.as_ref().is_some_and(|s| s.take(SPARE_POOL).is_some()), "both are free");
        }
    }

    /// A job whose run ends while it waits for its slot, or for the slot's machine to stop, starts nowhere: the slot is the
    /// next job's, and the money goes back.
    #[tokio::test(start_paused = true)]
    async fn a_job_nobody_wants_stops_waiting_for_its_start() {
        use crate::bookings::Bookings as _;
        for stops in [false, true] {
            let (fly, clock, p, slots) = slotted();
            let held = if stops {
                fly.answer(200, json!([slot_machine("started")]));
                fly.answer(200, json!({ "ok": true }));
                None
            } else {
                slots.take("o/r")
            };
            let gate = p.gate(&MachineId("5683d920b1e08e".to_owned())).lock_owned().await;
            let board = Arc::new(crate::board::Board::new(b"a secret of thirty-two characters".to_vec()));
            let bookings = Arc::new(crate::MemBookings::new());
            let budget = crate::Budget { limit: crate::Cents(2_600), server: crate::Cents::ZERO, warns: false };
            bookings.set_budget("tinkworks", budget).await.expect("a budget");
            let ids = Arc::new(mek_core::idgen::Random::default());
            let d = Arc::new(crate::dispatch::Dispatcher::new(p, bookings.clone(), board.clone(), clock, ids, "https://mek.example"));
            let request = crate::dispatch::Request { pool: needing("job7").pool, ..crate::dispatch::tests::request(600) };
            let run = tokio::spawn(async move { d.run(request).await });
            tokio::time::sleep(Duration::from_secs(5)).await;
            let open = bookings.all_open().await.expect("the store");
            assert_eq!(open.len(), 1);
            board.unwant(&open[0].id);
            drop(gate);
            let began = tokio::time::Instant::now();
            let ended = run.await.expect("joined");
            assert!(matches!(ended, Err(crate::dispatch::DispatchError::Start(ProviderError::Refused(_)))), "{ended:?}");
            assert_eq!(began.elapsed(), Duration::ZERO, "at once");
            assert_eq!(bookings.all_open().await.expect("the store"), []);
            assert!(!paths(&fly).iter().any(|p| p.starts_with("POST")), "{:?}", paths(&fly));
            if let Some(held) = held {
                slots.release(&held, false);
            }
            assert!(slots.take("o/r").is_some(), "the slot is free");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_that_needs_a_slot_waits_again_when_the_slots_machine_is_still_running() {
        let (fly, _, p, slots) = slotted();
        // Past the 15 s the last job's machine had to stop in: the job doesn't get a clean machine.
        fly.answer(200, json!([slot_machine("started")]));
        fly.answer(408, json!({ "error": "timeout" }));
        // Stopped by the next try.
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({ "id": "5683d920b1e08e" }));
        fly.answer(200, json!({ "ok": true }));
        assert_eq!(p.start(&needing("job7")).await, Ok(MachineId("5683d920b1e08e".to_owned())));
        assert_eq!(creates(&fly), 0, "no spare and no clean machine: {:?}", lock(&fly.sent));
        let waits: Vec<String> = lock(&fly.sent).iter().filter(|s| s.1.contains("/wait?")).map(|s| s.1.clone()).collect();
        assert!(waits[0].contains("timeout=25"), "{waits:?}");
        assert!(slots.take("o/r").is_none(), "the job holds the slot");
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_that_needs_a_slot_waits_again_for_any_refusal_of_its_slot() {
        let (fly, _, p, _slots) = slotted();
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(412, json!({ "error": "failed_precondition" }));
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({ "id": "5683d920b1e08e" }));
        fly.answer(200, json!({ "ok": true }));
        let began = tokio::time::Instant::now();
        assert_eq!(p.start(&needing("job8")).await, Ok(MachineId("5683d920b1e08e".to_owned())));
        assert_eq!(creates(&fly), 0, "{:?}", lock(&fly.sent));
        assert_eq!(began.elapsed(), RETRY_PAUSE, "a pause between the tries, so Fly isn't asked in a loop");
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_that_needs_a_slot_says_mek_set_the_limit_when_no_slot_comes() {
        let (fly, _, p, _slots) = slotted();
        for _ in 0..100 {
            fly.answer(200, json!([slot_machine("started")]));
            fly.answer(408, json!({ "error": "timeout" }));
        }
        let began = tokio::time::Instant::now();
        let Err(ProviderError::Refused(why)) = p.start(&needing("job9")).await else { panic!("expected a refusal") };
        assert!(why.contains("no slot came in 5 minutes") && why.contains("mek's own limit"), "{why}");
        assert!(began.elapsed() <= SLOT_LIMIT, "{:?}", began.elapsed());
        assert_eq!(creates(&fly), 0, "no clean machine");
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_that_needs_a_slot_stops_waiting_for_a_held_slot_at_the_limit() {
        let (fly, _, p, slots) = slotted();
        let held = slots.take("o/r").expect("the only slot");
        let began = tokio::time::Instant::now();
        let Err(ProviderError::Refused(why)) = p.start(&needing("job10")).await else { panic!("expected a refusal") };
        assert!(why.contains("no slot came"), "{why}");
        assert_eq!(began.elapsed(), SLOT_LIMIT);
        assert!(lock(&fly.sent).is_empty(), "Fly wasn't asked");
        slots.release(&held, false);
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_that_needs_a_slot_is_not_started_twice_when_its_start_got_no_answer() {
        let (fly, _, p, slots) = slotted();
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({}));
        fly.no_answer();
        assert!(matches!(p.start(&needing("job11")).await, Err(ProviderError::Failed(_))), "it may be running the job");
        assert_eq!(lock(&fly.sent).len(), 3, "no second try and no clean machine");
        assert!(slots.take("o/r").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_still_takes_a_clean_machine_when_its_slots_machine_is_still_running() {
        let (fly, _, p, _slots) = slotted();
        let build = Job {
            pool: Some(crate::provider::Pool { repo: "o/r".to_owned(), kind: "lint".to_owned(), wait: Wait::For(Duration::from_secs(90)) }),
            ..pooled("job12")
        };
        fly.answer(200, json!([slot_machine("started")]));
        fly.answer(408, json!({ "error": "timeout" }));
        fly.answer(200, json!({ "id": "148e21ea7e5089" }));
        assert_eq!(p.start(&build).await, Ok(MachineId("148e21ea7e5089".to_owned())));
        assert_eq!(creates(&fly), 1);
        assert!(lock(&fly.sent)[1].1.contains("timeout=15"), "{:?}", lock(&fly.sent)[1]);
    }

    #[test]
    fn a_start_with_no_answer_is_not_retried_on_a_clean_machine() {
        let (fly, _, p, slots) = slotted();
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({}));
        fly.no_answer();
        assert!(matches!(ready(p.start(&pooled("job6"))), Err(ProviderError::Failed(_))), "it may be running the job");
        assert_eq!(lock(&fly.sent).len(), 3, "no clean machine as well");
        assert!(slots.take("o/r").is_some(), "the slot is free; its next job waits for the machine");
    }

    #[test]
    fn a_slots_job_pays_from_its_own_start() {
        let (fly, clock, p, _) = slotted();
        let start = T0 * 1000;
        clock.advance(Duration::from_secs(600));
        // An hour-old run of another job, then this one's 5 minutes.
        let events = json!([
            { "type": "start", "timestamp": start - 3_600_000 }, { "type": "exit", "timestamp": start - 3_000_000 },
            { "type": "update", "timestamp": start - 1000 },
            { "type": "start", "timestamp": start }, { "type": "exit", "timestamp": start + 300_000 },
        ]);
        fly.answer(200, machine("stopped", events));
        assert_eq!(ready(p.status(&MachineId("148e21ea7e5089".to_owned()))), Ok(Status { state: State::Stopped, cost: Cents(4) }));
    }

    /// A job on a seated slot whose start got no answer, through the dispatcher; then Fly would answer a create with
    /// `create`. Gives the calls that made a machine, and the booking.
    async fn seated_start_lost(create: u16, again: bool) -> (usize, crate::bookings::Booked) {
        use crate::bookings::Bookings as _;
        let (fly, clock, p, _slots) = slotted();
        let board = Arc::new(crate::board::Board::new(b"a secret of thirty-two characters".to_vec()));
        let p = Arc::new(p.with_seats(board.clone(), "https://mek.example"));
        let id = "5683d920b1e08e";
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({ "id": id }));
        fly.answer(200, json!({ "ok": true }));
        p.start(&pooled("job2")).await.expect("first");
        let config = body(&lock(&fly.sent)[1])["config"].clone();
        fly.answer(200, json!({}));
        p.stop(&MachineId(id.to_owned())).await.expect("stop");
        let mut stopped = slot_machine("stopped");
        stopped["config"] = config;
        stopped["instance_id"] = json!("01HMVX");
        fly.answer(200, stopped);
        fly.answer(204, json!({}));
        if again {
            fly.answer(412, json!({}));
            fly.answer(200, json!({ "ok": true }));
        }
        fly.no_answer();
        fly.answer(create, json!({ "id": "148e21ea7e5089", "error": "no capacity" }));
        let bookings = Arc::new(crate::bookings::MemBookings::new());
        let budget = crate::ledger::Budget { limit: Cents(2_600), server: Cents::ZERO, warns: false };
        bookings.set_budget("o", budget).await.expect("budget");
        let ids = Arc::new(mek_core::idgen::Sequence::new("job"));
        let d = crate::dispatch::Dispatcher::new(p, bookings.clone(), board.clone(), clock, ids, "https://mek.example");
        let spec = crate::job::Spec {
            id: String::new(),
            function: "lint".to_owned(),
            source: crate::job::Source::Tarball { url: "u".to_owned(), token: "t".to_owned(), commit: "c".to_owned() },
            workspace: String::new(),
            prepare: vec![],
            fetch: crate::fetch::Fetch::default(),
            argv: vec!["true".to_owned()],
            env: std::collections::BTreeMap::new(),
            time_limit_secs: 1800,
            overlay: Vec::new(),
            git: false,
            tree: None,
            packages: None,
            network: crate::job::Network::None,
            handoff: None,
            round: 0,
            parts: Vec::new(),
        };
        let request = crate::dispatch::Request {
            tenant: "o".to_owned(),
            job: "1".to_owned(),
            size: Size::PERFORMANCE_8X,
            spec,
            pool: pooled("x").pool,
            key: Some("k".to_owned()),
            reported: None,
        };
        // On a clean machine it would wait for a report that never comes.
        let _ = tokio::time::timeout(Duration::from_secs(60), d.run(request)).await;
        let booked = bookings.get(&crate::dispatch::stable_id("o", "k")).await.expect("store").expect("booked");
        (creates(&fly), booked)
    }

    /// The job may be running on the slot: no second machine, and its money stays booked.
    #[tokio::test(start_paused = true)]
    async fn a_seated_start_with_no_answer_is_no_refusal() {
        for (create, again) in [(422, false), (200, false), (422, true), (200, true)] {
            let (creates, booked) = seated_start_lost(create, again).await;
            assert_eq!((creates, booked.closed), (0, false), "{create} {again}");
        }
    }

    /// Fly turned the request away for its rate: nothing was made, and the job asks again.
    #[tokio::test(start_paused = true)]
    async fn a_job_refused_for_too_many_requests_asks_again() {
        let (fly, _, p) = provider();
        fly.answer(429, json!({}));
        fly.answer(200, json!({ "id": "148e21ea7e5089" }));
        let began = tokio::time::Instant::now();
        assert_eq!(p.start(&job()).await, Ok(MachineId("148e21ea7e5089".to_owned())));
        assert_eq!((began.elapsed(), creates(&fly)), (first_ask(&job().id), 2));
    }

    /// Jobs refused in one burst don't ask again in one: Fly takes about one such call a second.
    #[test]
    fn jobs_refused_together_ask_again_at_different_moments() {
        let ids = (0..40).map(|n| crate::dispatch::stable_id("t", &format!("job {n}")));
        let mut asks: Vec<Duration> = ids.map(|id| first_ask(&id)).collect();
        assert!(asks.iter().all(|ask| *ask < LIMIT_RETRY), "{asks:?}");
        asks.sort_unstable();
        let most = asks.iter().map(|a| asks.iter().filter(|b| **b >= *a && b.saturating_sub(*a) < Duration::from_secs(1)).count()).max();
        assert!(most.is_some_and(|most| most <= 6), "{most:?} in one second: {asks:?}");
    }

    /// A sweep holds the slot's machine while it stops it: the job doesn't wait for that to end.
    #[tokio::test(start_paused = true)]
    async fn a_job_gets_a_clean_machine_when_a_sweep_holds_its_slot() {
        let (fly, _, p, _slots) = slotted();
        let _sweep = p.gate(&MachineId("5683d920b1e08e".to_owned())).lock_owned().await;
        fly.answer(200, json!([slot_machine("stopped")]));
        fly.answer(200, json!({ "id": "148e21ea7e5089" }));
        let started = tokio::time::timeout(Duration::from_secs(60), p.start(&pooled("job2"))).await.expect("in time");
        assert_eq!(started, Ok(MachineId("148e21ea7e5089".to_owned())));
    }

    /// The first attempt lost its start: its label went on the slot, the start didn't take effect, and the slot was given
    /// back. The list still shows that label; by the next call another job works there, or has only its seat yet.
    #[tokio::test(start_paused = true)]
    async fn a_slot_that_works_for_another_job_by_now_is_not_taken_over() {
        use crate::bookings::Bookings as _;
        let slot = "5683d920b1e08e";
        let key = crate::dispatch::stable_id("o", "k");
        for labeled in [true, false] {
            let (fly, clock, p, _slots) = slotted();
            let board = Arc::new(crate::board::Board::new(b"a secret of thirty-two characters".to_vec()));
            let p = Arc::new(p.with_seats(board.clone(), "https://mek.example"));
            let bookings = Arc::new(crate::bookings::MemBookings::new());
            let budget = crate::ledger::Budget { limit: Cents(2_600), server: Cents::ZERO, warns: false };
            bookings.set_budget("o", budget).await.expect("budget");
            let ask = crate::bookings::Ask {
                id: key.clone(),
                tenant: "o".to_owned(),
                job: "1".to_owned(),
                size: Size::PERFORMANCE_8X,
                time_limit: Duration::from_mins(35),
                now: Duration::from_secs(T0),
            };
            bookings.book(&ask).await.expect("booked");
            let _other = board.post(spec("other001"));
            board.seat(slot, "other001");
            let of = |state: &str, job: &str| {
                let mut m = slot_machine(state);
                m["config"]["metadata"][JOB_KEY] = json!(job);
                m["config"]["guest"] = json!({ "cpu_kind": "performance", "cpus": 8, "memory_mb": 16384 });
                m
            };
            fly.answer(200, json!([of("stopped", &key)]));
            fly.answer(200, of("started", if labeled { "other001" } else { &key }));
            // It asks for a machine of its own, and Fly refuses.
            fly.answer(422, json!({}));
            fly.answer(422, json!({}));
            let ids = Arc::new(mek_core::idgen::Sequence::new("job"));
            let d = crate::dispatch::Dispatcher::new(p, bookings.clone(), board.clone(), clock, ids, "https://mek.example");
            let request = crate::dispatch::Request {
                tenant: "o".to_owned(),
                job: "1".to_owned(),
                size: Size::PERFORMANCE_8X,
                spec: spec(""),
                pool: None,
                key: Some("k".to_owned()),
                reported: None,
            };
            let ran = tokio::time::timeout(Duration::from_secs(60), d.run(request)).await;
            assert!(ran.is_ok(), "it waits for a report that can't come");
            assert_eq!(board.seated(slot, &board.machine_token(slot)).map(|s| s.job), Some("other001".to_owned()));
            assert_eq!(bookings.get(&key).await.expect("store").expect("booked").machine, None);
            assert!(!paths(&fly).iter().any(|p| p.ends_with("/stop")), "{:?}", paths(&fly));
        }
    }

    fn spec(id: &str) -> crate::job::Spec {
        crate::job::Spec {
            id: id.to_owned(),
            function: "lint".to_owned(),
            source: crate::job::Source::Tarball { url: "u".to_owned(), token: "t".to_owned(), commit: "c".to_owned() },
            workspace: String::new(),
            prepare: vec![],
            fetch: crate::fetch::Fetch::default(),
            argv: vec!["true".to_owned()],
            env: std::collections::BTreeMap::new(),
            time_limit_secs: 1800,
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
}
