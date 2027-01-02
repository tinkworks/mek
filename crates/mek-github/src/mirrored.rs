//! A run's files from mek's own git mirror (#217) instead of GitHub's API: one fetch of the commits a
//! pull request adds, then a tree, a diff and every file a function reads from local git, whatever the
//! repository's size. A repository with 1,800 Rust files (40 MB) is one `git cat-file --batch` here, where
//! the API took one round trip per file.
//!
//! Anything the mirror can't answer falls back to the API in the caller, so a mirror that is missing or
//! broken costs time, never an answer.

use crate::api::{File, Sha};
use crate::trees::{Listing, Tree, TreeEntry, Trees};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// What a run that the mirror failed says on its check.
const FAILED_READ: &str = "mek's git mirror failed a read, so this run asked GitHub's API instead.";

/// How long the reads of one call may take together while it has its turn to parse (`turns.rs`).
const READING: Duration = Duration::from_secs(30);

/// A repository's mirror, with one reader shared by the run's calls.
#[derive(Clone)]
pub(crate) struct Mirror {
    store: Arc<mek_git::Store>,
    name: mek_git::Name,
    reader: Arc<Mutex<Option<mek_git::Reader>>>,
    /// Whether a read that the API then answers failed.
    failed: Arc<AtomicBool>,
}

impl Mirror {
    pub(crate) fn new(store: Arc<mek_git::Store>, name: mek_git::Name) -> Mirror {
        Mirror { store, name, reader: Arc::new(Mutex::new(None)), failed: Arc::default() }
    }

    /// What to say of a run that a failed read sent to GitHub's API; `None` when none did.
    pub(crate) fn fell_back(&self) -> Option<&'static str> {
        self.failed.load(Ordering::Relaxed).then_some(FAILED_READ)
    }

    /// Notes a failed `read`: its caller asks the API.
    fn noted<T>(&self, read: Result<T, mek_git::Error>) -> Result<T, mek_git::Error> {
        // What is over a limit is no failure, and the API isn't asked for it.
        let over = |error: &mek_git::Error| matches!(error, mek_git::Error::TooMany { .. } | mek_git::Error::TooMuch { .. });
        if read.as_ref().is_err_and(|error| !over(error)) {
            self.failed.store(true, Ordering::Relaxed);
        }
        read
    }

    /// The tree of `at` in `repository`, this mirror's, from `trees` or else listed here.
    pub(crate) async fn tree(&self, trees: &Arc<Trees>, repository: &str, at: &Sha) -> Result<Tree, mek_git::Error> {
        let (this, trees, repository, at) = (self.clone(), Arc::clone(trees), repository.to_owned(), at.as_str().to_owned());
        blocking(move || trees.listed(&this, &repository, &at)).await
    }

    /// Every file of `at`'s tree, as [`crate::api::InstallationApi::tree_entries`] lists them. Blocks.
    pub(crate) fn list(&self, at: &str) -> Result<Listing, mek_git::Error> {
        let mut listing = Listing::default();
        self.noted(self.store.each_file(&self.name, at, |entry| {
            if let ("blob" | "commit", Some(kind)) = (entry.kind.as_str(), mek_runs::Kind::from_mode(&entry.mode)) {
                listing.push(TreeEntry { path: &entry.path, kind, sha: &entry.object });
            }
        }))?;
        Ok(listing)
    }

    /// What `head` changed since it met `base`, as [`crate::api::InstallationApi::changed_files`] lists it.
    pub(crate) async fn changed(&self, base: &Sha, head: &Sha) -> Result<Vec<String>, mek_git::Error> {
        let (store, name) = (self.store.clone(), self.name.clone());
        let (base, head) = (base.as_str().to_owned(), head.as_str().to_owned());
        self.noted(blocking(move || store.changed(&name, &base, &head)).await)
    }

    /// The file at `path` in `at`, if it has at most `max` bytes.
    pub(crate) async fn file(&self, at: &Sha, path: &str, max: usize) -> Result<File, mek_git::Error> {
        let (this, at, path) = (self.clone(), at.as_str().to_owned(), path.to_owned());
        let blob = self.noted(blocking(move || this.read(&at, &path, max)).await)?;
        Ok(match blob {
            mek_git::Blob::Missing => File::Missing,
            mek_git::Blob::TooLarge(_) => File::TooLarge,
            mek_git::Blob::Bytes(bytes) => File::Bytes(bytes.into()),
        })
    }

    /// [`Mirror::file`] for a thread that may block: the run's one reader, started on first use and again
    /// after it failed.
    pub(crate) fn read(&self, at: &str, path: &str, max: usize) -> Result<mek_git::Blob, mek_git::Error> {
        self.noted(self.read_once(at, path, max))
    }

    fn read_once(&self, at: &str, path: &str, max: usize) -> Result<mek_git::Blob, mek_git::Error> {
        let mut reader = mek_core::clock::lock(&self.reader);
        if reader.is_none() {
            *reader = Some(self.store.reader(&self.name)?);
        }
        let Some(open) = reader.as_mut() else { return Err(mek_git::Error::Read("no reader".to_owned())) };
        let read = open.read(at, path, max);
        if matches!(read, Err(mek_git::Error::Read(_))) {
            *reader = None;
        }
        read
    }

    /// The blobs named by `ids`, in order, each if it has at most `max` bytes: one pipelined pass of the same
    /// reader, with no round trip per file. An error once they are over `total` together. Blocks: call it from a blocking
    /// thread.
    pub(crate) fn blobs(&self, ids: &[&str], max: usize, total: usize) -> Result<Vec<mek_git::Blob>, mek_git::Error> {
        let mut reader = mek_core::clock::lock(&self.reader);
        if reader.is_none() {
            *reader = Some(self.store.reader(&self.name)?);
        }
        let Some(open) = reader.as_mut() else { return Err(mek_git::Error::Read("no reader".to_owned())) };
        let read = open.read_many(ids, max, total);
        if matches!(read, Err(mek_git::Error::Read(_) | mek_git::Error::TooMuch { .. })) {
            *reader = None;
        }
        read
    }

    /// The reads of a call that has its turn to parse. Blocks.
    pub(crate) fn reading(&self) -> Result<Reading, mek_git::Error> {
        let mut reader = self.store.reader(&self.name)?;
        let stopper = reader.stopper();
        Reading::of(READING, move |ids, max, total| reader.read_many(ids, max, total), move || stopper.stop())
    }
}

