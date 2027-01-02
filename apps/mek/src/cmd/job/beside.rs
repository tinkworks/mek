//! A share's archive of tests (#407), downloaded and unpacked while the source is, so that the share waits for the longer
//! of the two and not for both, and then for nextest to unpack. The archive goes from curl through zstd into tar, never to
//! the disk whole, and only into a directory of its own: cargo's `target` appears once all of it has come.
//!
//! nextest then runs from the unpacked files, as it does from an archive that it unpacks itself.

use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use mek_core::clock::lock;
use mek_core::retry::Sleeper;
use mek_machines::job::{HANDOFF_FAILED, MAX_HANDOFF, Spec};
use mek_machines::plain_tar::{Plain, Seen};

use super::fetching::{STALLED, STATUS, UNPACK, bytes_came, config, curl_ended, heard, listen, say};
use super::{CRAWLING, CRAWLING_SECS, Tools, remove_any};

/// Where the archive is unpacked, beside the source and on the disk of `target`, which it becomes by a rename.
const UNPACKING: &str = "mek-unpacking";

/// How long after a try that failed the archive is asked for again: a store that is busy for a moment costs the share this
/// and not a build of its own.
const AGAIN_AFTER: Duration = Duration::from_millis(1500);

/// What an archive has for nextest to run from, in `target/nextest`.
const BINARIES: &str = "target/nextest/binaries-metadata.json";
const WORKSPACE: &str = "target/nextest/cargo-metadata.json";

/// The processes of work that another part's failure ends, and whether it did.
#[derive(Clone, Default)]
pub(super) struct Stop(Arc<Mutex<Work>>);

#[derive(Default)]
struct Work {
    stopped: bool,
    running: Vec<Arc<Mutex<Child>>>,
}

impl Stop {
    /// Starts `command`, unless the work was stopped. Whoever waits for it reads its output to the end first: [`Stop::now`]
    /// needs the same lock.
    pub(super) fn start(&self, command: &mut Command) -> anyhow::Result<Arc<Mutex<Child>>> {
        // Held while it starts: a process is either never started or known to `now`.
        let mut work = lock(&self.0);
        anyhow::ensure!(!work.stopped, "stopped, as another part of the job failed");
        let child = Arc::new(Mutex::new(command.spawn()?));
        work.running.push(child.clone());
        Ok(child)
    }

    /// Ends what runs and starts nothing more.
    pub(super) fn now(&self) {
        let mut work = lock(&self.0);
        work.stopped = true;
        for child in work.running.drain(..) {
            let _ = lock(&child).kill();
        }
    }

    pub(super) fn stopped(&self) -> bool {
        lock(&self.0).stopped
    }
}

/// An archive of tests to unpack beside the source.
pub(super) struct Archive {
    url: String,
    /// Its name in the job's home, for the log.
    path: String,
    /// What gets `target`, as `nextest --extract-to` would give it.
    root: PathBuf,
}

/// Takes the archive that the share `spec` runs from out of its handoff, and has its command run from what will be in
/// `root`, the directory with the source on a machine with no slot ([`super::handoff::root`]). `None`, and nothing changed,
/// for every other job.
pub(super) fn archive(spec: &mut Spec, root: Option<&Path>) -> Option<Archive> {
    let root = root.filter(|_| !spec.git && spec.parts.is_empty())?;
    let handoff = spec.handoff.as_mut()?;
    let (file, to) = (format!("{}{}", mek_machines::fetch::HOME, handoff.path), root.display().to_string());
    let pair = |flag: &str, value: &str| spec.argv.windows(2).position(|w| w[0] == flag && w[1] == value);
    let (from, _) = (pair("--archive-file", &file)?, pair("--extract-to", &to)?);
    let url = handoff.get.take()?;
    let at = |path: &str| root.join(path).display().to_string();
    let unpacked = [("--binaries-metadata", at(BINARIES)), ("--cargo-metadata", at(WORKSPACE)), ("--target-dir-remap", at("target"))];
    spec.argv.splice(from..from + 2, unpacked.into_iter().flat_map(|(flag, path)| [flag.to_owned(), path]));
    if let Some(extract) = spec.argv.iter().position(|a| a == "--extract-to") {
        spec.argv.drain(extract..extract + 2);
    }
    spec.argv.retain(|a| a != "--extract-overwrite");
    Some(Archive { url, path: handoff.path.clone(), root: root.to_path_buf() })
}

