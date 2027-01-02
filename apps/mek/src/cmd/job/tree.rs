//! The files of a job's source against its commit's tree: git's own ids, from the bytes, names and modes that are on the
//! disk (docs/machines.md, "The commit's own files"). It runs as `mek job` itself does, before the source is the job's.
//!
//! A tree's id fixes every name, mode and byte below it, so files that give the commit's id are the commit's. Links are
//! read, never followed. What git has no kind for (a pipe, a socket) is never opened, and is no file of a commit.

#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::Path;
use std::sync::{Condvar, Mutex};

use anyhow::Context as _;
use mek_core::clock::lock;
use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY};

use super::remove_any;

/// A git object's id.
pub(super) type Id = [u8; 20];

const FILE: u32 = 0o100_644;
const EXECUTABLE: u32 = 0o100_755;
const LINK: u32 = 0o120_000;
const SUBMODULE: u32 = 0o160_000;
/// What is on the disk and git has no kind for.
const OTHER: u32 = 0;

/// The one entry of a source's top that isn't the commit's: the job's own repository, made by `mek job`. What builds leave
/// (`target/`), the caches, the toolchains and the job's home are not in the source: they are beside it.
const OURS: &str = ".git";

/// What is at a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    mode: u32,
    id: Id,
}

/// A tree's files, links and submodules, by their whole path. Its order is that of a git tree's entries at every level.
pub(super) type Listing = BTreeMap<Vec<u8>, Entry>;

/// The files weren't the commit's, whichever way they came: an answer of its own, red, which another try won't change.
#[derive(Debug)]
pub(super) struct NotTheCommits(String);

impl std::fmt::Display for NotTheCommits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", mek_machines::job::NOT_THE_COMMITS, self.0)
    }
}

impl std::error::Error for NotTheCommits {}

