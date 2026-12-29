//! The mirrors in object storage (docs/hosting.md, "The mirrors in object storage"): each repository's refs
//! and packs are kept outside the machine, packs in an S3-compatible bucket and the list in a [`Manifest`],
//! so the local repositories are a cache.
//!
//! **Publish**, after a fetch: pack what the row's packs don't have, upload each pack under its SHA-256, then
//! swap the row. A pack is stored before a row names it. A writer whose row is stale loses the swap and
//! starts over: read the row, fetch, publish. Once [`COMPACT_AT`] small packs have gathered, the next publish
//! packs everything again. **Nothing is deleted**: a machine that read an older row can still be downloading its packs.
//!
//! **Hydrate**: download the row's packs, check each one's length and SHA-256, index them, check that every
//! object the refs reach is there, then move the refs. A repository that wasn't there is built beside its
//! place and renamed into it whole, so a half-done hydration is never a mirror.
//!
//! A pack that is missing or wrong in the bucket fails the hydration, the caller fetches from its remote,
//! and that [`Session`]'s publish writes all new packs.

use crate::manifest::{Manifest, ManifestError, Pack, Row};
use crate::{Error, Name, Ref, Store, transfer};
use bytes::Bytes;
use mek_client::s3::Bucket;
use mek_client::{ClientOptions, HttpClient};
use mek_core::cache::BoxFut;
use mek_core::clock::{SharedClock, lock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The variable that names the bucket, and turns this on. It has no default: the fetch phase's cache
/// bucket may expire objects.
pub const BUCKET_ENV: &str = "MEK_GIT_BUCKET";
/// The size a pack is cut at, which bounds one upload and the memory it takes.
pub const PACK_SIZE: u64 = 32 << 20;
/// The largest pack mek uploads or downloads: a pack is over [`PACK_SIZE`] only for one object that is.
pub const MAX_PACK: u64 = 512 << 20;
/// A row with this many packs, beyond those its bytes need at [`PACK_SIZE`] each, gets one full repack at
/// its next publish: the small ones of single pushes are what this counts.
pub const COMPACT_AT: usize = 32;
/// How long a signed URL lives.
const EXPIRY: Duration = Duration::from_mins(15);
/// How often a request that failed is sent in all.
const SENDS: usize = 3;
/// How long one request may take: a pack of [`PACK_SIZE`] at 200 KiB a second still fits.
const REQUEST: Duration = Duration::from_mins(5);
/// The file in a repository that says which row it last took or published.
const MARKER: &str = "mek-manifest";

/// The bucket from `MEK_GIT_BUCKET` and `MEK_GIT_ENDPOINT`, `MEK_GIT_KEY_ID`, `MEK_GIT_SECRET`,
/// `MEK_GIT_REGION`, each of the last four defaulting to its `MEK_CACHE_*` value (the region, then, to
/// `auto`). `Err` names the first variable that is missing or malformed; `MEK_GIT_BUCKET` also when it is
/// the cache's bucket.
///
/// # Errors
/// The variable's name.
pub fn bucket_from_env(get: impl Fn(&str) -> Option<String>) -> Result<Bucket, &'static str> {
    let set = |name: &str| get(name).filter(|v| !v.is_empty());
    let or = |own: &'static str, cache: &'static str| match set(own) {
        Some(value) => Ok((value, own)),
        None => set(cache).map(|value| (value, cache)).ok_or(own),
    };
    let bucket = set(BUCKET_ENV).ok_or(BUCKET_ENV)?;
    if !Bucket::name_reads(&bucket) {
        return Err(BUCKET_ENV);
    }
    let (endpoint, from) = or("MEK_GIT_ENDPOINT", "MEK_CACHE_ENDPOINT")?;
    if !Bucket::endpoint_reads(&endpoint) {
        return Err(from);
    }
    let (key_id, _) = or("MEK_GIT_KEY_ID", "MEK_CACHE_KEY_ID")?;
    let (secret, _) = or("MEK_GIT_SECRET", "MEK_CACHE_SECRET")?;
    if set("MEK_CACHE_BUCKET").as_ref() == Some(&bucket) && set("MEK_CACHE_ENDPOINT").as_ref() == Some(&endpoint) {
        return Err(BUCKET_ENV);
    }
    let region = or("MEK_GIT_REGION", "MEK_CACHE_REGION").map_or_else(|_| "auto".to_owned(), |(region, _)| region);
    Ok(Bucket { endpoint, bucket, region, key_id, secret })
}

