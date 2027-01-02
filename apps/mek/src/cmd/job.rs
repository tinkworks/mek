//! `mek job`: the program on a machine. It reads its job from mek (`MEK_JOB`, `MEK_JOB_TOKEN`), fetches
//! the source, runs the job's command with no shell, sends the log in pieces as it comes and ends with
//! one report (`mek_machines::job`). A Fly machine runs it as its command and is removed when it exits;
//! a runner on someone's own computer (#231) runs it once per job.
//!
//! The command runs with a cleared environment: `PATH`, `HOME` and what the spec names. On Linux as
//! root, it runs in a network namespace of its own with only loopback (`unshare --net`) and as the
//! `job` user when there is one (`setpriv`), so it can't reach the network or the machine's API
//! socket. What runs before the command has this program's own `PATH` and none of the job's variables
//! ([`Wrapped`]). macOS has no safe way to cut a command's network (docs/runners.md, "No network"), so a job that
//! must have none is refused there unless `--host-network` says it may have the Mac's. Elsewhere it runs as
//! it is, and the log's first line says so.
//!
//! A runner passes `MEK_JOB_CACHE`, a directory its slot keeps between jobs: `CARGO_HOME` and
//! `CARGO_TARGET_DIR` go there, with the slot's own `RUSTUP_HOME` and `cargo/bin` first on `PATH`, so a
//! Mac builds warm as its self-hosted GitHub runner does. Only a
//! runner of the owner's repositories sets it, so what one job leaves is read by the owner's next. There a cargo
//! build is incremental unless its call says not to (`incremental`).

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, StatusCode, header};
use mek_client::{ClientOptions, HttpClient};
use mek_core::clock::Clock;
use mek_core::retry::Sleeper;
use mek_machines::job::{Ending, MAX_LOG, MAX_PIECE, Phases, Report, Source, Spec};

mod bazel;
mod beside;
mod built;
pub(super) mod checkout;
mod crates;
mod egress;
mod fetching;
mod handoff;
mod harmless;
mod incremental;
mod memory;
mod muztazh;
mod overlay;
mod packages;
mod parts;
mod processes;
mod proxy;
mod room;
mod slot;
pub(super) mod tree;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// mek's server. Default: `MEK_URL`, else <https://mek.fly.dev>.
    #[arg(long, env = "MEK_URL")]
    server: Option<String>,
    /// The job's directory, empty or missing: the source goes in `src`, the command's `HOME` is `home`.
    #[arg(long, default_value = "/work")]
    dir: PathBuf,
    /// A directory only this program uses, outside `--dir`: the fetch phase's signed URLs and packed
    /// cache go here, out of the job's reach.
    #[arg(long, default_value = "/var/tmp/mek-job")]
    scratch: PathBuf,
    /// Empty `--dir`'s `src` and `home` first: a runner reuses one directory per slot.
    #[arg(long)]
    clean: bool,
    /// On a Mac, run the command with this Mac's network: nothing here can cut it off, so without this a
    /// job that must have no network is refused. Changes nothing elsewhere.
    #[arg(long)]
    host_network: bool,
}

/// The longest a tarball may be: simee's is 69 MB gzipped (2026-12-19), so this leaves room.
const MAX_TARBALL: usize = 1 << 30;

/// How often the log is sent while the command runs.
const LOG_EVERY: Duration = Duration::from_secs(1);
/// How long mek may answer that it doesn't know the job before the command is stopped: a restart lost the job,
/// so nothing would take its report, and mek dispatches it again (mek#265). Longer than a deploy (about 2 min) and the resume at boot.
const GONE_AFTER: Duration = Duration::from_secs(180);
/// How often a running command is asked whether it has ended: what its end can cost the job.
const EXIT_POLL: Duration = Duration::from_millis(10);
/// How long a command's last log pieces may hold up what comes after it.
const FLUSH_WAIT: Duration = Duration::from_secs(5);
/// How long the report waits before it is posted again.
const REPORT_AGAIN: Duration = Duration::from_secs(5);

