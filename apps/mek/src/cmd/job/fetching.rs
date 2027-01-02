//! The fetch phase's own work in `mek job` (#230, `mek_machines::fetch`): restoring the cache, the pinned
//! downloads, and saving the cache. It runs as this program's user (root on a machine) with the
//! network, before any of the job's own commands but `prepare`, and the signed URLs it uses stay in
//! `--scratch`, out of the job's reach.
//!
//! Bytes move with `curl` and `tar` (zstd on every core), streamed: a cache of a few GB never sits in
//! this program's memory.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::Context as _;
use bytes::Bytes;
use mek_machines::fetch::{
    Cache, Download, MAX_PARTS, Object, Unpack, inside, lock_digest, manifest, manifest_lock, manifest_of_lock, parse_manifest,
};
use ring::digest;

use super::Tools;
use super::beside::hashed;

/// zstd packs on every core, in a pipe of its own after `tar`, never through tar's own options: macOS's
/// bsdtar reads `-I` as a list of files, and pads what its compressor writes to whole records, which
/// zstd then refuses to unpack.
const PACK: [&str; 3] = ["-T0", "-q", "-c"];

/// zstd unpacks, in a pipe of its own before `tar`.
pub(super) const UNPACK: [&str; 3] = ["-d", "-q", "-c"];

/// Where a level is unpacked on a warm slot, in the slot's own `~/.cache` ([`unpack_home`]).
pub(super) const RESTORING: &str = "mek-restore";

/// curl's limits for reading a level: a store that doesn't answer in 30 s, or sends under 1,000 bytes a second for a
/// minute, breaks the level, and the job goes on to the next one or fetches. A stall isn't tried again, only what fails in
/// the first 30 s: a second try would send the part from its start into the same zstd. No limit on the whole, which can
/// be 32 GiB.
pub(super) const STALLED: [&str; 8] = ["--connect-timeout", "30", "--speed-limit", "1000", "--speed-time", "60", "--retry-max-time", "30"];

/// curl's limits for crates, in place of [`STALLED`]: the fetch they stand in for takes some seconds, so a copy that doesn't
/// come at once is no use. The manifest, the crates ([`crates_get`] adds their time), and main's upload of them, which
/// nothing waits for but its own job.
pub(super) const CRATES_MANIFEST: &str = "connect-timeout = 2\nmax-time = 2\nretry = 0\n";
const CRATES_GET: &str = "connect-timeout = 2\nspeed-limit = 1000000\nspeed-time = 2\nretry = 0\n";
const CRATES_PUT: &str = "connect-timeout = 5\nspeed-limit = 1000000\nspeed-time = 10\nmax-time = 60\nretry = 0\n";

/// [`CRATES_GET`] for crates of `bytes`, with how long they may take: 6 s, or what they take at 15 MB/s where that is more,
/// up to 20 s. A large copy stands in for a long fetch: docs/machines.md, "Crates and git dependencies", has the times.
fn crates_get(bytes: u64) -> String {
    format!("{CRATES_GET}max-time = {}\n", (bytes / 15_000_000).clamp(6, 20))
}

/// Has curl end what it says on stderr with the last answer's HTTP status, the bytes of it that came, and the bytes its
/// `Content-Length` said, for [`curl_ended`].
pub(super) const STATUS: [&str; 2] = ["--write-out", "%{stderr}\nmek-http %{http_code} %{size_download} %header{content-length}"];

/// The start of the line [`STATUS`] adds.
const STATUS_LINE: &str = "\nmek-http ";

/// Why what curl was asked for isn't done.
#[derive(Debug)]
pub(super) struct CurlFailed {
    /// The last answer's status; 0 when there was none.
    http: u16,
    said: String,
}

impl std::fmt::Display for CurlFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.said.is_empty() { write!(f, "curl failed: HTTP status {}", self.http) } else { write!(f, "curl failed: {}", self.said) }
    }
}

impl std::error::Error for CurlFailed {}

/// Whether a curl started with [`STATUS`] did what it was asked: it exited 0, the last answer was a 2xx, and all of it
/// came. Its exit alone doesn't say: with `--retry`, macOS's 8.14.1 exits 0 after any failure it doesn't try again, such
/// as a 404, a 403 or an answer cut off partway (2026-12-28, Darwin 27). A refused upload would count as saved, and half
/// a file as fetched. Nor does `--fail` mind a redirect that isn't followed.
pub(super) fn curl_ended(status: std::process::ExitStatus, stderr: &[u8]) -> Result<(), CurlFailed> {
    let stderr = String::from_utf8_lossy(stderr);
    let (said, answer) = stderr.rsplit_once(STATUS_LINE).unwrap_or((&stderr, ""));
    let mut answer = answer.split_whitespace();
    let http = answer.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    let came = answer.next().and_then(|n| n.parse::<u64>().ok());
    // None where the answer didn't say, or curl is older than 7.84 and can't.
    let length = answer.next().and_then(|n| n.parse::<u64>().ok());
    let whole = length.is_none() || length == came;
    if status.success() && (200..300).contains(&http) && whole { Ok(()) } else { Err(CurlFailed { http, said: said.trim().to_owned() }) }
}

