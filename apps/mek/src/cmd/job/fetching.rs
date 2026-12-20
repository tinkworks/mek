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
use mek_machines::fetch::{Cache, Download, MAX_PARTS, Object, Unpack, inside, manifest, parse_manifest};
use ring::digest;

use super::Tools;

/// zstd packs on every core, in a pipe of its own after `tar`, never through tar's own options: macOS's
/// bsdtar reads `-I` as a list of files, and pads what its compressor writes to whole records, which
/// zstd then refuses to unpack.
const PACK: [&str; 3] = ["-T0", "-q", "-c"];

/// zstd unpacks, in a pipe of its own before `tar`.
const UNPACK: [&str; 3] = ["-d", "-q", "-c"];

/// Restores the first of the cache's levels that answers into the job's home, and says which. A level
/// that is missing, or that breaks partway, leaves nothing of itself behind.
pub(super) async fn restore(cache: &Cache, t: &Tools<'_>) -> anyhow::Result<Option<usize>> {
    for (i, level) in cache.levels.iter().enumerate() {
        let began = Instant::now();
        match restore_level(level, cache.part_bytes, t) {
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
                for p in cache.paths.iter().filter(|p| inside(p)) {
                    let _ = std::fs::remove_dir_all(t.home.join(p));
                }
                say(t, format!("mek job: cache level {i}: {why}\n")).await;
            }
        }
    }
    Ok(None)
}

/// Reads a level's manifest, then streams its parts in order into one `tar`.
fn restore_level(level: &Object, part_bytes: u64, t: &Tools<'_>) -> Result<(u64, usize), Missed> {
    let text = read_manifest(&level.manifest, t.scratch)?;
    let lengths = parse_manifest(&text, part_bytes).map_err(|e| Missed::Broken(anyhow::anyhow!("the manifest: {e}")))?;
    if lengths.len() > level.parts.len() {
        return Err(Missed::Broken(anyhow::anyhow!("the manifest names {} parts; {} are signed", lengths.len(), level.parts.len())));
    }
    let mut configs = Vec::new();
    for (n, url) in level.parts.iter().take(lengths.len()).enumerate() {
        configs.push(config(t.scratch, &format!("restore-{n}"), url).map_err(Missed::Broken)?);
    }
    let got = unpack_from(&configs, &lengths, t.home);
    for c in &configs {
        let _ = std::fs::remove_file(c);
    }
    got.map(|bytes| (bytes, lengths.len()))
}

