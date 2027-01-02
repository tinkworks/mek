//! The fetch phase (#230, owner's decision of 2026-12-18): a job that needs downloads gets them with the
//! network on, from mek's own code, and then runs its command with the network off.
//!
//! - [`Download`]: a file mek pins by SHA-256 ([`SDK`], [`BAZEL`]), fetched and checked by `mek job`
//!   before the job's `prepare` commands. A pipeline names a package; it never gives a URL.
//! - [`Cache`]: what the fetch phase leaves in the job's home, kept in an object store
//!   ([`crate::store`]) under a key from the files that declare it ([`key`]). Only a run of main writes
//!   main's level; a pull request reads it and writes a level of its own (docs/design.md, "Who may write
//!   the cache"). `mek job` restores before `prepare` and saves after it, before the command runs, so
//!   the command, offline, can never write the cache. (A `bazel` job that lost a file runs `prepare` once more after its
//!   command, docs/machines.md, and saves nothing then.)
//! - [`bazel()`]: the job for a Bazel build or test: downloads, `bazel fetch`, `bazel shutdown` (so the
//!   build's server doesn't keep the fetch phase's network), then the build with no network.
//!
//! What runs in the fetch phase is not only mek's code: `bazel fetch` evaluates the repository's module
//! extensions and repository rules, which may run programs. They run as the job's user, with no secret
//! on the machine, and what they leave in the cache reaches only their own level.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeMap;
use std::time::Duration;

use ring::digest;
use serde::{Deserialize, Serialize};

use crate::job::Handoff;
use crate::slots::MOUNT;
use crate::store::Bucket;

/// Changes when what a cache holds, or how it is packed, changes: every key changes with it.
/// 2: a cache is parts and a manifest ([`Object`]).
pub const FORMAT: u32 = 2;

/// The most one part of a saved cache may be: one `PUT`, under R2's and S3's 5 GiB for a single upload.
pub const PART_BYTES: u64 = 4 << 30;

/// The most parts a cache may have: 32 GiB packed in all. Past it, `mek job` doesn't save, and says so.
pub const MAX_PARTS: usize = 8;

/// The first line of a cache's manifest; each line after it is one part's length in bytes.
const MANIFEST: &str = "mek cache 2";

/// A file to download and check before the job's `prepare` commands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Download {
    /// `https://` only.
    pub url: String,
    /// Its SHA-256, lowercase hex: a file that doesn't match is an error and is never unpacked.
    pub sha256: String,
    /// Where it goes, relative to the job's home.
    pub to: String,
    pub unpack: Unpack,
}

/// What to do with a downloaded file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unpack {
    /// A program: the file itself, executable, at `to`.
    Executable,
    /// A zip with one top directory, which becomes `to`: how Android's SDK packages come.
    Zip,
}

/// The cache of a fetch phase. Its URLs are bearer credentials: `Debug` shows how many, not what.
///
/// The fields are new names for format 2, each with a default: a `mek job` of another version reads a spec
/// of this one as having no cache, never as broken.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    /// The fetch phase's [`key`]. A warm slot whose volume holds this key's cache already neither restores
    /// nor saves it.
    #[serde(default)]
    pub key: String,
    /// The levels to try in order; the first that answers is unpacked into the job's home.
    #[serde(default)]
    pub levels: Vec<Object>,
    /// The job's own level, saved when nothing was restored.
    #[serde(default)]
    pub put: Option<Object>,
    /// How long a part may be ([`PART_BYTES`]; less in tests).
    #[serde(default = "part_bytes")]
    pub part_bytes: u64,
    /// The directories it holds, relative to the job's home.
    pub paths: Vec<String>,
    /// The job writes a level that pull requests read (main's own run): it trusts nothing a warm slot kept, as another
    /// job may have left anything there. Its home cache and its downloads are dropped first, then the levels are
    /// restored or fetched anew, and the cache is saved when no level had it (docs/design.md, "Main's own run").
    #[serde(default)]
    pub clean: bool,
    /// It holds what cargo downloaded ([`crates()`]): a warm slot has its own and restores none, and what is restored is
    /// checked against the job's `Cargo.lock`.
    #[serde(default)]
    pub crates: bool,
}

fn part_bytes() -> u64 {
    PART_BYTES
}

impl Default for Cache {
    fn default() -> Self {
        Cache { key: String::new(), levels: Vec::new(), put: None, part_bytes: PART_BYTES, paths: Vec::new(), clean: false, crates: false }
    }
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache")
            .field("key", &self.key)
            .field("levels", &self.levels.len())
            .field("put", &self.put.is_some())
            .field("part_bytes", &self.part_bytes)
            .field("paths", &self.paths)
            .field("clean", &self.clean)
            .field("crates", &self.crates)
            .finish()
    }
}

/// One level's cache in the bucket: the packed `tar.zst` cut into parts of at most [`Cache::part_bytes`],
/// and a manifest naming their lengths, written last, so a level whose save broke partway has none and
/// counts as missing. Its URLs are signed for one method each (`GET` to restore, `PUT` to save).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Object {
    pub manifest: String,
    /// [`MAX_PARTS`] of them: a manifest names how many hold the cache.
    pub parts: Vec<String>,
}

impl std::fmt::Debug for Object {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Object").field("parts", &self.parts.len()).finish_non_exhaustive()
    }
}