/// The bytes of the last answer's body that a curl started with [`STATUS`] got.
pub(super) fn bytes_came(stderr: &[u8]) -> u64 {
    let stderr = String::from_utf8_lossy(stderr);
    stderr.rsplit_once(STATUS_LINE).and_then(|(_, answer)| answer.split_whitespace().nth(1)?.parse().ok()).unwrap_or(0)
}

/// The most of a tool's messages that is kept, for the job's log.
const SAID: usize = 2 << 10;

/// Restores the first of the cache's levels that answers into the job's home, and says which. A level
/// that is missing, or that breaks partway, leaves nothing of itself behind.
pub(super) async fn restore(cache: &Cache, t: &Tools<'_>) -> anyhow::Result<Option<usize>> {
    for (i, level) in cache.levels.iter().enumerate() {
        let began = Instant::now();
        match restore_level(level, cache, t) {
            Ok((bytes, parts)) => {
                let line = format!(
                    "mek job: cache restored from level {i}: {} in {parts} parts in {} ms\n",
                    mb(bytes),
                    began.elapsed().as_millis()
                );
                say(t, line).await;
                return Ok(Some(i));
            }
            Err(why) => {
                if cache.crates {
                    drop_crates(&cache.paths, t.home)?;
                } else {
                    for p in cache.paths.iter().filter(|p| inside(p)) {
                        let _ = std::fs::remove_dir_all(t.home.join(p));
                    }
                }
                say(t, format!("mek job: cache level {i}: {why}\n")).await;
            }
        }
    }
    Ok(None)
}

/// Removes what a broken level of crates left at `paths` in `home`. When one of them can't be removed all of cargo's home goes.
///
/// # Errors
/// When that can't be removed either: no cargo may use such a home.
fn drop_crates(paths: &[String], home: &Path) -> anyhow::Result<()> {
    if paths.iter().filter(|p| inside(p)).try_for_each(|p| super::remove_any(&home.join(p))).is_ok() {
        return Ok(());
    }
    super::remove_any(&home.join(".cargo")).context("a broken copy of crates is left in the job's home")
}

/// Reads a level's manifest, then streams its parts in order into one `tar`.
fn restore_level(level: &Object, cache: &Cache, t: &Tools<'_>) -> Result<(u64, usize), Missed> {
    let text = read_manifest(&level.manifest, t.scratch, if cache.crates { CRATES_MANIFEST } else { "" })?;
    let of_lock = || {
        let (lock, sha256) = manifest_lock(&text)?;
        Some((level.of_lock(lock)?, sha256))
    };
    let of_lock = if cache.crates {
        Some(of_lock().context("the manifest names no lockfile with its part's SHA-256").map_err(Missed::Broken)?)
    } else {
        None
    };
    let (level, sha256) = of_lock.as_ref().map_or((level, None), |(level, sha256)| (level, Some(*sha256)));
    let lengths = parse_manifest(&text, cache.part_bytes).map_err(|e| Missed::Broken(anyhow::anyhow!("the manifest: {e}")))?;
    if lengths.len() > level.parts.len() {
        return Err(Missed::Broken(anyhow::anyhow!("the manifest names {} parts; {} are signed", lengths.len(), level.parts.len())));
    }
    let to_part = if cache.crates { crates_get(lengths.iter().copied().fold(0, u64::saturating_add)) } else { String::new() };
    let mut configs = Vec::new();
    for (n, url) in level.parts.iter().take(lengths.len()).enumerate() {
        configs.push(config_with(t.scratch, &format!("restore-{n}"), url, &to_part).map_err(Missed::Broken)?);
    }
    let got = unpack_home(&cache.paths, t.home, cache.crates, |dir| unpack_from(&configs, &lengths, sha256, dir));
    for c in &configs {
        let _ = std::fs::remove_file(c);
    }
    got.map(|bytes| (bytes, lengths.len()))
}

/// Has `unpack` unpack a level so that `paths` end up in `home`, and gives what it gives.
///
/// On a warm slot `~/.cache` is a link to the slot's volume, and tar unpacks nothing through a link that leads out of
/// its directory (Ubuntu's 1.35: "Cannot mkdir: Invalid cross-device link", for each file). So there a level is unpacked
/// beside where the link leads, on the volume, and each of its directories is then moved into place.
///
/// With `apart` a level is unpacked beside its place on a clean machine too: nothing of it is in `home` before all of it came
/// as its manifest says, and then `paths` alone.
fn unpack_home(paths: &[String], home: &Path, apart: bool, unpack: impl FnOnce(&Path) -> Result<u64, Missed>) -> Result<u64, Missed> {
    let link = home.join(".cache");
    let dir = if std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
        std::fs::canonicalize(&link).context("the slot's ~/.cache").map_err(Missed::Broken)?.join(RESTORING)
    } else if apart {
        home.join(RESTORING)
    } else {
        return unpack(home);
    };
    // What a job that was cut off partway left.
    super::remove_any(&dir).and_then(|()| super::make_private(&dir)).map_err(Missed::Broken)?;
    let got = unpack(&dir)
        .and_then(|bytes| place(paths, &dir, home, |from, to| std::fs::rename(from, to)).map(|()| bytes).map_err(Missed::Broken));
    let _ = std::fs::remove_dir_all(&dir);
    got
}