/// A level's manifest, or [`Missed::Missing`] when the level has none.
#[expect(clippy::disallowed_methods, reason = "once per cache level: curl reads its manifest")]
fn read_manifest(url: &str, scratch: &Path) -> Result<String, Missed> {
    let config = config(scratch, "manifest", url).map_err(Missed::Broken)?;
    let out =
        Command::new("curl").args(["-fsS", "--retry", "2", "--max-filesize", "4096", "-K"]).arg(&config).stdin(Stdio::null()).output();
    let _ = std::fs::remove_file(&config);
    let out = out.context("starting curl").map_err(Missed::Broken)?;
    // curl -f exits 22 on an HTTP error, a missing object's 404 among them.
    if out.status.code() == Some(22) {
        return Err(Missed::Missing);
    }
    if !out.status.success() {
        return Err(Missed::Broken(anyhow::anyhow!("curl failed: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    String::from_utf8(out.stdout).map_err(|_| Missed::Broken(anyhow::anyhow!("the manifest isn't text")))
}

/// Whether `level` has a manifest, so a save to it would only write it again.
pub(super) fn has(level: &Object, t: &Tools<'_>) -> bool {
    read_manifest(&level.manifest, t.scratch).is_ok()
}

/// Why a level wasn't restored.
#[derive(Debug)]
enum Missed {
    Missing,
    Broken(anyhow::Error),
}

impl std::fmt::Display for Missed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Missed::Missing => f.write_str("not there"),
            Missed::Broken(e) => write!(f, "{e:#}"),
        }
    }
}

/// Streams each part (`curl -K config`) in order into one `tar` in `home`, each its manifest's length.
#[expect(clippy::disallowed_methods, reason = "once per cache level: curl and tar stream the cache, which no library here does")]
fn unpack_from(configs: &[PathBuf], lengths: &[u64], home: &Path) -> Result<u64, Missed> {
    let broken = |e: anyhow::Error| Missed::Broken(e);
    let mut zstd = Command::new("zstd")
        .args(UNPACK)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting zstd")
        .map_err(broken)?;
    let unpacked = zstd.stdout.take().context("zstd's stdout").map_err(broken)?;
    let tar = Command::new("tar")
        .args(["-xf", "-", "--no-same-owner", "-C"])
        .arg(home)
        .stdin(unpacked)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting tar")
        .map_err(broken)?;
    let mut to = zstd.stdin.take().context("zstd's stdin").map_err(broken)?;
    let mut total = 0u64;
    let mut failed = None;
    for (n, (config, &want)) in configs.iter().zip(lengths).enumerate() {
        match copy_part(config, &mut to) {
            Ok(got) if got == want => total = total.saturating_add(got),
            Ok(got) => failed = Some(anyhow::anyhow!("part {n} is {got} bytes, not the manifest's {want}")),
            Err(e) => failed = Some(e.context(format!("part {n}"))),
        }
        if failed.is_some() {
            break;
        }
    }
    drop(to);
    let zstd = zstd.wait_with_output().context("waiting for zstd").map_err(broken)?;
    let tar = tar.wait_with_output().context("waiting for tar").map_err(broken)?;
    if let Some(e) = failed {
        return Err(Missed::Broken(e));
    }
    if !zstd.status.success() {
        return Err(Missed::Broken(anyhow::anyhow!("zstd failed: {}", String::from_utf8_lossy(&zstd.stderr).trim())));
    }
    if !tar.status.success() {
        return Err(Missed::Broken(anyhow::anyhow!("tar failed: {}", String::from_utf8_lossy(&tar.stderr).trim())));
    }
    Ok(total)
}

/// Copies one part from `curl -K config` into `to`, and counts it.
#[expect(clippy::disallowed_methods, reason = "once per cache part: curl streams it")]
fn copy_part(config: &Path, to: &mut impl std::io::Write) -> anyhow::Result<u64> {
    let mut curl = Command::new("curl")
        .args(["-fsS", "--retry", "2", "-K"])
        .arg(config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting curl")?;
    let mut from = curl.stdout.take().context("curl's stdout")?;
    let mut buf = vec![0u8; 1 << 20];
    let mut bytes = 0u64;
    let copied: anyhow::Result<()> = loop {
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
    anyhow::ensure!(curl.status.success(), "curl failed: {}", String::from_utf8_lossy(&curl.stderr).trim());
    copied?;
    Ok(bytes)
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
/// the job: a cache that wasn't saved is fetched again next time, and the log says why.
pub(super) async fn save(cache: &Cache, t: &Tools<'_>) {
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
    let saved = pack_and_put(&paths, &dir, level, cache.part_bytes, t);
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
fn pack_and_put(paths: &[&String], dir: &Path, level: &Object, part_bytes: u64, t: &Tools<'_>) -> anyhow::Result<(u64, usize)> {
    // Whatever is there, a plain file too: a path that isn't a directory would stop every later save.
    super::remove_any(dir)?;
    super::make_private(dir)?;
    let mut tar = Command::new("tar")
        .args(["-cf", "-", "-C"])
        .arg(t.home)
        .args(paths)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting tar")?;
    let archive = tar.stdout.take().context("tar's stdout")?;
    let mut zstd =
        Command::new("zstd").args(PACK).stdin(archive).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting zstd")?;
    let packed = zstd.stdout.take().context("zstd's stdout")?;
    // Suffixes 0 to 9: more than MAX_PARTS, so one too many is seen and refused.
    let split = Command::new("split")
        .args(["-b", &part_bytes.to_string(), "-d", "-a", "1", "-", "part."])
        .current_dir(dir)
        .stdin(packed)
        .output()
        .context("starting split")?;
    let tar = tar.wait_with_output().context("waiting for tar")?;
    let zstd = zstd.wait_with_output().context("waiting for zstd")?;
    // zstd first: when it fails, tar only sees a broken pipe.
    anyhow::ensure!(zstd.status.success(), "zstd failed: {}", String::from_utf8_lossy(&zstd.stderr).trim());
    anyhow::ensure!(tar.status.success(), "tar failed: {}", String::from_utf8_lossy(&tar.stderr).trim());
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
    for (n, ((part, _), url)) in parts.iter().zip(&level.parts).enumerate() {
        put(url, part, t.scratch).with_context(|| format!("part {n}"))?;
        let _ = std::fs::remove_file(part);
    }
    let lengths: Vec<u64> = parts.iter().map(|(_, len)| *len).collect();
    let manifest_file = dir.join("manifest");
    std::fs::write(&manifest_file, manifest(&lengths))?;
    put(&level.manifest, &manifest_file, t.scratch).context("the manifest")?;
    Ok((bytes, parts.len()))
}

/// `PUT`s `file` to `url` with `curl -T`, through a config so the URL is in no process's arguments.
#[expect(clippy::disallowed_methods, reason = "once per cache part: curl puts it")]
fn put(url: &str, file: &Path, scratch: &Path) -> anyhow::Result<()> {
    let config = config(scratch, "save", url)?;
    let out = Command::new("curl").args(["-fsS", "--retry", "2", "-K"]).arg(&config).arg("-T").arg(file).stdin(Stdio::null()).output();
    let _ = std::fs::remove_file(&config);
    let out = out.context("starting curl")?;
    anyhow::ensure!(out.status.success(), "curl failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// Writes a curl config naming `url` into `scratch`, readable only by this program's user, so the
/// signed URL never appears in a process's arguments.
pub(super) fn config(scratch: &Path, name: &str, url: &str) -> anyhow::Result<PathBuf> {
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
    file.write_all(format!("url = \"{url}\"\n").as_bytes())?;
    Ok(path)
}

#[expect(clippy::disallowed_methods, reason = "once per download: curl fetches a pinned file to disk")]
fn get(url: &str, to: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(url.starts_with("https://") || url.starts_with("http://"), "`{url}` isn't http");
    let out = Command::new("curl").args(["-fsSL", "--retry", "2", "-o"]).arg(to).arg("--").arg(url).stdin(Stdio::null()).output()?;
    anyhow::ensure!(out.status.success(), "curl failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

#[expect(clippy::disallowed_methods, reason = "once per zip download: unzip unpacks an SDK package")]
fn unzip(zip: &Path, into: &Path) -> anyhow::Result<()> {
    let out = Command::new("unzip").args(["-q"]).arg(zip).arg("-d").arg(into).stdin(Stdio::null()).output().context("starting unzip")?;
    anyhow::ensure!(out.status.success(), "unzip failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// A file's SHA-256 as lowercase hex, and its length.
fn sha256(path: &Path) -> anyhow::Result<(String, u64)> {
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

fn mb(bytes: u64) -> String {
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

    #[test]
    fn sha256_of_a_known_file() {
        let scratch = mek_testkit::Scratch::new("job-fetch-sha");
        let path = scratch.path().join("abc");
        std::fs::write(&path, "abc").expect("write");
        let (sha, n) = sha256(&path).expect("sha");
        assert_eq!(sha, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(n, 3);
    }
}
