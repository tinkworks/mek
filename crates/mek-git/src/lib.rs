//! The git data mek keeps (#51, #183): one bare repository per repository under a root directory,
//! `<root>/<owner>/<name>.git`, brought up to date by fetching every branch and tag from its remote.
//!
//! The owner decided on 2026-12-18 (#184) that git data starts as bare repositories on a Fly volume,
//! served by `git` itself, so this runs the `git` binary. One process per fetch, never per file.
//!
//! **Every millisecond is attributed.** [`Fetched`] says how long each step took (creating the
//! repository, the fetch, reading the refs), measured on the [`Clock`] mek is given, so a slow mirror
//! shows where its time went.
//!
//! **The token stays out of sight.** It reaches git only through its environment, as an HTTP header
//! that git doesn't print, never in a URL, an argument or an error; [`Token`] has no readable `Debug`.
//!
//! **Object storage** ([`remote`]). The mirrors' refs and packs are also kept outside the machine, so a
//! machine without the volume fills its mirrors from there: packs in an S3-compatible bucket, refs and the
//! pack list in [`manifest`]. The local repositories are then a cache.
//!
//! **Reading for a person** ([`browse`]): refs, one directory, one file and a page of commits, each with a
//! deadline and a cap on what git may print.
//!
//! **Work that isn't pushed** ([`overlay`]): its commits are made beside a mirror, never in it.
//!
//! **Whether a mirror is current** ([`status`]): every [`Store::fetch`] records how it ended, beside the pushes mek
//! was told of.
//!
//! **One writer per repository.** Two fetches into the same repository at once can fail on git's ref
//! locks; the caller runs one at a time per repository, as mek's worker does.
#![deny(clippy::arithmetic_side_effects)]

pub mod browse;
pub mod manifest;
pub mod overlay;
pub mod remote;
pub mod serve;
pub mod status;
mod transfer;

#[cfg(any(test, feature = "fake"))]
pub mod fake;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mek_core::clock::{Clock, lock};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What is fetched: every branch and every tag, as they are on the remote. A ref the remote deleted
/// is deleted here too (`--prune`), and a force push is followed (`+`).
pub const REFSPECS: &[&str] = &["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"];

/// GitHub's longest owner name.
const MAX_OWNER: usize = 39;
/// GitHub's longest repository name.
const MAX_REPO: usize = 100;

/// A repository's `owner/name`, checked so that it names exactly one directory under the root.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Name {
    owner: String,
    repo: String,
}

impl Name {
    /// Reads `owner/name` as GitHub writes it: ASCII letters, digits, `-`, `_` and `.`, neither part
    /// empty nor starting with `.`, within GitHub's lengths. Anything else, `..` or a `/` too many
    /// included, is `None`.
    #[must_use]
    pub fn parse(full_name: &str) -> Option<Name> {
        let (owner, repo) = full_name.split_once('/')?;
        let part = |text: &str, max: usize| {
            !text.is_empty()
                && text.len() <= max
                && !text.starts_with('.')
                && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        };
        (part(owner, MAX_OWNER) && part(repo, MAX_REPO)).then(|| Name { owner: owner.to_owned(), repo: repo.to_owned() })
    }

    /// `owner/name`.
    #[must_use]
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    /// The repository's place under a root: `<owner>/<name>.git`.
    fn relative(&self) -> PathBuf {
        Path::new(&self.owner).join(format!("{}.git", self.repo))
    }
}

/// A token that may read the remote, such as a GitHub App installation token.
pub struct Token(String);

impl Token {
    /// Wraps a token.
    #[must_use]
    pub fn new(token: String) -> Token {
        Token(token)
    }

    /// The header git sends with every request: GitHub takes an installation token as the password of
    /// the user `x-access-token`.
    fn header(&self) -> String {
        format!("Authorization: Basic {}", STANDARD.encode(format!("x-access-token:{}", self.0)))
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

/// What went wrong. No variant quotes the token or the remote's URL, which can carry credentials.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// `git` couldn't be started.
    #[error("starting git for {what}: {source}")]
    Start {
        /// The step.
        what: &'static str,
        /// Why.
        source: std::io::Error,
    },
    /// `git` ended badly. `stderr` is git's own message, with the token never in it: git gets it as a
    /// header, which it doesn't print.
    #[error("git {what} failed ({status}): {stderr}")]
    Git {
        /// The step.
        what: &'static str,
        /// git's exit status.
        status: String,
        /// The end of what git wrote to stderr.
        stderr: String,
    },
    /// The repository's directory couldn't be made.
    #[error("creating {path}: {source}")]
    Dir {
        /// The directory.
        path: PathBuf,
        /// Why.
        source: std::io::Error,
    },
    /// `git for-each-ref` printed a line that isn't `<object> <ref>`.
    #[error("reading the refs: unexpected line {0:?}")]
    Refs(String),
    /// An object id that isn't hex, or a path git's batch protocol can't carry.
    #[error("not an object id or a path git reads: {0}")]
    Id(String),
    /// `git cat-file --batch` stopped, or answered what it never answers.
    #[error("reading a file: {0}")]
    Read(String),
    /// A listing was stopped: it is longer than this reads.
    #[error("the tree has more than {files} files, or their names more than {} MiB", .bytes >> 20)]
    TooMany {
        /// The most files.
        files: usize,
        /// The most bytes of git's output.
        bytes: usize,
    },
    /// A batch of reads was stopped: the blobs are longer together than its caller takes.
    #[error("the files are over {} MiB together", .bytes >> 20)]
    TooMuch {
        /// The most bytes.
        bytes: usize,
    },
}

/// The most that one listing may have.
#[derive(Clone, Copy)]
struct Most {
    files: usize,
    bytes: usize,
}

/// As many files as GitHub's API lists at most. The largest repository mek reads has 47,195, in 5.4 MiB of output
/// (`git ls-tree -r -z | wc -c`, 2027-01-01). A listing at this limit takes some 20 MB here.
const MOST: Most = Most { files: 100_000, bytes: 12 << 20 };

/// How long git may take for one listing.
const LISTING: Duration = Duration::from_mins(1);

/// A ref and the object it names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ref {
    /// The full name, such as `refs/heads/main`.
    pub name: String,
    /// The object id, in hex.
    pub object: String,
}