pub(crate) async fn run(a: Args) -> anyhow::Result<()> {
    let began = Instant::now();
    let server = a.server.unwrap_or_else(|| "https://mek.fly.dev".to_owned());
    let (mek, spec) = if let Ok(id) = std::env::var("MEK_JOB") {
        let token = std::env::var("MEK_JOB_TOKEN").context("MEK_JOB_TOKEN is the job's token")?;
        let mek = Mek::new(&server, &id, &token)?;
        let spec = mek.spec().await?;
        (mek, spec)
    } else {
        // A reused machine: its config names no job, and mek says which one it was started for.
        let machine = std::env::var("FLY_MACHINE_ID").context("MEK_JOB, or FLY_MACHINE_ID on a reused machine, names the job")?;
        let token = std::env::var("MEK_MACHINE_TOKEN").context("MEK_MACHINE_TOKEN is the machine's token")?;
        let Some(seat) = seat(&server, &machine, &token).await? else {
            // Started for no job, as a spare is to pull a new image: nothing to do.
            tracing::info!(machine, "mek has no job for this machine");
            return Ok(());
        };
        (Mek::new(&server, &seat.job, &seat.token)?, seat.spec)
    };
    let mut spec = spec;
    let writes_main = writes_main(&spec);
    if writes_main {
        // Nothing of the machine's shared `/tmp`: a job of a pull request may have left anything there.
        spec.env.entry("TMPDIR".to_owned()).or_insert_with(|| "~/.tmp".to_owned());
    }
    let mut phases = Phases { spec_ms: ms(began.elapsed()), ..Phases::default() };

    let host = Host { mac_network: a.host_network, ..Host::here() };
    host.refusal(spec.network).map_or(Ok(()), |why| Err(anyhow::anyhow!("mek job: {why}")))?;
    // A job with a handoff has its source and `target` at one path on every machine: a slot's, made here when this is none.
    let root = handoff::root(&spec, job_cache().as_deref());
    if let Some(root) = &root {
        spec.env.entry("CARGO_TARGET_DIR".to_owned()).or_insert_with(|| root.join("target").display().to_string());
    }
    let (src, home) = (root.as_deref().unwrap_or(&a.dir).join("src"), a.dir.join("home"));
    // A job that writes main's level starts in directories made for it, whatever a runner or a slot left in them.
    if a.clean || writes_main {
        empty(&[&src, &home])?;
    }
    let fetching = Instant::now();
    let (kind, mut moved, mut coming) = (slot::kind(&spec), None, None);
    let tools = Tools { host: &host, mek: &mek, home: &home, scratch: &a.scratch };
    let sourced = with_source(&mut spec, root.as_deref(), &src, &kind, (&mut moved, &mut coming), &tools, &mut phases).await;
    let fetched = match sourced {
        Ok(src) => {
            let readying = Instant::now();
            let ready = hand_to_job(&spec, &src, &a.dir, &home, root.as_deref(), &host, &mek);
            phases.ready_ms = ms(readying.elapsed());
            let cache = job_cache().filter(|_| host.switches_user());
            match ready {
                Ok(made) => {
                    fetching::say(&tools, found(&spec, &host, moved.as_ref(), made.as_ref(), &mut phases)).await;
                    fetch_with_figures(&spec, &src.join(&spec.workspace), &tools, cache.as_deref(), &mut phases).await.map(|()| src)
                }
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    };
    let (fetched, made) = with_built(fetched, coming, &spec, &tools, &mut phases).await;
    phases.fetch_ms = ms(fetching.elapsed());
    let src = match fetched {
        Ok(src) => src,
        Err(e) => {
            return mek.report(&unsourced(&e, phases, &spec, &host)).await;
        }
    };

    // Bazel's remote cache, through a socket in the job's home (#59): it lives as long as the command. One
    // that doesn't answer is left out, flags and all, so the job builds without it rather than not at all.
    if let Some(remote) = spec.fetch.remote_cache.clone()
        && let Err(why) = proxy::answers(&remote).await
    {
        let flags = mek_machines::grotz::bazel_flags(&remote);
        spec.argv.retain(|a| !flags.contains(a));
        spec.fetch.remote_cache = None;
        // Not the upstream's name: the log is posted where anyone reads it, and the name wakes grotz.
        let line = format!("mek job: the remote cache didn't answer ({why}): building without it\n");
        tracing::warn!(why, "the remote cache didn't answer");
        if let Err(e) = mek.log(Bytes::from(line)).await {
            tracing::warn!(error = %e, "a log line wasn't taken");
        }
    }
    let proxy = match &spec.fetch.remote_cache {
        Some(remote) => match proxy::serve(remote, &home.join(mek_machines::grotz::SOCKET)) {
            Ok(proxy) => Some(proxy),
            Err(e) => {
                let summary = format!("the remote cache's proxy didn't start: {e:#}");
                return mek.report(&broken(summary, phases, &spec, &host)).await;
            }
        },
        None => None,
    };
    box_bazel_rc(&spec, &home, &host, &mek).await;
    handoff::recording(&mut spec, &home);
    let running = Instant::now();
    let killed = memory::kills();
    let ((ending, exit, summary), parts) = asked(&mut spec, &src, &home, &host, &mek).await;
    if let Some(line) = memory::line(killed, memory::kills()) {
        mek_core::clock::lock(&mek.held).extend_from_slice(line.as_bytes());
    }
    drop(proxy);
    phases.run_ms = ms(running.elapsed());
    left(&spec, &kind, moved.is_some(), ending, &mut phases);
    let tools = Tools { host: &host, mek: &mek, home: &home, scratch: &a.scratch };
    built::save(&spec, ending, made, &src.join(&spec.workspace), &tools).await;
    let (ending, summary) = handoff::after(&spec, &src.join(&spec.workspace), &tools, ending, summary, &mut phases).await;
    let compared = compared(&spec);
    mek.report(&Report { ending, exit, summary, phases, parts, output_base: output_base(&spec, &host), compared }).await
}

/// The source, where it is, with a box run's overlay; beside it, a share's archive of tests unpacked in `root`
/// ([`beside`]), from which its command then runs. In `phases`, the source's own time and what the archive took after it.
/// In `coming`, the dependencies main compiled, on their way.
async fn with_source(
    spec: &mut Spec,
    root: Option<&Path>,
    src: &Path,
    kind: &str,
    (moved, coming): (&mut Option<slot::Moved>, &mut Option<built::Coming>),
    t: &Tools<'_>,
    phases: &mut Phases,
) -> anyhow::Result<PathBuf> {
    let began = Instant::now();
    // The files are compared once: nothing else may be at work on them. Here and not in [`source`], as the archive's tar is a
    // process of `job` too.
    t.host.no_job_process().await.context("the source didn't fetch")?;
    let (archive, stop) = (beside::archive(spec, root), beside::Stop::default());
    // Not before no process of `job` is left: its tar is one. So a fetch through muztazh, which ends them all, comes first.
    if spec.fetch.muztazh.is_none() {
        *coming = built::coming(spec, t);
    }
    let sourcing = async {
        let sourced = source(spec, src, t.host, kind, moved, &mut phases.compare_ms, &stop).await;
        let sourced = with_overlay(sourced, spec, t.mek, t.host, phases).await;
        phases.source_ms = ms(began.elapsed());
        sourced.context("the source didn't fetch")
    };
    let Some(archive) = archive else { return sourcing.await };
    let sourced = archive.beside(sourcing, &stop, t, &mek_client::TokioSleeper).await;
    phases.restore_ms = ms(began.elapsed()).saturating_sub(phases.source_ms);
    sourced
}

/// The source once the dependencies main compiled are in its `target/`, for a job that asks for them: without them it is an
/// error, as the job compares a build with them. And what the set is made of that this job is to save, known before its
/// command runs.
async fn with_built(
    sourced: anyhow::Result<PathBuf>,
    coming: Option<built::Coming>,
    spec: &Spec,
    t: &Tools<'_>,
    phases: &mut Phases,
) -> (anyhow::Result<PathBuf>, Option<anyhow::Result<mek_machines::built::Made>>) {
    if spec.fetch.built.is_none() {
        return (sourced, None);
    }
    let began = Instant::now();
    let src = match sourced {
        Ok(src) => src,
        Err(e) => {
            if let Some(coming) = coming {
                coming.drop().await;
            }
            return (Err(e), None);
        }
    };
    let coming = coming.or_else(|| spec.fetch.muztazh.as_ref().and_then(|_| built::coming(spec, t)));
    let dir = src.join(&spec.workspace);
    let made = built::made(spec, &src, &dir, t);
    let Some(coming) = coming else {
        // What is saved for others is what this job's command compiled, all of it.
        let empty = std::fs::symlink_metadata(dir.join("target")).is_err();
        let made = made.and_then(|made| empty.then_some(made).ok_or_else(|| anyhow::anyhow!("there was a target/ before the command")));
        return (Ok(src), Some(made));
    };
    let taken = coming.take(made, &dir, t).await;
    phases.restore_ms = phases.restore_ms.saturating_add(ms(began.elapsed()));
    (taken.map(|()| src), None)
}

/// What the job found on its warm slot, for its log and in `phases` ([`slot`]), with what was dropped for room.
fn found(spec: &Spec, host: &Host, moved: Option<&slot::Moved>, made: Option<&room::Made>, phases: &mut Phases) -> String {
    let mut note = made.map_or_default(room::Made::line);
    if slot_for(spec).is_some() && host.switches_user() {
        let n = slot::number();
        note.push_str(&slot::line(n, moved, made));
        phases.slot = Some(slot::figures(n, moved, made));
    }
    note
}

/// After the command of a job on a warm slot: the free space it left and, when it ran to its end on the slot's checkout
/// (`moved`), the slot's record of it.
fn left(spec: &Spec, kind: &str, moved: bool, ending: Ending, phases: &mut Phases) {
    let (Some(on), Some(cache)) = (&mut phases.slot, slot_for(spec)) else { return };
    on.free_after = room::space(&cache).map(|s| s.free);
    if moved && matches!(ending, Ending::Passed | Ending::Failed) {
        let Source::Tarball { commit, .. } = &spec.source;
        checkout::ended(&cache, commit, kind);
    }
}

/// Hands the source in `src`, the home and, on a slot, its cache to the job's user; `root` is where a job with a handoff has
/// its source on a machine with no slot ([`handoff::root`]). What was done for room on a slot.
fn hand_to_job(
    spec: &Spec,
    src: &Path,
    dir: &Path,
    home: &Path,
    root: Option<&Path>,
    host: &Host,
    mek: &Mek,
) -> anyhow::Result<Option<room::Made>> {
    let slot = job_cache();
    handoff::placed(spec, src, slot.as_deref())?;
    packages::here(spec, mek)?;
    host.hand_over(dir, home)?;
    if let Some(root) = root {
        host.give(root)?;
        handoff::toolchains(root)?;
    }
    let Some(cache) = slot else { return Ok(None) };
    let made = host.ready_cache(&cache, spec)?;
    host.keep_home_cache(&cache, home)?;
    Ok(made)
}

/// The report of a job that couldn't run its command, and why.
fn broken(summary: String, phases: Phases, spec: &Spec, host: &Host) -> Report {
    Report { ending: Ending::Broken, exit: None, summary, phases, parts: None, output_base: output_base(spec, host), compared: false }
}

/// The report of a job that failed before its command: [`broken`], or a failed one where the files aren't the commit's or
/// muztazh refused its crates. Mek tries a broken job again, and that would end the same.
fn unsourced(e: &anyhow::Error, phases: Phases, spec: &Spec, host: &Host) -> Report {
    match e.downcast_ref::<tree::NotTheCommits>() {
        Some(why) => Report { ending: Ending::Failed, compared: true, ..broken(why.to_string(), phases, spec, host) },
        None if muztazh::fails_the_check(e) => {
            Report { ending: Ending::Failed, compared: compared(spec), ..broken(format!("{e:#}"), phases, spec, host) }
        }
        None => broken(format!("{e:#}"), phases, spec, host),
    }
}

/// Whether the files of a job that ran are the commit's, as [`source`] saw to: what comes by git always is, and a tarball
/// where mek named the commit's tree.
fn compared(spec: &Spec) -> bool {
    spec.git || spec.tree.is_some()
}

/// Whether the warm slot's volume holds Bazel's output base as the job ends; `None` with no volume. What the job's commands
/// left running there, such as Bazel's server, is ended first: the slot's next job waits until the machine has stopped, and
/// a process with files open on the volume can hold up its unmount (#461). So it is for an archive's build and its shares on a
/// machine with no volume (#407). Asked once [`handoff::after`] is done: its uploads have ended by then, and run as this
/// program's user, not the job's.
fn output_base(spec: &Spec, host: &Host) -> Option<bool> {
    let cache = job_cache();
    if cache.is_some() || spec.handoff.is_some() {
        host.end_job_processes();
    }
    cache.map(|cache| room::has_output_base(&cache))
}

/// Runs what the job asks for, its command or its [`parts`]: how it ended, and how each part did.
async fn asked(
    spec: &mut Spec,
    src: &Path,
    home: &Path,
    host: &Host,
    mek: &Mek,
) -> ((Ending, Option<i32>, String), Option<mek_machines::job::Parts>) {
    if !spec.parts.is_empty() {
        return parts::ended(parts::run(spec, src, home, host, mek).await);
    }
    let dir = src.join(&spec.workspace);
    let ran = execute_in_target(spec, &dir, home, host, mek).await;
    (ended(ran, spec), None)
}

/// [`execute_kept`] in the target directory this build gets where one is kept ([`incremental::where_kept`]), readied first.
/// A job that writes main's level has no slot ([`slot_for`]): it neither reads nor drops what a slot's builds left, and its
/// own output stays below its source, which was made for it.
async fn execute_in_target(spec: &mut Spec, dir: &Path, home: &Path, host: &Host, mek: &Mek) -> anyhow::Result<Ran> {
    let slot = slot_for(spec);
    let target = incremental::where_kept(spec, slot.as_deref());
    // Before the command and not after the report, which is when mek stops a slot's machine.
    if let Some(target) = &target {
        prune(
            target,
            if incremental::is_release_check(&spec.argv) { incremental::MAX_RELEASE_STATE } else { incremental::MAX_STATE },
            host,
        );
    }
    if let Some(cache) = slot.as_deref().filter(|_| spec.function == "docs") {
        drop_docs(&cache.join("target"), host, mek);
    }
    execute_kept(spec, target.as_deref(), slot.as_deref(), dir, home, host, mek).await
}

/// Removes each directory; one that isn't there is fine.
fn empty(dirs: &[&Path]) -> anyhow::Result<()> {
    for d in dirs {
        match std::fs::remove_dir_all(d) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(anyhow::Error::new(e).context(format!("emptying {}", d.display())));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Holds the incremental state in `target` to `max` bytes; a failure is only logged.
fn prune(target: &Path, max: u64, host: &Host) {
    host.end_job_processes();
    match incremental::prune(target, max) {
        Ok(0) => {}
        Ok(bytes) => tracing::info!(bytes, "dropped the oldest incremental state"),
        Err(e) => tracing::warn!(error = %e, "pruning the incremental state"),
    }
}

/// Drops the pages earlier `docs()` jobs rendered in the kept `target` ([`incremental::drop_docs`]); a failure is only
/// logged, as rustdoc then merges into what is there.
fn drop_docs(target: &Path, host: &Host, mek: &Mek) {
    host.end_job_processes();
    let began = Instant::now();
    match incremental::drop_docs(target) {
        Ok(false) => {}
        Ok(true) => {
            let line = format!("mek job: dropped the pages earlier docs jobs left, in {} ms\n", began.elapsed().as_millis());
            mek_core::clock::lock(&mek.held).extend_from_slice(line.as_bytes());
        }
        Err(e) => tracing::warn!(error = %e, "dropping the pages rustdoc left"),
    }
}

/// What the report says of how the command ended.
fn ended(executed: anyhow::Result<Ran>, spec: &Spec) -> (Ending, Option<i32>, String) {
    match executed {
        Ok(Ran { exit: Some(0), .. }) => (Ending::Passed, Some(0), format!("{} passed", spec.function)),
        Ok(Ran { exit: Some(code), .. }) => (Ending::Failed, Some(code), format!("{} failed with exit code {code}", spec.function)),
        Ok(Ran { timed_out: true, .. }) => {
            (Ending::TimedOut, None, format!("{} ran past its {} s limit and was killed", spec.function, spec.time_limit_secs))
        }
        Ok(Ran { .. }) => (Ending::Failed, None, format!("{} ended by a signal", spec.function)),
        Err(e) => (Ending::Broken, None, format!("{} didn't start: {e:#}", spec.function)),
    }
}

/// [`execute`], and once more in what is left of the job's time when what a slot keeps failed it and not the code:
/// the state in `target`, the kept target directory of an incremental build, or a build that filled the volume of
/// `slot` beside what earlier ones left, or a file that Bazel's output base there only remembers. What failed it is
/// dropped first. Without the output base Bazel lacks what `prepare` fetched into it, so a `bazel` job's runs again too,
/// with the network as before; it is what the slot's next job would run, and nothing of it is saved to the bucket.
async fn execute_kept(
    spec: &Spec,
    target: Option<&Path>,
    slot: Option<&Path>,
    dir: &Path,
    home: &Path,
    host: &Host,
    mek: &Mek,
) -> anyhow::Result<Ran> {
    let began = Instant::now();
    let ran = execute_measured(spec, slot, dir, home, host, mek).await?;
    let (why, dropped) = if let (Some(target), Some(stale)) = (target, &ran.stale) {
        host.end_job_processes();
        (stale.why, incremental::drop_state(target, stale).map(|()| "the incremental state".to_owned()).map_err(anyhow::Error::new))
    } else if let Some(made) = slot.and_then(|cache| room_again(spec, &ran, cache, host)) {
        ("the slot's volume was too full for the build (mek's limit, not the repository's)", made)
    } else if let Some(cache) = slot.filter(|_| ran.lost_input && spec.function == "bazel") {
        host.end_job_processes();
        let made = match room::drop_output_base(cache) {
            Ok(false) => return Ok(ran),
            Ok(true) => Ok("Bazel's output base".to_owned()),
            Err(e) => Err(e),
        };
        ("a file that Bazel counted on is gone, as after the remote cache was emptied", made)
    } else {
        return Ok(ran);
    };
    let left = spec.time_limit_secs.saturating_sub(began.elapsed().as_secs());
    let next = match &dropped {
        Ok(what) if left > 0 => format!("dropped {what}, running it once more"),
        Ok(what) => format!("dropped {what}, but the job's time is up"),
        Err(e) => format!("dropping what was kept failed: {e:#}"),
    };
    mek_core::clock::lock(&mek.held).extend_from_slice(format!("mek job: {why}: {next}\n").as_bytes());
    if dropped.is_err() || left == 0 {
        return Ok(ran);
    }
    let mut again = Spec { time_limit_secs: left, ..spec.clone() };
    if spec.function == "bazel" {
        if let Err(e) = prepare(&again, dir, home, host, mek).await {
            mek_core::clock::lock(&mek.held).extend_from_slice(format!("mek job: not run again: {e:#}\n").as_bytes());
            return Ok(ran);
        }
        again.time_limit_secs = spec.time_limit_secs.saturating_sub(began.elapsed().as_secs());
        if again.time_limit_secs == 0 {
            mek_core::clock::lock(&mek.held).extend_from_slice(b"mek job: not run again: the job's time is up\n");
            return Ok(ran);
        }
    }
    execute_measured(&again, slot, dir, home, host, mek).await
}

/// What went to make room for another run of a build that failed for want of it ([`room::drop_for_build`]); `None` when
/// that isn't why it failed, or there was nothing to drop.
fn room_again(spec: &Spec, ran: &Ran, cache: &Path, host: &Host) -> Option<anyhow::Result<String>> {
    let bazel = spec.function == "bazel";
    if ran.exit.is_none_or(|code| code == 0) || !(bazel || incremental::fills_target(&spec.argv)) {
        return None;
    }
    host.end_job_processes();
    let failed = room::Failed {
        said: if bazel { ran.bazel_out_of_room } else { ran.out_of_room },
        release_check: incremental::is_release_check(&spec.argv),
        bazel,
        lost_input: ran.lost_input,
    };
    let made = room::drop_for_build(cache, failed, &mut || room::space(cache)).transpose()?;
    Some(made.map(|made| made.filled()))
}

/// [`execute`], and on a slot a line in the log of the disk it left, passed or failed: with the figures before the fetch
/// phase, what the build wrote.
async fn execute_measured(spec: &Spec, slot: Option<&Path>, dir: &Path, home: &Path, host: &Host, mek: &Mek) -> anyhow::Result<Ran> {
    let ran = execute(spec, dir, home, host, mek).await;
    if let Some(line) = ran.as_ref().ok().and_then(|ran| built::compiled_line(spec, ran.elsewhere)) {
        mek_core::clock::lock(&mek.held).extend_from_slice(line.as_bytes());
    }
    if slot.is_some() {
        mek_core::clock::lock(&mek.held).extend_from_slice(room::figures("after the command", slot).as_bytes());
    }
    ran
}

/// [`bazel_rc`] for a box run with a remote cache; a failure is a line in the log, and the run goes on without it.
/// Without one (none configured, or it didn't answer), an rc an earlier run wrote is taken away: Bazel stops a build
/// whose remote cache doesn't answer.
async fn box_bazel_rc(spec: &Spec, home: &Path, host: &Host, mek: &Mek) {
    if spec.function != "box" {
        return;
    }
    let written = if let Some(remote) = &spec.fetch.remote_cache {
        bazel_rc(home, remote, host)
    } else {
        let path = home.join(".bazelrc");
        let ours = std::fs::read_to_string(&path).is_ok_and(|rc| rc.starts_with(BAZEL_RC_MARK));
        if ours { std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display())) } else { Ok(()) }
    };
    if let Err(e) = written {
        let _ = mek.log(Bytes::from(format!("mek job: ~/.bazelrc: {e:#}\n"))).await;
    }
}

/// The first line of the `~/.bazelrc` [`bazel_rc`] writes, by which a later run knows it is mek's.
const BAZEL_RC_MARK: &str = "# mek: grotz as the remote cache";

/// A box run's Bazel reads the remote cache with no flags of the developer's (#281): `~/.bazelrc`, the user's own
/// rc file Bazel reads after the workspace's, names `mek job`'s socket. A box's home is its own, so the file is
/// written each run, for the `job` user.
fn bazel_rc(home: &Path, remote: &mek_machines::grotz::RemoteCache, host: &Host) -> anyhow::Result<()> {
    let flags = mek_machines::grotz::bazel_flags(remote)
        .iter()
        .map(|f| f.replace(mek_machines::fetch::HOME, &format!("{}/", home.display())))
        .collect::<Vec<_>>();
    // `build`'s options are also test's, run's, coverage's, cquery's and aquery's; `query` takes none of them.
    let rc = format!("build {}\n", flags.join(" "));
    let path = home.join(".bazelrc");
    std::fs::write(&path, format!("{BAZEL_RC_MARK}, through mek job's socket (read only)\n{rc}"))
        .with_context(|| format!("writing {}", path.display()))?;
    if host.switches_user() {
        chown_one(&path)?;
    }
    Ok(())
}

/// A box run's working tree over the commit (#278), written as root before the files change hands, each written file
/// then given to `job`; nothing for a job with no overlay.
/// Its time is `phases.overlay_ms`.
async fn with_overlay(
    sourced: anyhow::Result<PathBuf>,
    spec: &Spec,
    mek: &Mek,
    host: &Host,
    phases: &mut Phases,
) -> anyhow::Result<PathBuf> {
    let src = sourced?;
    if spec.overlay.is_empty() {
        return Ok(src);
    }
    let overlaying = Instant::now();
    let written = overlay::apply(&src, &spec.overlay, |hash| mek.blob(hash)).await;
    phases.overlay_ms = ms(overlaying.elapsed());
    let written = written.context("the overlay didn't apply")?;
    if host.switches_user() {
        written.iter().try_for_each(|p| chown_one(p))?;
    }
    Ok(src)
}

/// How long a machine asks again while mek says nothing for certain, at first often, then once a second.
const ASK_OFTEN_FOR: Duration = Duration::from_secs(3);

/// Makes `attempt` until it answers, for as long as a deploy takes ([`GONE_AFTER`]): while one mek hands over to the
/// next (`mek_runs::handover`), nothing answers, or the one that does doesn't know the job until it has resumed its
/// runs. `Ok(Ok(_))` is the answer, `Ok(Err(why))` the last reason to ask again once the time is up, and `Err` an
/// answer that asking again won't change.
async fn across_handover<T, E, S, F>(clock: &dyn Clock, sleeper: &S, mut attempt: impl FnMut() -> F) -> anyhow::Result<Result<T, E>>
where
    S: Sleeper,
    F: Future<Output = anyhow::Result<Result<T, E>>>,
{
    let began = clock.now();
    loop {
        let again = match attempt().await? {
            Ok(answer) => return Ok(Ok(answer)),
            Err(why) => why,
        };
        let waited = clock.now().saturating_duration_since(began);
        if waited >= GONE_AFTER {
            return Ok(Err(again));
        }
        sleeper.sleep(if waited < ASK_OFTEN_FOR { Duration::from_millis(100) } else { Duration::from_secs(1) }).await;
    }
}

/// Whether mek may answer otherwise later: it doesn't know the job yet, or it, or what stands before it, fails.
fn not_yet(status: StatusCode) -> bool {
    status == StatusCode::NOT_FOUND || status.is_server_error()
}

/// The job reused machine `machine` was started for, its token and its spec (`GET /machine/seats/{machine}`).
/// `None` when mek says the machine was started for no job, or still names none after [`GONE_AFTER`].
async fn seat(server: &str, machine: &str, token: &str) -> anyhow::Result<Option<mek_machines::job::Seat>> {
    let http = HttpClient::new(ClientOptions { timeout: Duration::from_secs(30), max_body: Some(1 << 20), ..ClientOptions::default() })?;
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}")).context("MEK_MACHINE_TOKEN isn't a header value")?;
    auth.set_sensitive(true);
    let url = format!("{}/machine/seats/{machine}", server.trim_end_matches('/'));
    let asked = across_handover(&mek_core::clock::System, &mek_client::TokioSleeper, async || {
        let r = match http.send(Method::GET, &url, &[(header::AUTHORIZATION, auth.clone())], None).await {
            Ok(r) => r,
            Err(e) => return Ok(Err(Some(anyhow::Error::from(e)))),
        };
        if r.status.is_success() {
            return Ok(Ok(Some(r.json()?)));
        }
        if r.status == StatusCode::GONE {
            return Ok(Ok(None));
        }
        anyhow::ensure!(not_yet(r.status), "mek answered {} for the machine's job", r.status);
        let unknown = r.status == StatusCode::NOT_FOUND;
        Ok(Err((!unknown).then(|| anyhow::anyhow!("mek answered {} for the machine's job", r.status))))
    })
    .await?;
    match asked {
        Ok(seat) => Ok(seat),
        Err(None) => Ok(None),
        Err(Some(error)) => Err(error),
    }
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// mek's machine job routes, for one job.
struct Mek {
    http: HttpClient,
    base: String,
    auth: HeaderValue,
    /// Log a command left unsent ([`Flush::Later`]): the next command's log starts with it, and the report sends
    /// what is left.
    held: Mutex<Vec<u8>>,
}

impl Mek {
    fn new(server: &str, id: &str, token: &str) -> anyhow::Result<Self> {
        let http = HttpClient::new(ClientOptions {
            timeout: Duration::from_secs(30),
            max_body: Some(mek_machines::job::MAX_BLOB),
            ..ClientOptions::default()
        })?;
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}")).context("MEK_JOB_TOKEN isn't a header value")?;
        auth.set_sensitive(true);
        Ok(Mek { http, base: format!("{}/machine/jobs/{id}", server.trim_end_matches('/')), auth, held: Mutex::default() })
    }

    /// A blob of the job's overlay, by its SHA-256 (a box run, #278).
    async fn blob(&self, hash: String) -> anyhow::Result<Vec<u8>> {
        let url = format!("{}/blobs/{hash}", self.base);
        let r = self.http.send(Method::GET, &url, &[(header::AUTHORIZATION, self.auth.clone())], None).await?;
        anyhow::ensure!(r.status.is_success(), "mek answered {} for blob {hash}", r.status);
        Ok(r.body.to_vec())
    }

    async fn spec(&self) -> anyhow::Result<Spec> {
        let asked = across_handover(&mek_core::clock::System, &mek_client::TokioSleeper, async || {
            let r = match self.http.send(Method::GET, &self.base, &[(header::AUTHORIZATION, self.auth.clone())], None).await {
                Ok(r) => r,
                Err(e) => return Ok(Err(anyhow::Error::from(e))),
            };
            if not_yet(r.status) {
                return Ok(Err(anyhow::anyhow!("mek answered {} for the spec", r.status)));
            }
            anyhow::ensure!(r.status.is_success(), "mek answered {} for the spec", r.status);
            Ok(Ok(r.json()?))
        });
        asked.await?
    }

    /// What mek got for this job's crates from muztazh. It says so once.
    async fn crates_token(&self) -> anyhow::Result<mek_machines::muztazh::Answer> {
        let url = format!("{}/crates-token", self.base);
        let asked = across_handover(&mek_core::clock::System, &mek_client::TokioSleeper, async || {
            let r = match self.http.send(Method::POST, &url, &[(header::AUTHORIZATION, self.auth.clone())], None).await {
                Ok(r) => r,
                Err(e) => return Ok(Err(anyhow::Error::from(e))),
            };
            // No outage of muztazh's, so no reason for crates.io: this machine can't run the job.
            anyhow::ensure!(r.status != StatusCode::GONE, "mek gave this job's token for muztazh out already, or has none for it");
            if not_yet(r.status) {
                return Ok(Err(anyhow::anyhow!("mek answered {} for the crates' token", r.status)));
            }
            anyhow::ensure!(r.status.is_success(), "mek answered {} for the crates' token", r.status);
            // Not the error's text: it could have a piece of the body.
            Ok(Ok(r.json().map_err(|_| anyhow::anyhow!("mek's answer with the crates' token can't be read"))?))
        });
        asked.await?
    }

    /// Tells mek that this job needs no token for its crates: it gives none out from then on.
    async fn no_crates_token(&self) -> anyhow::Result<()> {
        let url = format!("{}/crates-token", self.base);
        let told = across_handover(&mek_core::clock::System, &mek_client::TokioSleeper, async || {
            let r = match self.http.send(Method::DELETE, &url, &[(header::AUTHORIZATION, self.auth.clone())], None).await {
                Ok(r) => r,
                Err(e) => return Ok(Err(anyhow::Error::from(e))),
            };
            let said = || anyhow::anyhow!("mek answered {} when told that this job needs no token for its crates", r.status);
            if not_yet(r.status) {
                return Ok(Err(said()));
            }
            if r.status.is_success() { Ok(Ok(())) } else { Err(said()) }
        });
        told.await?
    }

    /// Posts a piece of the log. `Ok(false)`: mek doesn't know this job (404), as after a restart that lost it.
    async fn log(&self, piece: Bytes) -> anyhow::Result<bool> {
        let url = format!("{}/log", self.base);
        let r = self.http.send(Method::POST, &url, &[(header::AUTHORIZATION, self.auth.clone())], Some(piece)).await?;
        if r.status == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        anyhow::ensure!(r.status.is_success(), "mek answered {} for the log", r.status);
        Ok(true)
    }

    async fn report(&self, report: &Report) -> anyhow::Result<()> {
        // What a prepare command left: a broken job's log ends with the command that failed. Through a restart, like
        // the report below: the log's end is what says how the job ended.
        let flushing = Instant::now();
        loop {
            // Not cut off sooner: a log only sent now, as the parts' is, can be megabytes, and what a cut-off send
            // holds is lost. Each piece has the client's own time limit.
            let _ = tokio::time::timeout(GONE_AFTER, send(&self.held, self)).await;
            if mek_core::clock::lock(&self.held).is_empty() || flushing.elapsed() >= GONE_AFTER {
                break;
            }
            tokio::time::sleep(REPORT_AGAIN).await;
        }
        // Where the job ran, too: a runner's terminal or a machine's log shows how it ended.
        tracing::info!(ending = ?report.ending, exit = ?report.exit, summary = report.summary, phases = ?report.phases, "reporting");
        let url = format!("{}/report", self.base);
        let headers: [(HeaderName, HeaderValue); 2] =
            [(header::AUTHORIZATION, self.auth.clone()), (header::CONTENT_TYPE, HeaderValue::from_static("application/json"))];
        let body = Bytes::from(serde_json::to_vec(report)?);
        // Through a restart: mek can't be reached, or doesn't know the job until it resumes its runs and posts the
        // spec again (mek#290). Tried again every few seconds for [`GONE_AFTER`].
        let began = Instant::now();
        loop {
            let error = match self.http.send(Method::POST, &url, &headers, Some(body.clone())).await {
                Ok(r) if r.status.is_success() => return Ok(()),
                Ok(r) if r.status != StatusCode::NOT_FOUND && !r.status.is_server_error() => {
                    anyhow::bail!("mek answered {} for the report", r.status)
                }
                Ok(r) => anyhow::anyhow!("mek answered {} for the report", r.status),
                Err(e) => e.into(),
            };
            if began.elapsed() >= GONE_AFTER {
                return Err(error);
            }
            tracing::warn!(error = %error, "the report wasn't taken; trying again");
            tokio::time::sleep(REPORT_AGAIN).await;
        }
    }
}

/// The source, and where it is: on a warm slot, the slot's checkout moved to the commit ([`checkout`]), handed to
/// `job`; else, for a job that reads git (`Spec::git`), the commit fetched into `dir` with a `.git` of its own
/// ([`checkout::git_source`]); else the tarball unpacked into `dir`. A slot's checkout that fails falls back to
/// the next of these. The files of each are compared with the commit's tree ([`tree`]) before the repository's first
/// command: a tarball that differs is dropped for a fetch with git, and files that differ then too are
/// [`tree::NotTheCommits`]. What the last comparison took is in `compare_ms`. A failure to fetch with git is an error, not a tarball without the `.git` the job needs: the
/// report is `Broken`, which says nothing about the repository's tests. `moved` gets what a slot's checkout did, for a job of
/// `kind` ([`slot::kind`]). `stop` can end the tarball's download.
async fn source(
    spec: &Spec,
    dir: &Path,
    host: &Host,
    kind: &str,
    moved: &mut Option<slot::Moved>,
    compare_ms: &mut u64,
    stop: &beside::Stop,
) -> anyhow::Result<PathBuf> {
    let Source::Tarball { url, token, commit } = &spec.source;
    let (repo, tree) = (checkout::github_repo(url), spec.tree.clone());
    if let (Some(cache), Some((owner, name))) = (slot_for(spec).filter(|_| host.switches_user()), repo) {
        let done = {
            let kind = kind.to_owned();
            let (owner, name, token, commit, tree) = (owner.to_owned(), name.to_owned(), token.clone(), commit.clone(), tree.clone());
            let cache = cache.clone();
            tokio::task::spawn_blocking(move || {
                let want = checkout::Want { commit: &commit, tree: tree.as_deref() };
                checkout::checkout(&cache, &owner, &name, &token, want, &kind)
            })
            .await?
        };
        match done.and_then(|(src, did)| host.give(&src).map(|()| (src, did))) {
            Ok((src, did)) => {
                checkout::handed(&cache, &did);
                *compare_ms = ms(did.compared);
                *moved = Some(did);
                return Ok(src);
            }
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "the slot's checkout failed: another source instead"),
        }
    }
    if !spec.git {
        fetch(&spec.source, dir, stop).await?;
        let Some(tree) = tree.clone() else { return Ok(dir.to_path_buf()) };
        let began = Instant::now();
        let same = {
            let dir = dir.to_path_buf();
            tokio::task::spawn_blocking(move || tree::is(&dir, &tree)).await??
        };
        *compare_ms = ms(began.elapsed());
        if same {
            return Ok(dir.to_path_buf());
        }
        tracing::warn!(commit, "the files aren't the commit's: fetching them with git");
        remove_any(dir)?;
    }
    let (owner, name) = repo.context("this job's files come by git, and the source isn't a GitHub repository mek can fetch with git")?;
    let (to, owner, name, token, commit) = (dir.to_path_buf(), owner.to_owned(), name.to_owned(), token.clone(), commit.clone());
    // Left for the hand-over to `job` with the rest of the source (`Host::hand_over`).
    let took = tokio::task::spawn_blocking(move || {
        let want = checkout::Want { commit: &commit, tree: tree.as_deref() };
        checkout::git_source(&to, &owner, &name, &token, want)
    })
    .await?
    .context("preparing git for the job failed (mek's own step, not the repository's tests)")?;
    *compare_ms = ms(took);
    Ok(dir.to_path_buf())
}

