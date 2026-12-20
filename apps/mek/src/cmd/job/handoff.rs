//! A file one job hands to others of its run through the store (#407, `mek_machines::job::Handoff`): a partitioned
//! `test()`'s archive of test binaries, built once and fetched by each runner. Like the fetch phase's, it runs as this
//! program's user (root on a machine) with the network, outside the job's command, and the signed URL stays in
//! `--scratch`, out of the job's reach.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::Context as _;
use mek_machines::fetch::inside;
use mek_machines::job::{Ending, Handoff, MAX_HANDOFF, Phases, Spec};

use super::Tools;
use super::fetching::{config, put, say};

/// Where the handoff's file is in the job's home, or why its path is no good.
fn file(h: &Handoff, home: &Path) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(inside(&h.path), "`{}` isn't a path inside the job's home", h.path);
    Ok(home.join(&h.path))
}

/// Fetches the file into the job's home before its command, and gives it to the job's user. A file that isn't there
/// fails the job as broken: its builder failed or never put it, and a command without it can't run.
pub(super) async fn restore(h: &Handoff, t: &Tools<'_>) -> anyhow::Result<()> {
    let Some(url) = &h.get else { return Ok(()) };
    let target = file(h, t.home)?;
    super::make_private(t.scratch)?;
    let began = Instant::now();
    let parent = target.parent().context("a path with no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("making {}", parent.display()))?;
    let part = target.with_extension("part");
    let got = fetch(url, &part, t.scratch);
    if let Err(e) = got {
        let _ = std::fs::remove_file(&part);
        return Err(e.context(format!("fetching {} from the run's other job (is its build done and put?)", h.path)));
    }
    std::fs::rename(&part, &target)?;
    t.host.give(&target)?;
    let bytes = std::fs::metadata(&target).map_or(0, |m| m.len());
    say(t, format!("mek job: fetched {}: {} bytes in {} ms\n", h.path, bytes, began.elapsed().as_millis())).await;
    Ok(())
}

#[expect(clippy::disallowed_methods, reason = "once per handoff: curl fetches the file to disk")]
fn fetch(url: &str, to: &Path, scratch: &Path) -> anyhow::Result<()> {
    let config = config(scratch, "handoff-get", url)?;
    let out = Command::new("curl").args(["-fsS", "--retry", "2", "-K"]).arg(&config).arg("-o").arg(to).stdin(Stdio::null()).output();
    let _ = std::fs::remove_file(&config);
    let out = out.context("starting curl")?;
    anyhow::ensure!(out.status.success(), "curl failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// After the command: puts its handoff when it passed, and says in the report when that failed, since the run's other jobs
/// would wait for a file that isn't there. Anything else ended as it was.
pub(super) async fn after(spec: &Spec, t: &Tools<'_>, ending: Ending, summary: String, phases: &mut Phases) -> (Ending, String) {
    let (Ending::Passed, Some(h)) = (ending, &spec.handoff) else { return (ending, summary) };
    let began = Instant::now();
    let put = publish(h, t).await;
    phases.publish_ms = super::ms(began.elapsed());
    match put {
        Ok(()) => (ending, summary),
        Err(e) => (Ending::Broken, format!("{} passed, but its file for the run's other jobs wasn't put: {e:#}", spec.function)),
    }
}

/// Puts the file the command wrote to the store, after the command passed. An error is the job's: the others would
/// wait for a file that isn't there, so the job's report says why and none of them starts a command.
async fn publish(h: &Handoff, t: &Tools<'_>) -> anyhow::Result<()> {
    let Some(url) = &h.put else { return Ok(()) };
    let source = file(h, t.home)?;
    let bytes = std::fs::metadata(&source)
        .with_context(|| format!("the command passed but wrote no {}", h.path))
        .and_then(|m| if m.is_file() { Ok(m.len()) } else { anyhow::bail!("{} isn't a file", h.path) })?;
    anyhow::ensure!(bytes <= MAX_HANDOFF, "{} is {bytes} bytes, over the {MAX_HANDOFF} mek puts in one object", h.path);
    super::make_private(t.scratch)?;
    t.host.end_job_processes();
    let began = Instant::now();
    put(url, &source, t.scratch).with_context(|| format!("putting {}", h.path))?;
    say(t, format!("mek job: put {}: {bytes} bytes in {} ms\n", h.path, began.elapsed().as_millis())).await;
    Ok(())
}