type Blobs = Result<Vec<mek_git::Blob>, mek_git::Error>;

/// The reads of a call that has its turn to parse. They have a git of their own, on a thread of its own, so that neither
/// a read that doesn't end nor another call's keeps the turn: past the time they have, the caller goes on without them.
pub(crate) struct Reading {
    ask: mpsc::Sender<(Vec<String>, usize, usize)>,
    answers: mpsc::Receiver<Blobs>,
    /// What is left of the time for all its reads.
    left: Duration,
    stop: Box<dyn Fn() + Send>,
}

impl Reading {
    fn of(
        left: Duration,
        mut read: impl FnMut(&[&str], usize, usize) -> Blobs + Send + 'static,
        stop: impl Fn() + Send + 'static,
    ) -> Result<Reading, mek_git::Error> {
        let (ask, asked) = mpsc::channel::<(Vec<String>, usize, usize)>();
        let (answer, answers) = mpsc::channel();
        // Not tokio's blocking threads: at shutdown it waits for those, and this one may not end.
        let work = move || {
            for (ids, max, total) in asked {
                let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
                if answer.send(read(&ids, max, total)).is_err() {
                    break;
                }
            }
        };
        let started = std::thread::Builder::new().name("mirror-read".to_owned()).spawn(work);
        started.map_err(|source| mek_git::Error::Start { what: "a thread for cat-file", source })?;
        Ok(Reading { ask, answers, left, stop: Box::new(stop) })
    }

    /// As [`Mirror::blobs`], within the time that is left. Blocks.
    pub(crate) fn blobs(&mut self, ids: &[&str], max: usize, total: usize) -> Blobs {
        let began = Instant::now();
        let stopped = || mek_git::Error::Read("the mirror's reader stopped".to_owned());
        self.ask.send((ids.iter().map(|id| (*id).to_owned()).collect(), max, total)).map_err(|_| stopped())?;
        let read = self.answers.recv_timeout(self.left);
        self.left = self.left.saturating_sub(began.elapsed());
        read.unwrap_or_else(|error| match error {
            mpsc::RecvTimeoutError::Disconnected => Err(stopped()),
            mpsc::RecvTimeoutError::Timeout => {
                tracing::warn!("the mirror's reads for a parse took too long: they are stopped");
                self.left = Duration::ZERO;
                (self.stop)();
                Err(mek_git::Error::Read("it took too long".to_owned()))
            }
        })
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, mek_git::Error> + Send + 'static) -> Result<T, mek_git::Error> {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|_| Err(mek_git::Error::Read("the mirror's reader stopped".to_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The caller goes on though the read never ends, and so does a later read.
    #[test]
    fn a_read_that_does_not_end_is_given_up() {
        let (end, ended) = mpsc::channel::<()>();
        let (stop, stopped) = mpsc::channel();
        let read = move |_: &[&str], _: usize, _: usize| -> Blobs {
            let _ = ended.recv();
            Ok(Vec::new())
        };
        let stops = move || stop.send(()).expect("the test listens");
        let mut reading = Reading::of(Duration::from_millis(1), read, stops).expect("a thread");
        for _ in 0..2 {
            let error = reading.blobs(&["ab"], 1, 1).expect_err("no time left");
            assert!(error.to_string().contains("too long"), "{error}");
            assert!(stopped.try_recv().is_ok(), "its git is stopped");
        }
        drop(end);
    }

    #[test]
    fn reads_within_their_time_are_answered_in_order() {
        let read = |ids: &[&str], max: usize, _: usize| -> Blobs { Ok(vec![mek_git::Blob::Bytes(format!("{ids:?} {max}").into_bytes())]) };
        let mut reading = Reading::of(Duration::from_mins(1), read, || ()).expect("a thread");
        for id in ["a", "b"] {
            let blobs = reading.blobs(&[id], 7, 7).expect("read");
            assert_eq!(blobs, [mek_git::Blob::Bytes(format!("[{id:?}] 7").into_bytes())]);
        }
    }

    /// Only a read that sends its caller to the API is a fallback.
    #[tokio::test]
    async fn a_failed_read_is_noted_by_every_clone() {
        let scratch = mek_testkit::Scratch::new("mirrored-fell-back");
        let name = mek_git::Name::parse("o/r").expect("a name");
        let mirror = Mirror::new(Arc::new(mek_git::Store::new(scratch.join("git"))), name);
        let run = mirror.clone();
        assert_eq!(run.fell_back(), None);
        let at = Sha::of(&mek_runs::Commit::new(&"ab".repeat(20)).expect("a commit"));
        run.tree(&Arc::default(), "o/r", &at).await.expect_err("no mirror");
        assert_eq!(mirror.fell_back(), Some(FAILED_READ));
    }
}