/// A manifest for parts of these lengths.
#[must_use]
pub fn manifest(parts: &[u64]) -> String {
    let mut out = format!("{MANIFEST}\n");
    for len in parts {
        out.push_str(&format!("{len}\n"));
    }
    out
}

/// The start of the line that names the `Cargo.lock` a cache of crates was made of, and its one part's SHA-256.
const OF_LOCK: &str = "lock ";

/// [`manifest`], for the crates of the `Cargo.lock` whose [`lock_digest`] is `lock`, in one part of `bytes` with this
/// SHA-256. Both are on one line: a mek that knows no SHA-256 reads the lengths and finds the part, and saves it anew.
#[must_use]
pub fn manifest_of_lock(bytes: u64, lock: &str, sha256: &str) -> String {
    format!("{}{OF_LOCK}{lock} {sha256}\n", manifest(&[bytes]))
}

/// The [`lock_digest`] a manifest names and its part's SHA-256, if it has both: crates without one are of no use, and
/// main saves them again.
#[must_use]
pub fn manifest_lock(text: &str) -> Option<(&str, &str)> {
    text.lines().last()?.strip_prefix(OF_LOCK)?.split_once(' ')
}

/// The part lengths a manifest names, refused when it isn't one, names no part or more than [`MAX_PARTS`], or
/// a part that is empty or over `part_bytes`.
///
/// # Errors
/// What is wrong with it.
pub fn parse_manifest(text: &str, part_bytes: u64) -> Result<Vec<u64>, String> {
    let mut lines = text.lines();
    if lines.next() != Some(MANIFEST) {
        return Err("not a mek cache manifest".to_owned());
    }
    let parts = lines
        .filter(|l| !l.starts_with(OF_LOCK))
        .map(|l| l.parse::<u64>().map_err(|_| format!("{l:?} isn't a length")))
        .collect::<Result<Vec<_>, _>>()?;
    if parts.is_empty() || parts.len() > MAX_PARTS {
        return Err(format!("{} parts, not 1 to {MAX_PARTS}", parts.len()));
    }
    if let Some(bad) = parts.iter().find(|&&len| len > part_bytes || len == 0) {
        return Err(format!("a part of {bad} bytes, not 1 to {part_bytes}"));
    }
    Ok(parts)
}

/// The fetch phase of a job: empty for a job that needs none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fetch {
    #[serde(default)]
    pub downloads: Vec<Download>,
    #[serde(default)]
    pub cache: Option<Cache>,
    /// Bazel's remote cache, which `mek job` serves the command through a socket in its home ([`crate::grotz`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_cache: Option<crate::grotz::RemoteCache>,
    /// The workspace's crates come through muztazh, on a clean machine ([`crate::muztazh`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muztazh: Option<crate::muztazh::Crates>,
    /// Dependencies that main compiled ([`crate::built`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built: Option<crate::built::Built>,
}

impl Fetch {
    /// Whether there is nothing to do.
    pub fn is_empty(&self) -> bool {
        self.downloads.is_empty() && self.cache.is_none() && self.remote_cache.is_none() && self.built.is_none() && self.muztazh.is_none()
    }
}

/// Whether `path` stays inside the directory it is relative to: not empty, not absolute, no `..`, no `.`.
pub fn inside(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.contains('\\') && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// A file mek pins, by the name a pipeline gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pin {
    pub name: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub to: &'static str,
    pub unpack: Unpack,
}

impl Pin {
    fn download(&self) -> Download {
        Download { url: self.url.to_owned(), sha256: self.sha256.to_owned(), to: self.to.to_owned(), unpack: self.unpack }
    }
}

/// Where SDK packages go, relative to the job's home; `ANDROID_HOME` in a job that has any.
pub const ANDROID_HOME: &str = "android-sdk";

/// Where pinned programs go, relative to the job's home; first on the job's `PATH`.
pub const BIN: &str = "bin";

/// Bazel's repository cache, relative to the job's home: the downloads Bazel's own fetch keeps by SHA-256.
pub const BAZEL_REPOSITORY_CACHE: &str = ".cache/bazel-repo";

/// Android SDK packages for Linux on `x86_64`, by sdkmanager's name, from Google's repository
/// (`https://dl.google.com/android/repository/repository2-3.xml`). Adding one is a mek release.
/// One per line, sorted.
pub const SDK: &[Pin] = &[
    Pin {
        name: "build-tools;37.0.0",
        url: "https://dl.google.com/android/repository/build-tools_r37_linux.zip",
        sha256: "01af179347cbcd9c208b7f8171f7b21f6dd1d2f85bcd15e88caa51d5d7b86060",
        to: "android-sdk/build-tools/37.0.0",
        unpack: Unpack::Zip,
    },
    Pin {
        name: "platforms;android-37.1",
        url: "https://dl.google.com/android/repository/platform-37.1_r01.zip",
        sha256: "cadf0a541847820ea3d8ffc5c192562a18376cf9ba510bf9659c772f9a442184",
        to: "android-sdk/platforms/android-37.1",
        unpack: Unpack::Zip,
    },
];