/// The tarball request's headers: GitHub's API refuses a request with no `User-Agent` (403).
fn tarball_headers(auth: HeaderValue) -> [(HeaderName, HeaderValue); 2] {
    [(header::AUTHORIZATION, auth), (header::USER_AGENT, HeaderValue::from_static("mek"))]
}

async fn fetch(source: &Source, dir: &Path, stop: &beside::Stop) -> anyhow::Result<()> {
    let Source::Tarball { url, token, commit } = source;
    let http =
        HttpClient::new(ClientOptions { timeout: Duration::from_secs(300), max_body: Some(MAX_TARBALL), ..ClientOptions::default() })?;
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}")).context("the source's token isn't a header value")?;
    auth.set_sensitive(true);
    let mut r = http.send(Method::GET, url, &tarball_headers(auth), None).await?;
    // GitHub's tarball route answers with a short-lived link to codeload: follow it once, without the token, and
    // unpack as it arrives (simee's 63 MB: about 1.2 s of gunzip and tar that no longer waits for the last byte).
    if r.status.is_redirection() {
        let to = r.headers.get(header::LOCATION).and_then(|v| v.to_str().ok()).context("a redirect with no location")?.to_owned();
        anyhow::ensure!(to.starts_with("https://"), "a redirect off https");
        let streamed = {
            let (to, dir, commit, stop) = (to.clone(), dir.to_path_buf(), commit.clone(), stop.clone());
            tokio::task::spawn_blocking(move || stream_tries(&to, &dir, &commit, CRAWLING_SECS, &stop)).await?
        };
        match streamed {
            Ok(()) => return Ok(()),
            Err(e) if stop.stopped() => return Err(e),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "streaming the tarball failed: downloading it whole");
                std::fs::remove_dir_all(dir).with_context(|| format!("emptying {}", dir.display()))?;
            }
        }
        r = http.send(Method::GET, &to, &[], None).await?;
    }
    anyhow::ensure!(r.status.is_success(), "the tarball answered {}", r.status);
    unpack(&r.body, dir, commit)
}

/// A download from GitHub that stays under [`CRAWLING`] bytes a second for this long is dropped, and tried on a new
/// connection.
pub(super) const CRAWLING_SECS: u32 = 10;

/// See [`CRAWLING_SECS`]. In 15 of simee's runs between 2026-12-25 12:00 and 2026-12-26 16:00 one machine took 155 to 308 s
/// for the 63 MB that the run's 9 or 10 other machines had in 2 to 6 s: about 300 kB/s against 10 MB/s and more.
pub(super) const CRAWLING: u32 = 1_000_000;

/// How often the tarball is streamed before it is downloaded whole, with no limit on its speed.
const STREAMS: u32 = 2;

/// [`stream_unpack`], again from the start in an empty `dir` when a try fails or crawls.
fn stream_tries(url: &str, dir: &Path, commit: &str, crawling_secs: u32, stop: &beside::Stop) -> anyhow::Result<()> {
    let mut tried = 1;
    loop {
        match stream_unpack(url, dir, commit, crawling_secs, stop) {
            Err(e) if tried < STREAMS && !stop.stopped() => {
                tracing::warn!(error = %format!("{e:#}"), tried, "streaming the tarball failed: again");
                remove_any(dir)?;
                tried += 1;
            }
            done => return done,
        }
    }
}

/// Downloads the gzipped tarball at `url` with curl into tar, which unpacks it into `dir` as it arrives, dropping
/// its first directory. The link goes to curl on its standard input, not its arguments: codeload's link carries a
/// token. At most [`MAX_TARBALL`] bytes, and not at a crawl ([`CRAWLING_SECS`]).
#[expect(clippy::disallowed_methods, reason = "once per job: curl and tar move the source, which no library here streams")]
fn stream_unpack(url: &str, dir: &Path, commit: &str, crawling_secs: u32, stop: &beside::Stop) -> anyhow::Result<()> {
    anyhow::ensure!(!url.contains(['"', '\\', '\n', '\r']), "a tarball link curl's config can't quote");
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    anyhow::ensure!(std::fs::read_dir(dir)?.next().is_none(), "{} isn't empty", dir.display());
    let mut curl = Command::new(own("curl"));
    curl.args(["--fail", "--silent", "--show-error", "--max-time", "300", "--max-filesize"])
        .arg(MAX_TARBALL.to_string())
        .args(["--connect-timeout", "10", "--speed-limit", &CRAWLING.to_string(), "--speed-time", &crawling_secs.to_string()])
        .args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let curl = stop.start(&mut curl).context("starting curl")?;
    let (stdin, body, said) = {
        let mut curl = mek_core::clock::lock(&curl);
        (curl.stdin.take(), curl.stdout.take(), curl.stderr.take())
    };
    let fetched = fetching::listen(said);
    // The config is one line: curl reads it to the end before it starts, and the pipe holds it.
    let config = stdin
        .context("curl's stdin")
        .and_then(|mut stdin| stdin.write_all(format!("url = \"{url}\"\n").as_bytes()).context("giving curl the link"));
    let body = body.context("curl's stdout");
    let tar = config
        .and(body)
        .and_then(|body| stop.start(untar(dir).stdin(body).stdout(Stdio::null()).stderr(Stdio::piped())).context("starting tar"));
    let tar = match tar {
        Ok(tar) => tar,
        Err(e) => {
            let mut curl = mek_core::clock::lock(&curl);
            let _ = curl.kill();
            let _ = curl.wait();
            return Err(e);
        }
    };
    let untarred = fetching::listen(mek_core::clock::lock(&tar).stderr.take());
    // Their output to its end first: `stop` needs the lock a wait holds.
    let (untarred, fetched) = (fetching::heard(untarred), fetching::heard(fetched));
    let (tar, curl) = (mek_core::clock::lock(&tar).wait()?, mek_core::clock::lock(&curl).wait()?);
    anyhow::ensure!(curl.success(), "curl failed: {fetched}");
    anyhow::ensure!(tar.success(), "tar failed: {untarred}");
    tracing::info!(commit, "unpacked as it arrived");
    Ok(())
}

/// The system's `tar`, to unpack a gzipped tarball into `dir` from its standard input, dropping its first directory. A Mac's
/// takes a file whose name starts with `._` for another's metadata, and wouldn't write it, unless told not to.
#[expect(clippy::disallowed_methods, reason = "once per job: tar unpacks the source, which no library here reads")]
fn untar(dir: &Path) -> Command {
    let mut tar = Command::new(own("tar"));
    if cfg!(target_os = "macos") {
        tar.args(["--options", "tar:!mac-ext"]);
    }
    tar.args(["-xzf", "-", "--strip-components=1", "--no-same-owner", "-C"]).arg(dir);
    tar
}

