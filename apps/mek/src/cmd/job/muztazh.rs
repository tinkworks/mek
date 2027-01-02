//! A job's crates through muztazh (`mek_machines::muztazh`, docs/machines.md, "Crates through muztazh"): a `cargo fetch` of
//! its own before `prepare`, which then finds every crate there.
//!
//! cargo has the token, and the repository isn't trusted with it. So:
//!
//! - Only on a clean machine, where no earlier job could write to cargo or its home ([`not_here`]).
//! - Before anything of the repository's ran, and never after ([`ready`]), in an empty folder that the job can't write to ([`Cargo::new`]): cargo reads no
//!   configuration of the repository's there, nor rustup its toolchain file. mek reads that one, and names the toolchain.
//! - All that cargo prints goes through [`Mask`] before it is logged, kept or judged.
//! - Whether crates.io may stand in is what muztazh answers mek ([`Cargo::judge`]), not what cargo prints.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use http::{HeaderValue, Method, StatusCode, header};
use mek_client::{ClientOptions, HttpClient};
use mek_core::clock::lock;
use mek_machines::job::Spec;
use mek_machines::muztazh::{Answer, Crates, HELD, REFUSED, TOKEN_PREFIX, first_line};

use super::{EXIT_POLL, LOG_EVERY, Tools, environment, job_cache, remove_any};

/// cargo's variable for the token of the registry that [`Cargo::settings`] calls `muztazh`.
const TOKEN_ENV: &str = "CARGO_REGISTRIES_MUZTAZH_TOKEN";

/// The tries with the network, as `commands::FETCH` has them: first one that drops a slow download, then one without that limit.
const TRIES: [&[(&str, &str)]; 2] = [&[("CARGO_HTTP_LOW_SPEED_LIMIT", "1000000"), ("CARGO_HTTP_TIMEOUT", "10")], &[]];

/// How long muztazh may take to answer [`Cargo::judge`]. It waits up to 15 s itself for who published a version.
const LOOK: Duration = Duration::from_secs(20);

/// The most of cargo's output that is looked at once it failed: its end.
const JUDGED: usize = 256 << 10;

/// The longest line of cargo's that is kept.
const MAX_LINE: usize = 64 << 10;

/// Why the job fails: muztazh answered, so crates.io isn't asked instead.
#[derive(Debug)]
enum Refused {
    /// By muztazh itself, or for what the repository says: another try ends the same.
    Surely(String),
    /// cargo failed, and muztazh is well.
    Failed,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Surely(why) => f.write_str(why),
            Refused::Failed => f.write_str(FAILED),
        }
    }
}

impl std::error::Error for Refused {}

/// Whether `why`, from a fetch phase, stays true without the restored crates.
pub(super) fn is_sure(why: &anyhow::Error) -> bool {
    matches!(why.downcast_ref(), Some(Refused::Surely(_)))
}

/// Whether `why`, a fetch phase's end, is a failed check and not a machine that couldn't run the job: unless something else
/// was said of it since, as that the disk was full.
pub(super) fn fails_the_check(why: &anyhow::Error) -> bool {
    why.downcast_ref::<Refused>().is_some_and(|refused| refused.to_string() == why.to_string())
}

/// Where a job's crates came from.
#[derive(Debug, Default)]
pub(super) struct Through {
    fell_back: bool,
}

/// The crates through muztazh, if the spec says so, and only then `prepare`, the first of the spec's commands. What fails
/// with crates that were `restored` is tried once more without them, each of the two by itself: once `prepare` has begun,
/// nothing is fetched with a token. So a job whose crates came through muztazh ends when `prepare` fails.
pub(super) async fn ready(spec: &Spec, dir: &Path, restored: bool, t: &Tools<'_>) -> anyhow::Result<Through> {
    let mut through = Through::default();
    if let Some(crates) = &spec.fetch.muztazh {
        through.crates(crates, spec, dir, restored, t).await?;
    }
    let again = restored && (spec.fetch.muztazh.is_none() || through.fell_back);
    match super::prepare(spec, dir, t.home, t.host, t.mek).await {
        Err(why) if again => {
            without_restored(&why, t)?;
            super::prepare(spec, dir, t.home, t.host, t.mek).await?;
        }
        prepared => prepared?,
    }
    Ok(through)
}