/// Bazel for Linux on `x86_64`, by the version a repository's `.bazelversion` names, from Bazel's own
/// releases. Adding one is a mek release. One per line, sorted.
pub const BAZEL: &[Pin] = &[Pin {
    name: "9.3.3",
    url: "https://releases.bazel.build/9.3.3/release/bazel-9.3.3-linux-x86_64",
    sha256: "24f30faa845410547a4fdeaa8d083e2eb9e95438b996ca76a0102ff8ef171334",
    to: "bin/bazel",
    unpack: Unpack::Executable,
}];

/// The level a cache is read from and written to (docs/design.md, "Who may write the cache").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// A run of main: reads and writes main's. Every run reads it, so only main's own run writes it, and from a job that
    /// starts with nothing a pull request could have left on a warm slot ([`Cache::clean`]).
    Main,
    /// A run of pull request `n`: reads its own, then main's, and writes only its own.
    Pull(u64),
}

impl Level {
    fn name(self) -> String {
        match self {
            Level::Main => "main".to_owned(),
            Level::Pull(n) => format!("pr-{n}"),
        }
    }
}

/// The name a level's cache is stored under: its manifest is `<name>.manifest`, its parts `<name>.tar.zst.<n>`.
pub fn object(repository: &str, level: Level, key: &str) -> String {
    format!("fetch/{repository}/{}/{key}", level.name())
}

fn signed(bucket: &Bucket, method: &str, name: &str, now: Duration, life: Duration) -> Object {
    Object {
        manifest: bucket.presign(method, &format!("{name}.manifest"), now, life),
        parts: (0..MAX_PARTS).map(|n| bucket.presign(method, &format!("{name}.tar.zst.{n}"), now, life)).collect(),
    }
}

/// The cache for a job of `repository` at `level`, under `key`, holding `paths`, with URLs that live
/// for `life` from `now` (since the Unix epoch).
pub fn cache(bucket: &Bucket, repository: &str, level: Level, key: &str, paths: &[&str], now: Duration, life: Duration) -> Cache {
    let reads = match level {
        Level::Main => vec![level],
        Level::Pull(_) => vec![level, Level::Main],
    };
    Cache {
        key: key.to_owned(),
        levels: reads.into_iter().map(|l| signed(bucket, "GET", &object(repository, l, key), now, life)).collect(),
        put: Some(signed(bucket, "PUT", &object(repository, level, key), now, life)),
        part_bytes: PART_BYTES,
        paths: paths.iter().map(|p| (*p).to_owned()).collect(),
        clean: false,
        crates: false,
    }
}

/// What is kept of cargo's home, relative to the job's: the registries' indexes and crates as they were downloaded, and the
/// bare clones of git dependencies. Never what cargo unpacked from them (`registry/src`, `git/checkouts`), which it makes
/// again, nor its configuration or credentials, which are beside these.
pub const CRATE_PATHS: [&str; 3] = [".cargo/git/db", ".cargo/registry/cache", ".cargo/registry/index"];

/// What cargo downloaded for the `Cargo.lock` of `workspace` of `repository`: main's newest, under one name, so that a job
/// with another `Cargo.lock` finds it too and downloads the difference. Main's own run (`main`) writes it and reads nothing:
/// what it keeps is what it downloaded, and no copy grows from the one before. Every other job has URLs that read, alone.
/// `index`: they came from there and not from crates.io ([`crate::muztazh::Crates`]). Cargo names its directories by the
/// index, so what came from one is of no use to a job that fetches from the other.
pub fn crates(bucket: &Bucket, repository: &str, workspace: &str, index: Option<&str>, main: bool, now: Duration, life: Duration) -> Cache {
    let from = index.map_or_else(String::new, |index| format!("{index}\n"));
    let name = digest::digest(&digest::SHA256, format!("mek crates {FORMAT}\n{workspace:?}\n{from}").as_bytes());
    let key = format!("crates-{}", hex(name.as_ref()));
    let name = object(repository, Level::Main, &key);
    let signed = |method: &str| Object {
        manifest: bucket.presign(method, &format!("{name}.manifest"), now, life),
        parts: SLOTS.chars().map(|slot| bucket.presign(method, &crates_part(&name, slot), now, life)).collect(),
    };
    Cache {
        levels: if main { Vec::new() } else { vec![signed("GET")] },
        put: main.then(|| signed("PUT")),
        part_bytes: PART_BYTES,
        paths: CRATE_PATHS.iter().map(|p| (*p).to_owned()).collect(),
        clean: main,
        crates: true,
        key,
    }
}

/// The first digits a [`lock_digest`] can have. Crates are one part, named by its lock's: the parts of two lockfiles whose
/// saves interleave have names of their own in 15 of 16 cases, a reader has a URL for each without knowing the lock, and no more than these are kept.
const SLOTS: &str = "0123456789abcdef";

fn crates_part(name: &str, slot: char) -> String {
    format!("{name}.{slot}.tar.zst")
}

impl Object {
    /// The object with the one part that holds the crates of the `Cargo.lock` whose [`lock_digest`] is `lock`.
    #[must_use]
    pub fn of_lock(&self, lock: &str) -> Option<Object> {
        let part = self.parts.get(SLOTS.find(lock.chars().next()?)?)?;
        Some(Object { manifest: self.manifest.clone(), parts: vec![part.clone()] })
    }
}

