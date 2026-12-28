//! A file one job hands to others of its run through the store (#407, `mek_machines::job::Handoff`): a partitioned
//! `test()`'s archive of test binaries, built once and fetched by each share. Like the fetch phase's, it runs as this
//! program's user (root on a machine) with the network, outside the job's command, and the signed URL stays in
//! `--scratch`, out of the job's reach.
//!
//! A failure to put or get says [`HANDOFF_FAILED`] first: the report is `Broken` and mek runs the call on its own
//! machine instead, as it would without a handoff.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::Context as _;
use mek_machines::fetch::inside;
use mek_machines::job::{Ending, HANDOFF_FAILED, Handoff, MAX_HANDOFF, Phases, Spec};

use super::Tools;
use super::fetching::{STATUS, config, curl_ended, say};

/// Where the handoff's file is in the job's home, or why its path is no good. Not on a warm slot: the archive holds
/// the build's `target/`, which the shares put back where the build had it, in a source at the same path, and a slot's
/// source and target directory are not a clean machine's.
fn file(h: &Handoff, home: &Path) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(inside(&h.path), "`{}` isn't a path inside the job's home", h.path);
    anyhow::ensure!(super::job_cache().is_none(), "a job with a handoff runs on a clean machine, not a warm slot");
    Ok(home.join(&h.path))
}

/// Fetches the file into the job's home before its command, and gives it to the job's user. A file that isn't there
/// fails the job as broken: its builder failed or never put it, and a command without it can't run.
pub(super) async fn restore(h: &Handoff, t: &Tools<'_>) -> anyhow::Result<()> {
    let Some(url) = &h.get else { return Ok(()) };
    let failed = |e: anyhow::Error| anyhow::anyhow!("{HANDOFF_FAILED}: fetching {} from the run's build: {e:#}", h.path);
    let target = file(h, t.home).map_err(failed)?;
    super::make_private(t.scratch)?;
    let began = Instant::now();
    let parent = target.parent().context("a path with no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("making {}", parent.display()))?;
    let part = target.with_extension("part");
    // Nothing the home held before, a link least of all, is written through.
    let _ = std::fs::remove_file(&part);
    let _ = std::fs::remove_file(&target);
    if let Err(e) = fetch(url, &part, t.scratch) {
        let _ = std::fs::remove_file(&part);
        return Err(failed(e));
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
    let mut curl = Command::new("curl");
    let out = curl.args(["-fsS", "--retry", "2"]).args(STATUS).arg("-K").arg(&config).arg("-o").arg(to).stdin(Stdio::null()).output();
    let _ = std::fs::remove_file(&config);
    let out = out.context("starting curl")?;
    Ok(curl_ended(out.status, &out.stderr)?)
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
        Err(e) => {
            (Ending::Broken, format!("{HANDOFF_FAILED}: {} passed, but its file for the run's other jobs wasn't put: {e:#}", spec.function))
        }
    }
}

/// Opens the file the command wrote, as this program (root) must: its directories checked to lead nowhere else, then the
/// file itself opened once, refusing a link (`O_NOFOLLOW`) and not waiting on a FIFO (`O_NONBLOCK`), and checked on that descriptor to be a regular file. Nothing
/// of the job runs any more (the caller ended it), so the path can't change between the checks; what is uploaded is what
/// was opened, never a path looked up again.
#[cfg(unix)]
fn written(h: &Handoff, home: &Path) -> anyhow::Result<(std::fs::File, u64)> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let source = file(h, home)?;
    // Not found is the command's own doing; everything below is about what it left in the way.
    std::fs::symlink_metadata(&source).with_context(|| format!("the command passed but wrote no {}", h.path))?;
    let parent = source.parent().context("a path with no parent")?;
    let (real, root) = (std::fs::canonicalize(parent)?, std::fs::canonicalize(home)?);
    anyhow::ensure!(real.starts_with(&root), "{} is reached through a link", h.path);
    let opened = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&source);
    let opened =
        opened.with_context(|| format!("the command passed but left no {} that can be opened without following a link", h.path))?;
    let meta = opened.metadata()?;
    anyhow::ensure!(meta.is_file(), "{} isn't a regular file", h.path);
    Ok((opened, meta.len()))
}