/// What a fetch did, and how long each step took.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fetched {
    /// Whether the bare repository was created by this fetch.
    pub created: bool,
    /// Creating the repository, zero when it was there.
    pub init: Duration,
    /// The fetch itself: negotiation, the pack and the ref updates.
    pub fetch: Duration,
    /// Reading the refs afterwards.
    pub refs: Duration,
    /// Every branch and tag after the fetch, sorted by name.
    pub after: Vec<Ref>,
}

impl Fetched {
    /// The whole fetch, the sum of its steps.
    #[must_use]
    pub fn total(&self) -> Duration {
        self.init.saturating_add(self.fetch).saturating_add(self.refs)
    }
}

/// The bare repositories under one root.
#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
    watch: status::Watch,
}

impl Store {
    /// The repositories under `root`, which mek's settings name (a Fly volume in production).
    #[must_use]
    pub fn new(root: PathBuf) -> Store {
        Store { root, watch: status::Watch::default() }
    }

    /// What is known of the mirrors, shared by this store's clones.
    #[must_use]
    pub fn watch(&self) -> &status::Watch {
        &self.watch
    }

    /// Where `name`'s bare repository is, whether or not it exists yet.
    #[must_use]
    pub fn path(&self, name: &Name) -> PathBuf {
        self.root.join(name.relative())
    }

    /// Where a repository that isn't here is filled from object storage before it takes its place. No
    /// [`Name`] is it: a part never starts with `.`.
    fn staging(&self, name: &Name) -> PathBuf {
        self.root.join(&name.owner).join(format!(".hydrating-{}.git", name.repo))
    }

    /// Brings `name`'s repository up to date with `remote`, creating it first if there is none. Blocks
    /// for as long as git takes: call it off the async runtime. How it ended goes in [`Store::watch`], and a disk
    /// that is [`status::DISK_WARNING`] percent full is logged as a warning.
    ///
    /// # Errors
    /// [`Error`]: git couldn't run or failed, or the directory couldn't be made. A fetch that failed
    /// leaves the refs as they were: git updates them only after the pack is in.
    pub fn fetch(&self, clock: &dyn Clock, name: &Name, remote: &str, token: Option<&Token>) -> Result<Fetched, Error> {
        let begun = self.watch.begin(name);
        let started = clock.now();
        let fetched = self.fetch_unwatched(clock, name, remote, token);
        let total = clock.now().saturating_duration_since(started);
        let result = fetched.as_ref().map(|f| f.after.as_slice()).map_err(ToString::to_string);
        self.watch.end(self, clock, name, &begun, total, result);
        if let Some(disk) = self.disk().filter(|disk| disk.percent() >= status::DISK_WARNING) {
            tracing::warn!(percent = disk.percent(), used = disk.used, total = disk.total, "the git mirrors' disk is filling up");
        }
        fetched
    }

    fn fetch_unwatched(&self, clock: &dyn Clock, name: &Name, remote: &str, token: Option<&Token>) -> Result<Fetched, Error> {
        let path = self.path(name);
        let created = !path.join("HEAD").is_file();
        let mut init = Duration::ZERO;
        if created {
            let start = clock.now();
            std::fs::create_dir_all(&path).map_err(|source| Error::Dir { path: path.clone(), source })?;
            run("init", git(&path).args(["init", "--bare", "--quiet"]))?;
            init = clock.now().saturating_duration_since(start);
        }
        let fetched = clock.now();
        let mut fetch = git(&path);
        if let Some(token) = token {
            // Read by git as `-c http.extraHeader=...`, but from the environment: not in `ps`.
            fetch.env("GIT_CONFIG_COUNT", "1").env("GIT_CONFIG_KEY_0", "http.extraHeader").env("GIT_CONFIG_VALUE_0", token.header());
        }
        fetch.args(["fetch", "--quiet", "--prune", "--no-write-fetch-head", "--", remote]).args(REFSPECS);
        run("fetch", &mut fetch)?;
        let listed = clock.now();
        let after = refs_at(&path)?;
        let end = clock.now();
        Ok(Fetched { created, init, fetch: listed.saturating_duration_since(fetched), refs: end.saturating_duration_since(listed), after })
    }

    /// `name`'s branches and tags, sorted by name; none if it has no repository yet.
    ///
    /// # Errors
    /// [`Error`] if git couldn't run or failed.
    pub fn refs(&self, name: &Name) -> Result<Vec<Ref>, Error> {
        let path = self.path(name);
        if !path.join("HEAD").is_file() {
            return Ok(Vec::new());
        }
        refs_at(&path)
    }
}