/// [`cache_looks`] for the crates under `key` of the `Cargo.lock` whose [`lock_digest`] is `lock`.
pub fn crates_looks(bucket: &Bucket, repository: &str, key: &str, lock: &str, now: Duration, life: Duration) -> (String, Vec<String>) {
    let name = object(repository, Level::Main, key);
    let part = lock.chars().next().map(|slot| bucket.presign("HEAD", &crates_part(&name, slot), now, life));
    (bucket.presign("GET", &format!("{name}.manifest"), now, life), part.into_iter().collect())
}

/// What a manifest names a `Cargo.lock` by: the SHA-256 of its bytes.
#[must_use]
pub fn lock_digest(lock: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, lock).as_ref())
}

/// What tells its holder whether `level` holds a whole cache under `key`, and nothing else: a URL that gets its
/// manifest, which a save writes last, and one for each part a manifest may name that asks whether it is there
/// (`HEAD`).
pub fn cache_looks(bucket: &Bucket, repository: &str, level: Level, key: &str, now: Duration, life: Duration) -> (String, Vec<String>) {
    let name = object(repository, level, key);
    let heads = (0..MAX_PARTS).map(|n| bucket.presign("HEAD", &format!("{name}.tar.zst.{n}"), now, life)).collect();
    (bucket.presign("GET", &format!("{name}.manifest"), now, life), heads)
}

/// The object a run's handoff `key` of `repository` is stored under: the commit is in its name, so only the jobs of one
/// run (one merge, one pull request head) ever name it, and no run's reads another's. It is not main's cache.
pub fn handoff_object(repository: &str, commit: &str, key: &str) -> String {
    format!("handoff/{repository}/{commit}/{key}")
}

/// A URL that lets its holder ask whether the handoff `key`'s object is there (`HEAD`), and nothing else: for the first
/// share of a run, before it builds what an earlier start of the same run may have put already.
pub fn handoff_head(bucket: &Bucket, repository: &str, commit: &str, key: &str, now: Duration, life: Duration) -> String {
    bucket.presign("HEAD", &handoff_object(repository, commit, key), now, life)
}

/// The two ends of one handoff of `path` (relative to the job's home): what the job that builds it puts, and what
/// the jobs that use it get. Every one has its source and `target` where a warm slot does, so the build can run on one.
/// URLs live for `life` from `now` (since the Unix epoch).
pub fn handoff(
    bucket: &Bucket,
    repository: &str,
    commit: &str,
    key: &str,
    path: &str,
    now: Duration,
    life: Duration,
) -> (Handoff, Handoff) {
    let name = handoff_object(repository, commit, key);
    let end = |method: &str| Some(bucket.presign(method, &name, now, life));
    let both = Handoff {
        key: key.to_owned(),
        path: path.to_owned(),
        root: Some(MOUNT.to_owned()),
        get: None,
        put: None,
        split: None,
        record: None,
    };
    (Handoff { put: end("PUT"), ..both.clone() }, Handoff { get: end("GET"), ..both })
}

/// Where the split of a handoff's tests goes, beside its archive and as private to the run: what its builder puts, and
/// what mek gets ([`crate::split`]).
pub fn split_urls(bucket: &Bucket, repository: &str, commit: &str, key: &str, now: Duration, life: Duration) -> (String, String) {
    let name = format!("{}.split", handoff_object(repository, commit, key));
    (bucket.presign("PUT", &name, now, life), bucket.presign("GET", &name, now, life))
}

/// A recording of test times by main's own run: of `kind`, the tests' build options, in `shares` shares, in one week.
#[derive(Clone, Copy, Debug)]
pub struct Recording<'a> {
    pub repository: &'a str,
    pub kind: &'a str,
    pub shares: u8,
    /// Weeks since the Unix epoch.
    pub week: u64,
}

impl Recording<'_> {
    /// The week of `now`, a time since the Unix epoch.
    #[must_use]
    pub fn week_of(now: Duration) -> u64 {
        now.as_secs() / (7 * 24 * 3600)
    }

    /// The object that holds the times of share `m`'s tests. Only a job of main's own run is ever given a URL to write one.
    #[must_use]
    pub fn object(&self, m: u8) -> String {
        format!("times/{}/main/{}/{}/{}/{m}", self.repository, self.kind, self.shares, self.week)
    }

    /// A signed URL for share `m`'s, good for one `method`.
    #[must_use]
    pub fn url(&self, bucket: &Bucket, method: &str, m: u8, now: Duration, life: Duration) -> String {
        bucket.presign(method, &self.object(m), now, life)
    }
}