/// Sends a request to a signed URL.
pub trait Transport: Send + Sync + 'static {
    /// The status and body. An error never quotes the URL.
    fn send<'a>(&'a self, method: &'static str, url: &'a str, body: Option<Bytes>) -> BoxFut<'a, Result<(u16, Bytes), String>>;
}

/// The client that carries packs.
///
/// # Errors
/// If TLS can't be set up.
pub fn http_client() -> Result<HttpClient, mek_client::Error> {
    let max_body = usize::try_from(MAX_PACK).ok();
    HttpClient::new(ClientOptions { timeout: REQUEST, max_body, http1_only: true, ..ClientOptions::default() })
}

impl Transport for HttpClient {
    fn send<'a>(&'a self, method: &'static str, url: &'a str, body: Option<Bytes>) -> BoxFut<'a, Result<(u16, Bytes), String>> {
        Box::pin(async move {
            let method = http::Method::from_bytes(method.as_bytes()).map_err(|_| "not a method".to_owned())?;
            match HttpClient::send(self, method, url, &[], body).await {
                Ok(response) => Ok((response.status.as_u16(), response.body)),
                // That one quotes the URL, signature and all.
                Err(mek_client::Error::Url(..)) => Err("a URL that doesn't parse".to_owned()),
                Err(error) => Err(error.to_string()),
            }
        })
    }
}