/// Takes the restored crates away after `why`: all of cargo's home, with what it unpacked from them and the stamps that
/// say the fetch is done.
fn without_restored(why: &anyhow::Error, t: &Tools<'_>) -> anyhow::Result<()> {
    say(t, &format!("mek job: {why:#}\nmek job: once more, without the restored crates\n"));
    t.host.end_job_processes();
    remove_any(&t.home.join(".cargo"))
}

impl Through {
    /// Whether what cargo downloaded may be kept for other jobs: not when crates.io stood in, as no job that goes through
    /// muztazh could use it.
    pub(super) fn may_keep(&self) -> bool {
        !self.fell_back
    }

    /// Every fetch with the job's token. Afterwards there is none, neither here nor at mek.
    async fn crates(&mut self, crates: &Crates, spec: &Spec, dir: &Path, restored: bool, t: &Tools<'_>) -> anyhow::Result<()> {
        let mut given = None;
        match self.fetch(crates, spec, dir, &mut given, t).await {
            // A version that is held back is so without the restored crates, too.
            Err(why) if restored && given.is_some() && !is_sure(&why) => {
                without_restored(&why, t)?;
                self.fetch(crates, spec, dir, &mut given, t).await?;
            }
            fetched => fetched?,
        }
        if given.is_none() {
            t.mek.no_crates_token().await?;
        }
        Ok(())
    }

    /// `given`: what mek answered for the token, which a second try uses again.
    async fn fetch(&mut self, crates: &Crates, spec: &Spec, dir: &Path, given: &mut Option<Answer>, t: &Tools<'_>) -> anyhow::Result<()> {
        if let Some(why) = not_here(job_cache().is_some(), t.host.switches_user()) {
            self.fell_back = true;
            say(t, &format!("mek job: {why}: its crates come from crates.io, not through muztazh\n"));
            return Ok(());
        }
        // Nothing that could read the environment of a process of this user's.
        t.host.end_job_processes();
        let limit = Duration::from_secs(spec.time_limit_secs);
        let toolchain = toolchain(dir, &spec.workspace)?;
        let cargo = Cargo::new(crates, dir, toolchain, t.host.tool("cargo"), limit, t)?;
        cargo.install(t).await?;
        let done = self.with(&cargo, given, t).await;
        // Its `git` or `rustc`, if one outlived it, has the token too.
        t.host.end_job_processes();
        remove_any(&cargo.folder)?;
        done
    }

    async fn with(&mut self, cargo: &Cargo<'_>, given: &mut Option<Answer>, t: &Tools<'_>) -> anyhow::Result<()> {
        let began = Instant::now();
        // Without the token: after a restore everything may be here.
        let mut passed = cargo.run(&["--offline"], &[], None, t).await?.passed;
        let mut asking = Duration::ZERO;
        if !passed {
            let answer = if let Some(given) = &*given {
                given.clone()
            } else {
                let asked = Instant::now();
                let answer = t.mek.crates_token().await?;
                asking = asked.elapsed();
                given.insert(answer).clone()
            };
            let token = match answer {
                Answer::Token { token } => token,
                Answer::Down { why, setup } => {
                    self.fall_back(&why, setup, t);
                    return Ok(());
                }
                Answer::Refused { why } => return Err(Refused::Surely(why).into()),
            };
            forget_addresses(t.home)?;
            for limits in TRIES {
                let ran = cargo.run(&[], limits, Some(&token), t).await?;
                passed = ran.passed;
                if passed {
                    break;
                }
                // A held version counts even when muztazh stopped answering after it said so.
                let found = match (refusal(&ran.said), ran.down) {
                    (Some(no), _) => Look::No(no),
                    (None, Some(down)) => Look::Down(down),
                    (None, None) => cargo.judge(&ran.said, &token).await,
                };
                match found {
                    Look::Fine => {}
                    Look::Down(why) => {
                        self.fall_back(&why, false, t);
                        return Ok(());
                    }
                    Look::Setup(why) => {
                        self.fall_back(&why, true, t);
                        return Ok(());
                    }
                    Look::No(why) => return Err(Refused::Surely(why).into()),
                }
            }
        }
        if !passed {
            return Err(Refused::Failed.into());
        }
        cargo.settle(t)?;
        say(
            t,
            &format!(
                "mek job: every crate came through muztazh or was here already, in {} ms, {} of them for the token\n",
                began.elapsed().as_millis(),
                asking.as_millis()
            ),
        );
        Ok(())
    }