/// Moves each of `paths` from `dir` to `home`, in place of what is there. One that isn't on the volume (`~/bin`, an SDK)
/// is copied.
fn place(paths: &[String], dir: &Path, home: &Path, rename: impl Fn(&Path, &Path) -> std::io::Result<()>) -> anyhow::Result<()> {
    for p in paths.iter().filter(|p| inside(p)) {
        let (from, to) = (dir.join(p), home.join(p));
        if std::fs::symlink_metadata(&from).is_err() {
            continue;
        }
        super::remove_any(&to)?;
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("making {}", parent.display()))?;
        }
        match rename(&from, &to) {
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => super::copy_tree(&from, &to)?,
            moved => moved.with_context(|| format!("moving the cache to {}", to.display()))?,
        }
    }
    Ok(())
}

/// Reads all of a tool's messages on a thread of its own, and keeps the first [`SAID`] bytes. A tool whose messages
/// nobody reads stops once the pipe is full (64 KiB), and with it every tool that feeds it: a tar with one message for
/// each file did, and held a slot until the job's limit.
pub(super) fn listen(from: Option<impl std::io::Read + Send + 'static>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let Some(mut from) = from else { return String::new() };
        let (mut kept, mut buf, mut all) = (Vec::new(), [0u8; 16 << 10], 0usize);
        loop {
            match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    all = all.saturating_add(n);
                    let room = SAID.saturating_sub(kept.len()).min(n);
                    kept.extend_from_slice(&buf[..room]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let said = String::from_utf8_lossy(&kept).trim().to_owned();
        if all > kept.len() { format!("{said} … ({all} bytes of messages)") } else { said }
    })
}

/// What [`listen`] heard, once the tool has ended.
pub(super) fn heard(said: std::thread::JoinHandle<String>) -> String {
    said.join().unwrap_or_default()
}

/// A level's manifest, or [`Missed::Missing`] when the level has none.
#[expect(clippy::disallowed_methods, reason = "once per cache level: curl reads its manifest")]
pub(super) fn read_manifest(url: &str, scratch: &Path, limits: &str) -> Result<String, Missed> {
    let config = config_with(scratch, "manifest", url, limits).map_err(Missed::Broken)?;
    let out = Command::new(super::own("curl"))
        .args(["-fsS", "--retry", "2", "--max-filesize", "4096"])
        .args(STALLED)
        .args(STATUS)
        .arg("-K")
        .arg(&config)
        .stdin(Stdio::null())
        .output();
    let _ = std::fs::remove_file(&config);
    let out = out.context("starting curl").map_err(Missed::Broken)?;
    // A refusal is a missing object's: a 404, or a store's 403 to whoever may not list what is there.
    curl_ended(out.status, &out.stderr).map_err(|e| if e.http >= 400 { Missed::Missing(e.http) } else { Missed::Broken(e.into()) })?;
    String::from_utf8(out.stdout).map_err(|_| Missed::Broken(anyhow::anyhow!("the manifest isn't text")))
}

/// Whether `level` has a manifest, so a save to it would only write it again.
pub(super) fn has(level: &Object, t: &Tools<'_>) -> bool {
    read_manifest(&level.manifest, t.scratch, "").is_ok()
}

/// Why a level wasn't restored.
#[derive(Debug)]
pub(super) enum Missed {
    /// With the store's status: a 404 is a level nobody saved, a 403 can be a URL it doesn't take.
    Missing(u16),
    Broken(anyhow::Error),
}

impl std::fmt::Display for Missed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Missed::Missing(http) => write!(f, "not there (HTTP {http})"),
            Missed::Broken(e) => write!(f, "{e:#}"),
        }
    }
}

/// Streams each part (`curl -K config`) in order into one `tar` in `dir`, each its manifest's length and, where the
/// manifest has one, with its `sha256`. What was unpacked of another part is no level: [`restore`] removes it.
#[expect(clippy::disallowed_methods, reason = "once per cache level: curl and tar stream the cache, which no library here does")]
fn unpack_from(configs: &[PathBuf], lengths: &[u64], sha256: Option<&str>, dir: &Path) -> Result<u64, Missed> {
    let mut tar = Command::new(super::own("tar"));
    tar.args(["-xf", "-", "--no-same-owner", "-C"]).arg(dir);
    unpack_with(tar, |to| {
        let mut total = 0u64;
        for (n, (config, &want)) in configs.iter().zip(lengths).enumerate() {
            let (got, digest) = copy_part(config, sha256.is_some(), to).with_context(|| format!("part {n}"))?;
            anyhow::ensure!(got == want, "part {n} is {got} bytes, not the manifest's {want}");
            anyhow::ensure!(digest.as_deref() == sha256, "part {n} hasn't the manifest's SHA-256");
            total = total.saturating_add(got);
        }
        Ok(total)
    })
}