/// Why a publish or a hydration failed.
#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    /// git failed.
    #[error(transparent)]
    Git(#[from] Error),
    /// The manifest failed.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// A file couldn't be read or written.
    #[error("a file of the mirror: {0}")]
    Io(#[from] std::io::Error),
    /// A request got no answer.
    #[error("{what} of {key}: {why}")]
    Request {
        /// `GET` or `PUT`.
        what: &'static str,
        /// The object.
        key: String,
        /// Why.
        why: String,
    },
    /// The bucket refused.
    #[error("{what} of {key}: status {status}")]
    Status {
        /// `GET` or `PUT`.
        what: &'static str,
        /// The object.
        key: String,
        /// The HTTP status.
        status: u16,
    },
    /// What the bucket holds under a key isn't what the row says.
    #[error("{0} doesn't have the length and SHA-256 the manifest says")]
    Corrupt(String),
    /// The packs don't make up the repository the row describes.
    #[error("the manifest's packs don't hold what its refs reach: {0}")]
    Incomplete(Error),
    /// A pack too long to carry.
    #[error("a pack of {0} bytes is over the most mek carries")]
    TooLarge(u64),
}

impl RemoteError {
    /// Whether what is stored is at fault, so that new packs are the way out.
    fn is_broken(&self) -> bool {
        matches!(self, RemoteError::Corrupt(_) | RemoteError::Incomplete(_) | RemoteError::Status { what: "GET", status: 404, .. })
    }
}

/// Whether `r` is a branch or a tag naming an object id: what may be written to a repository's refs.
pub(crate) fn ref_reads(r: &Ref) -> bool {
    (r.name.starts_with("refs/heads/") || r.name.starts_with("refs/tags/"))
        && !r.name.contains(|c: char| c.is_ascii_control() || c == ' ')
        && matches!(r.object.len(), 40 | 64)
        && r.object.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `pack` is one mek may have written.
pub(crate) fn pack_reads(pack: &Pack) -> bool {
    pack.sha256.len() == 64 && pack.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) && pack.size <= MAX_PACK
}

fn sha256(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest.as_ref().iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// A pack's key: its content names it.
fn key(name: &Name, sha256: &str) -> String {
    format!("git/{}/{sha256}.pack", name.full_name())
}

/// The distinct objects `refs` name.
fn tips(refs: &[Ref]) -> Vec<&str> {
    let mut tips: Vec<&str> = refs.iter().map(|r| r.object.as_str()).collect();
    tips.sort_unstable();
    tips.dedup();
    tips
}

/// The row a repository last took or published: its generation and packs.
fn read_marker(dir: &Path) -> Option<(u64, Vec<String>)> {
    let text = std::fs::read_to_string(dir.join(MARKER)).ok()?;
    let mut lines = text.lines();
    let generation = lines.next()?.parse().ok()?;
    Some((generation, lines.map(str::to_owned).collect()))
}

fn write_marker(dir: &Path, row: &Row) -> std::io::Result<()> {
    let packs: String = row.packs.iter().map(|p| format!("{}\n", p.sha256)).collect();
    let new = dir.join(format!("{MARKER}.new"));
    std::fs::write(&new, format!("{}\n{packs}", row.generation))?;
    std::fs::rename(new, dir.join(MARKER))
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, RemoteError> + Send + 'static) -> Result<T, RemoteError> {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|e| Err(RemoteError::Io(std::io::Error::other(e))))
}

/// What a hydration did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hydrated {
    /// The row's generation.
    pub generation: u64,
    /// Whether there was no mirror before.
    pub cold: bool,
    /// Packs downloaded.
    pub packs: usize,
    /// Their bytes.
    pub bytes: u64,
    /// Downloading them.
    pub download: Duration,
    /// Indexing them.
    pub index: Duration,
    /// Checking that nothing is missing.
    pub check: Duration,
}

/// What a publish did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Published {
    /// The row has the repository's refs now.
    Stored {
        /// The new row's generation.
        generation: u64,
        /// Bytes uploaded.
        bytes: u64,
        /// Packs the row names.
        packs: usize,
    },
    /// The row had them already, or there is nothing to publish.
    Unchanged,
    /// Someone else changed the row first: begin again, and fetch again.
    Lost,
    /// The manifest couldn't be read, so nothing was written.
    Skipped,
}

/// The mirrors of a [`Store`] in object storage.
pub struct Remote {
    store: Store,
    bucket: Bucket,
    transport: Arc<dyn Transport>,
    manifest: Arc<dyn Manifest>,
    clock: SharedClock,
    pack_size: u64,
    compact_at: usize,
    /// One publish or hydration of a repository at a time.
    locks: Mutex<HashMap<Name, Arc<tokio::sync::Mutex<()>>>>,
}

/// The manifest's row before the fetch.
#[derive(Clone)]
enum Base {
    /// It couldn't be read: nothing is published.
    Unread,
    Read(Option<Row>),
}

/// A repository held for one fetch and its publish: the row as it was before the fetch.
pub struct Session<'a> {
    remote: &'a Remote,
    name: Name,
    _held: tokio::sync::OwnedMutexGuard<()>,
    base: Base,
    /// The row's packs are at fault: publish all new ones.
    repair: bool,
}

impl Remote {
    /// `store`'s mirrors, kept in `bucket` and listed in `manifest`.
    #[must_use]
    pub fn new(store: Store, bucket: Bucket, transport: Arc<dyn Transport>, manifest: Arc<dyn Manifest>, clock: SharedClock) -> Remote {
        Remote { store, bucket, transport, manifest, clock, pack_size: PACK_SIZE, compact_at: COMPACT_AT, locks: Mutex::default() }
    }

    /// Other sizes, for tests: packs cut at `pack_size`, a full repack at `compact_at` packs.
    #[must_use]
    pub fn with_limits(mut self, pack_size: u64, compact_at: usize) -> Remote {
        self.pack_size = pack_size;
        self.compact_at = compact_at;
        self
    }