fn hex(id: &[u8]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// An id in hex.
pub(super) fn id(text: &str) -> Option<Id> {
    let digit = |b: u8| char::from(b).to_digit(16).and_then(|d| u8::try_from(d).ok());
    let bytes: Option<Vec<u8>> =
        text.as_bytes().chunks(2).map(|pair| if let [a, b] = pair { Some(digit(*a)? << 4 | digit(*b)?) } else { None }).collect();
    bytes?.try_into().ok()
}

/// A git object's id from its parts.
fn object(kind: &str, len: u64) -> Context {
    let mut hash = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    hash.update(format!("{kind} {len}\0").as_bytes());
    hash
}

fn finish(hash: Context) -> Id {
    let mut id = [0; 20];
    id.copy_from_slice(hash.finish().as_ref());
    id
}

fn of_bytes(kind: &str, bytes: &[u8]) -> Id {
    let mut hash = object(kind, u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    hash.update(bytes);
    finish(hash)
}

/// The id of the tree that has these files.
pub(super) fn root(files: &Listing) -> Id {
    /// Adds an entry to a tree's bytes.
    fn add(tree: &mut Vec<u8>, mode: u32, name: &[u8], id: &Id) {
        tree.extend_from_slice(format!("{mode:o} ").as_bytes());
        tree.extend_from_slice(name);
        tree.push(0);
        tree.extend_from_slice(id);
    }
    fn close(open: &mut Vec<(Vec<u8>, Vec<u8>)>) {
        if let Some((name, tree)) = open.pop()
            && let Some((_, parent)) = open.last_mut()
        {
            add(parent, 0o40_000, &name, &of_bytes("tree", &tree));
        }
    }
    // The directories that the last file is in, from the top, each with its name and the bytes of its tree so far.
    let mut open: Vec<(Vec<u8>, Vec<u8>)> = vec![(Vec::new(), Vec::new())];
    for (path, entry) in files {
        let mut names: Vec<&[u8]> = path.split(|b| *b == b'/').collect();
        let Some(name) = names.pop() else { continue };
        let same = open.iter().skip(1).zip(&names).take_while(|((open, _), name)| open.as_slice() == **name).count();
        while open.len() > same.saturating_add(1) {
            close(&mut open);
        }
        open.extend(names.iter().skip(same).map(|name| (name.to_vec(), Vec::new())));
        if let Some((_, tree)) = open.last_mut() {
            add(tree, entry.mode, name, &entry.id);
        }
    }
    while open.len() > 1 {
        close(&mut open);
    }
    of_bytes("tree", &open.pop().map_or_default(|(_, tree)| tree))
}

/// The tree that `git ls-tree -r -z --full-tree` lists.
pub(super) fn listed(text: &[u8]) -> anyhow::Result<Listing> {
    let entry = |line: &[u8]| {
        let tab = line.iter().position(|b| *b == b'\t')?;
        let (head, path) = (std::str::from_utf8(line.get(..tab)?).ok()?, line.get(tab.checked_add(1)?..)?);
        let mut words = head.split(' ');
        let (mode, _, id) = (u32::from_str_radix(words.next()?, 8).ok()?, words.next()?, self::id(words.next()?)?);
        Some((path.to_vec(), Entry { mode, id }))
    };
    let lines = text.split(|b| *b == 0).filter(|line| !line.is_empty());
    lines.map(|line| entry(line).with_context(|| format!("git listed {:?}", String::from_utf8_lossy(line)))).collect()
}

/// What the file system says of a file, which any change to it changes: the time is that of its last change (`ctime`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    inode: u64,
    len: u64,
    changed: (i64, i64),
}

impl Stamp {
    #[cfg(unix)]
    fn of(meta: &std::fs::Metadata) -> Stamp {
        use std::os::unix::fs::MetadataExt as _;
        Stamp { inode: meta.ino(), len: meta.size(), changed: (meta.ctime(), meta.ctime_nsec()) }
    }

    #[cfg(not(unix))]
    fn of(meta: &std::fs::Metadata) -> Stamp {
        Stamp { inode: 0, len: meta.len(), changed: (0, 0) }
    }

    /// Whether a change after `now` would have another time: not in the same tick of the file system's clock, nor where it
    /// counts whole seconds.
    fn is_past(&self, now: &Stamp) -> bool {
        let nanos = |(secs, nanos): (i64, i64)| i128::from(secs).saturating_mul(1_000_000_000).saturating_add(i128::from(nanos));
        self.changed.1 != 0 && nanos(self.changed).saturating_add(TICK_NANOS) < nanos(now.changed)
    }
}

/// Longer than a tick of any kernel's clock (10 ms at most).
const TICK_NANOS: i128 = 20_000_000;

/// The files of a slot that were read for an earlier job and haven't changed since: path, stamp and id.
#[derive(Debug, Default)]
pub(super) struct Known(BTreeMap<Vec<u8>, (Stamp, Id)>);

/// Where a slot has them, in the checkout's repository: root's alone, so no job can write it.
const KNOWN: &str = "mek-files";

impl Known {
    /// None where there is no record. A line that can't be read is left out, and its file is read.
    pub(super) fn of(git_dir: &Path) -> Known {
        let text = std::fs::read(git_dir.join(KNOWN)).unwrap_or_default();
        let read = |line: &[u8]| {
            let mut parts = line.splitn(6, |b| *b == b' ');
            let mut word = || parts.next().and_then(|w| std::str::from_utf8(w).ok());
            let id = self::id(word()?)?;
            let (inode, len) = (word()?.parse().ok()?, word()?.parse().ok()?);
            let changed = (word()?.parse().ok()?, word()?.parse().ok()?);
            Some((parts.next()?.to_vec(), (Stamp { inode, len, changed }, id)))
        };
        Known(text.split(|b| *b == 0).filter_map(read).collect())
    }

    /// Records the files in `src`, whose contents are `files`: after the last thing `mek job` does to them, and before the
    /// job's first process. One that changed just now is left out, as a change in the same tick wouldn't show.
    pub(super) fn record(git_dir: &Path, src: &Path, files: &Listing) -> anyhow::Result<()> {
        let (at, part) = (git_dir.join(KNOWN), git_dir.join(format!("{KNOWN}.part")));
        std::fs::write(&part, "").with_context(|| format!("writing {}", part.display()))?;
        let now = Stamp::of(&std::fs::symlink_metadata(&part)?);
        let mut text = Vec::new();
        for (path, entry) in files.iter().filter(|(_, e)| matches!(e.mode, FILE | EXECUTABLE)) {
            let Ok(meta) = std::fs::symlink_metadata(src.join(name(path)?)) else { continue };
            let stamp = Stamp::of(&meta);
            if meta.is_file() && stamp.is_past(&now) {
                let Stamp { inode, len, changed: (secs, nanos) } = stamp;
                text.extend_from_slice(format!("{} {inode} {len} {secs} {nanos} ", hex(&entry.id)).as_bytes());
                text.extend_from_slice(path);
                text.push(0);
            }
        }
        // Whole or not at all: a machine can stop at any moment.
        std::fs::write(&part, text).with_context(|| format!("writing {}", part.display()))?;
        std::fs::rename(&part, &at).with_context(|| format!("writing {}", at.display()))
    }

    /// Forgets them, before anything of `src` changes hands.
    pub(super) fn forget(git_dir: &Path) -> anyhow::Result<()> {
        remove_any(&git_dir.join(KNOWN))
    }
}

/// Work of [`on_disk`]: a directory to list, or files of one to read.
enum Work {
    Dir(Vec<u8>),
    Files(Vec<(Vec<u8>, std::fs::Metadata)>),
}

/// The work that is left, and how much isn't done.
#[derive(Default)]
struct Queue {
    left: Vec<Work>,
    open: usize,
}

/// How many files one thread takes at a time.
const AT_ONCE: usize = 32;

/// What is in `src`, but [`OURS`]: read by as many threads as there are processors, at most 16. A file of `known` that
/// didn't change since isn't read again. An empty directory is nothing, as to git.
pub(super) fn on_disk(src: &Path, known: &Known) -> anyhow::Result<Listing> {
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get).min(16);
    let queue = (Mutex::new(Queue { left: vec![Work::Dir(Vec::new())], open: 1 }), Condvar::new());
    let (queue, more) = (&queue.0, &queue.1);
    let worker = || {
        let (mut found, mut buffer) = (Vec::new(), vec![0; 256 << 10]);
        loop {
            let mut waiting = lock(queue);
            let work = loop {
                if let Some(work) = waiting.left.pop() {
                    break work;
                }
                if waiting.open == 0 {
                    return Ok(found);
                }
                waiting = more.wait(waiting).unwrap_or_else(std::sync::PoisonError::into_inner);
            };
            drop(waiting);
            let done = match work {
                Work::Dir(dir) => list(src, &dir, &mut found),
                Work::Files(files) => read(src, files, known, &mut found, &mut buffer).map(|()| Vec::new()),
            };
            let mut waiting = lock(queue);
            waiting.open = waiting.open.saturating_sub(1);
            let failed = match done {
                Ok(new) => {
                    waiting.open = waiting.open.saturating_add(new.len());
                    waiting.left.extend(new);
                    None
                }
                Err(e) => {
                    *waiting = Queue::default();
                    Some(e)
                }
            };
            drop(waiting);
            more.notify_all();
            if let Some(e) = failed {
                return Err(e);
            }
        }
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(worker)).collect();
        let mut all = Listing::new();
        for done in workers.into_iter().map(std::thread::ScopedJoinHandle::join) {
            all.extend(done.map_err(|_| anyhow::anyhow!("reading the source's files panicked"))??);
        }
        Ok(all)
    })
}