/// The key of a fetch phase: SHA-256 over [`FORMAT`], the files that declare what it fetches (path and
/// content, in path order), its downloads and its commands. Two jobs with the same key fetch the same
/// things. A key that misses a declaring file only costs downloads, never a wrong build: Bazel's
/// repository cache is addressed by each file's own SHA-256, and the fetch phase still runs after a
/// restore, getting what the cache lacks.
pub fn key(files: &BTreeMap<String, Vec<u8>>, downloads: &[Download], prepare: &[Vec<String>]) -> String {
    let mut ctx = digest::Context::new(&digest::SHA256);
    ctx.update(format!("mek fetch {FORMAT}\n").as_bytes());
    for (path, bytes) in files {
        let content = digest::digest(&digest::SHA256, bytes);
        ctx.update(format!("file {path:?} {}\n", hex(content.as_ref())).as_bytes());
    }
    for d in downloads {
        ctx.update(format!("download {:?} {} {:?} {:?}\n", d.url, d.sha256, d.to, d.unpack).as_bytes());
    }
    for argv in prepare {
        ctx.update(format!("prepare {argv:?}\n").as_bytes());
    }
    hex(ctx.finish().as_ref())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The files a Bazel module file points at that declare downloads: `include("//pkg:file")` and a
/// `lock_file = "//pkg:file"`, as paths from the repository's root. The caller reads them, and the files
/// they point at in turn, beside `MODULE.bazel`, `MODULE.bazel.lock` and `.bazelversion`.
pub fn bazel_references(module: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in module.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if !(line.starts_with("include(") || line.starts_with("lock_file")) {
            continue;
        }
        let Some(label) = line.split('"').nth(1) else { continue };
        let Some(label) = label.strip_prefix("//") else { continue };
        let path = match label.split_once(':') {
            Some(("", name)) => name.to_owned(),
            Some((package, name)) => format!("{package}/{name}"),
            None => continue,
        };
        if inside(&path) && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// The files at a Bazel workspace's root that every Bazel fetch phase declares, when they exist.
pub const BAZEL_ROOT_FILES: [&str; 3] = [".bazelversion", "MODULE.bazel", "MODULE.bazel.lock"];

/// What a pipeline asks of `bazel()`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BazelAsk {
    /// `build` or `test`.
    pub command: String,
    /// Target patterns: each starts with `//` or `@`.
    pub targets: Vec<String>,
    /// `.bazelrc` configs, such as `android` and `ci`.
    pub configs: Vec<String>,
    /// Android SDK packages, by sdkmanager's name ([`SDK`]).
    pub sdk: Vec<String>,
    /// The version in the repository's `.bazelversion`.
    pub version: String,
}

/// A job ready for a spec: [`crate::job::Spec`]'s fields, without the source and the cache's URLs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Planned {
    pub downloads: Vec<Download>,
    pub prepare: Vec<Vec<String>>,
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// The cache's directories, relative to the job's home.
    pub paths: Vec<&'static str>,
}

/// Why `bazel()` refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("`command` is `build` or `test`, not `{0}`")]
    Command(String),
    #[error("no targets")]
    NoTargets,
    #[error("`{0}` isn't a target pattern: one starts with `//` or `@` and has no spaces")]
    Target(String),
    #[error("`{0}` isn't a config name: letters, digits, `_` and `-`")]
    Config(String),
    #[error("mek has no pin for the SDK package `{0}`: adding one is a mek release")]
    Sdk(String),
    #[error("mek has no pin for Bazel `{0}` (the repository's .bazelversion): adding one is a mek release")]
    Bazel(String),
}

/// An argument that starts with this is the job's home followed by the rest: `mek job` expands it in
/// `prepare`, `argv` and the environment's values, since a pipeline's job can't know where its home is.
pub const HOME: &str = "~/";

/// The job for a Bazel build or test. The downloads put Bazel at `~/bin/bazel` and the SDK packages
/// under `~/android-sdk`. `prepare` fetches every target's repositories into the output base and
/// the repository cache, then shuts Bazel's server down. `argv` runs the command against what was
/// fetched, with no network.
pub fn bazel(ask: &BazelAsk) -> Result<Planned, Refused> {
    bazel_from(BAZEL, SDK, ask)
}

/// [`bazel()`] with the given pins.
fn bazel_from(bazels: &[Pin], sdks: &[Pin], ask: &BazelAsk) -> Result<Planned, Refused> {
    let steps = steps(ask)?;
    let version = ask.version.trim();
    let bazel = bazels.iter().find(|p| p.name == version).ok_or_else(|| Refused::Bazel(version.to_owned()))?;
    let mut downloads = vec![bazel.download()];
    for name in &ask.sdk {
        let pin = sdks.iter().find(|p| p.name == name).ok_or_else(|| Refused::Sdk(name.clone()))?;
        downloads.push(pin.download());
    }
    Ok(Planned { downloads, prepare: steps.prepare, argv: steps.argv, env: steps.env, paths: steps.paths })
}

/// What a Bazel job runs, without its downloads: everything but the version and the SDK packages' pins
/// is checked here, so a pipeline's call can be refused before any file is read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Steps {
    pub prepare: Vec<Vec<String>>,
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub paths: Vec<&'static str>,
}