/// Unpacks a gzipped tarball into `dir`, dropping its first directory, with the system's `tar`.
fn unpack(tarball: &[u8], dir: &Path, commit: &str) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    anyhow::ensure!(std::fs::read_dir(dir)?.next().is_none(), "{} isn't empty", dir.display());
    let mut tar = untar(dir).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().context("starting tar")?;
    let said = fetching::listen(tar.stderr.take());
    let written = tar.stdin.take().context("tar's stdin")?.write_all(tarball).context("writing to tar");
    let ended = tar.wait()?;
    let said = fetching::heard(said);
    anyhow::ensure!(ended.success(), "tar failed ({ended}): {said}");
    written?;
    tracing::info!(commit, bytes = tarball.len(), "unpacked");
    Ok(())
}

/// [`fetch_phase`] with the disk's figures in the log before and after, whichever way it ends (#456), and a failure
/// with a file system almost full said to be the machine's limit.
async fn fetch_with_figures(spec: &Spec, dir: &Path, t: &Tools<'_>, cache: Option<&Path>, phases: &mut Phases) -> anyhow::Result<()> {
    fetching::say(t, room::figures("before the fetch phase", cache)).await;
    let done = fetch_phase(spec, dir, t, phases).await;
    fetching::say(t, room::figures("after the fetch phase", cache)).await;
    match done {
        // A handoff that failed has to say so first, for mek to run the call without one: its own text has the reason.
        Err(e) if room::is_full(cache) && !e.to_string().starts_with(mek_machines::job::HANDOFF_FAILED) => {
            Err(e.context("the machine's disk filled during the fetch phase (mek's limit, not the repository's; the log has the figures)"))
        }
        done => done,
    }
}

/// What the fetch phase works with.
struct Tools<'a> {
    host: &'a Host,
    mek: &'a Mek,
    home: &'a Path,
    scratch: &'a Path,
}

/// The fetch phase and `prepare` (#230): the cache restored, the pinned downloads, the `prepare`
/// commands, and the cache saved when nothing was restored. All with the network; the job's command
/// runs after, without it, so nothing it does reaches the cache.
async fn fetch_phase(spec: &Spec, dir: &Path, t: &Tools<'_>, phases: &mut Phases) -> anyhow::Result<()> {
    let fetch = &spec.fetch;
    if writes_main(spec) {
        remove_any(t.scratch)?;
    }
    // Before the first command, also for what needs it only after the last one.
    if !fetch.is_empty() || t.host.switches_user() {
        make_private(t.scratch)?;
    }
    let restoring = Instant::now();
    // A slot keeps a cargo home of its own, which every job but main's (`clean`) uses.
    let cache = fetch.cache.as_ref().filter(|c| !c.crates || c.clean || job_cache().is_none());
    if let Some(cache) = cache.filter(|c| c.clean) {
        drop_kept(cache, fetch, t).await?;
    }
    let kept = cache.map(|cache| kept(cache, t.home));
    let restored = match (cache, kept) {
        (Some(cache), Some(Kept::Nothing)) => match fetching::restore(cache, t).await? {
            Some(_) if cache.crates && !check_crates(cache, dir, t).await? => None,
            restored => restored,
        },
        (Some(_), Some(Kept::This)) => {
            fetching::say(t, "mek job: this cache is on the slot's volume already: nothing restored\n".to_owned()).await;
            None
        }
        (Some(_), Some(Kept::Other)) => {
            fetching::say(
                t,
                "mek job: an earlier cache is on the slot's volume: nothing restored, the fetch adds what it lacks\n".to_owned(),
            )
            .await;
            None
        }
        _ => None,
    };
    phases.restore_ms = phases.restore_ms.saturating_add(ms(restoring.elapsed()));
    let downloading = Instant::now();
    for d in &fetch.downloads {
        fetching::download(d, t).await.with_context(|| format!("downloading {}", d.to))?;
    }
    // Of crates also when none is restored: a level that broke leaves this program's directories in cargo's home.
    if !fetch.downloads.is_empty() || restored.is_some() || cache.is_some_and(|c| c.crates) {
        t.host.give(t.home)?;
        // `chown -R` doesn't follow `~/.cache` where it links to a slot's volume: what the restore put there too.
        if let Some(cache) = cache {
            for p in cache.paths.iter().filter(|p| mek_machines::fetch::inside(p)) {
                let path = t.home.join(p);
                if path.exists() {
                    t.host.give(&path)?;
                }
            }
        }
    }
    phases.download_ms = ms(downloading.elapsed());
    if let Some(h) = &spec.handoff {
        let restoring = Instant::now();
        handoff::restore(h, t).await?;
        phases.restore_ms = phases.restore_ms.saturating_add(ms(restoring.elapsed()));
    }
    let through = muztazh::ready(spec, dir, restored.is_some() && cache.is_some_and(|c| c.crates), t).await?;
    if let Some(cache) = cache {
        let saving = Instant::now();
        let save = match kept {
            Some(Kept::This) => false,
            // The bucket may have this key from another slot or machine: writing gigabytes again gains nothing.
            Some(Kept::Other) => cache.put.as_ref().is_some_and(|level| !fetching::has(level, t)),
            _ => restored.is_none(),
        };
        if save && through.may_keep() {
            fetching::save(cache, dir, t).await;
        }
        keep(cache, t.home);
        phases.save_ms = ms(saving.elapsed());
    }
    Ok(())
}

/// Checks what a restore brought, its crates against the `Cargo.lock` in `dir`, and says so; whether it is of use. When it
/// can't be checked all of it goes, and the job downloads its own.
async fn check_crates(cache: &mek_machines::fetch::Cache, dir: &Path, t: &Tools<'_>) -> anyhow::Result<bool> {
    let checked = crates::tidy(t.home).and_then(|()| crates::keep_named(t.home, &dir.join("Cargo.lock")));
    let line = match &checked {
        Ok((stayed, went)) => format!("mek job: {stayed} restored crates are as Cargo.lock names them, {went} others removed\n"),
        Err(why) => format!("mek job: the restored crates are of no use, so none is used: {why:#}\n"),
    };
    if checked.is_err() {
        for p in cache.paths.iter().filter(|p| mek_machines::fetch::inside(p)) {
            remove_any(&t.home.join(p))?;
        }
    }
    fetching::say(t, line).await;
    Ok(checked.is_ok())
}

/// Before a job that writes a level pull requests read ([`Cache::clean`](mek_machines::fetch::Cache)): the job gets
/// nothing a pull request's job could have written. A machine's disk is reset to the image at each start, so what
/// outlives a job is the slot's volume, and that is writable by the `job` user. What this job reads before it saves,
/// and who can write it:
///
/// - The source (`/cache/src`'s kept checkout, `HOME`, the checkout's `.git`): the volume's. Not used: [`slot_for`]
///   is `None`, the source is unpacked into an empty `src` ([`run`]) and `home` is made for the job.
/// - `PATH` (`cargo/bin` on the volume first), `CARGO_HOME` and its `config.toml`, `RUSTUP_HOME`, `CARGO_TARGET_DIR`:
///   the volume's. Not used: [`environment`] gets no slot and gives the image's `PATH`, a `CARGO_HOME` in the job's
///   home and the image's `RUSTUP_HOME`.
/// - `~/.cache` (the repository cache, Bazel's output base and install, the record of keys): the volume's, and the only
///   thing of it the job takes, for its room. Emptied here, and a failure to empty it fails the job.
/// - The cache's directories, the downloads and their markers (a marker says "this file is the pinned one"): in the
///   home, which is new; dropped here all the same.
/// - Dotfiles (`~/.bazelrc`, `~/.gitconfig`, `~/.config`) and `~/bin`: in the new home. `/etc` and the image's tools:
///   root's. The workspace's own `.bazelrc` and the like come with the source at the commit.
/// - Temp files: `TMPDIR` is `~/.tmp`, in the new home; `/tmp` is the machine's own, reset at each start.
/// - Processes an earlier job left: ended here (`pkill -u job`) before anything is dropped.
/// - The fetch phase's own scratch (signed URLs, the packed parts): this program's, emptied here.
/// - The record that the slot holds the key: in `~/.cache`, so gone, and the job is a restore or a fetch.
async fn drop_kept(cache: &mek_machines::fetch::Cache, fetch: &mek_machines::fetch::Fetch, t: &Tools<'_>) -> anyhow::Result<()> {
    t.host.end_job_processes();
    // Through the link, which on a slot is the volume's directory: its children go, not the link or the directory.
    let link = t.home.join(".cache");
    match std::fs::read_dir(&link) {
        Ok(entries) => {
            for entry in entries {
                remove_any(&entry.with_context(|| format!("reading {}", link.display()))?.path())?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow::Error::new(e).context(format!("emptying {}", link.display()))),
    }
    for p in cache.paths.iter().filter(|p| mek_machines::fetch::inside(p)) {
        remove_any(&t.home.join(p))?;
    }
    for d in fetch.downloads.iter().filter(|d| mek_machines::fetch::inside(&d.to)) {
        remove_any(&t.home.join(&d.to))?;
        remove_any(&t.home.join(format!("{}.mek-sha256", d.to)))?;
    }
    let tmp = t.home.join(".tmp");
    std::fs::create_dir_all(&tmp).with_context(|| format!("making {}", tmp.display()))?;
    t.host.give(&tmp)?;
    fetching::say(t, "mek job: this job writes a level pull requests read: it uses nothing the slot kept but its room\n".to_owned()).await;
    Ok(())
}

/// Removes a file, a link (not what it points to) or a directory; nothing there is fine.
pub(super) fn remove_any(path: &Path) -> anyhow::Result<()> {
    let gone = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match gone {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(anyhow::Error::new(e).context(format!("dropping {}", path.display()))),
        _ => Ok(()),
    }
}

/// What a warm slot's volume holds of a fetch phase's cache, from the key it recorded ([`KEPT`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kept {
    /// This key's: nothing to restore or save.
    This,
    /// Another key's: most of what this one needs (Bazel's repository cache is by each file's SHA-256), so
    /// the fetch gets the rest rather than a restore replacing gigabytes.
    Other,
    /// None, or not a slot: restore as a clean machine does.
    Nothing,
}

/// Where a slot records the keys of the caches its volume holds, one file for each set of directories: in `~/.cache`,
/// which is the volume's (`Host::keep_home_cache`), so they go when the volume's cache does. One file for all let a
/// cargo-xwin job on Bazel's slot take Bazel's key for an earlier cache of its own, and restore nothing.
const KEPT: &str = ".cache/mek-fetch-keys";

/// [`KEPT`] in the slot's [`HOME_CACHE`], which is what `~/.cache` links to.
const KEPT_NAME: &str = "mek-fetch-keys";

/// The file that records which key of `cache`'s directories the slot holds.
fn kept_file(cache: &mek_machines::fetch::Cache, home: &Path) -> PathBuf {
    let name: String = cache.paths.join(",").chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    home.join(KEPT).join(name)
}

fn kept(cache: &mek_machines::fetch::Cache, home: &Path) -> Kept {
    if cache.key.is_empty() || job_cache().is_none() {
        return Kept::Nothing;
    }
    match std::fs::read_to_string(kept_file(cache, home)) {
        Ok(key) if key.trim() == cache.key => Kept::This,
        Ok(_) => Kept::Other,
        Err(_) => Kept::Nothing,
    }
}

/// Records that the slot's volume holds `cache`'s key, after a fetch phase that ended well.
fn keep(cache: &mek_machines::fetch::Cache, home: &Path) {
    if cache.key.is_empty() || job_cache().is_none() {
        return;
    }
    let file = kept_file(cache, home);
    let written = file.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&file, format!("{}\n", cache.key)));
    if let Err(e) = written {
        tracing::warn!(error = %e, "the slot's cache key wasn't recorded");
    }
}

/// Makes `dir`, readable by this program's user only.
fn make_private(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Runs the spec's `prepare` commands in `dir`, with the network but as the job's user, each to its
/// end; the first that fails stops the job as broken.
async fn prepare(spec: &Spec, dir: &Path, home: &Path, host: &Host, mek: &Mek) -> anyhow::Result<()> {
    for argv in &spec.prepare {
        let limit = Duration::from_secs(spec.time_limit_secs);
        let ran =
            run_logged(&host.as_job(argv), argv, dir, &spec.env, home, "", limit, mek, Flush::Later, slot_for(spec).as_deref()).await?;
        anyhow::ensure!(ran.exit == Some(0), "preparing with `{}` failed: {ran:?}", argv.join(" "));
    }
    Ok(())
}

/// The longest argument the log shows whole. A pipeline's own `filter` is shorter; a split of the tests (#407) can be longer.
const SHOWN: usize = 8 << 10;

/// A command for the log.
fn in_short(argv: &[String]) -> String {
    let short = |a: &String| if a.len() > SHOWN { format!("({} bytes)", a.len()) } else { a.clone() };
    argv.iter().map(short).collect::<Vec<_>>().join(" ")
}

/// Whether a command's last log is sent when it ends, or left for what comes next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flush {
    Now,
    Later,
}

/// How the command ended.
#[derive(Debug, PartialEq, Eq)]
struct Ran {
    exit: Option<i32>,
    timed_out: bool,
    /// It failed on a kept target directory's state, as its stderr says, not on the code.
    stale: Option<incremental::Stale>,
    /// The build in it ended for want of room.
    out_of_room: bool,
    /// If it is Bazel, it said so ([`bazel::out_of_room`]).
    bazel_out_of_room: bool,
    /// If it is Bazel, a file it counted on is gone ([`bazel::lost_input`]).
    lost_input: bool,
    /// How many crates cargo compiled that aren't the repository's own ([`built::Count`]).
    elsewhere: usize,
}

/// What this host lets `mek job` do to keep a command in: who it is, and which tools it has.
#[derive(Clone, Default)]
struct Host {
    /// This program's own `PATH`, where its tools are looked up.
    path: Option<OsString>,
    /// macOS. The logic below reads this, never the build's own platform, so its tests run anywhere.
    mac: bool,
    /// `--host-network`: on a Mac, a job that must have no network may run with the Mac's.
    mac_network: bool,
    linux_root: bool,
    unshare: bool,
    /// iproute2's `ip`, to bring loopback up in the new namespace: `unshare --net` leaves it down, and a
    /// tool that talks to its own server over TCP (Bazel's client) can't reach it then.
    ip: bool,
    setpriv: bool,
    job_user: bool,
}

impl Host {
    fn here() -> Host {
        let path = std::env::var_os("PATH");
        let has = |program: &str| find(program, path.as_deref()).is_some();
        Host {
            mac: cfg!(target_os = "macos"),
            mac_network: false,
            linux_root: cfg!(target_os = "linux") && is_root(),
            unshare: has("unshare"),
            ip: has("ip"),
            setpriv: has("setpriv"),
            job_user: has_job_user(),
            path,
        }
    }

    /// The absolute path of `program` on this program's own `PATH`; its bare name when it isn't there, which then doesn't
    /// start.
    fn tool(&self, program: &str) -> String {
        find(program, self.path.as_deref()).map_or_else(|| program.to_owned(), |at| at.display().to_string())
    }

    fn tools(&self, argv: &[&str]) -> Vec<String> {
        argv.split_first().map_or_else(Vec::new, |(program, args)| {
            std::iter::once(self.tool(program)).chain(args.iter().map(|a| (*a).to_owned())).collect()
        })
    }

    fn wrapped(&self, before: Vec<String>, argv: &[String]) -> Wrapped {
        Wrapped { before, argv: argv.to_vec(), path: self.path.clone() }
    }