    /// Leaves the crates to `prepare`, which gets them from crates.io.
    fn fall_back(&mut self, why: &str, setup: bool, t: &Tools<'_>) {
        self.fell_back = true;
        let what = if setup { "MUZTAZH ISN'T SET UP RIGHT" } else { "MUZTAZH IS DOWN" };
        tracing::error!(why, setup, "no crates through muztazh");
        say(t, &format!("mek job: {what}: {why}\nmek job: THIS JOB'S CRATES COME FROM crates.io, WHERE NO NEW VERSION IS HELD BACK\n"));
    }
}

/// What the check says of a fetch that failed while muztazh answered.
const FAILED: &str = "`cargo fetch` through muztazh failed, as the log shows. If cargo finds no matching version, muztazh may be \
    holding that version back, as too new or known to be bad: name another one in Cargo.lock. crates.io wasn't asked instead";

/// Why a job on this machine gets no token, if it gets none.
fn not_here(slot: bool, switches_user: bool) -> Option<&'static str> {
    if slot {
        return Some("this is a warm slot, whose cargo an earlier job could have changed");
    }
    (!switches_user).then_some("no user of its own runs this job's commands")
}

/// Adds a line to the job's log, which goes out with the next piece.
fn say(t: &Tools<'_>, line: &str) {
    lock(&t.mek.held).extend_from_slice(line.as_bytes());
}

/// The toolchain a repository names.
#[derive(Debug, Default, PartialEq, Eq)]
struct Toolchain {
    channel: String,
    profile: Option<String>,
    components: Vec<String>,
    targets: Vec<String>,
}

/// The toolchain the nearest toolchain file names, from `dir`, a job's `workspace`, up to its source's root; `None` without
/// one, for the image's own. No error has a word of the file.
fn toolchain(dir: &Path, workspace: &str) -> anyhow::Result<Option<Toolchain>> {
    let up = Path::new(workspace).components().count();
    let root = dir.ancestors().nth(up).context("the workspace isn't in the source")?;
    let root = std::fs::canonicalize(root).context("the source")?;
    let mut at = std::fs::canonicalize(dir).context("the workspace")?;
    while at.starts_with(&root) {
        // rustup's order.
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            let file = at.join(name);
            if std::fs::symlink_metadata(&file).is_err() {
                continue;
            }
            let file = std::fs::canonicalize(&file).with_context(|| format!("{name} leads nowhere"))?;
            anyhow::ensure!(file.starts_with(&root) && file.is_file(), "{name} isn't a file of the repository's");
            let text = std::fs::read_to_string(&file).map_err(|_| anyhow::anyhow!("{name} can't be read"))?;
            return named(&text)
                .map(Some)
                .map_err(|why| Refused::Surely(format!("{name} {why}, so mek can't fetch its crates through muztazh")).into());
        }
        if !at.pop() {
            break;
        }
    }
    Ok(None)
}