/// Lists directory `dir` of `src`: what needs no reading goes to `found`, and the rest is the work it answers.
fn list(src: &Path, dir: &[u8], found: &mut Vec<(Vec<u8>, Entry)>) -> anyhow::Result<Vec<Work>> {
    let at = src.join(name(dir)?);
    let (mut work, mut files) = (Vec::new(), Vec::new());
    for entry in std::fs::read_dir(&at).with_context(|| format!("listing {}", at.display()))? {
        let entry = entry.with_context(|| format!("listing {}", at.display()))?;
        if dir.is_empty() && entry.file_name() == OURS {
            continue;
        }
        let mut path = dir.to_vec();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(entry.file_name().as_encoded_bytes());
        // Of the entry itself, never of what a link points to.
        let meta = entry.metadata().with_context(|| format!("reading {}", entry.path().display()))?;
        if meta.is_dir() {
            work.push(Work::Dir(path));
        } else if meta.is_file() {
            files.push((path, meta));
            if files.len() == AT_ONCE {
                work.push(Work::Files(std::mem::take(&mut files)));
            }
        } else if meta.is_symlink() {
            let to = std::fs::read_link(entry.path()).with_context(|| format!("reading {}", entry.path().display()))?;
            found.push((path, Entry { mode: LINK, id: of_bytes("blob", to.as_os_str().as_encoded_bytes()) }));
        } else {
            found.push((path, Entry { mode: OTHER, id: [0; 20] }));
        }
    }
    if !files.is_empty() {
        work.push(Work::Files(files));
    }
    Ok(work)
}

/// Names `files` by their contents.
fn read(
    src: &Path,
    files: Vec<(Vec<u8>, std::fs::Metadata)>,
    known: &Known,
    found: &mut Vec<(Vec<u8>, Entry)>,
    buffer: &mut [u8],
) -> anyhow::Result<()> {
    for (path, meta) in files {
        let stamp = Stamp::of(&meta);
        let id = match known.0.get(&path) {
            Some((then, id)) if *then == stamp => *id,
            _ => {
                let at = src.join(name(&path)?);
                blob(&at, meta.len(), buffer).with_context(|| format!("reading {}", at.display()))?
            }
        };
        found.push((path, Entry { mode: if executable(&meta) { EXECUTABLE } else { FILE }, id }));
    }
    Ok(())
}

/// The id of the file at `at`, which has `len` bytes.
fn blob(at: &Path, len: u64, buffer: &mut [u8]) -> anyhow::Result<Id> {
    let (mut file, mut hash, mut left) = (std::fs::File::open(at)?, object("blob", len), len);
    loop {
        let n = file.read(buffer)?;
        if n == 0 {
            break;
        }
        left = u64::try_from(n).ok().and_then(|n| left.checked_sub(n)).context("it grew")?;
        hash.update(buffer.get(..n).unwrap_or_default());
    }
    anyhow::ensure!(left == 0, "it shrank");
    Ok(finish(hash))
}