    /// What makes the command after it the `job` user's, where this host can switch to it.
    fn switch(&self) -> Vec<String> {
        if self.switches_user() { self.tools(&["setpriv", "--reuid=job", "--regid=job", "--init-groups", "--"]) } else { Vec::new() }
    }

    /// The `tar` that unpacks what a build wrote, as the `job` user where this host can switch to it. The directory comes after.
    fn unpacker(&self) -> Vec<String> {
        let mut tar = self.switch();
        tar.extend(self.tools(&["tar", "-xf", "-", "--no-same-owner", "-C"]));
        tar
    }

    /// Why this host must not run a job with `network`: a Mac can't cut a command's network, so a job that must
    /// have none doesn't run there with the network in its place unless `--host-network` said so.
    fn refusal(&self, network: mek_machines::job::Network) -> Option<&'static str> {
        (self.mac && !self.mac_network && network.is_none()).then_some(
            "this job must have no network, and a Mac has no safe way to cut it off (docs/runners.md): `--host-network` runs it with this Mac's",
        )
    }

    /// Whether commands run as the `job` user.
    fn switches_user(&self) -> bool {
        self.linux_root && self.setpriv && self.job_user
    }

    /// `argv` as the `job` user where this host can switch to it.
    fn as_job(&self, argv: &[String]) -> Wrapped {
        self.wrapped(self.switch(), argv)
    }

    /// `argv` cut off from the network as far as this host allows, and a line for the log on what was done.
    fn jailed(&self, argv: &[String]) -> (Wrapped, &'static str) {
        if self.mac {
            return (
                self.wrapped(Vec::new(), argv),
                "mek job: the command runs with this host's network: a Mac can't cut it off (--host-network)\n",
            );
        }
        if !self.linux_root || !self.unshare {
            return (self.wrapped(Vec::new(), argv), "mek job: the command runs with this host's network: no namespace here\n");
        }
        let mut before = self.tools(&["unshare", "--net", "--"]);
        if self.ip {
            // Still root in the namespace: up goes loopback, then the command (as `job`) replaces the shell.
            before.extend(self.tools(&["sh", "-c", LOOPBACK_UP]));
            before.push(self.tool("ip"));
        }
        before.extend(self.switch());
        let note = match (self.switches_user(), self.ip) {
            (true, true) => "mek job: the command runs as `job` with only loopback\n",
            (false, true) => "mek job: the command runs with only loopback, as root: no `job` user here\n",
            (true, false) => "mek job: the command runs as `job` with no network, loopback down: no `ip` here\n",
            (false, false) => "mek job: the command runs with no network, loopback down, as root: no `ip` or `job` user here\n",
        };
        (self.wrapped(before, argv), note)
    }

    /// `argv` with the network, for a box run, but never Fly's private network (#288): as root, policy routing rules
    /// for the `job` user's uid alone make every `fdaa::/16` address unreachable for its sockets but DNS to Fly's
    /// resolver (`fdaa::3`, the machine's only one), then the command runs as `job`. `mek job` itself, as root, still
    /// reaches mek and grotz. Where the command can't run as another user than `mek job`, on a Linux host where `mek
    /// job` is root, it doesn't run: nothing else here could tell its sockets from `mek job`'s.
    fn open(&self, argv: &[String]) -> Result<(Wrapped, &'static str), &'static str> {
        if !self.linux_root {
            return Ok((self.wrapped(Vec::new(), argv), "mek job: the command runs with this host's network (a box run)\n"));
        }
        if !self.switches_user() || !self.ip {
            return Err("a box run needs the `job` user, setpriv and iproute2's `ip` to keep its command off Fly's private network");
        }
        let mut before = self.tools(&["sh", "-c", PRIVATE_CUT]);
        before.extend(["ip", "id"].map(|program| self.tool(program)));
        before.extend(self.switch());
        Ok((self.wrapped(before, argv), "mek job: the command runs as `job` with the network but not Fly's private network (a box run)\n"))
    }

    /// `argv` with loopback only and one way out, `mek job`'s proxy at `socket`, through `mek tool bridge` on
    /// `127.0.0.1:`[`PROXY_PORT`] (#288): in a namespace of its own, as root, loopback comes up and the bridge starts
    /// in the background with no output; once it listens (`ready`), the command runs as `job`.
    fn proxied(&self, argv: &[String], mek: &Path, socket: &Path, ready: &Path) -> Result<(Wrapped, &'static str), &'static str> {
        if !self.linux_root {
            return Err("a box run's listed network tier needs Linux and root, to give the command a namespace of its own");
        }
        if !self.unshare || !self.ip || !self.switches_user() {
            return Err("a box run's listed network tier needs unshare, iproute2's `ip`, setpriv and the `job` user");
        }
        let mut before = self.tools(&["unshare", "--net", "--"]);
        before.extend(self.tools(&["sh", "-c", BRIDGE_UP]));
        before.extend([mek, socket, ready].iter().map(|p| p.display().to_string()));
        before.push(PROXY_PORT.to_string());
        before.extend(["ip", "sleep"].map(|program| self.tool(program)));
        before.extend(self.switch());
        Ok((
            self.wrapped(before, argv),
            "mek job: the command runs as `job` with only loopback and mek's HTTPS proxy for its tier's hosts\n",
        ))
    }

    /// Gives `dir` to the `job` user again, after the fetch phase put files in it as root.
    #[expect(clippy::disallowed_methods, reason = "once per fetch phase: chown hands what it fetched to the job's user")]
    fn give(&self, dir: &Path) -> anyhow::Result<()> {
        if !self.switches_user() {
            return Ok(());
        }
        let out = Command::new(self.tool("chown")).args(["-R", "-h", "job:job"]).arg(dir).output().context("starting chown")?;
        anyhow::ensure!(out.status.success(), "chown failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        Ok(())
    }

    /// Ends every process of the `job` user, so none is left to change the files about to be cached or dropped:
    /// a build server `prepare` started, or anything a command left behind.
    #[expect(clippy::disallowed_methods, reason = "a few times per job: pkill ends what its commands left")]
    fn end_job_processes(&self) {
        if self.switches_user() {
            let _ = Command::new(self.tool("pkill")).args(["-KILL", "-u", "job"]).status();
        }
    }

    /// Ends every process of the `job` user and waits until none is left ([`processes`]): an error if one stays. It starts
    /// no process when there is none.
    async fn no_job_process(&self) -> anyhow::Result<()> {
        if !self.switches_user() {
            return Ok(());
        }
        let uid = job_uid().context("the `job` user's id isn't in /etc/passwd")?;
        let look = || processes::live(Path::new("/proc"), uid);
        processes::none_left(&mek_core::clock::System, &mek_client::TokioSleeper, look, || self.end_job_processes()).await
    }

    /// On a warm slot, the job's `~/.cache` is the slot's [`HOME_CACHE`]: what tools keep there outlives the job,
    /// Bazel's output base above all, which also needs more room than a machine's 8 GB root file system has.
    /// Only the link and the directory itself change hands: what is in it is `job`'s already.
    fn keep_home_cache(&self, cache: &Path, home: &Path) -> anyhow::Result<()> {
        let kept = cache.join(HOME_CACHE);
        std::fs::create_dir_all(&kept).with_context(|| format!("making {}", kept.display()))?;
        if self.switches_user() && !owned_by_job(&kept) {
            chown_one(&kept)?;
        }
        let link = home.join(".cache");
        match std::fs::symlink_metadata(&link) {
            Ok(meta) if meta.file_type().is_symlink() || meta.is_file() => std::fs::remove_file(&link)?,
            Ok(_) => std::fs::remove_dir_all(&link)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(anyhow::Error::new(e).context(format!("reading {}", link.display()))),
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&kept, &link).with_context(|| format!("linking {}", link.display()))?;
        if self.switches_user() {
            chown_one(&link)?;
        }
        Ok(())
    }

    /// Readies a warm slot's cache on a machine where this runs as root (a Fly slot's volume, [`job_cache`]):
    /// room is made on the volume ([`room::make_room`]), the image's toolchains are copied in once, so a job
    /// installs none, and the volume's root is given to `job`. A runner's slot does this itself. What was
    /// dropped; `None` when nothing was measured.
    fn ready_cache(&self, cache: &Path, spec: &Spec) -> anyhow::Result<Option<room::Made>> {
        // Gigabytes that a machine stopped in the middle of a restore may have left: gone before room is made, which would
        // drop a build for them. No job fails for it: a restore clears the directory again, and says so when it can't.
        let _ = remove_any(&cache.join(HOME_CACHE).join(fetching::RESTORING));
        if !self.switches_user() {
            return Ok(None);
        }
        std::fs::create_dir_all(cache).with_context(|| format!("making {}", cache.display()))?;
        let works_in_home_cache = spec.fetch.cache.as_ref().is_some_and(|c| c.paths.iter().any(|p| p.starts_with(".cache")));
        let (need, bazel) = if spec.function == "bazel" { (room::BAZEL_FREE, room::BAZEL_BUILD) } else { (0, 0) };
        let (reads, build) = match (incremental::fills_target(&spec.argv), works_in_home_cache) {
            // Nothing of another command's goes for the room it would like.
            (true, _) if incremental::is_release_check(&spec.argv) => (room::Reads::Target, 0),
            (true, false) => (room::Reads::Target, room::BUILD_FREE),
            (true, true) => (room::Reads::TargetAndCache, room::BUILD_FREE),
            (false, true) => (room::Reads::Bazel, bazel),
            (false, false) => (room::Reads::Target, 0),
        };
        let made = room::make_room(cache, &room::ladder(reads), need, build, &mut || room::space(cache))?;
        let rustup = cache.join(TOOLCHAINS);
        let seeded = match std::env::var_os("RUSTUP_HOME").map(PathBuf::from) {
            Some(image) if image.is_dir() && !rustup.exists() => {
                copy_tree(&image, &rustup)?;
                true
            }
            _ => false,
        };
        if seeded {
            self.give(&rustup)?;
        }
        // The cache itself, not what is in it: its `git` is root's alone ([`checkout`]).
        if !owned_by_job(cache) {
            chown_one(cache)?;
        }
        Ok(made)
    }

    /// Gives the job's directory to the `job` user, once the source is in it.
    #[expect(clippy::disallowed_methods, reason = "once per job: chown hands the unpacked source to the job's user")]
    fn hand_over(&self, dir: &Path, home: &Path) -> anyhow::Result<()> {
        std::fs::create_dir_all(home)?;
        if !self.switches_user() {
            return Ok(());
        }
        let out = Command::new(self.tool("chown")).args(["-R", "-h", "job:job"]).arg(dir).output().context("starting chown")?;
        anyhow::ensure!(out.status.success(), "chown failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        Ok(())
    }
}

/// A program with its arguments, and the only variables it starts with.
type Start = (Vec<String>, Vec<(String, OsString)>);

/// A command of the job's, and what this program runs before it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Wrapped {
    /// Ends by running the arguments that follow it.
    before: Vec<String>,
    argv: Vec<String>,
    /// This program's own `PATH`.
    path: Option<OsString>,
}

impl Wrapped {
    /// What to start, and with which variables. `vars` ([`environment`]) are for `argv` alone: what comes `before` it has
    /// this program's own `PATH` and nothing else, and `env` sets them once all of that is done.
    fn start(&self, vars: Vec<(String, String)>, home: &Path) -> anyhow::Result<Start> {
        let argv = self.argv.iter().map(|a| expand(a, home));
        let program = self.argv.first().context("an empty command")?;
        if self.before.is_empty() {
            return Ok((argv.collect(), vars.into_iter().map(|(name, value)| (name, value.into())).collect()));
        }
        anyhow::ensure!(!program.contains('='), "`env` would take `{program}` for a variable");
        let mut all = self.before.clone();
        all.push(find("env", self.path.as_deref()).map_or_else(|| "env".to_owned(), |at| at.display().to_string()));
        if !vars.iter().any(|(name, _)| name == "PATH") {
            all.extend(["-u", "PATH"].map(str::to_owned));
        }
        all.push("--".to_owned());
        all.extend(vars.iter().map(|(name, value)| format!("{name}={value}")));
        all.extend(argv);
        Ok((all, self.path.iter().map(|path| ("PATH".to_owned(), path.clone())).collect()))
    }
}

/// The directory on a slot's volume that is the job's `RUSTUP_HOME`.
const TOOLCHAINS: &str = "rustup";

/// The directory on a slot's volume that is the job's `~/.cache` ([`Host::keep_home_cache`]).
const HOME_CACHE: &str = "home-cache";

/// Copies `from` to `to` as it is (`cp -a`), into a new directory beside `to` first, so a copy cut off
/// halfway is never taken for a whole one.
#[expect(clippy::disallowed_methods, reason = "once per slot: the image's toolchains into its volume")]
fn copy_tree(from: &Path, to: &Path) -> anyhow::Result<()> {
    let partial = to.with_extension("partial");
    let _ = remove_any(&partial);
    let out = Command::new(own("cp")).arg("-a").arg(from).arg(&partial).output().context("starting cp")?;
    let copied = if out.status.success() {
        std::fs::rename(&partial, to).with_context(|| format!("moving the copy to {}", to.display()))
    } else {
        Err(anyhow::anyhow!("cp failed: {}", String::from_utf8_lossy(&out.stderr).trim()))
    };
    if copied.is_err() {
        // Its room above all: a disk that filled is why most copies fail.
        let _ = remove_any(&partial);
    }
    copied
}

/// Gives `dir` itself, not what is in it, to `job`.
#[expect(clippy::disallowed_methods, reason = "once per slot: its volume's root to the job's user")]
fn chown_one(dir: &Path) -> anyhow::Result<()> {
    let out = Command::new(own("chown")).args(["-h", "job:job"]).arg(dir).output().context("starting chown")?;
    anyhow::ensure!(out.status.success(), "chown failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// The `job` user's id, from `/etc/passwd`.
fn job_uid() -> Option<u32> {
    let users = std::fs::read_to_string("/etc/passwd").ok()?;
    users.lines().find(|l| l.starts_with("job:"))?.split(':').nth(2)?.parse().ok()
}

/// Whether `dir` belongs to the `job` user already: then what is in it does too, as only `job` writes there.
#[cfg(unix)]
fn owned_by_job(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (job_uid(), std::fs::metadata(dir)) {
        (Some(uid), Ok(meta)) => meta.uid() == uid,
        _ => false,
    }
}

#[cfg(not(unix))]
fn owned_by_job(_dir: &Path) -> bool {
    false
}

/// Where `program` is on `path`. A directory that isn't absolute doesn't count: it would depend on where the program starts.
fn find(program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?).filter(|dir| dir.is_absolute()).map(|dir| dir.join(program)).find(|at| can_run(at))
}

/// Whether `at` is a file that someone may run: a shell passes over any other on `PATH`, too.
#[cfg(unix)]
fn can_run(at: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(at).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn can_run(at: &Path) -> bool {
    at.is_file()
}

/// What starts `program` from this program's own `PATH`: its absolute path, or its bare name when it isn't there.
fn own(program: &str) -> PathBuf {
    find(program, std::env::var_os("PATH").as_deref()).unwrap_or_else(|| program.into())
}

/// Whether this process runs as root, from `/proc/self/status`.
fn is_root() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("Uid:")).map(|l| l.split_whitespace().nth(1) == Some("0")))
        .unwrap_or(false)
}

/// Whether this host has a `job` user.
fn has_job_user() -> bool {
    std::fs::read_to_string("/etc/passwd").is_ok_and(|p| p.lines().any(|l| l.starts_with("job:")))
}

/// The command's environment: `PATH` with the job's `~/bin` first, `HOME`, the toolchains' `RUSTUP_HOME`
/// when this process has it, `CARGO_HOME` in the job's home, and the spec's, with `~/` expanded (an empty one unsets
/// the variable).
/// Nothing else of this process's.
fn environment(spec_env: &BTreeMap<String, String>, home: &Path, cache: Option<&Path>) -> Vec<(String, String)> {
    let mut env = vec![("HOME".to_owned(), home.display().to_string())];
    let path = std::env::var("PATH").ok();
    // A runner's slot keeps its own toolchains, cargo and build between jobs: the slot's user can't
    // read the owner's home, and nothing in it is shared with another slot.
    if let Some(cache) = cache {
        let bin = cache.join("cargo/bin").display().to_string();
        env.push(("CARGO_HOME".to_owned(), cache.join("cargo").display().to_string()));
        env.push(("CARGO_TARGET_DIR".to_owned(), cache.join("target").display().to_string()));
        env.push(("RUSTUP_HOME".to_owned(), cache.join(TOOLCHAINS).display().to_string()));
        env.push(("PATH".to_owned(), path.map_or_else(|| bin.clone(), |p| format!("{bin}:{p}"))));
    } else {
        env.push(("CARGO_HOME".to_owned(), home.join(".cargo").display().to_string()));
        env.extend(path.map(|p| ("PATH".to_owned(), p)));
        env.extend(std::env::var("RUSTUP_HOME").ok().map(|v| ("RUSTUP_HOME".to_owned(), v)));
    }
    // `DEVELOPER_DIR` picks the Xcode a Mac's jobs build with.
    env.extend(std::env::var("DEVELOPER_DIR").ok().map(|v| ("DEVELOPER_DIR".to_owned(), v)));
    // An empty value in the spec unsets the variable: a test that takes a slot only for its `.git` gets no
    // `CARGO_TARGET_DIR`, so scripts that default to `./target` see what they would anywhere else.
    for (k, v) in spec_env {
        env.retain(|(name, _)| name != k);
        if !v.is_empty() {
            env.push((k.clone(), expand(v, home)));
        }
    }
    // The fetch phase's programs (`~/bin`) next: after a runner's cargo, before the host's.
    let fetched = home.join(mek_machines::fetch::BIN).display().to_string();
    if let Some((_, path)) = env.iter_mut().find(|(k, _)| k == "PATH") {
        *path = match cache {
            Some(cache) => {
                let cargo = cache.join("cargo/bin").display().to_string();
                let rest = path.strip_prefix(&format!("{cargo}:")).unwrap_or(path).to_owned();
                format!("{cargo}:{fetched}:{rest}")
            }
            None => format!("{fetched}:{path}"),
        };
    }
    env
}

/// `arg` with `~/` as `home` ([`mek_machines::fetch::HOME`]) where it leads the argument or the value
/// of a `--flag=~/…` or `--flag=unix:~/…`: `bazel --repository_cache=~/.cache/bazel-repo`.
fn expand(arg: &str, home: &Path) -> String {
    let at = |rest: &str| home.join(rest).display().to_string();
    if let Some(rest) = arg.strip_prefix(mek_machines::fetch::HOME) {
        return at(rest);
    }
    if arg.starts_with("--")
        && let Some((flag, value)) = arg.split_once('=')
        && let Some((scheme, rest)) = value
            .strip_prefix(mek_machines::fetch::HOME)
            .map(|rest| ("", rest))
            .or_else(|| value.strip_prefix("unix:").and_then(|v| v.strip_prefix(mek_machines::fetch::HOME)).map(|rest| ("unix:", rest)))
    {
        return format!("{flag}={scheme}{}", at(rest));
    }
    arg.to_owned()
}

/// As root: the `job` user's sockets may reach Fly's resolver for DNS and nothing else of `fdaa::/16`, Fly's private
/// network; then the arguments run in its place (`sh -c PRIVATE_CUT <ip> <id> <argv>`). Each rule is taken away before it is
/// added, so a reused machine keeps one of each.
const PRIVATE_CUT: &str = "u=$(\"$1\" -u job) || exit 1; shift; \
for r in \"pref 100 uidrange $u-$u to fdaa::3/128 ipproto udp dport 53 lookup main\" \
\"pref 101 uidrange $u-$u to fdaa::3/128 ipproto tcp dport 53 lookup main\" \
\"pref 102 uidrange $u-$u to fdaa::/16 prohibit\"; do \
while \"$0\" -6 rule del $r 2>/dev/null; do :; done; \"$0\" -6 rule add $r || exit 1; done; exec \"$@\"";

/// In the namespace, as root: loopback up, the bridge in the background with no output, a wait of at most 5 s for it
/// to listen, then the command in its place. `sh -c BRIDGE_UP <mek> <socket> <ready> <port> <ip> <sleep> <argv>`.
const BRIDGE_UP: &str = "\"$4\" link set lo up || exit 1; \
\"$0\" tool bridge --socket \"$1\" --port \"$3\" --ready \"$2\" </dev/null >/dev/null 2>&1 & \
i=0; while [ ! -e \"$2\" ]; do i=$((i+1)); if [ $i -gt 500 ]; then echo 'mek job: the bridge to the proxy did not start' >&2; exit 1; fi; \"$5\" 0.01; done; \
shift 5; exec \"$@\"";

/// Brings the namespace's loopback up, then runs its arguments in its place (`sh -c LOOPBACK_UP <ip> <argv>`).
const LOOPBACK_UP: &str = "\"$0\" link set lo up && exec \"$@\"";

/// Whether the job writes a level that pull requests read (main's own run, [`Cache::clean`](mek_machines::fetch::Cache)).
fn writes_main(spec: &Spec) -> bool {
    spec.fetch.cache.as_ref().is_some_and(|c| c.clean)
}

/// The slot's volume as the job's command and its source may use it: all of it for a job of a pull request, none for
/// one that writes main's level. What a slot keeps is writable by the `job` user and outlives its job, so a job whose
/// output every pull request restores takes nothing from it that it reads before it saves: not the kept checkout (git
/// looks only at a file's size and time there, with `core.checkStat=minimal`, never at its contents), not `cargo/bin`
/// first on `PATH`, not `CARGO_HOME`, `RUSTUP_HOME` or the target directory. The volume's `~/.cache` is the one thing it takes, emptied ([`drop_kept`]), for its room.
fn slot_for(spec: &Spec) -> Option<PathBuf> {
    slot_of(job_cache(), spec)
}

fn slot_of(volume: Option<PathBuf>, spec: &Spec) -> Option<PathBuf> {
    volume.filter(|_| !writes_main(spec))
}

/// The runner slot's cache, `MEK_JOB_CACHE`, when it names an absolute path.
fn job_cache() -> Option<PathBuf> {
    std::env::var_os("MEK_JOB_CACHE").map(PathBuf::from).filter(|p| p.is_absolute())
}

/// Runs the spec's command in `dir`, cut off from the network where the host allows, sending its
/// output to mek as it comes.
async fn execute(spec: &Spec, dir: &Path, home: &Path, host: &Host, mek: &Mek) -> anyhow::Result<Ran> {
    use mek_machines::job::Network;
    use mek_machines::net::Tier;
    let limit = Duration::from_secs(spec.time_limit_secs);
    let tier = match spec.network {
        Network::None => {
            let (wrapped, note) = host.jailed(&spec.argv);
            return run_logged(&wrapped, &spec.argv, dir, &spec.env, home, note, limit, mek, Flush::Now, slot_for(spec).as_deref()).await;
        }
        // A box run's command has the network (the owner's decision, 2026-12-19), as `job`, without Fly's private one.
        Network::Full => {
            let (wrapped, note) = host.open(&spec.argv).map_err(|why| anyhow::anyhow!(why))?;
            return run_logged(&wrapped, &spec.argv, dir, &spec.env, home, note, limit, mek, Flush::Now, slot_for(spec).as_deref()).await;
        }
        Network::Registries => Tier::Registries,
        Network::Source => Tier::Source,
    };
    // A listed tier (#288): loopback only, and mek's proxy outside as the one way out.
    let net = home.join(".mek-net");
    // Made anew for each command.
    host.end_job_processes();
    remove_any(&net)?;
    std::fs::create_dir_all(&net).with_context(|| format!("making {}", net.display()))?;
    let socket = net.join("egress.sock");
    let ready = net.join("bridge.ready");
    let egress = egress::serve(tier, &socket)?;
    let mek_exe = std::env::current_exe().context("finding mek's own path")?;
    let (wrapped, note) = host.proxied(&spec.argv, &mek_exe, &socket, &ready).map_err(|why| anyhow::anyhow!(why))?;
    let mut env = spec.env.clone();
    let proxy = format!("http://127.0.0.1:{PROXY_PORT}");
    for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY"] {
        env.insert(name.to_owned(), proxy.clone());
    }
    env.insert("NO_PROXY".to_owned(), "localhost,127.0.0.1,::1".to_owned());
    let ran = run_logged(&wrapped, &spec.argv, dir, &env, home, note, limit, mek, Flush::Now, slot_for(spec).as_deref()).await;
    let summary = egress.summary();
    drop(egress);
    if !summary.is_empty() {
        let _ = mek.log(Bytes::from(summary)).await;
    }
    ran
}

