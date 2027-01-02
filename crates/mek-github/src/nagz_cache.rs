//! What nagz found in files it has linted, kept for a repository's next `nagz()`: a file whose bytes, lint levels and
//! nagz are the same isn't parsed again. nagz keys each entry by all of that, so an old cache only misses.
//!
//! It is a cache: whatever goes wrong with it, nagz parses every file, and its answer is the same. The last one of each
//! repository is in memory, and in the fetch cache's bucket when there is one, so that it outlives a deploy.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use mek_client::s3::Bucket;
use mek_core::clock::{SharedClock, lock};
use mek_core::span;
use mek_git::remote::Transport;

/// What every cache's key starts with. No machine gets a URL of one.
const PREFIX: &str = "nagz/";

/// The largest cache kept. mek's own, of 497 files, takes 0.3 MiB. Entries of files that changed since stay in it, so one
/// that outgrows this is dropped whole, and the next lint starts it again.
pub(crate) const MAX_CACHE: usize = 2 << 20;

/// How long a lint waits for the bucket: about what it takes to parse the files again.
const WITHIN: Duration = Duration::from_secs(1);

/// How long storing one may take: nobody waits for it.
const STORE_WITHIN: Duration = Duration::from_secs(10);

/// How long a signed URL lives.
const EXPIRY: Duration = Duration::from_mins(15);

/// Each repository's cache.
#[derive(Default)]
pub struct NagzCache {
    memory: Mutex<BTreeMap<String, Bytes>>,
    remote: Option<Remote>,
}

struct Remote {
    bucket: Bucket,
    transport: Arc<dyn Transport>,
    clock: SharedClock,
}

impl NagzCache {
    /// In memory, and in `bucket` through `transport`.
    #[must_use]
    pub fn new(bucket: Bucket, transport: Arc<dyn Transport>, clock: SharedClock) -> NagzCache {
        NagzCache { memory: Mutex::default(), remote: Some(Remote { bucket, transport, clock }) }
    }

    /// As [`NagzCache::new`], over HTTPS.
    ///
    /// # Errors
    /// If TLS can't be set up.
    pub fn over_https(bucket: Bucket, clock: SharedClock) -> Result<NagzCache, mek_client::Error> {
        let options = mek_client::ClientOptions { max_body: Some(MAX_CACHE), http1_only: true, ..mek_client::ClientOptions::default() };
        Ok(NagzCache::new(bucket, Arc::new(mek_client::HttpClient::new(options)?), clock))
    }

    /// The cache of `repository`; empty when there is none, or the bucket doesn't give it in time.
    pub(crate) async fn get(&self, repository: &str) -> Bytes {
        let kept = lock(&self.memory).get(repository).cloned();
        if let Some(kept) = kept {
            return kept;
        }
        let Some(remote) = &self.remote else { return Bytes::new() };
        match span::traced("nagz.cache", remote.send("GET", repository, None, WITHIN)).await {
            Ok((200, bytes)) if bytes.len() <= MAX_CACHE => {
                // One that a lint stored meanwhile is newer.
                lock(&self.memory).entry(repository.to_owned()).or_insert(bytes).clone()
            }
            Ok((200 | 404, _)) => Bytes::new(),
            Ok((status, _)) => {
                tracing::warn!(repository, status, "couldn't read nagz's cache: every file is parsed");
                Bytes::new()
            }
            Err(error) => {
                tracing::warn!(repository, %error, "couldn't read nagz's cache: every file is parsed");
                Bytes::new()
            }
        }
    }

    /// Keeps `cache` for `repository`'s next lint, unless it is still what it `was`, and stores it beside what goes on.
    pub(crate) fn keep(self: &Arc<Self>, repository: &str, was: &Bytes, cache: Vec<u8>) {
        if cache == *was {
            return;
        }
        let repository = repository.to_owned();
        // An empty one in its place, also in the bucket, or the next start would take the old one again.
        let cache = if cache.len() > MAX_CACHE { Bytes::new() } else { Bytes::from(cache) };
        lock(&self.memory).insert(repository.clone(), cache.clone());
        if self.remote.is_none() {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let Some(remote) = &this.remote else { return };
            match remote.send("PUT", &repository, Some(cache), STORE_WITHIN).await {
                Ok((200..=299, _)) => {}
                Ok((status, _)) => tracing::warn!(repository, status, "couldn't store nagz's cache: it is kept until mek stops"),
                Err(error) => tracing::warn!(repository, %error, "couldn't store nagz's cache: it is kept until mek stops"),
            }
        });
    }
}

