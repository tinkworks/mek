//! A file one job hands to others of its run through the store (#407, `mek_machines::job::Handoff`): a partitioned
//! `test()`'s archive of test binaries, built once and fetched by each share. Like the fetch phase's, it runs as this
//! program's user (root on a machine) with the network, outside the job's command, and the signed URL stays in
//! `--scratch`, out of the job's reach.
//!
//! A failure to put or get says [`HANDOFF_FAILED`] first: the report is `Broken` and mek runs the call on its own
//! machine instead, as it would without a handoff.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use mek_machines::fetch::inside;
use mek_machines::job::{Ending, HANDOFF_FAILED, Handoff, MAX_HANDOFF, Phases, Spec, Splitting};
use mek_machines::split::{self, Times};

use super::Tools;
use super::fetching::{STATUS, config, curl_ended, say};

/// The directory that has to hold the source and cargo's `target` and is no slot's, for a job with a handoff on a machine
/// with no slot ([`Handoff::root`]): this program makes it there.
pub(super) fn root(spec: &Spec, slot: Option<&Path>) -> Option<PathBuf> {
    spec.handoff.as_ref().filter(|_| slot.is_none())?.root.as_ref().map(PathBuf::from).filter(|root| root.is_absolute())
}

/// Refuses a job with a handoff whose source, now in `src`, isn't where the run's other machines have theirs: what this
/// one builds would have the wrong paths compiled in, or what it runs would look for its files elsewhere. A slot's
/// checkout that failed leaves the source elsewhere. And one that gets its file never runs on a slot, whose kept
/// `target/` the archive's would go over.
pub(super) fn placed(spec: &Spec, src: &Path, slot: Option<&Path>) -> anyhow::Result<()> {
    let Some(h) = &spec.handoff else { return Ok(()) };
    let fits = match (&h.root, slot) {
        (None, slot) => slot.is_none(),
        (Some(root), None) => src == Path::new(root).join("src"),
        (Some(root), Some(slot)) => h.get.is_none() && slot == Path::new(root) && src == slot.join("src"),
    };
    anyhow::ensure!(fits, "{HANDOFF_FAILED}: the source is in {}, not where the run's other machines have it", src.display());
    Ok(())
}

/// Gives a machine with no slot the image's toolchains at the path a slot has them, `<root>/rustup`, by a link to
/// `RUSTUP_HOME`: a test of an archive built on a slot has `env!("CARGO")` compiled in as the slot's. What the job's
/// `prepare` installs is there too. A machine without the link runs no share: that test would fail as the repository's.
pub(super) fn toolchains(root: &Path) -> anyhow::Result<()> {
    std::env::var_os("RUSTUP_HOME").map(PathBuf::from).filter(|image| image.is_dir()).map_or(Ok(()), |image| link(&image, root))
}

#[cfg(unix)]
fn link(image: &Path, root: &Path) -> anyhow::Result<()> {
    let at = root.join(super::TOOLCHAINS);
    match std::os::unix::fs::symlink(image, &at) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && std::fs::read_link(&at).is_ok_and(|to| to == image) => Ok(()),
        linked => linked.with_context(|| format!("{HANDOFF_FAILED}: linking {} to the image's toolchains", at.display())),
    }
}

#[cfg(not(unix))]
fn link(_: &Path, _: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Where the handoff's file is in the job's home, or why its path is no good.
fn file(h: &Handoff, home: &Path) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(inside(&h.path), "`{}` isn't a path inside the job's home", h.path);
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
    let mut curl = Command::new(super::own("curl"));
    let out = curl.args(["-fsS", "--retry", "2"]).args(STATUS).arg("-K").arg(&config).arg("-o").arg(to).stdin(Stdio::null()).output();
    let _ = std::fs::remove_file(&config);
    let out = out.context("starting curl")?;
    Ok(curl_ended(out.status, &out.stderr)?)
}