    /// The local mirrors.
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Holds `name`, reads its row and fills the mirror from it if the row is new to this machine. Never
    /// fails: what goes wrong is logged, and the caller fetches from its remote as it would without this.
    /// The row is read before that fetch, so a publish can't put older refs over newer ones.
    pub async fn begin(&self, name: &Name) -> Session<'_> {
        let one = lock(&self.locks).entry(name.clone()).or_default().clone();
        let held = one.lock_owned().await;
        let repository = name.full_name();
        let (mut base, mut repair) = (Base::Unread, false);
        match self.manifest.read(&repository).await {
            Ok(row) => {
                if let Some(row) = &row
                    && let Err(error) = self.hydrate(name, row).await
                {
                    repair = error.is_broken();
                    tracing::warn!(repository, %error, repair, "couldn't fill the mirror from object storage; its remote has it");
                }
                base = Base::Read(row);
            }
            Err(error) => tracing::warn!(repository, %error, "couldn't read the git manifest"),
        }
        Session { remote: self, name: name.clone(), _held: held, base, repair }
    }

    /// Fills `name`'s mirror from `row`: `None` when it has that row already, or the row has no refs.
    async fn hydrate(&self, name: &Name, row: &Row) -> Result<Option<Hydrated>, RemoteError> {
        if row.refs.is_empty() {
            return Ok(None);
        }
        if let Some(bad) = row.packs.iter().find(|p| !pack_reads(p)) {
            return Err(RemoteError::TooLarge(bad.size));
        }
        if row.refs.iter().any(|r| !ref_reads(r)) {
            return Err(ManifestError::Row("a ref").into());
        }
        let started = self.clock.now();
        let path = self.store.path(name);
        let staging = self.store.staging(name);
        let (store, owned, live_path, generation) = (self.store.clone(), name.clone(), path.clone(), row.generation);
        let refs = row.refs.clone();
        let (live, have) = blocking(move || {
            let live = store.exists(&owned);
            if !live {
                return Ok((false, None));
            }
            let marker = read_marker(&live_path);
            if marker.as_ref().is_some_and(|(at, _)| *at == generation) {
                return Ok((true, None));
            }
            let tips = tips(&refs);
            // Everything the refs name is here: nothing to download.
            let all = transfer::present(&live_path, &tips)?.len() == tips.len();
            Ok((true, Some((all, marker.map_or_default(|(_, packs)| packs)))))
        })
        .await?;
        if live && have.is_none() {
            return Ok(None);
        }
        let dir = if live {
            path.clone()
        } else {
            let new = staging.clone();
            blocking(move || {
                remove_dir(&new)?;
                Ok(transfer::init(&new)?)
            })
            .await?;
            staging.clone()
        };
        let mut done = Hydrated { generation: row.generation, cold: !live, ..Hydrated::default() };
        let filled = self.fill(name, row, &dir, have, &mut done).await;
        if live {
            filled?;
        } else {
            let filled = match filled {
                Ok(()) => {
                    blocking(move || {
                        // A repository with no ref: a first fetch that failed.
                        remove_dir(&path)?;
                        Ok(std::fs::rename(&dir, &path)?)
                    })
                    .await
                }
                error => error,
            };
            if filled.is_err() {
                let _ = blocking(move || Ok(remove_dir(&staging)?)).await;
            }
            filled?;
        }
        tracing::info!(
            repository = name.full_name(),
            generation = done.generation,
            cold = done.cold,
            packs = done.packs,
            bytes = done.bytes,
            download_ms = done.download.as_millis(),
            index_ms = done.index.as_millis(),
            check_ms = done.check.as_millis(),
            total_ms = self.since(started).as_millis(),
            "filled the mirror from object storage"
        );
        Ok(Some(done))
    }

    /// Whether so many small packs have gathered that everything is packed again.
    fn gathered(&self, packs: &[Pack]) -> bool {
        let bytes = packs.iter().fold(0u64, |sum, p| sum.saturating_add(p.size));
        let full = usize::try_from(bytes.checked_div(self.pack_size).unwrap_or(0)).unwrap_or(usize::MAX);
        packs.len() >= self.compact_at.saturating_add(full)
    }

    fn since(&self, start: Instant) -> Duration {
        self.clock.now().saturating_duration_since(start)
    }

    /// The row's packs into the repository at `dir`, then its refs. `have` is `None` for an empty one, else
    /// whether it has every tip and which packs it took before.
    async fn fill(
        &self,
        name: &Name,
        row: &Row,
        dir: &Path,
        have: Option<(bool, Vec<String>)>,
        done: &mut Hydrated,
    ) -> Result<(), RemoteError> {
        let packs = dir.join("objects").join("pack");
        let (all, taken) = have.unwrap_or_default();
        for pack in row.packs.iter().filter(|p| !all && !taken.contains(&p.sha256)) {
            let asked = self.clock.now();
            let key = key(name, &pack.sha256);
            let body = self.request("GET", &key, None).await?;
            done.download = done.download.saturating_add(self.since(asked));
            let got = self.clock.now();
            let (pack, dir, packs, key) = (pack.clone(), dir.to_path_buf(), packs.clone(), key);
            let length = pack.size;
            blocking(move || {
                if u64::try_from(body.len()).ok() != Some(pack.size) || sha256(&body) != pack.sha256 {
                    return Err(RemoteError::Corrupt(key));
                }
                std::fs::create_dir_all(&packs)?;
                let at = packs.join(format!("pack-{}.pack", pack.sha256));
                // An index beside it means git has read it already.
                if !at.with_extension("idx").is_file() {
                    std::fs::write(&at, &body)?;
                    if let Err(error) = transfer::index(&dir, &at) {
                        let _ = std::fs::remove_file(&at);
                        return Err(RemoteError::Incomplete(error));
                    }
                }
                Ok(())
            })
            .await?;
            done.index = done.index.saturating_add(self.since(got));
            done.packs = done.packs.saturating_add(1);
            done.bytes = done.bytes.saturating_add(length);
        }
        let checking = self.clock.now();
        let (row, dir) = (row.clone(), dir.to_path_buf());
        blocking(move || {
            transfer::connected(&dir, &tips(&row.refs)).map_err(RemoteError::Incomplete)?;
            transfer::set_refs(&dir, &row.refs)?;
            Ok(write_marker(&dir, &row)?)
        })
        .await?;
        done.check = self.since(checking);
        Ok(())
    }

    /// Sends `method` for `key`, again after no answer or a server's error, and returns a success's body.
    async fn request(&self, method: &'static str, key: &str, body: Option<Bytes>) -> Result<Bytes, RemoteError> {
        let mut sent = 1;
        loop {
            let url = self.bucket.presign(method, key, self.clock.unix(), EXPIRY);
            let failed = match self.transport.send(method, &url, body.clone()).await {
                Ok((200..=299, answer)) => return Ok(answer),
                Ok((status, _)) => RemoteError::Status { what: method, key: key.to_owned(), status },
                Err(why) => RemoteError::Request { what: method, key: key.to_owned(), why },
            };
            let again = matches!(failed, RemoteError::Request { .. } | RemoteError::Status { status: 429 | 500.., .. });
            if !again || sent >= SENDS {
                return Err(failed);
            }
            sent = sent.saturating_add(1);
        }
    }
}