#[cfg(not(unix))]
fn written(_: &Handoff, _: &Path) -> anyhow::Result<(std::fs::File, u64)> {
    anyhow::bail!("a handoff is put from a Unix machine")
}

/// `PUT`s what `file` holds, read from the descriptor on curl's standard input with its length said, as the store wants
/// (no chunked upload), through a config so the URL is in no process's arguments.
#[expect(clippy::disallowed_methods, reason = "once per handoff: curl puts the file")]
fn upload(url: &str, file: std::fs::File, bytes: u64, scratch: &Path) -> anyhow::Result<()> {
    let config = config(scratch, "handoff-put", url)?;
    let out = Command::new("curl")
        .args(["-fsS", "--retry", "0"])
        .args(STATUS)
        .arg("-K")
        .arg(&config)
        .args(["-T", "-", "-H", "Transfer-Encoding:", "-H", "Expect:", "-H"])
        .arg(format!("Content-Length: {bytes}"))
        .stdin(Stdio::from(file))
        .output();
    let _ = std::fs::remove_file(&config);
    let out = out.context("starting curl")?;
    Ok(curl_ended(out.status, &out.stderr)?)
}

/// Puts the file the command wrote to the store, after the command passed. An error is the job's: the others would
/// wait for a file that isn't there, so the job's report says why and none of them starts from it.
async fn publish(h: &Handoff, t: &Tools<'_>) -> anyhow::Result<()> {
    let Some(url) = &h.put else { return Ok(()) };
    // First: what the job left running could swap the path while it is checked.
    t.host.end_job_processes();
    let (opened, bytes) = written(h, t.home)?;
    anyhow::ensure!(bytes <= MAX_HANDOFF, "{} is {bytes} bytes, over the {MAX_HANDOFF} mek puts in one object", h.path);
    super::make_private(t.scratch)?;
    let began = Instant::now();
    upload(url, opened, bytes, t.scratch).with_context(|| format!("putting {}", h.path))?;
    say(t, format!("mek job: put {}: {bytes} bytes in {} ms\n", h.path, began.elapsed().as_millis())).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_store_that_refuses_hands_nothing_over() {
        use mek_cli::fake::{FakeServer, Reply};
        let scratch = mek_testkit::Scratch::new("job-handoff-refused");
        let server = FakeServer::start(|r, _| if r.path == "/there" { Reply::text("tests") } else { Reply::status(404) }).await;
        let (from, to) = (scratch.path().join("from"), scratch.path().join("to"));
        std::fs::write(&from, "archive").expect("a file");
        let both = |path: &str| {
            let url = format!("http://{}{path}", server.address);
            let file = std::fs::File::open(&from).expect("open");
            (fetch(&url, &to, scratch.path()), upload(&url, file, 7, scratch.path()))
        };
        let (got, handed) = both("/there");
        got.expect("fetched");
        handed.expect("handed over");
        assert_eq!(std::fs::read_to_string(&to).expect("there"), "tests");
        assert!(server.requests().iter().any(|r| r.method == "PUT" && r.body == b"archive"));
        let (got, handed) = both("/gone");
        for refused in [got, handed] {
            assert!(refused.expect_err("refused").to_string().starts_with("curl failed: "));
        }
    }

    /// Half an archive is not one: its command would fail as the repository's fault.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_cut_off_partway_is_not_fetched() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let scratch = mek_testkit::Scratch::new("job-handoff-cut");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let url = format!("http://{}/archive", listener.local_addr().expect("an address"));
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(stream.read_u8().await.expect("a request"));
                }
                stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\nhalf").await.expect("sent");
                stream.shutdown().await.expect("closed");
            }
        });
        let cut_off = fetch(&url, &scratch.path().join("to"), scratch.path()).expect_err("4 of 1000 bytes");
        server.abort();
        assert!(cut_off.to_string().starts_with("curl failed: curl: (18)"), "{cut_off}");
    }
}