/// What a toolchain file says, or what is wrong with it.
fn named(text: &str) -> Result<Toolchain, &'static str> {
    let word = |text: &str| {
        let fits = text.len() <= 100 && text.starts_with(|c: char| c.is_ascii_alphanumeric());
        let fits = fits && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        fits.then(|| text.to_owned()).ok_or("has a name that can't be one")
    };
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    if let [channel] = lines.as_slice()
        && !channel.starts_with('[')
    {
        return Ok(Toolchain { channel: word(channel)?, ..Toolchain::default() });
    }
    let file: toml::Table = text.parse().map_err(|_| "isn't TOML")?;
    let told = file.get("toolchain").and_then(toml::Value::as_table).ok_or("has no [toolchain]")?;
    if told.contains_key("path") {
        return Err("names a toolchain by its path");
    }
    let one = |key: &str| told.get(key).map(|value| value.as_str().ok_or("has a name that can't be one").and_then(word)).transpose();
    let some = |key: &str| -> Result<Vec<String>, &'static str> {
        let Some(list) = told.get(key) else { return Ok(Vec::new()) };
        let list = list.as_array().ok_or("has a name that can't be one")?;
        list.iter().map(|value| value.as_str().ok_or("has a name that can't be one").and_then(word)).collect()
    };
    let channel = one("channel")?.ok_or("names no channel")?;
    Ok(Toolchain { channel, profile: one("profile")?, components: some("components")?, targets: some("targets")? })
}

/// Removes what a restored index says of where its crates are. cargo sends the token there, so muztazh has to say it itself.
fn forget_addresses(home: &Path) -> anyhow::Result<()> {
    let indexes = match std::fs::read_dir(home.join(".cargo/registry/index")) {
        Ok(indexes) => indexes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("reading the restored indexes"),
    };
    for index in indexes {
        remove_any(&index?.path().join("config.json"))?;
    }
    Ok(())
}

/// What muztazh says to mek itself.
#[derive(Debug, PartialEq, Eq)]
enum Look {
    Fine,
    Down(String),
    Setup(String),
    No(String),
}

/// How a `cargo fetch` ended.
struct Ran {
    passed: bool,
    /// The end of what it printed, masked.
    said: String,
    /// muztazh stopped answering, so cargo was stopped too: it would try each crate again.
    down: Option<String>,
}

/// `cargo fetch` for one workspace through muztazh.
struct Cargo<'a> {
    crates: &'a Crates,
    base: &'a str,
    program: String,
    toolchain: Option<Toolchain>,
    manifest: PathBuf,
    /// Empty, and no one's but this program's user's.
    folder: PathBuf,
    limit: Duration,
    /// Between the two times that muztazh doesn't answer.
    pause: Duration,
    http: HttpClient,
}

