//! The mirrors in object storage (docs/hosting.md, "The mirrors in object storage"): each repository's refs
//! and packs are kept outside the machine, packs in an S3-compatible bucket and the list in a [`Manifest`],
//! so the local repositories are a cache.
//!
//! **Publish**, after a fetch: pack what the row's packs don't have, upload each pack and its index under their
//! SHA-256, then swap the row. A pack is stored before a row names it. A writer whose row is stale loses the swap and
//! starts over: read the row, fetch, publish. Once [`COMPACT_AT`] small packs have gathered, the next publish
//! packs everything again. **Nothing is deleted**: a machine that read an older row can still be downloading its packs.
//!
//! **Hydrate**: download the row's packs and their indexes, check each one's length and SHA-256, build the
//! index of a pack whose own is missing or wrong, check that every object the refs reach is there, then move
//! the refs. A repository that wasn't there is built beside its
//! place and renamed into it whole, so a half-done hydration is never a mirror.
//!
//! A pack that is missing or wrong in the bucket fails the hydration, the caller fetches from its remote,
//! and that [`Session`]'s publish writes all new packs.

use crate::manifest::{Manifest, ManifestError, Pack, PackIndex, Row};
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
/// How long one pack's index may take to fetch or to store, sends again and all: without it the index is built, so a
/// stalled one isn't waited for as a pack is.
const INDEX_LIMIT: Duration = Duration::from_secs(10);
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

/// A pack index's key.
fn index_key(name: &Name, sha256: &str) -> String {
    format!("git/{}/{sha256}.idx", name.full_name())
}

/// Whether `bytes` are what `size` and `hash` say.
fn matches(bytes: &[u8], size: u64, hash: &str) -> bool {
    u64::try_from(bytes.len()).ok() == Some(size) && sha256(bytes) == hash
}

/// Whether `index` is a whole version 2 index of a repository whose object ids are `width` bytes: it ends with
/// its own checksum.
fn whole_index(index: &[u8], width: usize) -> bool {
    let algorithm = match width {
        20 => &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        32 => &ring::digest::SHA256,
        _ => return false,
    };
    let Some((body, own)) = index.len().checked_sub(width).and_then(|end| index.split_at_checked(end)) else { return false };
    index.starts_with(b"\xfftOc\0\0\0\x02") && ring::digest::digest(algorithm, body).as_ref() == own
}

/// Whether `index` is a whole index of `pack`: before its own checksum it names the pack's.
fn indexes(index: &[u8], pack: &[u8], width: usize) -> bool {
    let named = index.len().checked_sub(width).and_then(|end| index.get(end.checked_sub(width)?..end));
    let own = pack.len().checked_sub(width).and_then(|start| pack.get(start..));
    whole_index(index, width) && named.is_some() && named == own
}

/// The length of the object ids `refs` name, in bytes.
fn id_width(refs: &[Ref]) -> usize {
    refs.first().map_or(0, |r| r.object.len() / 2)
}

/// The bytes of the index mek stored for `pack`, if it is there and whole.
fn stored_index<'a>(row: &'a Row, pack: &Pack) -> Option<&'a PackIndex> {
    row.indexes.iter().find(|i| i.pack == pack.sha256)
}

/// Writes `index` as the index of the pack at `at`: whole or not at all.
fn write_index(at: &Path, index: &[u8]) -> std::io::Result<()> {
    let new = at.with_extension("idx.new");
    std::fs::write(&new, index)?;
    std::fs::rename(new, at.with_extension("idx"))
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
    /// Packs whose stored index was used, so that none was built.
    pub reused: usize,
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
    index_limit: Duration,
    /// One publish or hydration of a repository at a time.
    locks: Mutex<HashMap<Name, Arc<tokio::sync::Mutex<()>>>>,
    /// One index built at a time: it takes a core and memory, and repositories are filled side by side.
    indexing: tokio::sync::Semaphore,
}

/// The manifest's row before the fetch.
#[derive(Clone)]
enum Base {
    /// It couldn't be read: nothing is published.
    Unread,
    Read(Option<Row>),
}

/// How a downloaded pack got an index.
enum Placed {
    /// It had one.
    Before,
    /// The stored one.
    Stored,
    /// It needs one.
    Not,
}