/// The port a listed tier's bridge listens on, inside the command's namespace.
const PROXY_PORT: u16 = 3128;

/// Runs `wrapped` in `dir` with [`environment`], sending `note` and then its output
/// to mek as it comes, and kills it after `limit`.
#[expect(clippy::disallowed_methods, reason = "the job's commands: the children this program is for")]
#[expect(clippy::too_many_arguments, reason = "one call for prepare, one for the command")]
async fn run_logged(
    wrapped: &Wrapped,
    shown: &[String],
    dir: &Path,
    env: &BTreeMap<String, String>,
    home: &Path,
    note: &str,
    limit: Duration,
    mek: &Mek,
    flush: Flush,
    slot: Option<&Path>,
) -> anyhow::Result<Ran> {
    let began = Instant::now();
    let (argv, vars) = wrapped.start(environment(env, home, slot), home)?;
    let (program, args) = argv.split_first().context("an empty command")?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(vars)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {program}"))?;
    let mut first = std::mem::take(&mut *mek_core::clock::lock(&mek.held));
    first.extend_from_slice(note.as_bytes());
    let log = Arc::new(Mutex::new(first));
    let stderr = Arc::new(Mutex::new(Messages::default()));
    let readers = [
        child.stdout.take().map(|s| read_into(s, log.clone(), None)),
        child.stderr.take().map(|s| read_into(s, log.clone(), Some(stderr.clone()))),
    ];
    let deadline = Instant::now() + limit;
    let mut timed_out = false;
    let mut sent = Instant::now();
    let mut gone = Gone::default();
    // A piece of the log on its way: while mek is slow or restarting, the command's end is still seen at once.
    let mut sending: Option<std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>>> = None;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline && !timed_out {
            timed_out = true;
            kill(&mut child);
        }
        if sending.is_none() && sent.elapsed() >= LOG_EVERY {
            sending = Some(Box::pin(send(&log, mek)));
            sent = Instant::now();
        }
        let tick = tokio::time::sleep(EXIT_POLL);
        let Some(piece) = sending.as_mut() else {
            tick.await;
            continue;
        };
        tokio::select! {
            known = piece => {
                sending = None;
                if gone.after(known, Instant::now(), GONE_AFTER) {
                    kill(&mut child);
                    let _ = child.wait();
                    anyhow::bail!("mek stopped knowing this job for {} s (a restart lost it), so it was stopped", GONE_AFTER.as_secs());
                }
            }
            () = tick => {}
        }
    };
    for r in readers.into_iter().flatten() {
        let _ = r.join();
    }
    let exit = if timed_out { None } else { status.code() };
    let (said, elsewhere) = {
        let messages = mek_core::clock::lock(&stderr);
        (String::from_utf8_lossy(&messages.end).into_owned(), messages.compiled.elsewhere())
    };
    let ran = Ran {
        exit,
        timed_out,
        stale: incremental::stale(exit, &said),
        out_of_room: incremental::out_of_room(exit, &said),
        bazel_out_of_room: bazel::out_of_room(exit, &said),
        lost_input: bazel::lost_input(exit, &said),
        elsewhere,
    };
    let line = format!("mek job: `{}` took {:.2} s\n", in_short(shown), began.elapsed().as_secs_f64());
    mek_core::clock::lock(&log).extend_from_slice(line.as_bytes());
    if flush == Flush::Later {
        // The next command's log, or the report, sends it: one round trip to mek fewer between commands. A piece
        // already on its way still goes.
        if let Some(piece) = sending {
            let _ = tokio::time::timeout(FLUSH_WAIT, piece).await;
        }
        let rest = std::mem::take(&mut *mek_core::clock::lock(&log));
        mek_core::clock::lock(&mek.held).extend_from_slice(&rest);
        return Ok(ran);
    }
    // The rest of the log, waited for a little: a mek that is restarting doesn't hold up the next command (a piece
    // it can't take is dropped either way, as the report still counts).
    let _ = tokio::time::timeout(FLUSH_WAIT, async {
        if let Some(piece) = sending {
            piece.await;
        }
        send(&log, mek).await;
    })
    .await;
    // What mek didn't take goes with the next command's log or the report, which wait for a restart.
    let rest = std::mem::take(&mut *mek_core::clock::lock(&log));
    if !rest.is_empty() {
        let mut held = mek_core::clock::lock(&mek.held);
        held.extend_from_slice(&rest);
        let over = held.len().saturating_sub(MAX_LOG);
        held.drain(..over);
    }
    Ok(ran)
}

/// What is kept of a command's stderr beside the log.
#[derive(Default)]
struct Messages {
    /// Its last [`incremental::MAX_STDERR`] bytes.
    end: Vec<u8>,
    compiled: built::Count,
}

/// Reads `pipe` to its end into `log`, and into `messages` what is kept of them.
fn read_into(
    mut pipe: impl Read + Send + 'static,
    log: Arc<Mutex<Vec<u8>>>,
    messages: Option<Arc<Mutex<Messages>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 16 << 10];
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 {
                break;
            }
            mek_core::clock::lock(&log).extend_from_slice(&buf[..n]);
            if let Some(messages) = &messages {
                let mut messages = mek_core::clock::lock(messages);
                messages.compiled.heard(&buf[..n]);
                let end = &mut messages.end;
                end.extend_from_slice(&buf[..n]);
                let over = end.len().saturating_sub(incremental::MAX_STDERR);
                end.drain(..over);
            }
        }
    })
}

fn kill(child: &mut Child) {
    let _ = child.kill();
}

/// Sends what the log holds, in pieces of at most [`MAX_PIECE`]. A piece mek doesn't take (it is restarting, or
/// doesn't know the job until it resumes it) goes back to the log's front with what follows it, for the next send:
/// a deploy during a job no longer loses the log's end, where a test run's failures are. False when mek answered
/// that it doesn't know the job.
async fn send(log: &Mutex<Vec<u8>>, mek: &Mek) -> bool {
    let held = std::mem::take(&mut *mek_core::clock::lock(log));
    let mut at = 0;
    let mut known = true;
    for piece in held.chunks(MAX_PIECE) {
        match mek.log(Bytes::copy_from_slice(piece)).await {
            Ok(true) => {
                at += piece.len();
                continue;
            }
            Ok(false) => {
                tracing::warn!("mek doesn't know this job: the log waits");
                known = false;
            }
            Err(e) => tracing::warn!(error = %e, "a log piece wasn't taken: the log waits"),
        }
        break;
    }
    if let Some(rest) = held.get(at..).filter(|rest| !rest.is_empty()) {
        unsent(&mut mek_core::clock::lock(log), rest);
    }
    known
}

/// Puts `rest`, the part of the log mek hasn't taken, back before what came since, keeping at most [`MAX_LOG`]
/// bytes: past it mek drops the rest anyway, so the oldest go first and the end, the part that says how it ended,
/// stays.
fn unsent(log: &mut Vec<u8>, rest: &[u8]) {
    log.splice(0..0, rest.iter().copied());
    let over = log.len().saturating_sub(MAX_LOG);
    log.drain(..over);
}

/// Since when mek has answered, without a break, that it doesn't know the job.
#[derive(Default)]
struct Gone(Option<Instant>);