/// Unpacks what `feed` writes, a `tar.zst`, through zstd into `tar`; gives what `feed` gives.
#[expect(clippy::disallowed_methods, reason = "once per cache level: zstd and tar unpack the cache as it arrives")]
fn unpack_with(mut tar: Command, feed: impl FnOnce(&mut std::process::ChildStdin) -> anyhow::Result<u64>) -> Result<u64, Missed> {
    let broken = |e: anyhow::Error| Missed::Broken(e);
    let mut zstd = Command::new(super::own("zstd"))
        .args(UNPACK)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting zstd")
        .map_err(broken)?;
    let unpacked = zstd.stdout.take().context("zstd's stdout").map_err(broken)?;
    let mut tar = tar.stdin(unpacked).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().context("starting tar").map_err(broken)?;
    let mut to = zstd.stdin.take().context("zstd's stdin").map_err(broken)?;
    let (zstd_said, tar_said) = (listen(zstd.stderr.take()), listen(tar.stderr.take()));
    let fed = feed(&mut to);
    drop(to);
    let zstd = zstd.wait().context("waiting for zstd").map_err(broken)?;
    let tar = tar.wait().context("waiting for tar").map_err(broken)?;
    let (zstd_said, tar_said) = (heard(zstd_said), heard(tar_said));
    // What feeds them sees only a broken pipe when one of them ends early: why is in what they said.
    let total = fed.map_err(|e| match format!("{zstd_said} {tar_said}").trim() {
        "" => broken(e),
        said => broken(e.context(format!("unpacking: {said}"))),
    })?;
    if !zstd.success() {
        return Err(Missed::Broken(anyhow::anyhow!("zstd failed: {zstd_said}")));
    }
    if !tar.success() {
        return Err(Missed::Broken(anyhow::anyhow!("tar failed: {tar_said}")));
    }
    Ok(total)
}

/// Copies one part from `curl -K config` into `to`, counts it and, with `hash`, gives its SHA-256.
#[expect(clippy::disallowed_methods, reason = "once per cache part: curl streams it")]
fn copy_part(config: &Path, hash: bool, to: &mut impl std::io::Write) -> anyhow::Result<(u64, Option<String>)> {
    let mut curl = Command::new(super::own("curl"))
        .args(["-fsS", "--retry", "2"])
        .args(STALLED)
        .args(STATUS)
        .arg("-K")
        .arg(config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting curl")?;
    let mut from = curl.stdout.take().context("curl's stdout")?;
    let mut buf = vec![0u8; 1 << 20];
    let mut bytes = 0u64;
    let mut digest = None;
    let copied: anyhow::Result<()> = loop {
        if hash {
            break hashed(&mut from, to).map(|(n, sha256)| (bytes, digest) = (n, Some(sha256))).context("passing on what curl reads");
        }
        match from.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                bytes = bytes.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
                if let Err(e) = to.write_all(&buf[..n]) {
                    break Err(anyhow::Error::new(e).context("tar stopped reading"));
                }
            }
            Err(e) => break Err(anyhow::Error::new(e).context("reading curl")),
        }
    };
    drop(from);
    let curl = curl.wait_with_output().context("waiting for curl")?;
    curl_ended(curl.status, &curl.stderr)?;
    copied?;
    Ok((bytes, digest))
}

/// Fetches `d` into the job's home unless the same file, by SHA-256, is already there (from the cache).
pub(super) async fn download(d: &Download, t: &Tools<'_>) -> anyhow::Result<()> {
    anyhow::ensure!(inside(&d.to), "`{}` isn't a path inside the job's home", d.to);
    let target = t.home.join(&d.to);
    let marker = t.home.join(format!("{}.mek-sha256", d.to));
    if target.exists() && std::fs::read_to_string(&marker).is_ok_and(|m| m.trim() == d.sha256) {
        say(t, format!("mek job: {} is already there\n", d.to)).await;
        return Ok(());
    }
    let began = Instant::now();
    let parent = target.parent().context("a path with no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("making {}", parent.display()))?;
    let part = t.home.join(format!("{}.part", d.to));
    get(&d.url, &part)?;
    let (sha, bytes) = sha256(&part)?;
    if sha != d.sha256 {
        let _ = std::fs::remove_file(&part);
        anyhow::bail!("{} has SHA-256 {sha}, not the pinned {}", d.url, d.sha256);
    }
    let _ = std::fs::remove_dir_all(&target);
    let _ = std::fs::remove_file(&target);
    match d.unpack {
        Unpack::Executable => {
            std::fs::rename(&part, &target)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
            }
        }
        Unpack::Zip => {
            let unzipped = t.home.join(format!("{}.unzip", d.to));
            let _ = std::fs::remove_dir_all(&unzipped);
            unzip(&part, &unzipped)?;
            let _ = std::fs::remove_file(&part);
            let mut entries = std::fs::read_dir(&unzipped)?.collect::<Result<Vec<_>, _>>()?;
            anyhow::ensure!(entries.len() == 1, "the zip has {} top entries, not one directory", entries.len());
            let top = entries.pop().context("one entry")?.path();
            anyhow::ensure!(top.is_dir(), "the zip's top entry isn't a directory");
            std::fs::rename(&top, &target)?;
            std::fs::remove_dir(&unzipped)?;
        }
    }
    std::fs::write(&marker, format!("{}\n", d.sha256))?;
    say(t, format!("mek job: downloaded {}: {} in {} ms\n", d.to, mb(bytes), began.elapsed().as_millis())).await;
    Ok(())
}