impl Store {
    /// Whether `name` has a mirror here to read from: a repository whose first fetch brought its objects in. `git init`
    /// makes `HEAD` before that fetch, and git writes a ref only once its objects are here, so this asks for a branch
    /// or a tag. A mirror an earlier version of mek made has them, so it needs no marker. A remote with neither is
    /// never a mirror. One `git for-each-ref`: call it off the async runtime.
    #[must_use]
    pub fn exists(&self, name: &Name) -> bool {
        let path = self.path(name);
        path.join("HEAD").is_file()
            && run("for-each-ref", git(&path).args(["for-each-ref", "--count=1", "--format=%(refname)", "refs/heads", "refs/tags"]))
                .is_ok_and(|output| !output.stdout.is_empty())
    }

    /// Whether every one of `objects` (hex ids) is in `name`'s repository. One `git cat-file`.
    ///
    /// # Errors
    /// [`Error`] if git couldn't run or failed; [`Error::Id`] for an id that isn't hex.
    pub fn has(&self, name: &Name, objects: &[&str]) -> Result<bool, Error> {
        if objects.is_empty() {
            return Ok(true);
        }
        let mut input = String::new();
        for object in objects {
            input.push_str(hex(object)?);
            input.push('\n');
        }
        let output = run_with_input("cat-file", git(&self.path(name)).args(["cat-file", "--batch-check=%(objectname)"]), input.as_bytes())?;
        Ok(!String::from_utf8_lossy(&output.stdout).lines().any(|line| line.ends_with(" missing")))
    }

    /// Fetches `objects` (commits, by id) from `remote` into `name`'s repository without moving a ref: the
    /// commits of a pull request that no branch has, such as GitHub's merge of it. Several of these can run
    /// beside [`Store::fetch`]: git writes objects through temporary files, and this updates no ref.
    ///
    /// # Errors
    /// [`Error`] if git couldn't run or failed; [`Error::Id`] for an id that isn't hex.
    pub fn fetch_objects(
        &self,
        clock: &dyn Clock,
        name: &Name,
        remote: &str,
        token: Option<&Token>,
        objects: &[&str],
    ) -> Result<Duration, Error> {
        let start = clock.now();
        let mut fetch = git(&self.path(name));
        if let Some(token) = token {
            fetch.env("GIT_CONFIG_COUNT", "1").env("GIT_CONFIG_KEY_0", "http.extraHeader").env("GIT_CONFIG_VALUE_0", token.header());
        }
        fetch.args(["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--", remote]);
        for object in objects {
            fetch.arg(hex(object)?);
        }
        run("fetch", &mut fetch)?;
        Ok(clock.now().saturating_duration_since(start))
    }

    /// Every file of `commit`'s tree, as `git ls-tree -r` lists them: no directories. One `git ls-tree`.
    ///
    /// # Errors
    /// [`Error`] if git couldn't run or failed, or printed an entry it can't read; [`Error::TooMany`] for a tree that is
    /// longer than mek reads, where git is stopped.
    pub fn tree(&self, name: &Name, commit: &str) -> Result<Vec<Entry>, Error> {
        self.tree_within(name, commit, MOST)
    }

    fn tree_within(&self, name: &Name, commit: &str, most: Most) -> Result<Vec<Entry>, Error> {
        self.entries(name, commit, most, Entry::parse)
    }

    fn entries<T>(&self, name: &Name, commit: &str, most: Most, one: impl FnMut(&[u8]) -> Result<T, Error>) -> Result<Vec<T>, Error> {
        let rev = format!("{}^{{tree}}", hex(commit)?);
        let mut command = git(&self.path(name));
        command.args(["ls-tree", "-r", "-z", "--full-tree", &rev]);
        listed("ls-tree", command, most, one)
    }

    /// Gives `one` every file of `commit`'s tree, as [`Store::tree`] lists them, each as git prints it. After an error it has
    /// had some of them.
    ///
    /// # Errors
    /// As [`Store::tree`].
    pub fn each_file(&self, name: &Name, commit: &str, mut one: impl FnMut(Entry)) -> Result<(), Error> {
        self.entries(name, commit, MOST, |line| Entry::parse(line).map(&mut one)).map(|_: Vec<()>| ())
    }

    /// The paths that `head` changed since it and `base` met (`base...head`), a rename under both names, as
    /// GitHub's compare lists them. One `git diff`.
    ///
    /// A caller that hasn't listed `head`'s tree does that first ([`Store::tree`]).
    ///
    /// # Errors
    /// [`Error`] if git couldn't run or failed; [`Error::TooMany`] for more paths than mek reads, where git is stopped.
    pub fn changed(&self, name: &Name, base: &str, head: &str) -> Result<Vec<String>, Error> {
        self.changed_within(name, base, head, MOST)
    }

    fn changed_within(&self, name: &Name, base: &str, head: &str, most: Most) -> Result<Vec<String>, Error> {
        let range = format!("{}...{}", hex(base)?, hex(head)?);
        let mut command = git(&self.path(name));
        // Without rename detection a rename is a deletion and an addition: both names, as GitHub lists them.
        command.args(["diff", "--name-only", "--no-renames", "-z", &range, "--"]);
        listed("diff", command, most, |path| Ok(String::from_utf8_lossy(path).into_owned()))
    }