/// After the command, in `dir`: what becomes of its tests' times ([`tests`]), then puts its handoff when it passed, and says in the report when that failed, since the run's other jobs
/// would wait for a file that isn't there. So does a command that failed and left the machine's own disk full, which the
/// archive, and on a machine with no slot `target/` too, are on: mek runs the call as it would without a handoff, and that
/// says whether the code fails. Anything else ended as it was.
pub(super) async fn after(
    spec: &Spec,
    dir: &Path,
    t: &Tools<'_>,
    ending: Ending,
    summary: String,
    phases: &mut Phases,
) -> (Ending, String) {
    let Some(h) = &spec.handoff else { return (ending, summary) };
    tests(spec, dir, t, ending, phases).await;
    if ending == Ending::Failed && t.host.switches_user() && super::room::is_full(None) {
        return (Ending::Broken, format!("{HANDOFF_FAILED}: {summary}, with the machine's disk full (mek's limit, not the repository's)"));
    }
    if ending != Ending::Passed {
        return (ending, summary);
    }
    let began = Instant::now();
    let put = publish(h, t).await;
    phases.publish_ms = phases.publish_ms.saturating_add(super::ms(began.elapsed()));
    match put {
        Ok(()) => (ending, summary),
        Err(e) => {
            (Ending::Broken, format!("{HANDOFF_FAILED}: {} passed, but its file for the run's other jobs wasn't put: {e:#}", spec.function))
        }
    }
}

/// nextest's `JUnit` report of a share whose times are recorded, and what asks nextest for it, in the job's home.
const JUNIT: &str = "mek-junit.xml";
const JUNIT_CONFIG: &str = "mek-junit.toml";

/// The list of an archive's tests, in the job's home.
const LIST: &str = "mek-tests.json";

/// The longest `JUnit` report that is read: it has what a failed test printed.
const MAX_JUNIT: u64 = 256 << 20;

/// How long listing the built tests may take, before the shares split by count.
const LIST_LIMIT: Duration = Duration::from_secs(60);

/// Before the command of a share whose times are recorded: has nextest write a `JUnit` report too. A failure is only that
/// nothing is recorded.
pub(super) fn recording(spec: &mut Spec, home: &Path) {
    if spec.handoff.as_ref().is_none_or(|h| h.record.is_none()) {
        return;
    }
    let config = home.join(JUNIT_CONFIG);
    // Never through a link that `prepare` left there.
    let written = super::remove_any(&config).and_then(|()| {
        let path = home.join(JUNIT);
        Ok(std::fs::write(&config, format!("[profile.default.junit]\npath = '{}'\n", path.display()))?)
    });
    match written {
        Ok(()) => spec.argv.extend(["--tool-config-file".to_owned(), format!("mek:{}", config.display())]),
        Err(error) => tracing::warn!(error = format!("{error:#}"), "no test times are recorded"),
    }
}

/// After the command, in `dir`, before its file is put: how a build's tests are split among the shares, and how long a
/// recorded share's took. Neither fails the job: without the one the shares split by count, without the other the times
/// of the week before stand.
async fn tests(spec: &Spec, dir: &Path, t: &Tools<'_>, ending: Ending, phases: &mut Phases) {
    let Some(h) = &spec.handoff else { return };
    let began = Instant::now();
    if let Some(url) = h.record.as_ref().filter(|_| matches!(ending, Ending::Passed | Ending::Failed)) {
        let said = match record(url, t) {
            Ok(bytes) => format!("mek job: recorded how long each test took: {bytes} bytes\n"),
            Err(e) => format!("mek job: how long each test took isn't recorded: {e:#}\n"),
        };
        say(t, said).await;
    }
    if let Some(s) = h.split.as_ref().filter(|_| ending == Ending::Passed) {
        let said = match split(s, spec, dir, t).await {
            Ok(said) => said.to_owned(),
            Err(e) => format!("by count: {e:#}"),
        };
        say(t, format!("mek job: the shares split the tests {said} ({} ms)\n", began.elapsed().as_millis())).await;
    }
    phases.publish_ms = phases.publish_ms.saturating_add(super::ms(began.elapsed()));
}

fn record(url: &str, t: &Tools<'_>) -> anyhow::Result<usize> {
    t.host.end_job_processes();
    let xml = read(JUNIT, t.home, MAX_JUNIT)?;
    let times = Times::of_junit(&String::from_utf8_lossy(&xml));
    anyhow::ensure!(!times.is_empty(), "nextest's report names no test");
    let text = times.text();
    anyhow::ensure!(text.len() <= split::MAX_TIMES, "{} bytes of times are too many", text.len());
    put_text(url, &text, t.scratch)?;
    Ok(text.len())
}