fn remove_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

impl Session<'_> {
    /// Puts the repository's refs, and the objects the row lacks, in object storage.
    ///
    /// # Errors
    /// [`RemoteError`]: the row is as it was.
    pub async fn publish(self) -> Result<Published, RemoteError> {
        let Base::Read(base) = self.base else { return Ok(Published::Skipped) };
        let remote = self.remote;
        let path = remote.store.path(&self.name);
        let started = remote.clock.now();
        let (store, name) = (remote.store.clone(), self.name.clone());
        let refs = blocking(move || Ok(store.refs(&name)?)).await?;
        if refs.is_empty() {
            return Ok(Published::Unchanged);
        }
        if !self.repair
            && let Some(row) = base.as_ref().filter(|row| row.refs == refs)
        {
            let (row, path) = (row.clone(), path.clone());
            blocking(move || Ok(write_marker(&path, &row)?)).await?;
            return Ok(Published::Unchanged);
        }
        let compact = self.repair || base.as_ref().is_some_and(|row| remote.gathered(&row.packs));
        let out: PathBuf = path.join("mek-publish");
        let (dir, out_dir, new, old, pack_size) = (path.clone(), out.clone(), refs.clone(), base.clone(), remote.pack_size);
        let files = blocking(move || {
            remove_dir(&out_dir)?;
            std::fs::create_dir(&out_dir)?;
            let old_tips = old.as_ref().filter(|_| !compact).map_or_default(|row| tips(&row.refs));
            // One that is gone from here can't bound the walk: its objects are packed again.
            let have = transfer::present(&dir, &old_tips)?;
            Ok(transfer::pack(&dir, &tips(&new), &have, &out_dir, pack_size)?)
        })
        .await;
        let packed_ms = remote.since(started).as_millis();
        let uploading = remote.clock.now();
        let uploaded = match files {
            Ok(files) => remote.upload(&self.name, files).await,
            Err(error) => Err(error),
        };
        let _ = blocking(move || Ok(remove_dir(&out)?)).await;
        let uploaded = uploaded?;
        let upload_ms = remote.since(uploading).as_millis();
        let bytes = uploaded.iter().fold(0u64, |sum, p| sum.saturating_add(p.size));
        let expected = base.as_ref().map(|row| row.generation);
        let generation = expected.unwrap_or(0).checked_add(1).ok_or(ManifestError::Row("a generation"))?;
        let mut packs = base.filter(|_| !compact).map_or_default(|row| row.packs);
        for pack in uploaded {
            if !packs.contains(&pack) {
                packs.push(pack);
            }
        }
        let row = Row { generation, refs, packs };
        let swapping = remote.clock.now();
        let repository = self.name.full_name();
        let won = remote.manifest.swap(&repository, expected, &row).await?;
        let swap_ms = remote.since(swapping).as_millis();
        if !won {
            tracing::info!(repository, generation, "the git manifest changed meanwhile: fetching again");
            return Ok(Published::Lost);
        }
        let count = row.packs.len();
        blocking(move || Ok(write_marker(&path, &row)?)).await?;
        tracing::info!(
            repository,
            generation,
            compacted = compact,
            bytes,
            packs = count,
            pack_ms = packed_ms,
            upload_ms,
            swap_ms,
            total_ms = remote.since(started).as_millis(),
            "published the mirror to object storage"
        );
        Ok(Published::Stored { generation, bytes, packs: count })
    }
}

impl Remote {
    async fn upload(&self, name: &Name, files: Vec<PathBuf>) -> Result<Vec<Pack>, RemoteError> {
        let mut packs = Vec::with_capacity(files.len());
        for file in files {
            let (body, pack) = blocking(move || {
                let length = std::fs::metadata(&file)?.len();
                if length > MAX_PACK {
                    return Err(RemoteError::TooLarge(length));
                }
                let body = std::fs::read(&file)?;
                let size = u64::try_from(body.len()).map_err(|_| RemoteError::TooLarge(length))?;
                let pack = Pack { sha256: sha256(&body), size };
                Ok((Bytes::from(body), pack))
            })
            .await?;
            let key = key(name, &pack.sha256);
            if let Err(refused) = self.request("PUT", &key, Some(body)).await {
                // A locked bucket refuses to write an object again: one that is there, whole, is stored.
                let there = matches!(refused, RemoteError::Status { .. })
                    && self.request("GET", &key, None).await.is_ok_and(|got| sha256(&got) == pack.sha256);
                if !there {
                    return Err(refused);
                }
            }
            packs.push(pack);
        }
        Ok(packs)
    }
}

#[cfg(test)]
mod tests;