impl<'a> Cargo<'a> {
    fn new(
        crates: &'a Crates,
        dir: &Path,
        toolchain: Option<Toolchain>,
        program: String,
        limit: Duration,
        t: &Tools<'_>,
    ) -> anyhow::Result<Cargo<'a>> {
        let base = crates.base().context("the address of muztazh's index")?;
        // Beside the scratch, which the job's user can't enter.
        let mut folder = t.scratch.as_os_str().to_owned();
        folder.push("-empty");
        let folder = PathBuf::from(folder);
        remove_any(&folder)?;
        std::fs::create_dir_all(&folder).with_context(|| format!("making {}", folder.display()))?;
        // cargo reads the configuration of every folder above its own, and then its home's.
        for above in folder.ancestors().map(|above| above.join(".cargo")).chain([t.home.join(".cargo")]) {
            for name in ["config", "config.toml", "credentials", "credentials.toml"] {
                let file = above.join(name);
                anyhow::ensure!(std::fs::symlink_metadata(&file).is_err(), "cargo would read {}", file.display());
            }
        }
        let http = HttpClient::new(ClientOptions { timeout: LOOK, max_body: Some(64 << 10), ..ClientOptions::default() })?;
        Ok(Cargo { crates, base, program, toolchain, manifest: dir.join("Cargo.toml"), folder, limit, pause: Duration::from_secs(1), http })
    }

    /// What replaces crates.io: for the fetch on its command line, and for the job's later commands in [`Self::settle`].
    fn settings(&self) -> [(&'static str, &'static str, String); 2] {
        [("source.crates-io", "replace-with", "muztazh".to_owned()), ("registries.muztazh", "index", self.crates.index.clone())]
    }

    /// Has the job's later commands look for its crates where they are. They get no token.
    fn settle(&self, t: &Tools<'_>) -> anyhow::Result<()> {
        let text: String = self.settings().iter().map(|(table, key, value)| format!("[{table}]\n{key} = {value:?}\n")).collect();
        let cargo_home = t.home.join(".cargo");
        let file = cargo_home.join("config.toml");
        std::fs::create_dir_all(&cargo_home).with_context(|| format!("making {}", cargo_home.display()))?;
        std::fs::write(&file, text).with_context(|| format!("writing {}", file.display()))?;
        t.host.give(&file)
    }

    /// Installs the repository's toolchain when the image doesn't have it, as `rustup show` would in the repository, where a
    /// file could make it run another one.
    async fn install(&self, t: &Tools<'_>) -> anyhow::Result<()> {
        let (Some(toolchain), Some(rustup)) = (&self.toolchain, std::env::var_os("RUSTUP_HOME")) else { return Ok(()) };
        let here = toolchain.is_in(&Path::new(&rustup).join("toolchains"));
        if here {
            return Ok(());
        }
        let ran = self.command(&toolchain.install(t.host.tool("rustup")), &[], None, t).await?;
        anyhow::ensure!(ran.passed, "installing the toolchain {} failed, as the log shows", toolchain.channel);
        Ok(())
    }

    /// Runs `cargo fetch` with `options` and the variables `env`, and with `token` if it may have it.
    async fn run(&self, options: &[&str], env: &[(&str, &str)], token: Option<&str>, t: &Tools<'_>) -> anyhow::Result<Ran> {
        let mut argv: Vec<String> = [&self.program, "fetch", "--locked"].map(str::to_owned).to_vec();
        argv.extend(options.iter().map(|option| (*option).to_owned()));
        argv.extend(["--manifest-path".to_owned(), self.manifest.display().to_string()]);
        for (table, key, value) in self.settings() {
            argv.extend(["--config".to_owned(), format!("{table}.{key}={value:?}")]);
        }
        argv.extend(["--config".to_owned(), r#"registries.muztazh.credential-provider="cargo:token""#.to_owned()]);
        self.command(&argv, env, token, t).await
    }

    /// Runs `argv` in the empty folder as the job's user. Of the spec's variables it gets none: they are the repository's.
    #[expect(clippy::disallowed_methods, reason = "a few times per job: cargo, which fetches its crates")]
    async fn command(&self, argv: &[String], env: &[(&str, &str)], token: Option<&str>, t: &Tools<'_>) -> anyhow::Result<Ran> {
        let began = Instant::now();
        let mut vars = BTreeMap::from([("CARGO_TERM_COLOR".to_owned(), "never".to_owned())]);
        vars.extend(self.toolchain.iter().map(|toolchain| ("RUSTUP_TOOLCHAIN".to_owned(), toolchain.channel.clone())));
        vars.extend(env.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())));
        // This program's own `PATH`, without the job's `~/bin`.
        vars.extend(t.host.path.iter().map(|path| ("PATH".to_owned(), path.to_string_lossy().into_owned())));
        let (all, vars) = t.host.as_job(argv).start(environment(&vars, t.home, None), t.home)?;
        let (program, args) = all.split_first().context("an empty command")?;
        let mut child = Command::new(program)
            .args(args)
            .current_dir(&self.folder)
            .env_clear()
            .envs(vars)
            .envs(token.map(|token| (TOKEN_ENV, token)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {program}"))?;
        let mask = Arc::new(Mask::new(token.unwrap_or_default()));
        let came = Arc::new(Mutex::new(Vec::new()));
        let readers = [
            child.stdout.take().map(|pipe| read_masked(pipe, mask.clone(), came.clone())),
            child.stderr.take().map(|pipe| read_masked(pipe, mask, came.clone())),
        ];
        // What the offline try lacks is no news.
        let quiet = argv.iter().any(|arg| arg == "--offline");
        let (mut said, mut down, mut looked, mut sent) = (Vec::new(), None, false, Instant::now());
        let take = |said: &mut Vec<u8>| {
            let new = std::mem::take(&mut *lock(&came));
            if !quiet {
                lock(&t.mek.held).extend_from_slice(&new);
            }
            said.extend_from_slice(&new);
            let over = said.len().saturating_sub(JUDGED);
            said.drain(..over);
        };
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            let over = began.elapsed() >= self.limit;
            if let Some(token) = token.filter(|_| !looked && !over) {
                take(&mut said);
                if String::from_utf8_lossy(&said).contains("spurious network error") {
                    looked = true;
                    down = self.gone(token).await;
                }
            }
            if over || down.is_some() {
                let _ = child.kill();
                break child.wait()?;
            }
            if sent.elapsed() >= LOG_EVERY {
                take(&mut said);
                super::send(&t.mek.held, t.mek).await;
                sent = Instant::now();
            }
            tokio::time::sleep(EXIT_POLL).await;
        };
        // A process it left would hold the pipes open.
        t.host.end_job_processes();
        for reader in readers.into_iter().flatten() {
            let _ = reader.join();
        }
        take(&mut said);
        let shown = argv.iter().take_while(|arg| *arg != "--config").cloned().collect::<Vec<_>>().join(" ");
        let how = status.code().map_or_else(|| "stopped".to_owned(), |code| format!("exit {code}"));
        let through = if argv.iter().any(|arg| arg == "--config") { " through muztazh" } else { "" };
        say(t, &format!("mek job: `{shown}`{through} took {} ms, {how}\n", began.elapsed().as_millis()));
        Ok(Ran { passed: status.success() && down.is_none(), said: String::from_utf8_lossy(&said).into_owned(), down })
    }

    /// Why muztazh can't be reached, if it doesn't answer twice.
    async fn gone(&self, token: &str) -> Option<String> {
        let config = format!("{}index/config.json", self.base);
        for again in [true, false] {
            match self.ask(&config, token).await {
                Ok(_) => return None,
                Err(_) if again => tokio::time::sleep(self.pause).await,
                Err(why) => return Some(why),
            }
        }
        None
    }

    /// The status and the text muztazh answers for `url`, or why it doesn't.
    async fn ask(&self, url: &str, token: &str) -> Result<(StatusCode, String), String> {
        let mut auth = HeaderValue::from_str(token).map_err(|_| "the token isn't a header".to_owned())?;
        auth.set_sensitive(true);
        match self.http.send(Method::GET, url, &[(header::AUTHORIZATION, auth)], None).await {
            Ok(r) => Ok((r.status, r.text())),
            // A crate, or a long index.
            Err(mek_client::Error::TooLarge(_)) => Ok((StatusCode::OK, String::new())),
            Err(error) => Err(format!("it doesn't answer: {error}")),
        }
    }

    /// Why a fetch failed that printed `said`: what muztazh answers mek for the addresses in it. A refusal by any of them wins
    /// over an outage.
    async fn judge(&self, said: &str, token: &str) -> Look {
        let config = format!("{}index/config.json", self.base);
        let mut worst = Look::Fine;
        for url in std::iter::once(config).chain(addresses(said, self.base)) {
            let found = match self.ask(&url, token).await {
                Ok((status, text)) => answered(status, &text),
                // Nor would it answer for the others.
                Err(why) => return Look::Down(why),
            };
            match found {
                Look::No(why) => return Look::No(why),
                found if worst == Look::Fine => worst = found,
                _ => {}
            }
        }
        worst
    }
}