impl Archive {
    /// Unpacks the archive while `source` gets the source, and answers what that does. When one fails the other is stopped
    /// (`stop` has the processes of both) and the error is the first one's: the archive's says [`HANDOFF_FAILED`] first,
    /// for mek to run the call without one. So does a source for which the archive left no room.
    pub(super) async fn beside(
        self,
        source: impl Future<Output = anyhow::Result<PathBuf>>,
        stop: &Stop,
        t: &Tools<'_>,
        sleeper: &impl Sleeper,
    ) -> anyhow::Result<PathBuf> {
        let began = Instant::now();
        let failed = |e: anyhow::Error| anyhow::anyhow!("{HANDOFF_FAILED}: fetching {} from the run's build: {e:#}", self.path);
        super::make_private(t.scratch)?;
        let config = config(t.scratch, "handoff-get", &self.url).map_err(failed)?;
        let as_job = t.host.switches_user();
        let tar = t.host.unpacker();
        let unpacking = async {
            let got = tries(&config, &self.root, &tar, as_job, stop, sleeper).await.map(|bytes| (bytes, began.elapsed()));
            let _ = std::fs::remove_file(&config);
            got.map_err(failed)
        };
        let mut unpacking = std::pin::pin!(unpacking);
        let no_room = |e: anyhow::Error| {
            let full = as_job && super::room::is_full(None);
            if full { anyhow::anyhow!("{HANDOFF_FAILED}: no room for the source beside the archive: {e:#}") } else { e }
        };
        let mut source = std::pin::pin!(source);
        let (src, (bytes, took), waited) = tokio::select! {
            src = &mut source => match src {
                Ok(src) => {
                    let sourced = Instant::now();
                    (src, unpacking.await?, sourced.elapsed())
                }
                Err(e) => {
                    // Before what was unpacked goes.
                    let e = no_room(e);
                    stop.now();
                    let _ = unpacking.await;
                    return Err(e);
                }
            },
            got = &mut unpacking => match got {
                Ok(got) => (source.await.map_err(no_room)?, got, Duration::ZERO),
                Err(e) => {
                    stop.now();
                    return Err(e);
                }
            },
        };
        let line = format!(
            "mek job: fetched and unpacked {} beside the source: {bytes} bytes in {} ms, {} ms of them after the source\n",
            self.path,
            took.as_millis(),
            waited.as_millis()
        );
        say(t, line).await;
        Ok(src)
    }
}

/// Unpacks the archive into `root`, once more from the start, [`AGAIN_AFTER`] later, when a try fails or crawls
/// ([`CRAWLING_SECS`]), then with no limit on its speed but a stall's. What a failed try unpacked is gone.
async fn tries(config: &Path, root: &Path, tar: &[String], as_job: bool, stop: &Stop, sleeper: &impl Sleeper) -> anyhow::Result<u64> {
    let (crawling, secs) = (CRAWLING.to_string(), CRAWLING_SECS.to_string());
    let unpack = async |limits: Vec<String>| {
        let (config, root, tar, stop) = (config.to_path_buf(), root.to_path_buf(), tar.to_vec(), stop.clone());
        tokio::task::spawn_blocking(move || unpack_once(&config, &root, &tar, as_job, &limits, &stop)).await?
    };
    match unpack(vec!["--speed-limit".to_owned(), crawling, "--speed-time".to_owned(), secs]).await {
        Err(e) if !stop.stopped() => {
            tracing::warn!(error = %format!("{e:#}"), "unpacking the archive as it came failed: again");
            sleeper.sleep(AGAIN_AFTER).await;
            unpack(Vec::new()).await
        }
        done => done,
    }
}