/// The commands of a Bazel job, as [`bazel()`] runs them: `bazel fetch`, `bazel shutdown`, then the
/// command with `--nofetch`.
pub fn steps(ask: &BazelAsk) -> Result<Steps, Refused> {
    if !matches!(ask.command.as_str(), "build" | "test") {
        return Err(Refused::Command(ask.command.clone()));
    }
    if ask.targets.is_empty() {
        return Err(Refused::NoTargets);
    }
    for t in &ask.targets {
        let pattern = (t.starts_with("//") || t.starts_with('@')) && !t.chars().any(|c| c.is_whitespace() || c == '\0');
        if !pattern {
            return Err(Refused::Target(t.clone()));
        }
    }
    for c in &ask.configs {
        if c.is_empty() || !c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return Err(Refused::Config(c.clone()));
        }
    }
    let program = format!("{HOME}{BIN}/bazel");
    let common: Vec<String> =
        ask.configs.iter().map(|c| format!("--config={c}")).chain([format!("--repository_cache={HOME}{BAZEL_REPOSITORY_CACHE}")]).collect();
    let with_targets = |command: &str| {
        let mut argv = vec![program.clone(), command.to_owned()];
        argv.extend(common.iter().cloned());
        argv.push("--".to_owned());
        argv.extend(ask.targets.iter().cloned());
        argv
    };
    let prepare = vec![with_targets("fetch"), vec![program.clone(), "shutdown".to_owned()]];
    let mut argv = with_targets(&ask.command);
    // The flags go before `--`; with no network a fetch that was missed fails at once.
    argv.splice(2..2, ["--nofetch".to_owned()]);
    let mut env = BTreeMap::new();
    let mut paths = vec![BAZEL_REPOSITORY_CACHE, BIN];
    if !ask.sdk.is_empty() {
        env.insert("ANDROID_HOME".to_owned(), format!("{HOME}{ANDROID_HOME}"));
        paths.push(ANDROID_HOME);
    }
    Ok(Steps { prepare, argv, env, paths })
}

/// How long the fetch phase's cache URLs live: a job's whole limit, and the boot and fetch before it.
pub fn url_life(time_limit: Duration) -> Duration {
    time_limit.saturating_add(Duration::from_mins(30))
}

#[cfg(test)]
#[expect(clippy::duration_suboptimal_units, reason = "Unix times in seconds, as a signature counts them")]
mod tests {
    use super::*;

    #[test]
    fn a_manifest_reads_back_and_refuses_what_isnt_one() {
        for parts in [vec![1], vec![4 << 30, 4 << 30, 17], vec![5; MAX_PARTS]] {
            assert_eq!(parse_manifest(&manifest(&parts), 4 << 30), Ok(parts.clone()), "{parts:?}");
        }
        for (text, why) in [
            ("", "not a mek cache manifest"),
            ("mek cache 1\n5\n", "not a mek cache manifest"),
            ("mek cache 2\n", "0 parts"),
            ("mek cache 2\n1\n2\n3\n4\n5\n6\n7\n8\n9\n", "9 parts"),
            ("mek cache 2\n11\n", "a part of 11"),
            ("mek cache 2\n0\n", "a part of 0"),
            ("mek cache 2\n-1\n", "isn't a length"),
            ("mek cache 2\n18446744073709551616\n", "isn't a length"),
        ] {
            assert!(parse_manifest(text, 10).is_err_and(|e| e.contains(why)), "{text:?}: {:?}", parse_manifest(text, 10));
        }
    }

    #[test]
    fn a_manifest_of_crates_names_their_lockfile_and_sha256() {
        let text = manifest_of_lock(5, &lock_digest(b"abc"), "5a");
        assert_eq!(parse_manifest(&text, 10), Ok(vec![5]));
        assert_eq!(manifest_lock(&text), Some(("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", "5a")));
        assert_eq!(manifest_lock(&manifest(&[5])), None);
        assert_eq!(manifest_lock("mek cache 2\n5\nlock ab\n"), None, "as it was before it had a SHA-256");
        assert!(parse_manifest("mek cache 2\nlock ab\n", 10).is_err(), "no part");
    }