    /// A reader of `name`'s files: one `git cat-file --batch` for as many reads as the caller makes.
    ///
    /// # Errors
    /// [`Error::Start`] if git couldn't be started.
    pub fn reader(&self, name: &Name) -> Result<Reader, Error> {
        let mut command = git(&self.path(name));
        command.args(["cat-file", "--batch"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = command.spawn().map_err(|source| Error::Start { what: "cat-file", source })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(std::io::BufReader::new);
        if let (Some(stdin), Some(stdout)) = (stdin, stdout) {
            return Ok(Reader { child: Arc::new(Mutex::new(child)), stdin, stdout });
        }
        let _ = child.kill();
        let _ = child.wait();
        Err(Error::Start { what: "cat-file", source: std::io::Error::other("no pipes") })
    }
}

/// A file in a commit's tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Git's mode, such as `100644`, `100755`, `120000` or `160000` (a submodule).
    pub mode: String,
    /// `blob`, or `commit` for a submodule.
    pub kind: String,
    /// The object id, in hex.
    pub object: String,
    /// The path from the top of the tree.
    pub path: String,
}

impl Entry {
    /// One `ls-tree -z` entry: `<mode> SP <type> SP <object> TAB <path>`.
    fn parse(line: &[u8]) -> Result<Entry, Error> {
        let bad = || Error::Refs(String::from_utf8_lossy(line).into_owned());
        let tab = line.iter().position(|b| *b == b'\t').ok_or_else(bad)?;
        let (head, path) = line.split_at(tab);
        let path = path.get(1..).ok_or_else(bad)?;
        let head = std::str::from_utf8(head).map_err(|_| bad())?;
        let mut parts = head.split(' ');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(mode), Some(kind), Some(object), None) if !path.is_empty() => Ok(Entry {
                mode: mode.to_owned(),
                kind: kind.to_owned(),
                object: object.to_owned(),
                path: String::from_utf8_lossy(path).into_owned(),
            }),
            _ => Err(bad()),
        }
    }
}

/// A file read by a [`Reader`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Blob {
    /// No file at that path in that commit, or a directory there.
    Missing,
    /// Longer than the caller reads: its length.
    TooLarge(u64),
    /// The file's bytes.
    Bytes(Vec<u8>),
}

/// One `git cat-file --batch` process, which reads file after file without starting git again. Stopped
/// when dropped.
pub struct Reader {
    child: Arc<Mutex<std::process::Child>>,
    stdin: std::process::ChildStdin,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}

/// Stops a [`Reader`]'s git from another thread, which ends the read it is at with an error.
pub struct Stopper(Arc<Mutex<std::process::Child>>);

impl Stopper {
    /// Doesn't wait: when the reader holds its git it is ending it already.
    pub fn stop(&self) {
        if let Ok(mut child) = self.0.try_lock() {
            let _ = child.kill();
        }
    }
}

impl Reader {
    /// What stops this reader while it reads.
    pub fn stopper(&self) -> Stopper {
        Stopper(Arc::clone(&self.child))
    }

    /// The file at `path` in `commit`, if it has at most `max` bytes.
    ///
    /// # Errors
    /// [`Error::Id`] for a commit id that isn't hex or a path git's batch protocol can't carry (a newline);
    /// [`Error::Read`] if git stopped or answered what it never answers.
    pub fn read(&mut self, commit: &str, path: &str, max: usize) -> Result<Blob, Error> {
        use std::io::Write as _;
        if path.contains(['\n', '\r']) || path.is_empty() {
            return Err(Error::Id(path.escape_debug().to_string()));
        }
        let io = |source: std::io::Error| Error::Read(source.to_string());
        writeln!(self.stdin, "{}:{path}", hex(commit)?).map_err(io)?;
        self.stdin.flush().map_err(io)?;
        answer(&mut self.stdout, max)
    }

    /// The objects named by `ids`, each if it is a blob of at most `max` bytes, in order. Every id is written while
    /// the answers are read, so git never waits for a round trip: on simee's 1,550 crate sources (32 MB), 0.17 s
    /// against 0.37 s for as many [`Reader::read`]s (4-core Linux, 2026-12-19, a bare clone at bfaa080).
    ///
    /// git is stopped once the blobs are more than `total` bytes together, and this reader answers nothing more.
    ///
    /// # Errors
    /// [`Error::Id`] for an id that isn't hex; [`Error::TooMuch`] for blobs over `total`; [`Error::Read`] if git stopped or
    /// answered what it never answers.
    pub fn read_many(&mut self, ids: &[&str], max: usize, total: usize) -> Result<Vec<Blob>, Error> {
        use std::io::Write as _;
        for id in ids {
            hex(id)?;
        }
        let (stdin, stdout, child) = (&mut self.stdin, &mut self.stdout, &self.child);
        std::thread::scope(|scope| {
            let writer = scope.spawn(move || -> std::io::Result<()> {
                let mut out = std::io::BufWriter::new(stdin);
                for id in ids {
                    writeln!(out, "{id}")?;
                }
                out.flush()
            });
            let mut blobs = Vec::with_capacity(ids.len());
            let (mut read, mut left) = (Ok(()), total);
            for _ in ids {
                // A blob longer than what is left is passed over unread, like one over `max`.
                let blob = match answer(stdout, max.min(left)) {
                    Ok(Blob::TooLarge(size)) if usize::try_from(size).is_ok_and(|size| size <= max) => Err(Error::TooMuch { bytes: total }),
                    blob => blob,
                };
                match blob {
                    Ok(blob) => {
                        if let Blob::Bytes(bytes) = &blob {
                            left = left.saturating_sub(bytes.len());
                        }
                        blobs.push(blob);
                    }
                    Err(error) => {
                        // A writer blocked on a full pipe ends only when git does.
                        let _ = lock(child).kill();
                        // What is left is no later call's answer.
                        let _ = std::io::copy(stdout, &mut std::io::sink());
                        read = Err(error);
                        break;
                    }
                }
            }
            let written = writer.join().map_err(|_| Error::Read("the writer to git cat-file stopped".to_owned()))?;
            read?;
            written.map_err(|source| Error::Read(source.to_string()))?;
            Ok(blobs)
        })
    }
}