/// Fails unless every object the row's refs reach is in the repository at `dir`.
async fn connected(dir: &Path, row: &Row) -> Result<(), RemoteError> {
    let (dir, refs) = (dir.to_path_buf(), row.refs.clone());
    blocking(move || transfer::connected(&dir, &tips(&refs)).map_err(RemoteError::Incomplete)).await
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
        Remote {
            store,
            bucket,
            transport,
            manifest,
            clock,
            pack_size: PACK_SIZE,
            compact_at: COMPACT_AT,
            index_limit: INDEX_LIMIT,
            locks: Mutex::default(),
            indexing: tokio::sync::Semaphore::new(1),
        }
    }

    /// Other sizes, for tests: packs cut at `pack_size`, a full repack at `compact_at` packs.
    #[must_use]
    pub fn with_limits(mut self, pack_size: u64, compact_at: usize) -> Remote {
        self.pack_size = pack_size;
        self.compact_at = compact_at;
        self
    }

    /// Another limit on an index's transfer, for tests.
    #[must_use]
    pub fn with_index_limit(mut self, limit: Duration) -> Remote {
        self.index_limit = limit;
        self
    }

    /// The local mirrors.
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// How many bytes of packs `name`'s row names: 0 without a row, or when it can't be read. What is
    /// filled first is chosen by it.
    pub async fn stored_bytes(&self, name: &Name) -> u64 {
        let row = self.manifest.read(&name.full_name()).await.ok().flatten();
        row.map_or(0, |row| row.packs.iter().fold(0u64, |sum, p| sum.saturating_add(p.size)))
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
            Ok(mut row) => {
                if let Some(row) = &mut row {
                    match self.hydrate(name, row).await {
                        Ok(Some((_, unused))) if !unused.is_empty() => {
                            // Forgotten in the row itself: this session may publish nothing, as the fill at boot
                            // does, and a later one stores what the row lacks.
                            row.indexes.retain(|i| !unused.contains(&i.pack));
                            if let Err(error) = self.manifest.set_indexes(&repository, row.generation, &row.indexes).await {
                                tracing::warn!(repository, %error, "couldn't forget the indexes that are no use");
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            repair = error.is_broken();
                            tracing::warn!(repository, %error, repair, "couldn't fill the mirror from object storage; its remote has it");
                        }
                    }
                }
                base = Base::Read(row);
            }
            Err(error) => tracing::warn!(repository, %error, "couldn't read the git manifest"),
        }
        Session { remote: self, name: name.clone(), _held: held, base, repair }
    }

    /// Fills `name`'s mirror from `row`: `None` when it has that row already, or the row has no refs. With what
    /// it did come the packs whose stored index couldn't be used.
    async fn hydrate(&self, name: &Name, row: &Row) -> Result<Option<(Hydrated, Vec<String>)>, RemoteError> {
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
        let unused = if live {
            filled?
        } else {
            let filled = match filled {
                Ok(unused) => {
                    blocking(move || {
                        // A repository with no ref: a first fetch that failed.
                        remove_dir(&path)?;
                        Ok(std::fs::rename(&dir, &path)?)
                    })
                    .await
                    .map(|()| unused)
                }
                Err(error) => Err(error),
            };
            if filled.is_err() {
                let _ = blocking(move || Ok(remove_dir(&staging)?)).await;
            }
            filled?
        };
        tracing::info!(
            repository = name.full_name(),
            generation = done.generation,
            cold = done.cold,
            packs = done.packs,
            bytes = done.bytes,
            indexes_reused = done.reused,
            download_ms = done.download.as_millis(),
            index_ms = done.index.as_millis(),
            check_ms = done.check.as_millis(),
            total_ms = self.since(started).as_millis(),
            "filled the mirror from object storage"
        );
        Ok(Some((done, unused)))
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
    /// whether it has every tip and which packs it took before. The packs whose stored index couldn't be used.
    async fn fill(
        &self,
        name: &Name,
        row: &Row,
        dir: &Path,
        have: Option<(bool, Vec<String>)>,
        done: &mut Hydrated,
    ) -> Result<Vec<String>, RemoteError> {
        let packs = dir.join("objects").join("pack");
        let (all, taken) = have.unwrap_or_default();
        let width = id_width(&row.refs);
        let (mut unused, mut reused) = (Vec::new(), Vec::new());
        for pack in row.packs.iter().filter(|p| !all && !taken.contains(&p.sha256)) {
            let asked = self.clock.now();
            let key = key(name, &pack.sha256);
            // Side by side: a small pack's index costs no round trip of its own.
            let index = async {
                match stored_index(row, pack) {
                    Some(stored) => self.index_of(name, stored).await,
                    None => None,
                }
            };
            let (body, index) = tokio::join!(self.request("GET", &key, None), index);
            let body = body?;
            done.download = done.download.saturating_add(self.since(asked));
            let got = self.clock.now();
            let (pack, packs, key, recorded) = (pack.clone(), packs.clone(), key, stored_index(row, pack).is_some());
            let (length, sha) = (pack.size, pack.sha256.clone());
            let (at, placed) = blocking(move || {
                if !matches(&body, pack.size, &pack.sha256) {
                    return Err(RemoteError::Corrupt(key));
                }
                std::fs::create_dir_all(&packs)?;
                let at = packs.join(format!("pack-{}.pack", pack.sha256));
                // An index beside it means git has read it already.
                if at.with_extension("idx").is_file() {
                    return Ok((at, Placed::Before));
                }
                std::fs::write(&at, &body)?;
                match index.filter(|index| indexes(index, &body, width)) {
                    Some(index) => {
                        write_index(&at, &index)?;
                        Ok((at, Placed::Stored))
                    }
                    None => Ok((at, Placed::Not)),
                }
            })
            .await?;
            match placed {
                Placed::Before => {}
                Placed::Stored => {
                    done.reused = done.reused.saturating_add(1);
                    reused.push((sha, at));
                }
                Placed::Not => {
                    if recorded {
                        tracing::warn!(repository = name.full_name(), pack = sha, "a pack's stored index is no use: building it");
                        unused.push(sha);
                    }
                    self.build_index(dir, at).await?;
                }
            }
            done.index = done.index.saturating_add(self.since(got));
            done.packs = done.packs.saturating_add(1);
            done.bytes = done.bytes.saturating_add(length);
        }
        let checking = self.clock.now();
        if let Err(error) = connected(dir, row).await {
            if reused.is_empty() {
                return Err(error);
            }
            // An index that passed its checks and is still wrong: build them all.
            tracing::warn!(repository = name.full_name(), %error, "the stored indexes don't serve the mirror: building them");
            done.reused = 0;
            for (sha, at) in reused {
                unused.push(sha);
                std::fs::remove_file(at.with_extension("idx"))?;
                self.build_index(dir, at).await?;
            }
            connected(dir, row).await?;
        }
        let (row, dir) = (row.clone(), dir.to_path_buf());
        blocking(move || {
            transfer::set_refs(&dir, &row.refs)?;
            Ok(write_marker(&dir, &row)?)
        })
        .await?;
        done.check = self.since(checking);
        Ok(unused)
    }

    /// A stored index, if it can be had whole: without it the pack is indexed here.
    async fn index_of(&self, name: &Name, stored: &PackIndex) -> Option<Bytes> {
        let key = index_key(name, &stored.sha256);
        match self.limited("GET", &key, self.request("GET", &key, None)).await {
            Ok(body) => Some(body).filter(|body| matches(body, stored.size, &stored.sha256)),
            Err(error) => {
                tracing::warn!(%error, "couldn't get a pack's index");
                None
            }
        }
    }

    /// `work` on a pack's index, given up after the index's limit.
    async fn limited<T>(
        &self,
        what: &'static str,
        key: &str,
        work: impl Future<Output = Result<T, RemoteError>>,
    ) -> Result<T, RemoteError> {
        tokio::time::timeout(self.index_limit, work)
            .await
            .unwrap_or_else(|elapsed| Err(RemoteError::Request { what, key: key.to_owned(), why: elapsed.to_string() }))
    }

    /// Builds the index of the pack at `at`, and removes a pack git can't read.
    async fn build_index(&self, dir: &Path, at: PathBuf) -> Result<(), RemoteError> {
        // Never closed.
        let _one = self.indexing.acquire().await.map_err(|e| std::io::Error::other(e.to_string()))?;
        let dir = dir.to_path_buf();
        blocking(move || {
            transfer::index(&dir, &at).map_err(|error| {
                let _ = std::fs::remove_file(&at);
                RemoteError::Incomplete(error)
            })
        })
        .await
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
            let (marked, path) = (row.clone(), path.clone());
            blocking(move || Ok(write_marker(&path, &marked)?)).await?;
            remote.store_missing_indexes(&self.name, row).await;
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
            Ok(files) => remote.upload(&self.name, files, id_width(&refs)).await,
            Err(error) => Err(error),
        };
        let _ = blocking(move || Ok(remove_dir(&out)?)).await;
        let uploaded = uploaded?;
        let upload_ms = remote.since(uploading).as_millis();
        let bytes = uploaded.iter().fold(0u64, |sum, (p, _)| sum.saturating_add(p.size));
        let expected = base.as_ref().map(|row| row.generation);
        let generation = expected.unwrap_or(0).checked_add(1).ok_or(ManifestError::Row("a generation"))?;
        let kept = base.filter(|_| !compact);
        let mut indexed = match &kept {
            Some(row) => remote.upload_local_indexes(&self.name, row).await,
            None => Vec::new(),
        };
        let mut packs = kept.map_or_default(|row| {
            indexed.extend(row.indexes);
            row.packs
        });
        for (pack, index) in uploaded {
            indexed.retain(|i| index.is_none() || i.pack != pack.sha256);
            indexed.extend(index);
            if !packs.contains(&pack) {
                packs.push(pack);
            }
        }
        indexed.retain(|i| packs.iter().any(|p| p.sha256 == i.pack));
        let row = Row { generation, refs, packs, indexes: indexed };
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
    async fn upload(&self, name: &Name, files: Vec<PathBuf>, width: usize) -> Result<Vec<(Pack, Option<PackIndex>)>, RemoteError> {
        let mut packs = Vec::with_capacity(files.len());
        for file in files {
            let index = file.with_extension("idx");
            let (body, sha256, size) = read_object(file).await?;
            let at = key(name, &sha256);
            let (stored, index) = tokio::join!(self.put(&at, body, &sha256), self.upload_index(name, &sha256, index, width));
            stored?;
            packs.push((Pack { sha256, size }, index));
        }
        Ok(packs)
    }

    /// Stores the index at `file` of the pack `pack`. A failure only costs the next fill its building.
    async fn upload_index(&self, name: &Name, pack: &str, file: PathBuf, width: usize) -> Option<PackIndex> {
        let stored = async {
            let (body, sha256, size) = read_object(file).await?;
            let key = index_key(name, &sha256);
            if !whole_index(&body, width) {
                return Err(RemoteError::Corrupt(key));
            }
            self.limited("PUT", &key, self.put(&key, body, &sha256)).await?;
            Ok::<_, RemoteError>(PackIndex { pack: pack.to_owned(), sha256, size })
        };
        stored.await.inspect_err(|error| tracing::warn!(repository = name.full_name(), %error, "couldn't store a pack's index")).ok()
    }

    /// Stores the indexes that `row` lacks and this mirror has: of packs it filled itself from.
    async fn upload_local_indexes(&self, name: &Name, row: &Row) -> Vec<PackIndex> {
        let dir = self.store.path(name).join("objects").join("pack");
        let mut stored = Vec::new();
        for pack in row.packs.iter().filter(|p| stored_index(row, p).is_none()) {
            let file = dir.join(format!("pack-{}.idx", pack.sha256));
            if file.is_file() {
                stored.extend(self.upload_index(name, &pack.sha256, file, id_width(&row.refs)).await);
            }
        }
        stored
    }

    /// Records in `row`, which stays at its generation, the indexes it lacks and this mirror has.
    async fn store_missing_indexes(&self, name: &Name, row: &Row) {
        let mut indexes = self.upload_local_indexes(name, row).await;
        if indexes.is_empty() {
            return;
        }
        let (repository, count) = (name.full_name(), indexes.len());
        indexes.extend(row.indexes.iter().cloned());
        match self.manifest.set_indexes(&repository, row.generation, &indexes).await {
            Ok(true) => tracing::info!(repository, count, "stored the indexes of the mirror's packs"),
            Ok(false) => {}
            Err(error) => tracing::warn!(repository, %error, "couldn't record the packs' indexes"),
        }
    }

    /// Stores `body`, whose SHA-256 is `hash`, at `key`.
    async fn put(&self, key: &str, body: Bytes, hash: &str) -> Result<(), RemoteError> {
        if let Err(refused) = self.request("PUT", key, Some(body)).await {
            // A locked bucket refuses to write an object again: one that is there, whole, is stored.
            let there =
                matches!(refused, RemoteError::Status { .. }) && self.request("GET", key, None).await.is_ok_and(|got| sha256(&got) == hash);
            if !there {
                return Err(refused);
            }
        }
        Ok(())
    }
}

/// A file to store: its bytes, their SHA-256 and their length.
async fn read_object(file: PathBuf) -> Result<(Bytes, String, u64), RemoteError> {
    blocking(move || {
        let length = std::fs::metadata(&file)?.len();
        if length > MAX_PACK {
            return Err(RemoteError::TooLarge(length));
        }
        let body = std::fs::read(&file)?;
        let size = u64::try_from(body.len()).map_err(|_| RemoteError::TooLarge(length))?;
        let hash = sha256(&body);
        Ok((Bytes::from(body), hash, size))
    })
    .await
}

#[cfg(test)]
mod tests;