impl Toolchain {
    /// Whether rustup has it in `toolchains`.
    fn is_in(&self, toolchains: &Path) -> bool {
        let host = format!("{}-{}-", self.channel, std::env::consts::ARCH);
        let Ok(entries) = std::fs::read_dir(toolchains) else { return false };
        entries.flatten().any(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            *name == *self.channel || name.starts_with(&host)
        })
    }

    fn install(&self, rustup: String) -> Vec<String> {
        let mut argv = vec![rustup];
        argv.extend(["toolchain", "install", &self.channel, "--no-self-update"].map(str::to_owned));
        for (flag, values) in
            [("--profile", self.profile.as_slice()), ("--component", self.components.as_slice()), ("--target", self.targets.as_slice())]
        {
            argv.extend(values.iter().flat_map(|value| [flag.to_owned(), value.clone()]));
        }
        argv
    }
}

/// What an answer of muztazh's means for a job.
fn answered(status: StatusCode, text: &str) -> Look {
    if let Some(no) = refusal(text) {
        return Look::No(no);
    }
    match status {
        StatusCode::UNAUTHORIZED => Look::Setup(format!("it answered 401: {}", first_line(text))),
        status if status.is_server_error() => Look::Down(format!("it answered {status}: {}", first_line(text))),
        _ => Look::Fine,
    }
}