/// Splits the built tests by the newest whole recording and puts the split for the shares. What was done, for the log.
async fn split(s: &Splitting, spec: &Spec, dir: &Path, t: &Tools<'_>) -> anyhow::Result<&'static str> {
    super::make_private(t.scratch)?;
    // First, as the list costs the shares its time and is no use without them.
    let Some(times) = s.times.iter().find_map(|files| recorded(files, t.scratch).ok()) else {
        return Ok("by count: main's run has recorded no times");
    };
    super::remove_any(&t.home.join(LIST))?;
    let mut argv = ["sh", "-c", "out=$1; shift; exec \"$@\" > \"$out\"", "sh"].map(str::to_owned).to_vec();
    argv.push(t.home.join(LIST).display().to_string());
    argv.extend(s.list.iter().cloned());
    let (wrapped, _) = t.host.jailed(&argv);
    let slot = super::slot_for(spec);
    let ran =
        super::run_logged(&wrapped, &s.list, dir, &spec.env, t.home, "", LIST_LIMIT, t.mek, super::Flush::Later, slot.as_deref()).await?;
    anyhow::ensure!(ran.exit == Some(0), "listing them failed");
    t.host.end_job_processes();
    let tests = split::listed(&read(LIST, t.home, split::MAX_LIST)?).map_err(anyhow::Error::msg)?;
    let Some(filters) = split::shares(&tests, &times, s.shares) else {
        return Ok("by count: the recorded times give no better split");
    };
    put_text(&s.put, &split::text(Some(&filters)), t.scratch)?;
    Ok("by how long each took on main")
}

/// One recording, when all of its files are there.
fn recorded(files: &[String], scratch: &Path) -> anyhow::Result<Times> {
    let mut times = Times::default();
    let to = scratch.join("times");
    for url in files {
        fetch(url, &to, scratch)?;
        anyhow::ensure!(std::fs::metadata(&to)?.len() <= split::MAX_TIMES as u64, "too long");
        times.read(&String::from_utf8_lossy(&std::fs::read(&to)?));
    }
    Ok(times)
}

/// What the job left at `path` in its home, of at most `most` bytes, read as [`written`] opens it.
fn read(path: &str, home: &Path, most: u64) -> anyhow::Result<Vec<u8>> {
    use std::io::Read as _;
    let (file, bytes) = written(path, home)?;
    anyhow::ensure!(bytes <= most, "{path} is {bytes} bytes");
    let mut read = Vec::new();
    file.take(most).read_to_end(&mut read)?;
    Ok(read)
}

fn put_text(url: &str, text: &str, scratch: &Path) -> anyhow::Result<()> {
    super::make_private(scratch)?;
    let path = scratch.join("put");
    std::fs::write(&path, text)?;
    upload(url, std::fs::File::open(&path)?, text.len().try_into()?, scratch)
}

/// Opens the file the command wrote, as this program (root) must: its directories checked to lead nowhere else, then the
/// file itself opened once, refusing a link (`O_NOFOLLOW`) and not waiting on a FIFO (`O_NONBLOCK`), and checked on that descriptor to be a regular file. Nothing
/// of the job runs any more (the caller ended it), so the path can't change between the checks; what is uploaded is what
/// was opened, never a path looked up again.
#[cfg(unix)]
fn written(path: &str, home: &Path) -> anyhow::Result<(std::fs::File, u64)> {
    use std::os::unix::fs::OpenOptionsExt as _;
    anyhow::ensure!(inside(path), "`{path}` isn't a path inside the job's home");
    let source = home.join(path);
    // Not found is the command's own doing; everything below is about what it left in the way.
    std::fs::symlink_metadata(&source).with_context(|| format!("the command passed but wrote no {path}"))?;
    let parent = source.parent().context("a path with no parent")?;
    let (real, root) = (std::fs::canonicalize(parent)?, std::fs::canonicalize(home)?);
    anyhow::ensure!(real.starts_with(&root), "{path} is reached through a link");
    let opened = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&source);
    let opened = opened.with_context(|| format!("the command passed but left no {path} that can be opened without following a link"))?;
    let meta = opened.metadata()?;
    anyhow::ensure!(meta.is_file(), "{path} isn't a regular file");
    Ok((opened, meta.len()))
}