/// Saves the cache's directories to the job's own level: parts first, the manifest last. Nothing here fails
/// the job: a cache that wasn't saved is fetched again next time, and the log says why. Crates are saved as those of the
/// `Cargo.lock` in `source`.
pub(super) async fn save(cache: &Cache, source: &Path, t: &Tools<'_>) {
    let Some(level) = &cache.put else { return };
    t.host.end_job_processes();
    let paths: Vec<&String> = cache.paths.iter().filter(|p| inside(p) && t.home.join(p).exists()).collect();
    if paths.is_empty() {
        say(t, "mek job: the cache's directories are empty, nothing saved\n".to_owned()).await;
        return;
    }
    let began = Instant::now();
    // On a slot, the parts go on its volume: a machine's root file system is 8 GB, and a cache can be most of it.
    let dir = super::job_cache().map_or_else(|| t.scratch.join("pack"), |c| c.join("mek-pack"));
    let tidy = if cache.crates { super::crates::tidy(t.home) } else { Ok(()) };
    let lock = if cache.crates { std::fs::read(source.join("Cargo.lock")).map(|lock| Some(lock_digest(&lock))) } else { Ok(None) };
    let saved = tidy
        .and_then(|()| lock.context("reading Cargo.lock"))
        .and_then(|lock| pack_and_put(&paths, &dir, level, cache.part_bytes, lock.as_deref(), t));
    let _ = std::fs::remove_dir_all(&dir);
    let line = match saved {
        Ok((bytes, parts)) => format!("mek job: cache saved: {} in {parts} parts in {} ms\n", mb(bytes), began.elapsed().as_millis()),
        Err(e) => format!("mek job: cache not saved: {e:#}\n"),
    };
    say(t, line).await;
}

#[expect(
    clippy::disallowed_methods,
    reason = "once per saved cache: tar packs it, split cuts it and curl puts it, which no library here does"
)]
fn pack_and_put(
    paths: &[&String],
    dir: &Path,
    level: &Object,
    part_bytes: u64,
    lock: Option<&str>,
    t: &Tools<'_>,
) -> anyhow::Result<(u64, usize)> {
    let of_lock = lock.map(|lock| level.of_lock(lock).context("no part for this lockfile")).transpose()?;
    let (level, limits) = of_lock.as_ref().map_or((level, ""), |level| (level, CRATES_PUT));
    // Whatever is there, a plain file too: a path that isn't a directory would stop every later save.
    super::remove_any(dir)?;
    super::make_private(dir)?;
    let mut tar = Command::new(super::own("tar"))
        .args(["-cf", "-", "-C"])
        .arg(t.home)
        .args(paths)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting tar")?;
    let archive = tar.stdout.take().context("tar's stdout")?;
    let mut zstd = Command::new(super::own("zstd"))
        .args(PACK)
        .stdin(archive)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting zstd")?;
    let packed = zstd.stdout.take().context("zstd's stdout")?;
    let (tar_said, zstd_said) = (listen(tar.stderr.take()), listen(zstd.stderr.take()));
    // Suffixes 0 to 9: more than MAX_PARTS, so one too many is seen and refused.
    let split = Command::new(super::own("split"))
        .args(["-b", &part_bytes.to_string(), "-d", "-a", "1", "-", "part."])
        .current_dir(dir)
        .stdin(packed)
        .output()
        .context("starting split")?;
    let tar = tar.wait().context("waiting for tar")?;
    let zstd = zstd.wait().context("waiting for zstd")?;
    let (tar_said, zstd_said) = (heard(tar_said), heard(zstd_said));
    // zstd first: when it fails, tar only sees a broken pipe.
    anyhow::ensure!(zstd.success(), "zstd failed: {zstd_said}");
    anyhow::ensure!(tar.success(), "tar failed: {tar_said}");
    anyhow::ensure!(split.status.success(), "split failed: {}", String::from_utf8_lossy(&split.stderr).trim());
    let mut parts = Vec::new();
    for n in 0..=9u8 {
        let part = dir.join(format!("part.{n}"));
        match std::fs::metadata(&part) {
            Ok(meta) => parts.push((part, meta.len())),
            Err(_) => break,
        }
    }
    let bytes = parts.iter().map(|(_, len)| *len).fold(0u64, u64::saturating_add);
    anyhow::ensure!(!parts.is_empty(), "tar wrote nothing");
    anyhow::ensure!(
        parts.len() <= MAX_PARTS.min(level.parts.len()),
        "{} packed is over the {} most",
        mb(bytes),
        mb(part_bytes.saturating_mul(u64::try_from(MAX_PARTS).unwrap_or(u64::MAX)))
    );
    // Before the parts go: crates are one (`Object::of_lock`).
    let of_lock = match (lock, parts.first()) {
        (Some(lock), Some((part, _))) => Some((lock, sha256(part)?.0)),
        _ => None,
    };
    let manifest_file = dir.join("manifest");
    if of_lock.is_some() {
        // The part may take the place of one that a manifest names. Should this job end before it writes its own, there is
        // no copy, which main sees and stores again: a part that its manifest doesn't fit looks whole to main.
        std::fs::write(&manifest_file, manifest(&[]))?;
        put(&level.manifest, &manifest_file, t.scratch, limits).context("the manifest")?;
    }
    for (n, ((part, _), url)) in parts.iter().zip(&level.parts).enumerate() {
        put(url, part, t.scratch, limits).with_context(|| format!("part {n}"))?;
        let _ = std::fs::remove_file(part);
    }
    let lengths: Vec<u64> = parts.iter().map(|(_, len)| *len).collect();
    std::fs::write(&manifest_file, of_lock.map_or_else(|| manifest(&lengths), |(lock, sha256)| manifest_of_lock(bytes, lock, &sha256)))?;
    put(&level.manifest, &manifest_file, t.scratch, limits).context("the manifest")?;
    Ok((bytes, parts.len()))
}