/// One answer of `git cat-file --batch`: its header, then the object's content and a newline.
fn answer(stdout: &mut std::io::BufReader<std::process::ChildStdout>, max: usize) -> Result<Blob, Error> {
    use std::io::{BufRead as _, Read as _};
    let io = |source: std::io::Error| Error::Read(source.to_string());
    let mut header = String::new();
    if stdout.read_line(&mut header).map_err(io)? == 0 {
        return Err(Error::Read("git cat-file stopped".to_owned()));
    }
    let header = header.trim_end_matches('\n');
    if header.ends_with(" missing") || header.ends_with(" ambiguous") {
        return Ok(Blob::Missing);
    }
    let mut parts = header.rsplitn(3, ' ');
    let (Some(size), Some(kind)) = (parts.next(), parts.next()) else {
        return Err(Error::Read(format!("unexpected header {header:?}")));
    };
    let size: u64 = size.parse().map_err(|_| Error::Read(format!("unexpected header {header:?}")))?;
    let length = usize::try_from(size).map_err(|_| Error::Read(format!("a file of {size} bytes")))?;
    // The content and its newline follow even when it isn't read: a tree too, and one too long.
    let with_newline = size.checked_add(1).ok_or_else(|| Error::Read(format!("a file of {size} bytes")))?;
    if kind != "blob" || length > max {
        std::io::copy(&mut stdout.take(with_newline), &mut std::io::sink()).map_err(io)?;
        return Ok(if kind == "blob" { Blob::TooLarge(size) } else { Blob::Missing });
    }
    let mut bytes = vec![0; length];
    stdout.read_exact(&mut bytes).map_err(io)?;
    let mut newline = [0u8; 1];
    stdout.read_exact(&mut newline).map_err(io)?;
    Ok(Blob::Bytes(bytes))
}

impl Drop for Reader {
    fn drop(&mut self) {
        let mut child = lock(&self.child);
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Reader(..)")
    }
}

/// `id` if it is an object id in hex: never an option or a revision expression.
fn hex(id: &str) -> Result<&str, Error> {
    if (4..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(id)
    } else {
        Err(Error::Id(id.escape_debug().to_string()))
    }
}

/// Runs `command` with `input` on its stdin; its output if it succeeded.
fn run_with_input(what: &'static str, command: &mut Command, input: &[u8]) -> Result<Output, Error> {
    use std::io::Write as _;
    run_with_writer(what, command, |stdin| stdin.write_all(input))
}

/// Runs `command` with what `write` writes on its stdin, as it is written; its output if it succeeded.
fn run_with_writer(
    what: &'static str,
    command: &mut Command,
    write: impl FnOnce(&mut std::process::ChildStdin) -> std::io::Result<()> + Send,
) -> Result<Output, Error> {
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|source| Error::Start { what, source })?;
    // Written beside the reads: an answer longer than a pipe holds would otherwise stop both ends.
    let stdin = child.stdin.take();
    let (output, written) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.map_or(Ok(()), |mut stdin| write(&mut stdin)));
        (child.wait_with_output(), writer.join())
    });
    let output = output.map_err(|source| Error::Start { what, source })?;
    if output.status.success() {
        // A git that ended well without reading everything would have answered less than was asked.
        written
            .unwrap_or_else(|_| Err(std::io::Error::other("the writer to git stopped")))
            .map_err(|source| Error::Start { what, source })?;
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(Error::Git { what, status: output.status.to_string(), stderr: stderr.trim().chars().take(2000).collect() })
}