impl Gone {
    /// Notes one answer; true once mek hasn't known the job for `limit`.
    fn after(&mut self, known: bool, now: Instant, limit: Duration) -> bool {
        if known {
            self.0 = None;
            return false;
        }
        let since = *self.0.get_or_insert(now);
        now.saturating_duration_since(since) >= limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sleep that moves the fake clock.
    pub(super) struct Moves(pub(super) mek_core::clock::Fake);

    impl Sleeper for Moves {
        fn sleep(&self, d: Duration) -> impl Future<Output = ()> + Send {
            self.0.advance(d);
            std::future::ready(())
        }
    }

    /// The seat and the spec cross a handover: a 404 or no connection is asked again, far longer than the 3 s a
    /// machine used to wait, and only as long as a deploy takes.
    #[tokio::test]
    async fn a_machine_asks_again_for_as_long_as_a_handover_takes() {
        let clock = mek_core::clock::Fake::at_unix(0);
        let sleeper = Moves(clock.clone());
        let answered = across_handover(&clock, &sleeper, async || {
            Ok(if clock.unix() >= Duration::from_secs(90) { Ok("the job") } else { Err("unknown") })
        });
        assert_eq!(answered.await.expect("asked"), Ok("the job"));

        let clock = mek_core::clock::Fake::at_unix(0);
        let sleeper = Moves(clock.clone());
        let never = across_handover(&clock, &sleeper, async || Ok(Err::<(), _>("unknown"))).await;
        assert_eq!(never.expect("asked"), Err("unknown"));
        assert_eq!(clock.unix().as_secs(), GONE_AFTER.as_secs());

        assert!(not_yet(StatusCode::NOT_FOUND) && not_yet(StatusCode::SERVICE_UNAVAILABLE));
        assert!(!not_yet(StatusCode::UNAUTHORIZED));
    }

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_log_mek_didnt_take_goes_back_before_what_came_since_and_keeps_its_end() {
        let mut log = b"later".to_vec();
        unsent(&mut log, b"earlier ");
        assert_eq!(log, b"earlier later");
        let mut big = vec![b'b'; MAX_LOG];
        unsent(&mut big, b"aa");
        assert_eq!(big.len(), MAX_LOG);
        assert!(big.iter().all(|&b| b == b'b'), "the oldest bytes go first");
    }

    #[test]
    fn home_expands_at_the_start_and_in_a_flags_value_only() {
        let home = Path::new("/home/job");
        assert_eq!(expand("~/bin/bazel", home), "/home/job/bin/bazel");
        assert_eq!(expand("--repository_cache=~/.cache/bazel-repo", home), "--repository_cache=/home/job/.cache/bazel-repo");
        assert_eq!(expand("--remote_proxy=unix:~/.mek-cache.sock", home), "--remote_proxy=unix:/home/job/.mek-cache.sock");
        assert_eq!(expand("--x=a~/b", home), "--x=a~/b");
        assert_eq!(expand("a=~/b", home), "a=~/b");
        assert_eq!(expand("build", home), "build");
    }

    impl Wrapped {
        fn whole(&self) -> Vec<String> {
            self.before.iter().chain(&self.argv).cloned().collect()
        }
    }

    /// A host that runs commands as another user, with stand-ins for its tools in `own`: each says its name and what it has
    /// of `MARK`, then runs what follows it. `second` has a second set, each of which says so.
    #[cfg(unix)]
    pub(super) fn host_of_stand_ins(own: &Path, second: &Path) -> Host {
        use std::os::unix::fs::PermissionsExt as _;
        let script = |at: PathBuf, text: &str| {
            std::fs::write(&at, format!("#!/bin/sh\n{text}\n")).expect("a script");
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).expect("executable");
        };
        for dir in [own, second] {
            std::fs::create_dir_all(dir).expect("a directory");
        }
        let here = std::env::var_os("PATH");
        for tool in ["sh", "env", "sleep"] {
            std::os::unix::fs::symlink(find(tool, here.as_deref()).expect("a tool"), own.join(tool)).expect("a link");
        }
        for tool in ["unshare", "setpriv"] {
            let text = format!("echo {tool} ${{MARK-none}}\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"");
            script(own.join(tool), &text);
        }
        script(own.join("id"), "echo 1001");
        for tool in ["chown", "pkill"] {
            script(own.join(tool), "exit 0");
        }
        script(own.join("ip"), "case \"$*\" in *del*) exit 1;; esac\necho ip ${MARK-none}");
        script(own.join("mek"), "while [ \"$1\" != --ready ]; do shift; done\n: > \"$2\"");
        for tool in ["unshare", "setpriv", "sh", "env", "sleep", "id", "ip"] {
            script(second.join(tool), &format!("echo second {tool}"));
        }
        script(second.join("cargo"), "echo cargo $MARK $1\nid");
        Host { path: Some(own.into()), linux_root: true, unshare: true, ip: true, setpriv: true, job_user: true, ..Host::default() }
    }

    /// Whatever the job's variables are, only its own command has them.
    #[cfg(unix)]
    #[tokio::test]
    async fn what_runs_before_a_command_has_this_programs_path_and_the_command_the_jobs() {
        let scratch = mek_testkit::Scratch::new("job-tools");
        let (own, second, home) = (scratch.join("own"), scratch.join("second"), scratch.join("home"));
        let host = host_of_stand_ins(&own, &second);
        let mek = Mek::new("http://127.0.0.1:1", "aaaaaaa1", "t").expect("mek");
        let cmd = argv(&["cargo", "~/x"]);
        let vars = [("MARK", "the job's".to_owned()), ("PATH", second.display().to_string())];
        let vars = BTreeMap::from(vars.map(|(name, value)| (name.to_owned(), value)));
        let listed = host.proxied(&cmd, &own.join("mek"), &scratch.join("socket"), &scratch.join("ready")).expect("runs").0;
        let end = format!("setpriv none\ncargo the job's {}/x\nsecond id\n", home.display());
        for (wrapped, first) in [
            (host.as_job(&cmd), ""),
            (host.jailed(&cmd).0, "unshare none\nip none\n"),
            (host.open(&cmd).expect("runs").0, "ip none\nip none\nip none\n"),
            (listed, "unshare none\nip none\n"),
        ] {
            assert!(Path::new(&wrapped.before[0]).starts_with(&own), "{wrapped:?}");
            let limit = Duration::from_mins(1);
            let ran = run_logged(&wrapped, &cmd, scratch.path(), &vars, &home, "", limit, &mek, Flush::Later, None).await;
            let log = String::from_utf8(std::mem::take(&mut *mek_core::clock::lock(&mek.held))).expect("text");
            assert_eq!(ran.expect("started").exit, Some(0), "{log}");
            assert_eq!(log.split("mek job: ").next(), Some(&*format!("{first}{end}")));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_tool_is_a_file_that_runs_in_an_absolute_directory() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = mek_testkit::Scratch::new("job-find");
        for (dir, mode) in [("text", 0o644), ("runs", 0o755)] {
            let at = scratch.join(dir).join("tool");
            std::fs::create_dir_all(scratch.join(dir)).expect("a directory");
            std::fs::write(&at, "").expect("a file");
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode)).expect("its mode");
        }
        let path = |dirs: &[&Path]| std::env::join_paths(dirs).expect("a path");
        let dirs = ["absent", "text", "runs"].map(|dir| scratch.join(dir));
        let found = find("tool", Some(&path(&[Path::new("."), Path::new(""), &dirs[0], &dirs[1], &dirs[2]])));
        assert_eq!(found, Some(dirs[2].join("tool")));
        // The same directory by a relative path.
        let up: PathBuf = std::env::current_dir().expect("here").components().skip(1).map(|_| "..").collect();
        let relative = up.join(dirs[2].strip_prefix("/").expect("absolute"));
        assert!(relative.join("tool").is_file());
        assert_eq!((find("tool", Some(&path(&[&relative]))), find("tool", None)), (None, None));
    }

    fn plain_host() -> Host {
        Host::default()
    }

    /// A job that writes main's level gets none of the slot's volume to run with: not its checkout, not `cargo/bin` on
    /// `PATH`, not its `CARGO_HOME`, `RUSTUP_HOME` or target directory. Another job gets all of it.
    #[test]
    fn a_job_that_writes_mains_level_has_no_slot_to_run_with() {
        let volume = Some(PathBuf::from("/var/mek/1/cache"));
        let mut spec: Spec = serde_json::from_value(serde_json::json!({
            "id": "",
            "function": "bazel",
            "workspace": "",
            "env": {},
            "source": { "kind": "tarball", "url": "", "token": "", "commit": "" },
            "argv": ["true"],
            "time_limit_secs": 1,
        }))
        .expect("a spec");
        assert_eq!(slot_of(volume.clone(), &spec), volume, "a pull request's job");
        spec.fetch.cache = Some(mek_machines::fetch::Cache { clean: true, ..Default::default() });
        assert_eq!(slot_of(volume, &spec), None, "main's");
        let env = environment(&BTreeMap::new(), Path::new("/w/home"), slot_of(Some(PathBuf::from("/c")), &spec).as_deref());
        assert!(env.iter().all(|(_, v)| !v.contains("/c/")), "{env:?}");
        assert!(env.contains(&("CARGO_HOME".to_owned(), "/w/home/.cargo".to_owned())), "{env:?}");
    }

    /// A `~/.cache` that can't be read isn't taken for an empty one: the job fails rather than save what is in it.
    #[tokio::test]
    async fn a_home_cache_that_cannot_be_emptied_fails_the_job() {
        let scratch = mek_testkit::Scratch::new("drop-kept");
        let home = scratch.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::write(home.join(".cache"), "not a directory").expect("a file");
        let (host, mek) = (plain_host(), Mek::new("http://127.0.0.1:1", "aaaaaaa1", "t").expect("mek"));
        let tools = Tools { host: &host, mek: &mek, home: &home, scratch: scratch.path() };
        let fetch = mek_machines::fetch::Fetch::default();
        let cache = mek_machines::fetch::Cache { clean: true, ..Default::default() };
        let failed = drop_kept(&cache, &fetch, &tools).await.expect_err("fails");
        assert!(format!("{failed:#}").contains("emptying"), "{failed:#}");
        // Nothing there is fine.
        std::fs::remove_file(home.join(".cache")).expect("removed");
        drop_kept(&cache, &fetch, &tools).await.expect("a home with no .cache");
    }

    /// A clean job's slot has nothing a pull request's job left in `~/.cache`, which is where cargo-xwin's SDK is kept
    /// (#506): its files, the record of which key the slot holds, and what else is there; the room stays.
    #[tokio::test]
    async fn a_clean_job_starts_with_no_file_of_the_slots_home_cache() {
        let scratch = mek_testkit::Scratch::new("drop-kept-xwin");
        let home = scratch.path().join("home");
        let xwin = home.join(".cache/cargo-xwin/splat/crt");
        std::fs::create_dir_all(&xwin).expect("the SDK");
        std::fs::write(xwin.join("planted.lib"), "a pull request's").expect("a file");
        std::fs::create_dir_all(home.join(KEPT)).expect("the record");
        std::fs::write(home.join(KEPT).join("_cache_cargo-xwin"), "a key").expect("a record");
        std::fs::write(home.join(".cache/other"), "x").expect("another");
        let (host, mek) = (plain_host(), Mek::new("http://127.0.0.1:1", "aaaaaaa1", "t").expect("mek"));
        let tools = Tools { host: &host, mek: &mek, home: &home, scratch: scratch.path() };
        let cache = mek_machines::fetch::Cache { clean: true, paths: vec![".cache/cargo-xwin".to_owned()], ..Default::default() };
        drop_kept(&cache, &mek_machines::fetch::Fetch::default(), &tools).await.expect("dropped");
        assert_eq!(std::fs::read_dir(home.join(".cache")).expect("the directory stays").count(), 0, "nothing of the slot's is left");
        assert_eq!(kept(&cache, &home), Kept::Nothing, "the slot's record of the key is gone: the cache is restored, not trusted");
    }