/// `PUT`s `file` to `url` with `curl -T`, through a config so the URL is in no process's arguments.
#[expect(clippy::disallowed_methods, reason = "once per cache part: curl puts it")]
pub(super) fn put(url: &str, file: &Path, scratch: &Path, limits: &str) -> anyhow::Result<()> {
    let config = config_with(scratch, "save", url, limits)?;
    let mut curl = Command::new(super::own("curl"));
    let out = curl.args(["-fsS", "--retry", "2"]).args(STATUS).arg("-K").arg(&config).arg("-T").arg(file).stdin(Stdio::null()).output();
    let _ = std::fs::remove_file(&config);
    let out = out.context("starting curl")?;
    Ok(curl_ended(out.status, &out.stderr)?)
}

/// Writes a curl config naming `url` into `scratch`, readable only by this program's user, so the
/// signed URL never appears in a process's arguments.
pub(super) fn config(scratch: &Path, name: &str, url: &str) -> anyhow::Result<PathBuf> {
    config_with(scratch, name, url, "")
}

/// [`config`], with more of curl's options, which take the place of those before it in the arguments.
fn config_with(scratch: &Path, name: &str, url: &str, options_too: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(url.starts_with("https://") || url.starts_with("http://"), "a cache URL that isn't http");
    anyhow::ensure!(!url.contains(['"', '\\', '\n', '\r']), "a cache URL with a character curl's config would misread");
    let path = scratch.join(format!("{name}.curl"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&path).with_context(|| format!("writing {}", path.display()))?;
    file.write_all(format!("{options_too}url = \"{url}\"\n").as_bytes())?;
    Ok(path)
}

#[expect(clippy::disallowed_methods, reason = "once per download: curl fetches a pinned file to disk")]
fn get(url: &str, to: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(url.starts_with("https://") || url.starts_with("http://"), "`{url}` isn't http");
    let mut curl = Command::new(super::own("curl"));
    let out = curl.args(["-fsSL", "--retry", "2"]).args(STATUS).arg("-o").arg(to).arg("--").arg(url).stdin(Stdio::null()).output()?;
    Ok(curl_ended(out.status, &out.stderr)?)
}

#[expect(clippy::disallowed_methods, reason = "once per zip download: unzip unpacks an SDK package")]
fn unzip(zip: &Path, into: &Path) -> anyhow::Result<()> {
    let out = Command::new(super::own("unzip"))
        .args(["-q"])
        .arg(zip)
        .arg("-d")
        .arg(into)
        .stdin(Stdio::null())
        .output()
        .context("starting unzip")?;
    anyhow::ensure!(out.status.success(), "unzip failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// A file's SHA-256 as lowercase hex, and its length.
pub(super) fn sha256(path: &Path) -> anyhow::Result<(String, u64)> {
    let mut file = std::fs::File::open(path)?;
    let mut ctx = digest::Context::new(&digest::SHA256);
    let mut buf = vec![0u8; 1 << 20];
    let mut bytes = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        bytes = bytes.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        ctx.update(&buf[..n]);
    }
    Ok((ctx.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect(), bytes))
}

pub(super) fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

pub(super) async fn say(t: &Tools<'_>, line: String) {
    if let Err(e) = t.mek.log(Bytes::from(line)).await {
        tracing::warn!(error = %e, "a log line wasn't taken");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_level_of_crates_gives_the_home_its_own_directories_and_only_when_whole() {
        let scratch = mek_testkit::Scratch::new("job-fetch-apart");
        let home = scratch.path().join("home");
        let paths = mek_machines::fetch::CRATE_PATHS.map(str::to_owned);
        let unpacked = |dir: &Path| {
            for file in [".cargo/registry/cache/r/a.crate", ".cargo/config.toml", ".bashrc"] {
                let at = dir.join(file);
                std::fs::create_dir_all(at.parent().expect("a parent")).expect("dirs");
                std::fs::write(at, "x").expect("a file");
            }
        };
        let left = || std::fs::read_dir(&home).expect("read").map(|f| f.expect("a file").file_name()).collect::<Vec<_>>();
        std::fs::create_dir_all(&home).expect("dirs");
        let broken = unpack_home(&paths, &home, true, |dir| {
            unpacked(dir);
            Err(Missed::Broken(anyhow::anyhow!("another SHA-256")))
        });
        assert!(broken.is_err() && left().is_empty(), "{:?}", left());
        let whole = unpack_home(&paths, &home, true, |dir| {
            unpacked(dir);
            Ok(1)
        });
        assert!(whole.is_ok() && home.join(".cargo/registry/cache/r/a.crate").is_file());
        assert!(!home.join(".cargo/config.toml").exists() && left() == [".cargo"], "{:?}", left());
        // What can't be removed path by path (here `.cargo` is a file) takes all of cargo's home with it.
        drop_crates(&paths, &home).expect("removed");
        assert!(!home.join(".cargo/registry/cache").exists() && home.join(".cargo").exists());
        std::fs::remove_dir_all(home.join(".cargo")).expect("gone");
        std::fs::write(home.join(".cargo"), "x").expect("a file");
        drop_crates(&paths, &home).expect("removed");
        assert!(left().is_empty(), "{:?}", left());
    }

    /// spectra's `desktop` is 179 MB, which 6 s would often cut off (docs/machines.md has how fast caches came).
    #[test]
    fn a_large_copy_of_crates_has_longer_to_come() {
        for (bytes, secs) in [(0, 6), (56_000_000, 6), (179_000_000, 11), (u64::MAX, 20)] {
            assert!(crates_get(bytes).ends_with(&format!("\nmax-time = {secs}\n")), "{bytes}: {}", crates_get(bytes));
        }
    }

    #[test]
    fn a_curl_config_is_private_and_refuses_what_it_would_misread() {
        let scratch = mek_testkit::Scratch::new("job-fetch-config");
        let path = config(scratch.path(), "restore", "https://h/b/k?X-Amz-Signature=ab").expect("config");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "url = \"https://h/b/k?X-Amz-Signature=ab\"\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777, 0o600);
        }
        assert!(config(scratch.path(), "x", "https://h/\"a").is_err());
        assert!(config(scratch.path(), "x", "https://h/a\nurl = \"file:///etc/passwd\"").is_err());
        assert!(config(scratch.path(), "x", "file:///etc/passwd").is_err());
    }

    /// A tar with more to say than a pipe holds, before it reads anything, still gets all of the cache and ends: its
    /// messages are read meanwhile. Nobody read them, and each such restore held a slot for 35 minutes (2026-12-25).
    #[cfg(unix)]
    #[test]
    #[expect(clippy::disallowed_methods, reason = "stands in for tar, and packs what it is given")]
    fn a_tar_with_many_messages_does_not_stop_the_restore() {
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut tar = Command::new("sh");
            tar.args(["-c", "head -c 1000000 /dev/zero | tr '\\0' 'x' >&2; cat >/dev/null; exit 2"]);
            // A frame of stored blocks: more bytes than the pipes between here and tar hold.
            let mut packed = Command::new("sh")
                .args(["-c", "head -c 4000000 /dev/urandom | zstd -q -c"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("zstd packs");
            let mut from = packed.stdout.take().expect("its output");
            let got = unpack_with(tar, |to| Ok(std::io::copy(&mut from, to)?));
            packed.wait().expect("packed");
            let _ = done.send(got.map_err(|e| e.to_string()));
        });
        let got = ended.recv_timeout(std::time::Duration::from_secs(30)).expect("the restore ends");
        let why = got.expect_err("tar's own failure");
        assert!(why.starts_with("tar failed: xxx") && why.ends_with("(1000000 bytes of messages)"), "{why}");
        assert!(why.len() < 2 * SAID, "the log gets the start of them");
    }

    /// On a slot, a level's directories take the place of what a restore cut off left, on the volume and in the home, and
    /// nothing else in `~/.cache` changes. A level that breaks leaves nothing of itself.
    #[cfg(unix)]
    #[test]
    fn on_a_slot_a_level_is_unpacked_on_the_volume_and_moved_into_place() {
        let scratch = mek_testkit::Scratch::new("job-unpack-home");
        let (home, volume) = (scratch.path().join("home"), scratch.path().join("volume"));
        let write = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
            std::fs::write(path, text).expect("a file");
        };
        write(volume.join("bazel/output"), "another tool's");
        write(volume.join("bazel-repo/half"), "cut off");
        write(volume.join(RESTORING).join("bin/old"), "cut off");
        std::fs::create_dir_all(&home).expect("home");
        std::os::unix::fs::symlink(&volume, home.join(".cache")).expect("a link");
        let paths = [".cache/bazel-repo", "bin", "not-in-it"].map(str::to_owned);
        let level = |dir: &Path| {
            assert_ne!(dir, home, "not through the link");
            assert_eq!(std::fs::read_dir(dir).expect("made").count(), 0, "empty");
            write(dir.join(".cache/bazel-repo/file"), "restored");
            write(dir.join("bin/tool"), "restored");
        };
        let got = unpack_home(&paths, &home, false, |dir| {
            level(dir);
            Ok(7)
        });
        assert_eq!(got.expect("restored"), 7);
        assert_eq!(std::fs::read_to_string(volume.join("bazel-repo/file")).expect("on the volume"), "restored");
        assert_eq!(std::fs::read_to_string(home.join("bin/tool")).expect("in the home"), "restored");
        assert!(!volume.join("bazel-repo/half").exists() && !volume.join(RESTORING).exists());
        assert!(volume.join("bazel/output").is_file() && home.join(".cache").is_symlink());
        let broke = unpack_home(&paths, &home, false, |dir| {
            level(dir);
            Err(Missed::Missing(404))
        });
        assert!(broke.is_err() && !volume.join(RESTORING).exists());
    }

    /// What is on another file system than the volume, as `~/bin` is on Fly, is copied.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_moved_across_file_systems_is_copied() {
        let scratch = mek_testkit::Scratch::new("job-place");
        let (dir, home) = (scratch.path().join("dir"), scratch.path().join("home"));
        std::fs::create_dir_all(dir.join("bin")).expect("dirs");
        std::fs::write(dir.join("bin/tool"), "restored").expect("a file");
        std::fs::create_dir_all(home.join("bin")).expect("dirs");
        std::fs::write(home.join("bin/old"), "before").expect("a file");
        let crosses = |_: &Path, _: &Path| Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices));
        place(&["bin".to_owned()], &dir, &home, crosses).expect("copied");
        assert_eq!(std::fs::read_to_string(home.join("bin/tool")).expect("in the home"), "restored");
        assert!(!home.join("bin/old").exists() && !home.join("bin.partial").exists());
        let refused = |_: &Path, _: &Path| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert!(place(&["bin".to_owned()], &dir, &home, refused).is_err(), "any other failure breaks the level");
    }

    #[test]
    fn sha256_of_a_known_file() {
        let scratch = mek_testkit::Scratch::new("job-fetch-sha");
        let path = scratch.path().join("abc");
        std::fs::write(&path, "abc").expect("write");
        let (sha, n) = sha256(&path).expect("sha");
        assert_eq!(sha, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(n, 3);
    }

    /// The exit of macOS's curl 8.14.1 is 0 after a failure it was told it may try again and didn't: what it says of the
    /// answer decides, on every system.
    #[test]
    fn an_exit_of_0_is_a_success_only_with_all_of_a_2xx() {
        let ok = std::process::ExitStatus::default();
        let ended = |said: &str| curl_ended(ok, said.as_bytes()).map_err(|e| (e.http, e.to_string()));
        for whole in ["200 7 7", "201 0 0", "200 7", "200 7 %header{content-length}", "204 0"] {
            assert_eq!(ended(&format!("\nmek-http {whole}")), Ok(()), "{whole}");
        }
        assert_eq!(ended("curl: (22) error: 503\n\nmek-http 206 7 7"), Ok(()), "a retry that worked");
        let refused = "curl: (22) The requested URL returned error: 404";
        assert_eq!(ended(&format!("{refused}\n\nmek-http 404 0 9")), Err((404, format!("curl failed: {refused}"))));
        let cut_off = "curl: (18) end of response with 995 bytes missing";
        assert_eq!(ended(&format!("{cut_off}\n\nmek-http 200 5 1000")), Err((200, format!("curl failed: {cut_off}"))));
        assert_eq!(ended("\nmek-http 302 0 0"), Err((302, "curl failed: HTTP status 302".to_owned())));
        for silent in ["", "\nmek-http 000 0 ", "\nmek-http ", "mek-http 200 0 0"] {
            assert_eq!(ended(silent).map_err(|(http, _)| http), Err(0), "{silent:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            let failed = std::process::ExitStatus::from_raw(23 << 8);
            assert!(curl_ended(failed, b"\nmek-http 200 7 7").is_err(), "it couldn't write what came");
        }
    }

    /// This system's curl against a store that refuses: nothing it was asked for counts as fetched, and nothing as saved.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_download_or_upload_is_never_a_success() {
        use mek_cli::fake::{FakeServer, Reply};
        let scratch = mek_testkit::Scratch::new("job-curl-refused");
        let server = FakeServer::start(|r, _| match r.path.trim_start_matches('/').parse() {
            Ok(200) => Reply::text("moved"),
            Ok(status) => Reply::status(status),
            Err(_) => Reply::status(500),
        })
        .await;
        let file = scratch.path().join("part");
        std::fs::write(&file, "saved").expect("a file");
        let all = |status: u16| {
            let url = format!("http://{}/{status}", server.address);
            let mut copied = Vec::new();
            let part = config(scratch.path(), "part", &url).and_then(|c| copy_part(&c, false, &mut copied));
            (read_manifest(&url, scratch.path(), ""), part, put(&url, &file, scratch.path(), ""), get(&url, &scratch.path().join("got")))
        };
        let (manifest, part, saved, got) = all(200);
        assert_eq!((manifest.expect("read"), part.expect("copied")), ("moved".to_owned(), (5, None)));
        saved.expect("saved");
        got.expect("fetched");
        assert_eq!(std::fs::read_to_string(scratch.path().join("got")).expect("there"), "moved");
        assert!(server.requests().iter().any(|r| r.method == "PUT" && r.body == b"saved"));
        for status in [302, 403, 404] {
            let (manifest, part, saved, got) = all(status);
            assert_eq!(matches!(manifest, Err(Missed::Missing(said)) if said == status), status >= 400, "{status}: {manifest:?}");
            assert!(manifest.is_err() && part.is_err() && got.is_err(), "{status}: {manifest:?} {part:?} {got:?}");
            assert!(saved.is_err(), "{status}: a refused upload counts as saved");
        }
    }
}