/// Where `repository`'s cache is. The linked nagz's commit is in it: nagz's own keys have only its version, which two commits
/// that find different things can share.
fn key(repository: &str) -> String {
    let commit = crate::nagz::NAGZ.rsplit(' ').next().unwrap_or_default();
    format!("{PREFIX}{commit}/{repository}")
}

impl Remote {
    async fn send(&self, method: &'static str, repository: &str, body: Option<Bytes>, within: Duration) -> Result<(u16, Bytes), String> {
        let url = self.bucket.presign(method, &key(repository), self.clock.unix(), EXPIRY);
        tokio::time::timeout(within, self.transport.send(method, &url, body))
            .await
            .unwrap_or_else(|_| Err(format!("no answer in {within:?}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_core::clock::Fake;
    use mek_git::fake::{FakeS3, Fault};

    struct World {
        clock: Arc<Fake>,
        s3: Arc<FakeS3>,
    }

    impl World {
        fn new() -> World {
            let clock = Arc::new(Fake::at_unix(1_798_761_600));
            World { s3: Arc::new(FakeS3::new(clock.clone())), clock }
        }

        /// A mek that has just started.
        fn start(&self) -> Arc<NagzCache> {
            Arc::new(NagzCache::new(self.s3.bucket(), self.s3.clone(), self.clock.clone()))
        }
    }

    /// Lets what was spawned run: the fake bucket answers at once.
    async fn stored(s3: &FakeS3, puts: usize) {
        while s3.requests().iter().filter(|(method, _)| *method == "PUT").count() < puts {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn a_cache_outlives_the_mek_that_made_it() {
        let world = World::new();
        let old = world.start();
        assert!(old.get("o/r").await.is_empty(), "none yet");
        old.keep("o/r", &Bytes::new(), b"kept".to_vec());
        assert_eq!(&old.get("o/r").await[..], b"kept");
        stored(&world.s3, 1).await;
        let new = world.start();
        assert_eq!(&new.get("o/r").await[..], b"kept");
        assert!(new.get("o/other").await.is_empty(), "each repository has its own");
        let commit = crate::nagz::NAGZ.split(' ').nth(2).expect("a commit");
        assert_eq!(world.s3.keys(), [format!("nagz/{commit}/o/r")], "another nagz starts with none");
        let asked = world.s3.requests().len();
        assert_eq!(&new.get("o/r").await[..], b"kept");
        new.keep("o/r", &Bytes::from_static(b"kept"), b"kept".to_vec());
        tokio::task::yield_now().await;
        assert_eq!(world.s3.requests().len(), asked, "once read it is in memory, and the same one isn't stored again");
    }

    #[tokio::test]
    async fn a_bucket_that_fails_is_an_empty_cache_and_is_asked_again() {
        let world = World::new();
        world.s3.set(&key("o/r"), Some(Bytes::from_static(b"kept")));
        world.s3.fail("GET", Fault::Cut, 1);
        world.s3.fail("GET", Fault::Status(503), 1);
        let cache = world.start();
        assert!(cache.get("o/r").await.is_empty());
        assert!(cache.get("o/r").await.is_empty());
        assert_eq!(&cache.get("o/r").await[..], b"kept");
        world.s3.fail("PUT", Fault::Cut, 1);
        cache.keep("o/r", &Bytes::new(), b"more".to_vec());
        stored(&world.s3, 1).await;
        assert_eq!(&cache.get("o/r").await[..], b"more", "still in memory");
    }

    #[tokio::test]
    async fn a_cache_that_outgrew_its_size_starts_again() {
        let world = World::new();
        let cache = world.start();
        cache.keep("o/r", &Bytes::new(), vec![b' '; MAX_CACHE]);
        assert_eq!(cache.get("o/r").await.len(), MAX_CACHE);
        stored(&world.s3, 1).await;
        cache.keep("o/r", &Bytes::new(), vec![b' '; MAX_CACHE + 1]);
        assert!(cache.get("o/r").await.is_empty());
        stored(&world.s3, 2).await;
        assert!(world.start().get("o/r").await.is_empty(), "nor does the next mek take the old one");
    }
}