    #[test]
    fn what_a_restore_that_was_cut_off_left_on_a_slot_goes_before_the_next_job() {
        let scratch = mek_testkit::Scratch::new("cut-off-restore");
        let kept = scratch.path().join(HOME_CACHE);
        std::fs::create_dir_all(kept.join(fetching::RESTORING).join("bin")).expect("a restore that was cut off");
        std::fs::create_dir_all(kept.join("bazel")).expect("another tool's");
        let spec: Spec = serde_json::from_value(serde_json::json!({
            "id": "",
            "function": "lint",
            "workspace": "",
            "env": {},
            "source": { "kind": "tarball", "url": "", "token": "", "commit": "" },
            "argv": ["true"],
            "time_limit_secs": 1,
        }))
        .expect("a spec");
        plain_host().ready_cache(scratch.path(), &spec).expect("readied");
        assert!(!kept.join(fetching::RESTORING).exists() && kept.join("bazel").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_that_fails_leaves_nothing_beside_its_target() {
        let scratch = mek_testkit::Scratch::new("copy-tree");
        let path = |p: &str| scratch.path().join(p);
        std::fs::create_dir_all(path("dir")).expect("dirs");
        std::fs::write(path("dir/file"), "x").expect("a file");
        // Copied whole, then not moved into place: what is there isn't an empty directory.
        std::fs::create_dir_all(path("to/full")).expect("dirs");
        for from in ["dir", "dir/file"] {
            assert!(copy_tree(&path(from), &path("to")).is_err(), "{from}");
            assert!(!path("to.partial").exists() && path("to/full").is_dir(), "{from}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn on_a_slot_the_homes_cache_is_the_volumes_and_stays() {
        let scratch = mek_testkit::Scratch::new("home-cache");
        let (cache, home) = (scratch.path().join("cache"), scratch.path().join("home"));
        std::fs::create_dir_all(home.join(".cache/old")).expect("home");
        let host = Host::default();
        host.keep_home_cache(&cache, &home).expect("linked");
        std::fs::write(home.join(".cache/kept"), "x").expect("write through the link");
        assert!(cache.join(HOME_CACHE).join("kept").is_file());
        host.keep_home_cache(&cache, &home).expect("again, for the next job");
        assert!(home.join(".cache/kept").is_file(), "the next job sees it");
        assert!(!cache.join(HOME_CACHE).join("old").exists(), "the home's own .cache went, not into the volume");
    }

    #[test]
    fn as_root_on_linux_the_command_gets_no_network_and_the_job_user() {
        let cmd = argv(&["cargo", "nextest", "run"]);
        let all = Host { linux_root: true, unshare: true, setpriv: true, job_user: true, ..Host::default() };
        let (out, note) = all.jailed(&cmd);
        assert_eq!(
            out.whole(),
            argv(&["unshare", "--net", "--", "setpriv", "--reuid=job", "--regid=job", "--init-groups", "--", "cargo", "nextest", "run"])
        );
        assert!(note.contains("as `job`") && note.contains("loopback down"));
        let (out, note) = Host { ip: true, ..all.clone() }.jailed(&cmd);
        assert_eq!(
            out.whole(),
            argv(&[
                "unshare",
                "--net",
                "--",
                "sh",
                "-c",
                LOOPBACK_UP,
                "ip",
                "setpriv",
                "--reuid=job",
                "--regid=job",
                "--init-groups",
                "--",
                "cargo",
                "nextest",
                "run"
            ]),
            "loopback comes up as root, before the switch to `job`"
        );
        assert!(note.contains("only loopback"));
        assert_eq!(all.as_job(&cmd).before, argv(&["setpriv", "--reuid=job", "--regid=job", "--init-groups", "--"]));
        let no_user = Host { job_user: false, ..all.clone() };
        let (out, note) = no_user.jailed(&cmd);
        assert_eq!(out.whole(), argv(&["unshare", "--net", "--", "cargo", "nextest", "run"]));
        assert!(note.contains("as root"));
        assert_eq!(no_user.as_job(&cmd).whole(), cmd);
        let not_root = Host { linux_root: false, ..all.clone() };
        let (out, note) = not_root.jailed(&cmd);
        assert_eq!(out.whole(), cmd);
        assert!(note.contains("this host's network"));
    }

    #[test]
    fn a_box_run_runs_as_job_off_flys_private_network_or_not_at_all() {
        let cmd = argv(&["cargo", "test"]);
        let all = Host { linux_root: true, unshare: true, ip: true, setpriv: true, job_user: true, ..Host::default() };
        {
            let (out, note) = all.open(&cmd).expect("runs");
            assert_eq!(
                out.whole(),
                argv(&[
                    "sh",
                    "-c",
                    PRIVATE_CUT,
                    "ip",
                    "id",
                    "setpriv",
                    "--reuid=job",
                    "--regid=job",
                    "--init-groups",
                    "--",
                    "cargo",
                    "test"
                ]),
                "the rules go in as root, before the switch to `job`"
            );
            assert!(note.contains("not Fly's private network"));
            assert!(PRIVATE_CUT.contains("to fdaa::/16 prohibit") && PRIVATE_CUT.contains("uidrange $u-$u"));
            for missing in
                [Host { ip: false, ..all.clone() }, Host { setpriv: false, ..all.clone() }, Host { job_user: false, ..all.clone() }]
            {
                assert!(missing.open(&cmd).is_err(), "root that can't tell the command's sockets apart runs nothing");
            }
        }
        let not_root = Host { linux_root: false, ..all.clone() };
        assert_eq!(not_root.open(&cmd).expect("runs").0.whole(), cmd, "not root: a developer's own host, as it is");
    }

    #[test]
    fn a_box_runs_bazel_reads_the_remote_cache_from_its_home_rc_and_never_writes() {
        let scratch = mek_testkit::Scratch::new("bazel-rc");
        let remote = mek_machines::grotz::RemoteCache {
            upstream: "grotz-x.flycast:8081".to_owned(),
            headers: std::collections::BTreeMap::from([("x-grotz-key".to_owned(), "a-key".to_owned())]),
            action_results: false,
        };
        let host = Host::default();
        bazel_rc(scratch.path(), &remote, &host).expect("written");
        let rc = std::fs::read_to_string(scratch.path().join(".bazelrc")).expect("an rc");
        let socket = format!("--remote_proxy=unix:{}/{}", scratch.path().display(), mek_machines::grotz::SOCKET);
        let line = rc.lines().find(|l| l.starts_with("build ")).expect("a line");
        assert!(line.contains("--remote_cache=grpc://mek-cache") && line.contains(&socket), "{line}");
        assert!(line.contains("--remote_upload_local_results=false"), "{line}");
        assert!(!rc.contains("a-key") && !rc.contains("grotz-x"), "the key and the app stay with mek job");
    }

    #[test]
    fn a_listed_tier_runs_as_job_with_loopback_and_the_bridge_or_not_at_all() {
        let cmd = argv(&["cargo", "fetch"]);
        let all = Host { linux_root: true, unshare: true, ip: true, setpriv: true, job_user: true, ..Host::default() };
        let (mek, socket, ready) =
            (Path::new("/usr/local/bin/mek"), Path::new("/h/.mek-net/egress.sock"), Path::new("/h/.mek-net/bridge.ready"));
        {
            let (out, note) = all.proxied(&cmd, mek, socket, ready).expect("runs");
            assert_eq!(
                out.whole(),
                argv(&[
                    "unshare",
                    "--net",
                    "--",
                    "sh",
                    "-c",
                    BRIDGE_UP,
                    "/usr/local/bin/mek",
                    "/h/.mek-net/egress.sock",
                    "/h/.mek-net/bridge.ready",
                    "3128",
                    "ip",
                    "sleep",
                    "setpriv",
                    "--reuid=job",
                    "--regid=job",
                    "--init-groups",
                    "--",
                    "cargo",
                    "fetch"
                ])
            );
            assert!(note.contains("only loopback"));
            assert!(BRIDGE_UP.contains("shift 5; exec \"$@\""), "the command replaces the shell");
            for missing in
                [Host { unshare: false, ..all.clone() }, Host { ip: false, ..all.clone() }, Host { job_user: false, ..all.clone() }]
            {
                assert!(missing.proxied(&cmd, mek, socket, ready).is_err());
            }
        }
        assert!(Host { linux_root: false, ..all.clone() }.proxied(&cmd, mek, socket, ready).is_err(), "never open in place of a tier");
    }

    #[test]
    fn a_job_mek_stopped_knowing_is_stopped_only_after_the_limit_without_a_break() {
        let limit = Duration::from_secs(60);
        let t0 = Instant::now();
        let mut gone = Gone::default();
        assert!(!gone.after(true, t0, limit));
        assert!(!gone.after(false, t0, limit));
        assert!(!gone.after(false, t0 + Duration::from_secs(59), limit));
        assert!(!gone.after(true, t0 + Duration::from_secs(60), limit), "a taken piece starts it over");
        assert!(!gone.after(false, t0 + Duration::from_secs(61), limit));
        assert!(gone.after(false, t0 + Duration::from_secs(121), limit));
    }

    #[test]
    fn the_tarball_request_names_its_agent() {
        let headers = tarball_headers(HeaderValue::from_static("Bearer t"));
        assert!(headers.iter().any(|(k, v)| k == header::USER_AGENT && v == "mek"));
        assert!(headers.iter().any(|(k, _)| k == header::AUTHORIZATION));
    }

    /// A Mac can't cut a command's network: a job that must have none is refused, never run with the network
    /// in its place, whatever the build's own platform.
    #[test]
    fn a_mac_refuses_a_job_that_must_have_no_network() {
        use mek_machines::job::Network;
        let mac = Host { mac: true, ..plain_host() };
        assert!(mac.refusal(Network::None).is_some_and(|why| why.contains("--host-network")));
        assert_eq!(mac.refusal(Network::Full), None, "a box run has the host's network anyway");
        assert_eq!(plain_host().refusal(Network::None), None);
    }

    /// With `--host-network` it runs the command as it is and says so.
    #[test]
    fn on_a_mac_with_host_network_the_command_runs_as_it_is() {
        let cmd = argv(&["cargo", "nextest", "run"]);
        let mac = Host { mac: true, mac_network: true, ..plain_host() };
        assert_eq!(mac.refusal(mek_machines::job::Network::None), None);
        let (out, note) = mac.jailed(&cmd);
        assert_eq!(out.whole(), cmd);
        assert!(note.contains("this host's network"), "{note}");
    }

    #[test]
    fn a_runners_cache_holds_cargos_home_and_target() {
        let env = environment(&BTreeMap::new(), Path::new("/w/home"), Some(Path::new("/var/mek/1/cache")));
        assert!(env.contains(&("CARGO_HOME".to_owned(), "/var/mek/1/cache/cargo".to_owned())));
        assert!(env.contains(&("CARGO_TARGET_DIR".to_owned(), "/var/mek/1/cache/target".to_owned())));
        assert!(env.contains(&("RUSTUP_HOME".to_owned(), "/var/mek/1/cache/rustup".to_owned())));
        let path = env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.as_str()).expect("PATH");
        assert!(path.starts_with("/var/mek/1/cache/cargo/bin"), "{path}");
        let env = environment(&BTreeMap::new(), Path::new("/w/home"), None);
        assert!(env.contains(&("CARGO_HOME".to_owned(), "/w/home/.cargo".to_owned())));
        assert!(!env.iter().any(|(k, _)| k == "CARGO_TARGET_DIR"));
        let unset = BTreeMap::from([("CARGO_TARGET_DIR".to_owned(), String::new())]);
        let env = environment(&unset, Path::new("/w/home"), Some(Path::new("/var/mek/1/cache")));
        assert!(!env.iter().any(|(k, _)| k == "CARGO_TARGET_DIR"), "an empty value unsets it: {env:?}");
        assert!(env.contains(&("CARGO_HOME".to_owned(), "/var/mek/1/cache/cargo".to_owned())));
    }

    #[test]
    fn the_command_sees_only_path_home_and_the_specs_variables() {
        let env = environment(&BTreeMap::from([("RUST_BACKTRACE".to_owned(), "1".to_owned())]), Path::new("/work/home"), None);
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(names.contains(&"HOME") && names.contains(&"CARGO_HOME") && names.contains(&"RUST_BACKTRACE"));
        assert!(
            names.iter().all(|n| ["HOME", "CARGO_HOME", "PATH", "RUSTUP_HOME", "DEVELOPER_DIR", "RUST_BACKTRACE"].contains(n)),
            "{names:?}"
        );
        assert!(env.contains(&("CARGO_HOME".to_owned(), "/work/home/.cargo".to_owned())));
    }

    /// mek tries a broken job again, and not one whose files can't be made its commit's.
    #[test]
    fn files_that_arent_the_commits_fail_the_job() {
        let scratch = mek_testkit::Scratch::new("job-unsourced");
        let listing = b"100644 blob e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\ta\0";
        let why = tree::check(scratch.path(), listing, "496d6428b9cf92981dc9495211e6e1120fb6f2ba").expect_err("`a` is missing");
        let spec: Spec = serde_json::from_value(serde_json::json!({
            "id": "", "function": "test", "workspace": "", "env": {}, "argv": [], "time_limit_secs": 1,
            "source": { "kind": "tarball", "url": "", "token": "", "commit": "" },
        }))
        .expect("a spec");
        let of = |e: &anyhow::Error| unsourced(e, Phases::default(), &spec, &Host::here());
        let report = of(&why.context("the source didn't fetch"));
        assert_eq!((report.ending, report.exit), (Ending::Failed, None));
        assert_eq!(report.summary, "couldn't check: the files aren't the commit's: a");
        assert_eq!(of(&anyhow::anyhow!("no network")).ending, Ending::Broken);
    }

    /// A fetch through muztazh ends every process of the job's user, and the `tar` that unpacks a set is one.
    #[tokio::test]
    async fn a_job_that_goes_through_muztazh_asks_for_its_compiled_dependencies_after_the_fetch() {
        let scratch = mek_testkit::Scratch::new("job-built-after");
        let (src, home) = (scratch.path().join("work/src"), scratch.path().join("work/home"));
        for dir in [&src, &home] {
            std::fs::create_dir_all(dir).expect("dirs");
        }
        let mut spec: Spec = serde_json::from_value(serde_json::json!({
            "id": "", "function": "coverage", "workspace": "", "env": {}, "argv": [], "time_limit_secs": 1,
            "source": { "kind": "tarball", "url": "", "token": "", "commit": "" },
            "fetch": { "built": { "name": "a", "image": "b", "get": { "manifest": "http://127.0.0.1:1/manifest", "parts": [] } } },
        }))
        .expect("a spec");
        spec.fetch.muztazh = Some(mek_machines::muztazh::Crates::at("http://127.0.0.1:1", "octo/repo"));
        let (host, mek) = (Host::default(), Mek::new("http://127.0.0.1:1", "j", "t").expect("a client"));
        let tools = Tools { host: &host, mek: &mek, home: &home, scratch: &scratch.path().join("private") };
        let (done, made) = with_built(Ok(src), None, &spec, &tools, &mut Phases::default()).await;
        let why = done.expect_err("no set is there").to_string();
        assert!(why.contains(mek_machines::built::NO_SET) && made.is_none(), "{why}");
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "tar makes the tarball the test unpacks")]
    fn a_tarball_unpacks_without_its_top_directory_into_an_empty_dir() {
        let scratch = mek_testkit::Scratch::new("job-unpack");
        let src = scratch.path().join("src");
        std::fs::create_dir_all(src.join("repo-abc/crates")).expect("dirs");
        std::fs::write(src.join("repo-abc/crates/a.rs"), "fn main() {}").expect("file");
        // A Mac's tar takes such a name for the metadata of `crates/a.rs`, where a commit has a file like any other.
        std::fs::write(src.join("repo-abc/crates/._a.rs"), "a file").expect("file");
        let mut tar = Command::new("tar");
        if cfg!(target_os = "macos") {
            tar.env("COPYFILE_DISABLE", "1");
        }
        let out = tar.args(["-czf", "-", "-C"]).arg(&src).arg("repo-abc").output().expect("tar");
        assert!(out.status.success());
        let dir = scratch.path().join("work");
        unpack(&out.stdout, &dir, "abc").expect("unpack");
        assert_eq!(std::fs::read_to_string(dir.join("crates/._a.rs")).expect("read"), "a file");
        assert_eq!(std::fs::read_to_string(dir.join("crates/a.rs")).expect("read"), "fn main() {}");
        assert!(unpack(&out.stdout, &dir, "abc").is_err(), "a second unpack into a full dir is refused");
    }

    /// A server whose first connection sends a few bytes and then nothing, and whose others send all of `body`.
    fn crawls_once(body: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::Read as _;
        let server = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/t.tgz", server.local_addr().expect("addr"));
        let served = std::thread::spawn(move || {
            for first in [true, false] {
                let (mut to, _) = server.accept().expect("accept");
                let _ = to.read(&mut [0; 4096]).expect("the request");
                write!(to, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).expect("head");
                to.write_all(if first { &body[..10] } else { &body }).expect("body");
                if first {
                    // Until curl hangs up.
                    let _ = to.read(&mut [0; 1]);
                }
            }
        });
        (url, served)
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "tar makes the tarball the test streams")]
    fn a_tarball_that_crawls_is_streamed_again_on_a_new_connection() {
        let scratch = mek_testkit::Scratch::new("job-crawl");
        std::fs::create_dir_all(scratch.path().join("repo-abc")).expect("dirs");
        std::fs::write(scratch.path().join("repo-abc/a.rs"), "fn main() {}").expect("file");
        let out = Command::new("tar").args(["-czf", "-", "-C"]).arg(scratch.path()).arg("repo-abc").output().expect("tar");
        assert!(out.status.success());
        let (url, served) = crawls_once(out.stdout);
        let dir = scratch.path().join("work");
        stream_tries(&url, &dir, "abc", 1, &beside::Stop::default()).expect("the second connection");
        assert_eq!(std::fs::read_to_string(dir.join("a.rs")).expect("read"), "fn main() {}");
        served.join().expect("both connections were used");
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "tar makes the tarball the test streams")]
    fn a_tarball_streams_from_curl_into_tar() {
        let scratch = mek_testkit::Scratch::new("job-stream");
        let src = scratch.path().join("src");
        std::fs::create_dir_all(src.join("repo-abc/crates")).expect("dirs");
        std::fs::write(src.join("repo-abc/crates/a.rs"), "fn main() {}").expect("file");
        let tarball = scratch.path().join("t.tgz");
        let status = Command::new("tar").arg("-czf").arg(&tarball).arg("-C").arg(&src).arg("repo-abc").status().expect("tar");
        assert!(status.success());
        let url = format!("file://{}", tarball.display());
        let dir = scratch.path().join("work");
        stream_unpack(&url, &dir, "abc", CRAWLING_SECS, &beside::Stop::default()).expect("stream");
        assert_eq!(std::fs::read_to_string(dir.join("crates/a.rs")).expect("read"), "fn main() {}");
        assert!(
            stream_unpack(&url, &dir, "abc", CRAWLING_SECS, &beside::Stop::default()).is_err(),
            "a second unpack into a full dir is refused"
        );
        let missing = format!("file://{}", scratch.path().join("missing.tgz").display());
        assert!(
            stream_unpack(&missing, &scratch.path().join("other"), "abc", CRAWLING_SECS, &beside::Stop::default()).is_err(),
            "curl's failure is the answer"
        );
        assert!(
            stream_unpack("https://x/\"y", &scratch.path().join("q"), "abc", CRAWLING_SECS, &beside::Stop::default()).is_err(),
            "a link with a quote is refused"
        );
    }
}