#[cfg(unix)]
fn executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn executable(_meta: &std::fs::Metadata) -> bool {
    false
}

/// A path of a tree, as the file system has it.
#[cfg(unix)]
#[expect(clippy::unnecessary_wraps, reason = "a path that isn't UTF-8 has no name elsewhere")]
fn name(path: &[u8]) -> anyhow::Result<&Path> {
    use std::os::unix::ffi::OsStrExt as _;
    Ok(Path::new(std::ffi::OsStr::from_bytes(path)))
}

#[cfg(not(unix))]
fn name(path: &[u8]) -> anyhow::Result<&Path> {
    Ok(Path::new(std::str::from_utf8(path).context("a path isn't UTF-8")?))
}

/// The paths at which `have`, what is on the disk, isn't `want`, the commit's. A file of an old commit may have a mode that
/// git no longer writes, and is a plain file; a submodule is an empty directory, so nothing.
fn differ<'a>(want: &'a Listing, have: &'a Listing) -> Vec<&'a [u8]> {
    let plain = |mode: u32| match mode {
        SUBMODULE | LINK => mode,
        mode if mode & 0o100 != 0 => EXECUTABLE,
        _ => FILE,
    };
    let as_wanted = |path: &Vec<u8>, w: &Entry| match have.get(path) {
        Some(h) => h.mode == plain(w.mode) && h.id == w.id,
        None => w.mode == SUBMODULE,
    };
    let wrong = want.iter().filter(|(path, w)| !as_wanted(path, w)).map(|(path, _)| path.as_slice());
    wrong.chain(have.keys().filter(|path| !want.contains_key(*path)).map(Vec::as_slice)).collect()
}

/// Makes the files in `src` the commit's, `want`: what isn't goes, `again` has git write what is missing, and they are
/// compared once more. An error that is [`NotTheCommits`] when that didn't do.
pub(super) fn put_right(src: &Path, want: &Listing, known: &Known, again: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
    let have = on_disk(src, known)?;
    let wrong = differ(want, &have);
    if wrong.is_empty() {
        return Ok(());
    }
    tracing::warn!(files = wrong.len(), first = few(&wrong), "files of the source aren't the commit's: written again");
    for path in wrong.iter().filter(|path| have.contains_key(**path)) {
        remove_any(&src.join(name(path)?))?;
    }
    again()?;
    // Every file is read this time, those that are known too.
    let have = on_disk(src, &Known::default())?;
    let wrong = differ(want, &have);
    if wrong.is_empty() { Ok(()) } else { Err(NotTheCommits(few(&wrong)).into()) }
}

/// The first of `paths`, and how many more there are.
fn few(paths: &[&[u8]]) -> String {
    let shown: Vec<String> = paths.iter().take(5).map(|p| String::from_utf8_lossy(p).escape_debug().take(200).collect()).collect();
    let more = paths.len().saturating_sub(shown.len());
    if more == 0 { shown.join(", ") } else { format!("{}, and {more} more", shown.join(", ")) }
}

/// An error unless the files in `src` are those of the tree `id`, `listing` being what `git ls-tree` said of it.
pub(in crate::cmd) fn check(src: &Path, listing: &[u8], id: &str) -> anyhow::Result<()> {
    let (want, have) = (commits(listing, id, None)?, on_disk(src, &Known::default())?);
    let wrong = differ(&want, &have);
    if wrong.is_empty() { Ok(()) } else { Err(NotTheCommits(few(&wrong)).into()) }
}

/// Whether the files in `src` are those of the tree `tree`.
pub(super) fn is(src: &Path, tree: &str) -> anyhow::Result<bool> {
    let want = id(tree).with_context(|| format!("{tree:?} isn't a tree's id"))?;
    Ok(root(&on_disk(src, &Known::default())?) == want)
}

/// A commit's tree as git has it, `listing` being what `git ls-tree` said: an error when its entries don't give the tree's
/// id, or `tree`, mek's word on it, is another.
pub(super) fn commits(listing: &[u8], id: &str, tree: Option<&str>) -> anyhow::Result<Listing> {
    let want = listed(listing)?;
    let has = hex(&root(&want));
    anyhow::ensure!(has == id, "git's list of the commit's files gives the tree {has}, not {id}");
    if let Some(tree) = tree {
        anyhow::ensure!(tree == id, "the commit's tree is {id}, and mek asked for {tree}");
    }
    Ok(want)
}

#[cfg(test)]
mod tests;