/// One try: the archive in a directory of its own, then its `target` in its place. Nothing else of it stays.
fn unpack_once(config: &Path, root: &Path, tar: &[String], as_job: bool, limits: &[String], stop: &Stop) -> anyhow::Result<u64> {
    let dir = root.join(UNPACKING);
    remove_any(&dir)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
    if as_job {
        super::chown_one(&dir)?;
    }
    let done = unpack_into(config, &dir, tar, limits, None, stop).and_then(|bytes| place(&dir, root).map(|()| bytes));
    let _ = remove_any(&dir);
    done
}

/// Puts the whole `target` that came in `dir` in its place in `root`, unless a build left more in the archive than files and
/// directories ([`only_files`]).
fn place(dir: &Path, root: &Path) -> anyhow::Result<()> {
    only_files(dir)?;
    for path in ["target", "target/nextest"] {
        let there = std::fs::symlink_metadata(dir.join(path)).is_ok_and(|m| m.is_dir());
        anyhow::ensure!(there, "it isn't an archive of tests: no {path}");
    }
    for path in [BINARIES, WORKSPACE] {
        let there = std::fs::symlink_metadata(dir.join(path)).is_ok_and(|m| m.is_file());
        anyhow::ensure!(there, "it isn't an archive of tests: no {path}");
    }
    let target = root.join("target");
    remove_any(&target)?;
    std::fs::rename(dir.join("target"), &target).with_context(|| format!("moving the archive's files to {}", target.display()))
}

/// Refuses a link of either kind, a FIFO, a socket or a device anywhere in `dir`, as nextest does in an archive it unpacks
/// itself: the archive is a pull request's, and what is in it is next given to the job's user by root.
pub(super) fn only_files(dir: &Path) -> anyhow::Result<()> {
    let mut todo = vec![dir.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("listing {}", dir.display()))? {
            let path = entry?.path();
            let meta = std::fs::symlink_metadata(&path).with_context(|| format!("reading {}", path.display()))?;
            if meta.is_dir() {
                todo.push(path);
            } else {
                anyhow::ensure!(meta.is_file() && !is_linked(&meta), "{} in the archive is a link or no file", path.display());
            }
        }
    }
    Ok(())
}

/// Whether a file has another name too: a hard link.
#[cfg(unix)]
pub(super) fn is_linked(meta: &std::fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(meta) > 1
}

#[cfg(not(unix))]
pub(super) fn is_linked(_: &std::fs::Metadata) -> bool {
    false
}

/// What an archive has to be once it is unpacked from zstd.
pub(super) struct Whole<'a> {
    pub(super) bytes: u64,
    pub(super) sha256: &'a str,
    /// What was in the set's other parts.
    pub(super) seen: &'a Seen,
}

/// Copies `from` to `to`, and answers how much it was and its SHA-256.
pub(super) fn hashed(from: &mut impl std::io::Read, to: &mut impl std::io::Write) -> std::io::Result<(u64, String)> {
    let (mut hash, mut bytes, mut piece) = (ring::digest::Context::new(&ring::digest::SHA256), 0u64, vec![0u8; 128 << 10]);
    loop {
        let n = match from.read(&mut piece) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            read => read?,
        };
        if n == 0 {
            let hex = hash.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect();
            return Ok((bytes, hex));
        }
        hash.update(&piece[..n]);
        to.write_all(&piece[..n])?;
        bytes = bytes.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
    }
}

/// Copies `from` to `to` if it is `whole`, and says what else it is. No more than its length goes to `to`, and nothing that
/// isn't a plain file or directory of a set ([`Plain`]).
fn copied_whole(mut from: impl std::io::Read, to: impl std::io::Write, whole: &Whole<'_>) -> Result<(), String> {
    let mut to = Plain::new(to, whole.seen.clone());
    // What was refused, before how much more there was: the rest of a refused one is still to be read.
    let (bytes, sha256) = hashed(&mut std::io::Read::take(&mut from, whole.bytes), &mut to).map_err(|e| format!("unpacking it: {e}"))?;
    if matches!(from.read(&mut [0u8; 1]), Ok(n) if n > 0) {
        return Err("it unpacks to more than it may".to_owned());
    }
    if bytes != whole.bytes || sha256 != whole.sha256 {
        return Err(format!("its {bytes} unpacked bytes aren't the ones that were packed"));
    }
    to.ended()
}