#[cfg(not(unix))]
fn written(_: &str, _: &Path) -> anyhow::Result<(std::fs::File, u64)> {
    anyhow::bail!("a handoff is put from a Unix machine")
}

/// `PUT`s what `file` holds, read from the descriptor on curl's standard input with its length said, as the store wants
/// (no chunked upload), through a config so the URL is in no process's arguments.
#[expect(clippy::disallowed_methods, reason = "once per handoff: curl puts the file")]
fn upload(url: &str, file: std::fs::File, bytes: u64, scratch: &Path) -> anyhow::Result<()> {
    let config = config(scratch, "handoff-put", url)?;
    let out = Command::new(super::own("curl"))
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
    let (opened, bytes) = written(&h.path, t.home)?;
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

    /// A job with a handoff builds or runs only where the run's other machines have the source and `target`: on a slot
    /// only to build, and never in the source a slot's failed checkout left elsewhere.
    #[test]
    fn a_job_with_a_handoff_runs_only_where_the_others_have_the_source() {
        let spec = |root: Option<&str>, get: bool| {
            let end = |is: bool| is.then(|| "https://x/y".to_owned());
            let mut spec: Spec = serde_json::from_value(serde_json::json!({
                "id": "1", "function": "test", "source": {"kind": "tarball", "url": "", "token": "", "commit": ""},
                "workspace": "", "argv": [], "env": {}, "time_limit_secs": 1,
            }))
            .expect("a spec");
            spec.handoff = Some(Handoff {
                key: "k".to_owned(),
                path: "a".to_owned(),
                root: root.map(str::to_owned),
                get: end(get),
                put: end(!get),
                split: None,
                record: None,
            });
            spec
        };
        let slot = Some(Path::new("/cache"));
        let fits = |spec: &Spec, src: &str, slot: Option<&Path>| placed(spec, Path::new(src), slot).map_err(|e| e.to_string());
        let (build, share) = (spec(Some("/cache"), false), spec(Some("/cache"), true));
        for (job, slot) in [(&build, slot), (&build, None), (&share, None)] {
            assert_eq!(fits(job, "/cache/src", slot), Ok(()));
            let elsewhere = fits(job, "/work/src", slot).expect_err("the tarball a failed checkout falls back to");
            assert!(elsewhere.starts_with(HANDOFF_FAILED), "mek runs the call without a handoff then: {elsewhere}");
        }
        assert!(fits(&share, "/cache/src", slot).is_err(), "the archive's target would go over the slot's");
        assert!(fits(&build, "/cache/src", Some(Path::new("/other"))).is_err(), "a slot kept elsewhere has other paths");
        assert_eq!(root(&build, None).as_deref(), slot, "a machine with no slot makes the directory");
        assert_eq!(root(&build, slot), None, "a slot has it");
        // From a mek before the root: the machine's own directory, and no slot.
        let old = spec(None, false);
        assert_eq!((root(&old, None), fits(&old, "/work/src", None)), (None, Ok(())));
        assert!(fits(&old, "/cache/src", slot).is_err());
        let none = Spec { handoff: None, ..old };
        assert_eq!((root(&none, None), fits(&none, "/work/src", slot)), (None, Ok(())), "any other job is as it was");
    }

    /// The toolchains are where a slot has them, also those installed after the link, and a second job finds the link made.
    #[cfg(unix)]
    #[test]
    fn a_machine_with_no_slot_has_the_toolchains_at_the_slots_path() {
        let scratch = mek_testkit::Scratch::new("job-handoff-toolchains");
        let (image, root) = (scratch.join("opt"), scratch.join("cache"));
        for dir in [&image, &root] {
            std::fs::create_dir_all(dir).expect("a directory");
        }
        link(&image, &root).expect("linked");
        link(&image, &root).expect("linked already");
        std::fs::write(image.join("cargo"), "installed later").expect("a toolchain");
        assert_eq!(std::fs::read_to_string(root.join("rustup/cargo")).expect("through the link"), "installed later");
        let elsewhere = link(&scratch.join("other"), &root).expect_err("another image's");
        assert!(elsewhere.to_string().starts_with(HANDOFF_FAILED), "mek runs the call without a handoff then: {elsewhere}");
    }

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