/// `git` in the bare repository at `path`, reading no configuration but the repository's own: no
/// system or user config, no prompt for a password.
fn git(path: &Path) -> Command {
    #[expect(clippy::disallowed_methods, reason = "the owner chose git itself for git data (#184); one process per fetch")]
    let mut command = Command::new("git");
    command
        .arg("--git-dir")
        .arg(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" })
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .stdin(Stdio::null());
    command
}

/// Runs `command`, which is step `what`; its output if it succeeded.
fn run(what: &'static str, command: &mut Command) -> Result<Output, Error> {
    let output = command.output().map_err(|source| Error::Start { what, source })?;
    if output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The end says why; a long stderr is mostly progress.
    let tail: String = stderr.trim().chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
    Err(Error::Git { what, status: output.status.to_string(), stderr: tail })
}

/// What `one` makes of each entry that `command` prints, each ended by a NUL. Entries are counted and made as git prints
/// them, and git is stopped once there are more than `most`.
fn listed<T>(what: &'static str, command: Command, most: Most, mut one: impl FnMut(&[u8]) -> Result<T, Error>) -> Result<Vec<T>, Error> {
    use browse::{Deadline, Failure};
    let too_many = || Failure::Git(Error::TooMany { files: most.files, bytes: most.bytes });
    let clock = mek_core::clock::System;
    let now = clock.now();
    let deadline = Deadline { clock: &clock, at: now.checked_add(LISTING).unwrap_or(now) };
    let (mut out, mut rest, mut bytes) = (Vec::new(), Vec::new(), 0usize);
    let ended = browse::streamed(what, command, Vec::new(), deadline, &mut |chunk: &[u8]| {
        bytes = bytes.saturating_add(chunk.len());
        if bytes > most.bytes {
            return Err(too_many());
        }
        for part in chunk.split_inclusive(|b| *b == 0) {
            let Some((0, end)) = part.split_last() else {
                rest.extend_from_slice(part);
                continue;
            };
            rest.extend_from_slice(end);
            if out.len() >= most.files {
                return Err(too_many());
            }
            out.push(one(&rest)?);
            rest.clear();
        }
        Ok(true)
    });
    match ended {
        Ok(()) => Ok(out),
        Err(Failure::Git(error)) => Err(error),
        Err(other) => Err(Error::Read(other.to_string())),
    }
}

fn refs_at(path: &Path) -> Result<Vec<Ref>, Error> {
    let output = run("for-each-ref", git(path).args(["for-each-ref", "--format=%(objectname) %(refname)", "refs/heads", "refs/tags"]))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut refs = text
        .lines()
        .map(|line| match line.split_once(' ') {
            Some((object, name)) if !object.is_empty() && !name.is_empty() => Ok(Ref { name: name.to_owned(), object: object.to_owned() }),
            _ => Err(Error::Refs(line.to_owned())),
        })
        .collect::<Result<Vec<_>, _>>()?;
    refs.sort();
    Ok(refs)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mek_core::clock::System;
    use mek_testkit::Scratch;

    /// A program that never answers, in git's place: the read ends when it is stopped.
    #[cfg(unix)]
    #[test]
    fn a_stopped_reader_ends_the_read_it_is_at() {
        #[expect(clippy::disallowed_methods, reason = "a process that says nothing")]
        let mut command = Command::new("/usr/bin/tail");
        let mut child = command.args(["-f", "/dev/null"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().expect("started");
        let (stdin, stdout) = (child.stdin.take().expect("a pipe"), child.stdout.take().expect("a pipe"));
        let mut reader = Reader { child: Arc::new(Mutex::new(child)), stdin, stdout: std::io::BufReader::new(stdout) };
        let stopper = reader.stopper();
        let read = std::thread::spawn(move || reader.read_many(&["abcd"], 1, 1));
        stopper.stop();
        assert!(matches!(read.join().expect("no panic"), Err(Error::Read(_))));
    }

    /// A working repository at `dir` with one commit on `main`, as the remote.
    pub(crate) fn remote(dir: &Path) -> String {
        let work = |args: &[&str]| {
            let mut command = git(&dir.join(".git"));
            command.arg("--work-tree").arg(dir).args(args);
            command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
            command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
            run("test", &mut command).expect("git in the remote");
        };
        work(&["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(dir.join("a.txt"), "one\n").expect("write");
        work(&["add", "a.txt"]);
        work(&["commit", "--quiet", "-m", "one"]);
        dir.to_str().expect("a UTF-8 path").to_owned()
    }

    pub(crate) fn commit(dir: &Path, message: &str) {
        let mut command = git(&dir.join(".git"));
        command.arg("--work-tree").arg(dir).args(["commit", "--quiet", "--allow-empty", "-m", message]);
        command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
        command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
        run("test", &mut command).expect("commit");
    }

    pub(crate) fn head(dir: &Path, rev: &str) -> String {
        let output = run("test", git(&dir.join(".git")).args(["rev-parse", rev])).expect("rev-parse");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    #[test]
    fn names_are_github_shaped_and_stay_under_the_root() {
        let name = Name::parse("tinkworks/mek").expect("a name");
        assert_eq!(name.full_name(), "tinkworks/mek");
        assert_eq!(Store::new(PathBuf::from("/data")).path(&name), Path::new("/data/tinkworks/mek.git"));
        assert!(Name::parse("a-b_c/d.e").is_some());
        for bad in ["", "mek", "/mek", "tinkworks/", "a/b/c", "../mek", "a/..", "a/.git", ".a/b", "a b/c", "a/b\0", "ä/b", "a/b\\c"] {
            assert!(Name::parse(bad).is_none(), "{bad:?}");
        }
        assert!(Name::parse(&format!("{}/x", "o".repeat(MAX_OWNER))).is_some());
        assert!(Name::parse(&format!("{}/x", "o".repeat(MAX_OWNER + 1))).is_none());
        assert!(Name::parse(&format!("o/{}", "r".repeat(MAX_REPO + 1))).is_none());
    }

    #[test]
    fn the_token_is_never_shown() {
        let token = Token::new("ghs_secret".to_owned());
        assert_eq!(format!("{token:?}"), "Token(..)");
        assert!(!token.header().contains("ghs_secret"), "only base64 of it, as HTTP basic auth");
    }

    #[test]
    fn a_first_fetch_creates_the_mirror_and_later_ones_follow_the_remote() {
        let scratch = Scratch::new("git-mirror");
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let url = remote(&source);
        let store = Store::new(scratch.join("mirror"));
        let name = Name::parse("tinkworks/mek").expect("a name");
        assert_eq!(store.refs(&name).expect("none yet"), Vec::new());

        let first = store.fetch(&System, &name, &url, None).expect("first fetch");
        assert!(first.created);
        assert_eq!(first.after, vec![Ref { name: "refs/heads/main".to_owned(), object: head(&source, "HEAD") }]);
        assert_eq!(first.total(), first.init.saturating_add(first.fetch).saturating_add(first.refs));

        // A new commit, a tag, a branch that comes and goes, and a force push.
        commit(&source, "two");
        run("test", git(&source.join(".git")).args(["tag", "v1"])).expect("tag");
        run("test", git(&source.join(".git")).args(["branch", "topic"])).expect("branch");
        let second = store.fetch(&System, &name, &url, None).expect("second fetch");
        assert!(!second.created);
        assert_eq!(second.init, Duration::ZERO);
        let names: Vec<&str> = second.after.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["refs/heads/main", "refs/heads/topic", "refs/tags/v1"]);

        run("test", git(&source.join(".git")).args(["branch", "-D", "topic"])).expect("delete");
        run("test", git(&source.join(".git")).args(["update-ref", "refs/heads/main", "HEAD~1"])).expect("rewind");
        let third = store.fetch(&System, &name, &url, None).expect("third fetch");
        let main = third.after.iter().find(|r| r.name == "refs/heads/main").expect("main");
        assert_eq!(main.object, head(&source, "refs/heads/main"), "a force push is followed");
        assert!(third.after.iter().all(|r| r.name != "refs/heads/topic"), "a deleted branch is pruned");
        assert_eq!(store.refs(&name).expect("refs"), third.after);
    }

    #[test]
    fn a_failed_fetch_says_which_step_and_keeps_the_refs() {
        let scratch = Scratch::new("git-mirror-fail");
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let url = remote(&source);
        let store = Store::new(scratch.join("mirror"));
        let name = Name::parse("o/r").expect("a name");
        let before = store.fetch(&System, &name, &url, None).expect("fetch").after;
        let missing = scratch.join("nothing-here");
        let token = Token::new("ghs_secret".to_owned());
        let err = store.fetch(&System, &name, missing.to_str().expect("UTF-8"), Some(&token)).expect_err("no remote");
        assert!(matches!(err, Error::Git { what: "fetch", .. }), "{err}");
        assert!(!err.to_string().contains("ghs_secret"));
        assert_eq!(store.refs(&name).expect("refs"), before);
    }

    /// `git init` alone, as while the first fetch runs or after it was cut off, is no mirror to read from: a run that
    /// took it for one fetched the pull request's whole history itself.
    #[test]
    fn a_repository_exists_once_its_first_fetch_completed() {
        let scratch = Scratch::new("git-mirror-first");
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let url = remote(&source);
        let store = Store::new(scratch.join("mirror"));
        let name = Name::parse("o/r").expect("a name");
        let path = store.path(&name);
        std::fs::create_dir_all(&path).expect("dir");
        run("init", git(&path).args(["init", "--bare", "--quiet"])).expect("init");
        assert!(!store.exists(&name), "initialized, nothing fetched");
        let missing = scratch.join("nothing-here");
        store.fetch(&System, &name, missing.to_str().expect("UTF-8"), None).expect_err("no remote");
        assert!(!store.exists(&name), "the first fetch failed");
        store.fetch(&System, &name, &url, None).expect("fetch");
        assert!(store.exists(&name));
    }

    /// Folders of ten entries each, one in the other, so that the test makes few objects.
    #[test]
    fn a_listing_longer_than_the_limit_is_stopped() {
        let scratch = Scratch::new("git-mirror-many");
        let store = Store::new(scratch.join("mirror"));
        let name = Name::parse("o/r").expect("a name");
        let path = store.path(&name);
        std::fs::create_dir_all(&path).expect("dir");
        let ask = |args: &[&str], input: &str| {
            let mut command = git(&path);
            command.args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
            command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
            let output = run_with_input("test", &mut command, input.as_bytes()).expect("git");
            String::from_utf8(output.stdout).expect("UTF-8").trim().to_owned()
        };
        ask(&["init", "--quiet", "--bare"], "");
        let level = |entry: &str| {
            let entries: String = (0..10).map(|n| format!("{entry}\t{n}\n")).collect();
            ask(&["mktree"], &entries)
        };
        let base = ask(&["commit-tree", &ask(&["mktree"], ""), "-m", "nothing"], "");
        let mut trees = vec![level(&format!("100644 blob {}", ask(&["hash-object", "-w", "--stdin"], "x")))];
        while trees.len() < 9 {
            trees.push(level(&format!("040000 tree {}", trees.last().expect("a tree"))));
        }
        let commit = |tree: &str| ask(&["commit-tree", tree, "-p", &base, "-m", "many"], "");
        let (hundred, many) = (commit(&trees[1]), commit(&trees[8]));

        let most = |files: usize, bytes: usize| Most { files, bytes };
        assert_eq!(store.tree_within(&name, &hundred, most(100, 1 << 20)).expect("at the limit").len(), 100);
        assert_eq!(store.changed_within(&name, &base, &hundred, most(100, 1 << 20)).expect("at the limit").len(), 100);
        let few = most(99, 1 << 20);
        assert!(matches!(store.tree_within(&name, &hundred, few), Err(Error::TooMany { files: 99, .. })));
        assert!(matches!(store.changed_within(&name, &base, &hundred, few), Err(Error::TooMany { files: 99, .. })));
        let short = most(1_000, 300);
        assert!(matches!(store.tree_within(&name, &hundred, short), Err(Error::TooMany { bytes: 300, .. })));
        assert!(matches!(store.changed_within(&name, &base, &hundred, short), Err(Error::TooMany { bytes: 300, .. })));
        let why = store.tree(&name, &many).expect_err("over the limit").to_string();
        assert_eq!(why, "the tree has more than 100000 files, or their names more than 12 MiB");
    }

    #[test]
    fn a_commit_no_branch_has_is_fetched_and_read_without_moving_a_ref() {
        let scratch = Scratch::new("git-mirror-read");
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let url = remote(&source);
        let store = Store::new(scratch.join("mirror"));
        let name = Name::parse("o/r").expect("a name");
        assert!(!store.exists(&name));
        let before = store.fetch(&System, &name, &url, None).expect("fetch").after;
        assert!(store.exists(&name));
        let base = head(&source, "HEAD");

        // A commit on no branch, as GitHub's merge of a pull request is: a file changed, one added, one removed,
        // an executable, a nested one, and one longer than the reader's limit.
        let work = |args: &[&str]| {
            let mut command = git(&source.join(".git"));
            command.arg("--work-tree").arg(&source).args(args);
            command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
            command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
            run("test", &mut command).expect("git in the remote");
        };
        work(&["checkout", "--quiet", "--detach"]);
        std::fs::write(source.join("a.txt"), "two\n").expect("write");
        std::fs::create_dir_all(source.join("d/e")).expect("dir");
        std::fs::write(source.join("d/e/f.rs"), "fn main() {}\n").expect("write");
        std::fs::write(source.join("big.txt"), "x".repeat(100)).expect("write");
        work(&["add", "a.txt", "d/e/f.rs", "big.txt"]);
        work(&["commit", "--quiet", "-m", "merge"]);
        let merge = head(&source, "HEAD");
        work(&["checkout", "--quiet", "main"]);

        assert!(store.has(&name, &[&base]).expect("has"));
        assert!(!store.has(&name, &[&base, &merge]).expect("has"), "no branch has it yet");
        store.fetch_objects(&System, &name, &url, None, &[&merge, &base]).expect("fetch the commit");
        assert!(store.has(&name, &[&base, &merge]).expect("has"));
        assert_eq!(store.refs(&name).expect("refs"), before, "no ref moved");

        let paths: Vec<String> = store.tree(&name, &merge).expect("tree").into_iter().map(|e| e.path).collect();
        assert_eq!(paths, ["a.txt", "big.txt", "d/e/f.rs"]);
        let entry = store.tree(&name, &merge).expect("tree").into_iter().find(|e| e.path == "d/e/f.rs").expect("nested");
        assert_eq!((entry.mode.as_str(), entry.kind.as_str()), ("100644", "blob"));
        assert_eq!(store.changed(&name, &base, &merge).expect("diff"), ["a.txt", "big.txt", "d/e/f.rs"]);

        let mut reader = store.reader(&name).expect("reader");
        assert_eq!(reader.read(&merge, "a.txt", 10).expect("read"), Blob::Bytes(b"two\n".to_vec()));
        assert_eq!(reader.read(&base, "a.txt", 10).expect("read"), Blob::Bytes(b"one\n".to_vec()));
        assert_eq!(reader.read(&merge, "big.txt", 10).expect("read"), Blob::TooLarge(100));
        assert_eq!(reader.read(&merge, "d", 10).expect("read"), Blob::Missing, "a directory");
        assert_eq!(reader.read(&base, "d/e/f.rs", 10).expect("read"), Blob::Missing);
        assert_eq!(reader.read(&merge, "d/e/f.rs", 100).expect("read"), Blob::Bytes(b"fn main() {}\n".to_vec()), "after skipping");
        assert!(matches!(reader.read(&merge, "a\nb", 10), Err(Error::Id(_))));
        assert!(matches!(reader.read("HEAD", "a.txt", 10), Err(Error::Id(_))));
        assert!(matches!(store.tree(&name, "--output=x"), Err(Error::Id(_))));

        let mut each = Vec::new();
        store.each_file(&name, &merge, |entry| each.push(entry)).expect("tree");
        assert_eq!(each, store.tree(&name, &merge).expect("tree"));
        let ids: Vec<String> = each.into_iter().map(|e| e.object).collect();
        let mut asked: Vec<&str> = ids.iter().map(String::as_str).collect();
        asked.push(&merge);
        asked.push("0000000000000000000000000000000000000000");
        let id = ids.first().expect("an id").as_str();
        let mut stopped = store.reader(&name).expect("reader");
        assert_eq!(stopped.read_many(&[id, id], 10, 8).expect("as much as it takes").len(), 2, "4 bytes each");
        assert!(matches!(stopped.read_many(&[id, id, id, id], 10, 11), Err(Error::TooMuch { bytes: 11 })));
        assert!(matches!(stopped.read_many(&[id], 10, 8), Err(Error::Read(_))), "its git is stopped");
        let blobs = reader.read_many(&asked, 50, usize::MAX).expect("read many");
        assert_eq!(
            blobs,
            [Blob::Bytes(b"two\n".to_vec()), Blob::TooLarge(100), Blob::Bytes(b"fn main() {}\n".to_vec()), Blob::Missing, Blob::Missing],
            "blobs in order; a commit and an unknown id are missing"
        );
        assert_eq!(reader.read(&merge, "a.txt", 10).expect("read after"), Blob::Bytes(b"two\n".to_vec()), "the reader goes on");
        assert_eq!(reader.read_many(&[], 10, 10).expect("none"), Vec::<Blob>::new());
        assert!(matches!(reader.read_many(&["HEAD"], 10, 10), Err(Error::Id(_))));
    }
}