/// The pipes that `child` writes to.
fn pipes(child: &Mutex<Child>) -> (Option<ChildStdout>, Option<ChildStderr>) {
    let mut child = lock(child);
    (child.stdout.take(), child.stderr.take())
}

/// Streams what curl gets through zstd into `tar` in `dir`; the bytes that came, once all three ended well. `tar` runs as
/// the job's user, whose build wrote the archive. An archive that isn't `whole` is refused.
#[expect(clippy::disallowed_methods, reason = "once per archive: curl, zstd and tar unpack it as it arrives")]
pub(super) fn unpack_into(
    config: &Path,
    dir: &Path,
    tar: &[String],
    limits: &[String],
    whole: Option<Whole<'_>>,
    stop: &Stop,
) -> anyhow::Result<u64> {
    let (program, args) = tar.split_first().context("no tar")?;
    let mut curl = Command::new(super::own("curl"));
    curl.args(["-fsS", "--max-filesize", &MAX_HANDOFF.to_string()]).args(STALLED).args(limits).args(STATUS).arg("-K").arg(config);
    let curl = stop.start(curl.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())).context("starting curl")?;
    let (came, curl_said) = pipes(&curl);
    let came = came.context("curl's stdout")?;
    // Whole, unlike the others': its last line has the status.
    let curl_said = std::thread::spawn(move || {
        let mut said = Vec::new();
        let _ = curl_said.map(|mut from| std::io::Read::read_to_end(&mut from, &mut said));
        said
    });
    // One that doesn't start closes the pipe of the one before it, which then ends.
    let zstd = stop.start(Command::new(super::own("zstd")).args(UNPACK).stdin(came).stdout(Stdio::piped()).stderr(Stdio::piped()));
    let zstd = zstd.context("starting zstd").and_then(|zstd| {
        let (out, said) = pipes(&zstd);
        Ok((zstd, out.context("zstd's stdout")?, listen(said)))
    });
    let mut other = None;
    let unpacked = zstd.and_then(|(zstd, out, zstd_said)| {
        let (given, through) = match whole {
            None => (Stdio::from(out), None),
            Some(whole) => (Stdio::piped(), Some((out, whole))),
        };
        let mut tar = Command::new(program);
        tar.args(args).arg(dir).env_clear().envs(std::env::var_os("PATH").map(|path| ("PATH", path)));
        let tar = stop.start(tar.stdin(given).stdout(Stdio::null()).stderr(Stdio::piped()));
        let tar = tar.context("starting tar").map(|tar| (listen(pipes(&tar).1), tar));
        if let (Some((out, whole)), Ok((_, tar))) = (through, &tar) {
            let to = lock(tar).stdin.take().context("tar's stdin")?;
            other = copied_whole(out, to, &whole).err();
        }
        let zstd = (heard(zstd_said), lock(&zstd).wait()?);
        let (said, tar) = tar?;
        Ok([("zstd", zstd), ("tar", (heard(said), lock(&tar).wait()?))])
    });
    let curl_said = curl_said.join().unwrap_or_default();
    let fetched = curl_ended(lock(&curl).wait()?, &curl_said);
    // All that failed: a download cut off fails the two after it, and a full disk the two before.
    let mut why: Vec<String> = other.into_iter().collect();
    why.extend(fetched.err().map(|e| e.to_string()));
    why.extend(unpacked?.into_iter().filter(|(_, (_, ended))| !ended.success()).map(|(name, (said, _))| format!("{name} failed: {said}")));
    anyhow::ensure!(why.is_empty(), "{}", why.join("; "));
    Ok(bytes_came(&curl_said))
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc::{Receiver, channel};

    use mek_core::retry::Instant as NoWait;
    use mek_machines::job::Handoff;
    use mek_testkit::Scratch;

    use super::super::{Host, Mek, stream_tries};
    use super::*;

    fn spec(argv: &[&str], root: &Path, url: &str) -> Spec {
        let mut spec: Spec = serde_json::from_value(serde_json::json!({
            "id": "1", "function": "test", "source": {"kind": "tarball", "url": "", "token": "", "commit": ""},
            "workspace": "", "argv": argv, "env": {}, "time_limit_secs": 1,
        }))
        .expect("a spec");
        spec.handoff = Some(Handoff {
            key: "k".to_owned(),
            path: "mek-tests.tar.zst".to_owned(),
            root: Some(root.display().to_string()),
            get: Some(url.to_owned()),
            put: None,
            split: None,
            record: None,
        });
        spec
    }

    const SHARE: [&str; 11] = [
        "cargo",
        "nextest",
        "run",
        "--archive-file",
        "~/mek-tests.tar.zst",
        "--workspace-remap",
        ".",
        "--extract-to",
        "/cache",
        "--extract-overwrite",
        "--partition",
    ];

    #[test]
    fn only_a_share_of_an_archive_runs_from_what_is_unpacked_beside_its_source() {
        let root = Path::new("/cache");
        let mut share = spec(&SHARE, root, "https://x/y");
        let archive = archive(&mut share, Some(root)).expect("a share");
        assert_eq!((archive.url.as_str(), archive.root.as_path()), ("https://x/y", root));
        assert!(share.handoff.as_ref().is_some_and(|h| h.get.is_none()), "it isn't fetched again");
        assert_eq!(
            share.argv.join(" "),
            "cargo nextest run --binaries-metadata /cache/target/nextest/binaries-metadata.json \
             --cargo-metadata /cache/target/nextest/cargo-metadata.json --target-dir-remap /cache/target --workspace-remap . --partition"
        );
        let same = |mut other: Spec, root: Option<&Path>| {
            let before = other.clone();
            assert!(super::archive(&mut other, root).is_none() && other == before, "{other:?}");
        };
        let share = || spec(&SHARE, root, "https://x/y");
        same(share(), None);
        same(Spec { handoff: None, ..share() }, Some(root));
        same(Spec { git: true, ..share() }, Some(root));
        same(spec(&["cat", "~/mek-tests.tar.zst"], root, "https://x/y"), Some(root));
        same(spec(&SHARE, root, "https://x/y"), Some(Path::new("/elsewhere")));
        let mut build = share();
        build.handoff.as_mut().expect("a handoff").get = None;
        same(build, Some(root));
    }

    /// A server that sends each caller the start of a file and then nothing, and hands out the connection.
    fn hangs() -> (String, Receiver<TcpStream>) {
        let server = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/file", server.local_addr().expect("an address"));
        let (send, connections) = channel();
        std::thread::spawn(move || {
            while let Ok((mut to, _)) = server.accept() {
                let _ = to.read(&mut [0; 4096]);
                let _ = to.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\nhalf");
                if send.send(to).is_err() {
                    break;
                }
            }
        });
        (url, connections)
    }

    async fn beside(
        scratch: &Scratch,
        url: &str,
        source: impl Future<Output = anyhow::Result<PathBuf>>,
        stop: &Stop,
        sleeper: &NoWait,
    ) -> anyhow::Result<PathBuf> {
        let root = scratch.path().join("cache");
        let host = Host::default();
        let mek = Mek::new("http://127.0.0.1:9", "1", "t").expect("a client");
        let tools = Tools { host: &host, mek: &mek, home: scratch.path(), scratch: &scratch.path().join("private") };
        let archive = Archive { url: url.to_owned(), path: "mek-tests.tar.zst".to_owned(), root: root.clone() };
        let done = archive.beside(source, stop, &tools, sleeper).await;
        assert!(!root.join(UNPACKING).exists() && root.join("target").exists() == done.is_ok(), "the whole archive or nothing");
        done
    }

    fn why(failed: anyhow::Result<PathBuf>) -> String {
        format!("{:#}", failed.expect_err("one of the two failed"))
    }

    /// Puts something at a path.
    type Add<'a> = &'a dyn Fn(&Path);

    /// The files nextest needs of an archive, and a test binary, in `dir`.
    fn unpacked(dir: &Path) {
        std::fs::create_dir_all(dir.join("target/nextest")).expect("dirs");
        for path in [BINARIES, WORKSPACE, "target/test"] {
            std::fs::write(dir.join(path), "x").expect("a file");
        }
    }

    /// The `target` in `from` as an archive.
    #[expect(clippy::disallowed_methods, reason = "tar and zstd make the archive the test unpacks")]
    fn packed(scratch: &Scratch, from: &Path) -> Vec<u8> {
        let (tar, zst) = (scratch.path().join("a.tar"), scratch.path().join("a.tar.zst"));
        assert!(Command::new("tar").arg("-cf").arg(&tar).arg("-C").arg(from).arg("target").status().expect("tar").success());
        assert!(Command::new("zstd").arg("-q").arg(&tar).arg("-o").arg(&zst).status().expect("zstd").success());
        std::fs::read(&zst).expect("the archive")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_archive_that_is_cut_off_or_is_something_else_is_never_put_in_place() {
        use mek_cli::fake::{FakeServer, Reply};
        let scratch = Scratch::new("job-beside-bad");
        let from = scratch.path().join("from");
        unpacked(&from);
        let mut half = packed(&scratch, &from);
        half.truncate(half.len() / 2);
        for bad in [half, b"no archive".to_vec()] {
            let store = FakeServer::start(move |_, _| Reply::text(bad.clone())).await;
            let (sleeper, source) = (NoWait::default(), std::future::ready(Ok(PathBuf::from("src"))));
            let url = format!("http://{}/archive", store.address);
            let why = why(beside(&scratch, &url, source, &Stop::default(), &sleeper).await);
            assert!(why.starts_with(HANDOFF_FAILED) && why.contains("zstd failed"), "{why}");
            assert_eq!(sleeper.recorded(), [AGAIN_AFTER], "once more, and then it's given up");
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tar_has_path_alone_of_this_programs_variables() {
        use mek_cli::fake::{FakeServer, Reply};
        let scratch = Scratch::new("job-beside-vars");
        let (from, dir) = (scratch.path().join("from"), scratch.path().join("to"));
        unpacked(&from);
        std::fs::create_dir_all(&dir).expect("a directory");
        let archive = packed(&scratch, &from);
        let store = FakeServer::start(move |_, _| Reply::text(archive.clone())).await;
        let config = config(scratch.path(), "vars", &format!("http://{}/archive", store.address)).expect("a config");
        let tar = ["/bin/sh", "-c", "cat >/dev/null; env > \"$0/vars\""].map(str::to_owned);
        let to = dir.clone();
        let done = tokio::task::spawn_blocking(move || unpack_into(&config, &to, &tar, &[], None, &Stop::default())).await;
        done.expect("join").expect("unpacked");
        let vars = std::fs::read_to_string(dir.join("vars")).expect("its variables");
        // The shell that says it sets the others.
        let mut rest: Vec<&str> = vars.lines().filter_map(|line| line.split_once('=')).map(|(name, _)| name).collect();
        rest.retain(|name| !["PWD", "OLDPWD", "SHLVL", "_"].contains(name));
        assert_eq!(rest, ["PATH"], "{vars}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_store_that_is_busy_for_a_moment_is_asked_again_a_little_later() {
        use mek_cli::fake::{FakeServer, Reply};
        let scratch = Scratch::new("job-beside-busy");
        let from = scratch.path().join("from");
        unpacked(&from);
        let archive = packed(&scratch, &from);
        let asked = std::sync::atomic::AtomicBool::new(false);
        let store = FakeServer::start(move |_, _| {
            let again = asked.swap(true, std::sync::atomic::Ordering::SeqCst);
            if again { Reply::text(archive.clone()) } else { Reply::status(503) }
        })
        .await;
        let (sleeper, source) = (NoWait::default(), std::future::ready(Ok(PathBuf::from("src"))));
        let url = format!("http://{}/archive", store.address);
        beside(&scratch, &url, source, &Stop::default(), &sleeper).await.expect("the second answer");
        assert_eq!((sleeper.recorded(), store.requests().len()), (vec![AGAIN_AFTER], 2));
        assert!(scratch.path().join("cache/target/test").is_file());
    }

    #[test]
    #[cfg(unix)]
    #[expect(clippy::disallowed_methods, reason = "mkfifo makes a FIFO, which std can't")]
    fn an_archive_with_anything_but_files_and_directories_is_refused() {
        let scratch = Scratch::new("job-beside-links");
        let outside = scratch.path().join("outside");
        std::fs::write(&outside, "not the job's").expect("a file");
        let placed = |name: &str, add: Add<'_>| {
            let (dir, root) = (scratch.path().join(name), scratch.path().join(format!("{name}-root")));
            unpacked(&dir);
            std::fs::create_dir_all(dir.join("target/deep/er")).expect("dirs");
            std::fs::create_dir_all(&root).expect("root");
            add(&dir.join("target/deep/er/it"));
            let done = place(&dir, &root);
            assert_eq!(root.join("target").exists(), done.is_ok(), "{name}");
            done.map_err(|e| e.to_string())
        };
        placed("file", &|at| std::fs::write(at, "x").expect("a file")).expect("files and directories are fine");
        let adds: [(&str, Add<'_>); 4] = [
            ("link", &|at| std::os::unix::fs::symlink(&outside, at).expect("a link")),
            ("link-to-dir", &|at| std::os::unix::fs::symlink(scratch.path(), at).expect("a link")),
            ("hard", &|at| std::fs::hard_link(&outside, at).expect("a hard link")),
            ("fifo", &|at| assert!(Command::new("mkfifo").arg(at).status().expect("mkfifo").success())),
        ];
        for (name, add) in adds {
            let why = placed(name, add).expect_err(name);
            assert!(why.ends_with("target/deep/er/it in the archive is a link or no file"), "{name}: {why}");
        }
    }

    /// Waits until the client of `connection` has hung up.
    fn hung_up(mut connection: TcpStream) {
        let _ = connection.read_to_end(&mut Vec::new());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_source_that_fails_ends_the_archives_download_and_is_the_error() {
        let scratch = Scratch::new("job-beside-source");
        let (url, connections) = hangs();
        let source = async {
            // Once the archive is on its way.
            let connection = tokio::task::spawn_blocking(move || connections.recv()).await.expect("join").expect("a caller");
            tokio::task::spawn_blocking(move || hung_up(connection));
            Err(anyhow::anyhow!("the source didn't fetch"))
        };
        let failed = beside(&scratch, &url, source, &Stop::default(), &NoWait::default()).await;
        assert_eq!(why(failed), "the source didn't fetch");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_archive_that_fails_ends_the_sources_download_and_is_the_error() {
        use mek_cli::fake::{FakeServer, Reply};
        let scratch = Scratch::new("job-beside-archive");
        let missing = FakeServer::start(|_, _| Reply::status(404)).await;
        let (url, connections) = hangs();
        let (stop, dir) = (Stop::default(), scratch.path().join("src"));
        let (held, to) = (stop.clone(), dir.clone());
        let downloading = tokio::task::spawn_blocking(move || stream_tries(&url, &to, "abc", CRAWLING_SECS, &held));
        let connection = tokio::task::spawn_blocking(move || connections.recv()).await.expect("join").expect("a caller");
        let url = format!("http://{}/gone", missing.address);
        let why = why(beside(&scratch, &url, std::future::pending(), &stop, &NoWait::default()).await);
        assert!(why.starts_with(HANDOFF_FAILED) && why.contains("404"), "{why}");
        assert!(downloading.await.expect("join").is_err(), "ended, and not tried again");
        hung_up(connection);
        assert!(stop.stopped(), "nothing starts after it");
    }
}