    /// Only main's own run can write the crates, whatever reads them, and each repository and workspace has its own.
    #[test]
    fn crates_are_written_by_main_alone_and_read_in_their_own_repository() {
        let (now, life) = (Duration::from_secs(1_797_642_000), Duration::from_secs(3600));
        let of = |repository: &str, workspace: &str, main: bool| crates(&bucket(), repository, workspace, None, main, now, life);
        let object = |o: &Object| o.manifest.split('?').next().unwrap_or_default().to_owned();
        let main = of("o/r", "", true);
        let pull = of("o/r", "", false);
        assert!(main.clean && main.levels.is_empty(), "main keeps what it downloaded itself: {main:?}");
        assert!(pull.put.is_none() && !pull.clean, "{pull:?}");
        let put = main.put.as_ref().expect("main writes");
        let written = object(put);
        let part = |lock: &str| put.of_lock(lock).expect("a part").parts;
        assert!(part("3f").len() == 1 && part("3f")[0].contains(".3.tar.zst?") && part("3f") != part("4f"), "{:?}", part("3f"));
        assert!(put.of_lock("").is_none() && put.of_lock("x").is_none());
        assert!(written.contains("/fetch/o/r/main/crates-"), "{written}");
        assert_eq!(pull.levels.iter().map(object).collect::<Vec<_>>(), std::slice::from_ref(&written), "what main wrote, and nothing else");
        for other in [of("o/private", "", false), of("o/r", "desktop", false)] {
            assert_ne!(object(&other.levels[0]), written);
        }
        assert!(object(&of("o/private", "", false).levels[0]).contains("/fetch/o/private/main/"));
        for path in CRATE_PATHS {
            assert!(inside(path), "{path}");
        }
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn paths_must_stay_inside() {
        for ok in ["bin", "android-sdk/platforms/android-37", ".cache/bazel-repo"] {
            assert!(inside(ok), "{ok}");
        }
        for bad in ["", "/etc", "a/../b", "..", "./a", "a//b", "a/", "a\\b"] {
            assert!(!inside(bad), "{bad}");
        }
    }

    #[test]
    fn simees_module_names_its_included_files_and_maven_lock() {
        let root = "module(name = \"simee\")\n# include(\"//not:this\")\n\
                    include(\"//ondevice/ios:apple.MODULE.bazel\")\n\
                    include(\"//ondevice/android:android.MODULE.bazel\")\n";
        assert_eq!(bazel_references(root), s(&["ondevice/ios/apple.MODULE.bazel", "ondevice/android/android.MODULE.bazel"]));
        let maven = "maven.install(\n    fail_if_repin_required = True,\n    lock_file = \"//ondevice/android:maven_install.json\",\n)";
        assert_eq!(bazel_references(maven), s(&["ondevice/android/maven_install.json"]));
        assert_eq!(bazel_references("include(\"//:root.MODULE.bazel\")"), s(&["root.MODULE.bazel"]));
        assert!(bazel_references("include(\"//../x:y\")\ninclude(\"@other//:z\")").is_empty(), "nothing outside the repository");
    }

    #[test]
    fn a_key_changes_with_any_input_and_only_then() {
        let files = BTreeMap::from([("MODULE.bazel".to_owned(), b"a".to_vec())]);
        let d = Download { url: "https://x/b".to_owned(), sha256: "00".to_owned(), to: "bin/bazel".to_owned(), unpack: Unpack::Executable };
        let prepare = vec![s(&["bazel", "fetch"])];
        let k = key(&files, std::slice::from_ref(&d), &prepare);
        assert_eq!(k.len(), 64);
        assert_eq!(k, key(&files.clone(), std::slice::from_ref(&d), &prepare), "the same inputs, the same key");
        let other = BTreeMap::from([("MODULE.bazel".to_owned(), b"b".to_vec())]);
        assert_ne!(k, key(&other, std::slice::from_ref(&d), &prepare));
        let renamed = BTreeMap::from([("x/MODULE.bazel".to_owned(), b"a".to_vec())]);
        assert_ne!(k, key(&renamed, std::slice::from_ref(&d), &prepare));
        assert_ne!(k, key(&files, &[Download { sha256: "01".to_owned(), ..d.clone() }], &prepare));
        assert_ne!(k, key(&files, std::slice::from_ref(&d), &[s(&["bazel", "fetch", "//x"])]));
    }

    fn bucket() -> Bucket {
        Bucket {
            endpoint: "https://acct.r2.cloudflarestorage.com".to_owned(),
            bucket: "mek-cache".to_owned(),
            region: "auto".to_owned(),
            key_id: "id".to_owned(),
            secret: "s".to_owned(),
        }
    }

    /// The builder only puts, the users only get, both the one object named by the commit: no level, so no pull request
    /// can write what main or another run reads (docs/design.md, "Who may write the cache").
    #[test]
    fn a_handoff_is_one_object_of_one_commit_put_by_its_builder_and_got_by_its_users() {
        let now = Duration::from_secs(1_797_642_000);
        let (build, run) = handoff(&bucket(), "o/r", "abc123", "k", "tests.tar.zst", now, Duration::from_secs(3600));
        let (put, get) = (build.put.as_deref().expect("a put"), run.get.as_deref().expect("a get"));
        assert!(build.get.is_none() && run.put.is_none());
        assert!(put.contains("/handoff/o/r/abc123/k?") && get.contains("/handoff/o/r/abc123/k?"), "{put} {get}");
        assert!(put.contains("X-Amz-Signature=") && put != get, "each method has its own signature");
        assert_eq!((build.path.as_str(), run.path.as_str()), ("tests.tar.zst", "tests.tar.zst"));
        assert!(!put.contains("/fetch/"), "never a cache level");
        assert_eq!((build.root.as_deref(), run.root.as_deref()), (Some("/cache"), Some("/cache")), "both as on a warm slot");
    }

    #[test]
    fn main_reads_and_writes_main_and_a_pull_request_reads_main_but_writes_its_own() {
        let now = Duration::from_secs(1_797_642_000);
        let life = Duration::from_secs(3600);
        let main = cache(&bucket(), "o/r", Level::Main, "k", &["bin"], now, life);
        assert_eq!((main.levels.len(), main.key.as_str()), (1, "k"));
        assert!(main.levels[0].manifest.contains("/fetch/o/r/main/k.manifest?"));
        assert!(main.levels[0].parts.len() == MAX_PARTS && main.levels[0].parts[7].contains("/fetch/o/r/main/k.tar.zst.7?"));
        assert!(main.put.as_ref().is_some_and(|o| o.manifest.contains("/fetch/o/r/main/k.manifest?")));
        let pull = cache(&bucket(), "o/r", Level::Pull(7), "k", &["bin"], now, life);
        assert!(pull.levels[0].manifest.contains("/pr-7/k.manifest?") && pull.levels[1].manifest.contains("/main/k.manifest?"));
        assert!(pull.put.as_ref().is_some_and(|o| o.parts[0].contains("/pr-7/k.tar.zst.0?")), "a pull request never writes main's");
        assert!(!format!("{pull:?}").contains("Signature"), "Debug shows no URL");
    }

    #[test]
    fn bazel_refuses_what_it_cant_run_safely() {
        let ask = BazelAsk { command: "build".to_owned(), targets: s(&["//a:b"]), version: "0.0.0-none".to_owned(), ..BazelAsk::default() };
        assert_eq!(bazel(&BazelAsk { command: "run".to_owned(), ..ask.clone() }), Err(Refused::Command("run".to_owned())));
        assert_eq!(bazel(&BazelAsk { targets: vec![], ..ask.clone() }), Err(Refused::NoTargets));
        assert_eq!(
            bazel(&BazelAsk { targets: s(&["--output_base=/"]), ..ask.clone() }),
            Err(Refused::Target("--output_base=/".to_owned()))
        );
        assert_eq!(bazel(&BazelAsk { targets: s(&["//a b"]), ..ask.clone() }), Err(Refused::Target("//a b".to_owned())));
        assert_eq!(bazel(&BazelAsk { configs: s(&["ci --x"]), ..ask.clone() }), Err(Refused::Config("ci --x".to_owned())));
        assert_eq!(bazel(&ask), Err(Refused::Bazel("0.0.0-none".to_owned())));
    }

    #[test]
    fn every_pin_is_https_a_sha256_and_a_path_inside_home() {
        for p in SDK.iter().chain(BAZEL) {
            assert!(p.url.starts_with("https://"), "{p:?}");
            assert!(p.sha256.len() == 64 && p.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{p:?}");
            assert!(inside(p.to), "{p:?}");
        }
        for table in [SDK, BAZEL] {
            assert!(table.windows(2).all(|w| w[0].name < w[1].name), "sorted, no duplicates");
        }
    }

    /// mek's own tables answer what simee's ondevice-android asks: Bazel 9.3.3, the 37.1 platform
    /// and build-tools 37.0.0, each under the job's home where its tools look.
    #[test]
    fn the_tables_pin_what_simees_android_build_needs() {
        let planned = bazel(&BazelAsk {
            command: "build".to_owned(),
            targets: s(&["//ondevice/android/..."]),
            configs: vec![],
            sdk: s(&["build-tools;37.0.0", "platforms;android-37.1"]),
            version: "9.3.3".to_owned(),
        })
        .expect("pinned");
        let to: Vec<&str> = planned.downloads.iter().map(|d| d.to.as_str()).collect();
        assert!(to.contains(&"bin/bazel"), "{to:?}");
        assert!(to.contains(&"android-sdk/build-tools/37.0.0"), "{to:?}");
        assert!(to.contains(&"android-sdk/platforms/android-37.1"), "{to:?}");
    }

    /// The plan with a pin in place, as `bazel()` builds it for simee's ondevice-android.
    #[test]
    fn a_bazel_job_fetches_shuts_down_and_builds_offline() {
        let pin = Pin { name: "9.3.3", url: "https://x/bazel", sha256: "ab", to: "bin/bazel", unpack: Unpack::Executable };
        let planned = bazel_from(
            &[pin],
            &[],
            &BazelAsk {
                command: "test".to_owned(),
                targets: s(&["//ondevice/android:apks", "//ondevice/android/protocol:tests"]),
                configs: s(&["android", "ci"]),
                sdk: vec![],
                version: "9.3.3\n".to_owned(),
            },
        )
        .expect("planned");
        let common = ["--config=android", "--config=ci", "--repository_cache=~/.cache/bazel-repo", "--"];
        let mut fetch = s(&["~/bin/bazel", "fetch"]);
        fetch.extend(s(&common));
        fetch.extend(s(&["//ondevice/android:apks", "//ondevice/android/protocol:tests"]));
        assert_eq!(planned.prepare, vec![fetch, s(&["~/bin/bazel", "shutdown"])]);
        assert_eq!(planned.argv[..4], s(&["~/bin/bazel", "test", "--nofetch", "--config=android"])[..]);
        assert_eq!(planned.argv.iter().filter(|a| *a == "--").count(), 1);
        assert_eq!(planned.downloads.len(), 1);
        assert!(planned.env.is_empty());
        assert_eq!(planned.paths, vec![BAZEL_REPOSITORY_CACHE, BIN]);
    }

    #[test]
    fn sdk_packages_go_under_android_home_and_into_the_cache() {
        let bazel = Pin { name: "9.3.3", url: "https://x/bazel", sha256: "ab", to: "bin/bazel", unpack: Unpack::Executable };
        let sdk = Pin {
            name: "build-tools;37.0.0",
            url: "https://x/bt.zip",
            sha256: "cd",
            to: "android-sdk/build-tools/37.0.0",
            unpack: Unpack::Zip,
        };
        let ask = BazelAsk {
            command: "build".to_owned(),
            targets: s(&["//a"]),
            sdk: s(&["build-tools;37.0.0"]),
            version: "9.3.3".to_owned(),
            ..BazelAsk::default()
        };
        let planned = bazel_from(&[bazel], &[sdk], &ask).expect("planned");
        assert_eq!(planned.downloads.len(), 2);
        assert_eq!(planned.env.get("ANDROID_HOME").map(String::as_str), Some("~/android-sdk"));
        assert_eq!(planned.paths, vec![BAZEL_REPOSITORY_CACHE, BIN, ANDROID_HOME]);
        let unknown = BazelAsk { sdk: s(&["platforms;android-1"]), ..ask };
        assert_eq!(bazel_from(&[bazel], &[sdk], &unknown), Err(Refused::Sdk("platforms;android-1".to_owned())));
    }
}