/// What the check says when muztazh holds a version back or refuses, if `text` says so anywhere.
fn refusal(text: &str) -> Option<String> {
    let from = |mark: &str| text.find(mark).and_then(|at| text.get(at.saturating_add(mark.len())..)).map(first_line);
    if let Some(held) = from(HELD) {
        return Some(format!(
            "muztazh holds back a version in Cargo.lock: {held}. Wait until then, or name an earlier version with \
             `cargo update --precise`. crates.io wasn't asked instead"
        ));
    }
    from(REFUSED).map(|why| format!("muztazh refused this job: {why}"))
}

/// The last addresses below `base` in `said`, at most 4, the last one first.
fn addresses(said: &str, base: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for (at, _) in said.rmatch_indices(base) {
        let rest = said.get(at..).unwrap_or_default();
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || "-._~%+/:".contains(c))).unwrap_or(rest.len());
        let url = rest.get(..end).unwrap_or_default().to_owned();
        if !url.contains("..") && !found.contains(&url) {
            found.push(url);
        }
        if found.len() == 4 {
            break;
        }
    }
    found
}

/// How much of a token's secret part a line may have without being masked.
const PIECE: usize = 8;

/// Takes a token, or a part of one, out of lines.
struct Mask {
    /// Every [`PIECE`] bytes of the token's secret part.
    pieces: BTreeSet<Vec<u8>>,
}

impl Mask {
    fn new(token: &str) -> Mask {
        // What is before the last `_` names the repository, as many lines do.
        let secret = token.rsplit('_').next().filter(|last| last.len() >= 32).unwrap_or(token);
        Mask { pieces: secret.as_bytes().windows(PIECE).map(<[u8]>::to_vec).collect() }
    }

    /// `line` up to where a token, or a piece of this one, begins.
    fn line(&self, line: &[u8]) -> Vec<u8> {
        let prefix = line.windows(TOKEN_PREFIX.len()).position(|at| at == TOKEN_PREFIX.as_bytes());
        let piece = line.windows(PIECE).position(|at| self.pieces.contains(at));
        let Some(at) = prefix.into_iter().chain(piece).min() else { return line.to_vec() };
        let mut masked = line.get(..at).unwrap_or_default().to_vec();
        masked.extend_from_slice(b"(masked)\n");
        masked
    }
}

/// Reads `pipe` to its end into `to`, line by line and masked: a line is there only once all of it came.
fn read_masked(mut pipe: impl std::io::Read + Send + 'static, mask: Arc<Mask>, to: Arc<Mutex<Vec<u8>>>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let (mut buf, mut line) = ([0u8; 16 << 10], Vec::new());
        loop {
            let came = match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => buf.get(..n).unwrap_or_default(),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            for piece in came.split_inclusive(|b| *b == b'\n') {
                let ends = piece.ends_with(b"\n");
                let room = MAX_LINE.saturating_sub(line.len()).min(piece.len());
                line.extend_from_slice(piece.get(..room).unwrap_or_default());
                if ends {
                    if !line.ends_with(b"\n") {
                        line.extend_from_slice(b" (cut)\n");
                    }
                    lock(&to).extend_from_slice(&mask.line(&line));
                    line.clear();
                }
            }
        }
        lock(&to).extend_from_slice(&mask.line(&line));
    })
}

#[cfg(test)]
mod tests;
