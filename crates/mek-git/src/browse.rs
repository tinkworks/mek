//! What a person browsing a mirror reads: its branches and tags, one directory of a commit, one file, a page of
//! commits, and what changed between two ([`Change`], [`Patch`]).
//!
//! **Text from a request never reaches git.** A caller picks a ref from [`Store::browse_refs`] and passes its
//! object id on; every revision given to git here is that id, or one git printed, checked to be hex. A path is
//! walked one directory at a time, its names compared with what `git ls-tree` lists, and a cursor is compared with
//! what `git log` prints.
//!
//! **Every read ends.** Each has a deadline, past which git is killed, and a cap on what it may print
//! ([`Failure`]). These block: call them off the async runtime.

mod diff;

pub use diff::{Change, Patch};

use crate::{Entry, Name, Ref, Store, git, hex};
use mek_core::clock::Clock;
use std::io::{Read as _, Write as _};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Instant;

/// The most `git for-each-ref` may print: some 80,000 branches and tags.
const MAX_REFS: usize = 8 << 20;
/// The most `git ls-tree` may print for one directory: some 100,000 entries.
const MAX_DIRECTORY: usize = 8 << 20;
/// The most commits walked from a ref to find a page's cursor and fill the page.
const MAX_WALK: usize = 200_000;
/// The longest field of a commit's record that is read.
const MAX_FIELD: usize = 1 << 20;
/// The longest subject or author kept, in characters.
const MAX_TEXT: usize = 500;

/// Why a read gave nothing.
#[derive(Debug, thiserror::Error)]
pub enum Failure {
    /// git couldn't run, or failed.
    #[error(transparent)]
    Git(#[from] crate::Error),
    /// The deadline passed.
    #[error("git took too long")]
    Timeout,
    /// More than this reads.
    #[error("too large to read")]
    TooLarge,
    /// The cursor isn't in the history it pages.
    #[error("no such commit in this history")]
    Cursor,
}

/// Until when a read may run.
#[derive(Clone, Copy)]
pub struct Deadline<'a> {
    /// The clock `at` is on.
    pub clock: &'a dyn Clock,
    /// When git is killed.
    pub at: Instant,
}

/// A commit, as a list shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Commit {
    /// Its id.
    pub id: String,
    /// Its parents' ids, the first parent first.
    pub parents: Vec<String>,
    /// When it was committed, in seconds since the Unix epoch.
    pub committed: i64,
    /// Its author's name. No address: nothing that shows commits needs one.
    pub author: String,
    /// The first paragraph of its message, on one line.
    pub subject: String,
}

/// A page of commits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Commits {
    /// Newest first, as `git log` orders them.
    pub commits: Vec<Commit>,
    /// Whether there are more after these.
    pub more: bool,
}

impl Store {
    /// `name`'s branches and tags, sorted by name; `None` while there is no mirror of it to read (none yet, or its
    /// first fill hasn't brought a ref).
    ///
    /// # Errors
    /// [`Failure`].
    pub fn browse_refs(&self, name: &Name, deadline: Deadline<'_>) -> Result<Option<Vec<Ref>>, Failure> {
        let path = self.path(name);
        if !path.join("HEAD").is_file() {
            return Ok(None);
        }
        let mut command = git(&path);
        command.args(["for-each-ref", "--format=%(objectname) %(refname)", "refs/heads", "refs/tags"]);
        let output = capped("for-each-ref", command, Vec::new(), deadline, MAX_REFS)?;
        let mut refs: Vec<Ref> = String::from_utf8_lossy(&output)
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(object, name)| Ref { name: name.to_owned(), object: object.to_owned() })
            .collect();
        refs.sort();
        Ok((!refs.is_empty()).then_some(refs))
    }

    /// The commit that `object` (hex, a ref's) is or tags; `None` for a tag of a file or a directory.
    ///
    /// # Errors
    /// [`Failure`].
    pub fn commit_of(&self, name: &Name, object: &str, deadline: Deadline<'_>) -> Result<Option<String>, Failure> {
        let mut command = git(&self.path(name));
        command.args(["rev-parse", "--verify", "--quiet", &format!("{}^{{commit}}", hex(object)?)]);
        match capped("rev-parse", command, Vec::new(), deadline, 1024) {
            Ok(output) => Ok(Some(String::from_utf8_lossy(&output).trim().to_owned())),
            Err(Failure::Git(crate::Error::Git { .. })) => Ok(None),
            Err(failure) => Err(failure),
        }
    }

    /// The entries of the directory at `path` (its names from the top, none for the top) in `commit`, each with its
    /// name as its `path`; `None` when there is no directory there.
    ///
    /// # Errors
    /// [`Failure`].
    pub fn directory(&self, name: &Name, commit: &str, path: &[&str], deadline: Deadline<'_>) -> Result<Option<Vec<Entry>>, Failure> {
        let mut entries = self.list(name, &format!("{}^{{tree}}", hex(commit)?), deadline)?;
        for part in path {
            let Some(next) = entries.iter().find(|entry| entry.path == *part && entry.kind == "tree") else { return Ok(None) };
            entries = self.list(name, hex(&next.object)?, deadline)?;
        }
        Ok(Some(entries))
    }

    /// One directory: `tree` is a revision made here, never a request's.
    fn list(&self, name: &Name, tree: &str, deadline: Deadline<'_>) -> Result<Vec<Entry>, Failure> {
        let mut command = git(&self.path(name));
        command.args(["ls-tree", "-z", tree, "--"]);
        let output = capped("ls-tree", command, Vec::new(), deadline, MAX_DIRECTORY)?;
        output.split(|b| *b == 0).filter(|line| !line.is_empty()).map(|line| Entry::parse(line).map_err(Failure::Git)).collect()
    }

    /// The size of each of `objects` (hex ids), in order; `None` for one that isn't here.
    ///
    /// # Errors
    /// [`Failure`].
    pub fn sizes(&self, name: &Name, objects: &[&str], deadline: Deadline<'_>) -> Result<Vec<Option<u64>>, Failure> {
        if objects.is_empty() {
            return Ok(Vec::new());
        }
        let mut input = Vec::new();
        for object in objects {
            input.extend_from_slice(hex(object)?.as_bytes());
            input.push(b'\n');
        }
        let max = objects.len().saturating_mul(256);
        let mut command = git(&self.path(name));
        command.args(["cat-file", "--batch-check=%(objectsize)"]);
        let output = capped("cat-file", command, input, deadline, max)?;
        // A missing object answers `<id> missing`, which is no number.
        Ok(String::from_utf8_lossy(&output).lines().map(|line| line.parse().ok()).collect())
    }

    /// The bytes of the blob `object` (hex), of at most `max`.
    ///
    /// # Errors
    /// [`Failure`]; [`Failure::TooLarge`] past `max`.
    pub fn blob(&self, name: &Name, object: &str, max: usize, deadline: Deadline<'_>) -> Result<Vec<u8>, Failure> {
        let mut command = git(&self.path(name));
        command.args(["cat-file", "blob", hex(object)?]);
        capped("cat-file", command, Vec::new(), deadline, max)
    }

    /// `limit` commits of `commit`'s history, newest first: from the start, or those after the commit `before`,
    /// which is only compared with what git prints.
    ///
    /// # Errors
    /// [`Failure`]; [`Failure::Cursor`] when `before` isn't within the history walked.
    pub fn commits(
        &self,
        name: &Name,
        commit: &str,
        before: Option<&str>,
        limit: usize,
        deadline: Deadline<'_>,
    ) -> Result<Commits, Failure> {
        let mut command = git(&self.path(name));
        command.args(["log", "-z", "--no-show-signature", "--no-decorate", "--format=%H%x00%P%x00%ct%x00%an%x00%s", hex(commit)?, "--"]);
        let mut page = Commits::default();
        let mut after = before;
        let (mut records, mut walked) = (Records::default(), 0_usize);
        streamed("log", command, Vec::new(), deadline, &mut |chunk: &[u8]| {
            for piece in chunk.split_inclusive(|b| *b == 0) {
                let Some([id, parents, committed, author, subject]) = records.piece(piece)? else { continue };
                walked = walked.saturating_add(1);
                if let Some(cursor) = after {
                    if cursor == id {
                        after = None;
                    }
                } else if page.commits.len() == limit {
                    page.more = true;
                    return Ok(false);
                } else {
                    page.commits.push(Commit {
                        id,
                        parents: parents.split_whitespace().map(str::to_owned).collect(),
                        committed: committed.parse().unwrap_or_default(),
                        author: author.chars().take(MAX_TEXT).collect(),
                        subject: subject.chars().take(MAX_TEXT).collect(),
                    });
                }
                if walked >= MAX_WALK {
                    return if after.is_some() { Err(Failure::TooLarge) } else { Ok(false) };
                }
            }
            Ok(true)
        })?;
        if after.is_some() {
            return Err(Failure::Cursor);
        }
        Ok(page)
    }
}

/// The records of `git log -z` with four `%x00` in its format: five fields, each ended by a zero byte, however the
/// bytes are cut into chunks.
#[derive(Default)]
struct Records {
    pending: Vec<u8>,
    fields: Vec<String>,
}

impl Records {
    /// Takes the next bytes, with no zero byte but perhaps the last; a record when they end one.
    fn piece(&mut self, piece: &[u8]) -> Result<Option<[String; 5]>, Failure> {
        let (bytes, ends) = piece.strip_suffix(&[0]).map_or((piece, false), |bytes| (bytes, true));
        if bytes.len() > MAX_FIELD.saturating_sub(self.pending.len()) {
            return Err(Failure::TooLarge);
        }
        self.pending.extend_from_slice(bytes);
        if !ends {
            return Ok(None);
        }
        self.fields.push(String::from_utf8_lossy(&self.pending).into_owned());
        self.pending.clear();
        if self.fields.len() < 5 {
            return Ok(None);
        }
        Ok(<[String; 5]>::try_from(std::mem::take(&mut self.fields)).ok())
    }
}

/// What `command` printed, at most `max` bytes of it.
pub(crate) fn capped(what: &'static str, command: Command, input: Vec<u8>, deadline: Deadline<'_>, max: usize) -> Result<Vec<u8>, Failure> {
    let mut output = Vec::new();
    streamed(what, command, input, deadline, &mut |chunk: &[u8]| {
        if chunk.len() > max.saturating_sub(output.len()) {
            return Err(Failure::TooLarge);
        }
        output.extend_from_slice(chunk);
        Ok(true)
    })?;
    Ok(output)
}

/// Runs `command` with `input` on its stdin, giving `sink` what it prints as it comes, until it ends, `sink` has
/// enough (`Ok(false)`) or fails, or the deadline passes. git is killed and reaped in every case.
pub(crate) fn streamed(
    what: &'static str,
    mut command: Command,
    input: Vec<u8>,
    deadline: Deadline<'_>,
    sink: &mut dyn FnMut(&[u8]) -> Result<bool, Failure>,
) -> Result<(), Failure> {
    let start = |source| Failure::Git(crate::Error::Start { what, source });
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().map_err(start)?;
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let ended = std::thread::scope(|scope| {
        // Written beside the reads: an answer longer than a pipe holds would otherwise stop both ends.
        scope.spawn(move || stdin.map(|mut stdin| stdin.write_all(&input)));
        let (send, receive) = mpsc::sync_channel::<Vec<u8>>(4);
        scope.spawn(move || {
            let Some(mut stdout) = stdout else { return };
            let mut buffer = vec![0; 64 << 10];
            while let Ok(read) = stdout.read(&mut buffer) {
                if read == 0 || send.send(buffer.get(..read).unwrap_or_default().to_vec()).is_err() {
                    return;
                }
            }
        });
        let ended = loop {
            let left = deadline.at.saturating_duration_since(deadline.clock.now());
            if left.is_zero() {
                break Err(Failure::Timeout);
            }
            match receive.recv_timeout(left) {
                Ok(chunk) => match sink(&chunk) {
                    Ok(true) => {}
                    Ok(false) => break Ok(false),
                    Err(failure) => break Err(failure),
                },
                Err(mpsc::RecvTimeoutError::Timeout) => break Err(Failure::Timeout),
                Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(true),
            }
        };
        // A reader or a writer blocked on a pipe ends only when git does.
        if !matches!(ended, Ok(true)) {
            let _ = child.kill();
        }
        drop(receive);
        ended
    });
    let status = child.wait().map_err(start)?;
    if ended? && !status.success() {
        return Err(Failure::Git(crate::Error::Git { what, status: status.to_string(), stderr: String::new() }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_core::clock::{Fake, System};
    use mek_testkit::Scratch;
    use std::path::Path;
    use std::time::Duration;

    /// A mirror of a repository with two commits on `main`, an annotated tag and a tag of a file.
    fn mirror(scratch: &Scratch) -> (Store, Name) {
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let work = |args: &[&str]| {
            let mut command = git(&source.join(".git"));
            command.arg("--work-tree").arg(&source).args(args);
            command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
            command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
            crate::run("test", &mut command).expect("git in the remote");
        };
        let write = |path: &str, text: &str| {
            let path = source.join(path);
            std::fs::create_dir_all(path.parent().unwrap_or(Path::new("."))).expect("dirs");
            std::fs::write(path, text).expect("write");
        };
        work(&["init", "--quiet", "--initial-branch=main"]);
        write("a.txt", "one\n");
        write("dir/deep/b c.txt", "two\n");
        work(&["add", "."]);
        work(&["commit", "--quiet", "-m", "first"]);
        work(&["tag", "-a", "v1", "-m", "v1"]);
        work(&["tag", "a-file", "HEAD:a.txt"]);
        work(&["commit", "--quiet", "--allow-empty", "-m", "second\nstill the subject\n\nbody"]);
        let store = Store::new(scratch.join("mirror"));
        let name = Name::parse("o/r").expect("a name");
        store.fetch(&System, &name, source.to_str().expect("UTF-8"), None).expect("fetch");
        (store, name)
    }

    fn soon(clock: &System) -> Deadline<'_> {
        let now = clock.now();
        Deadline { clock, at: now.checked_add(Duration::from_secs(60)).unwrap_or(now) }
    }

    #[test]
    fn a_mirror_is_read_by_the_ids_of_its_refs() {
        let scratch = Scratch::new("git-browse");
        let (store, name) = mirror(&scratch);
        let clock = System;
        assert!(store.browse_refs(&Name::parse("o/none").expect("a name"), soon(&clock)).expect("read").is_none());
        let refs = store.browse_refs(&name, soon(&clock)).expect("read").expect("a mirror");
        let named: Vec<&str> = refs.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(named, ["refs/heads/main", "refs/tags/a-file", "refs/tags/v1"]);
        let commit_of = |i: usize| store.commit_of(&name, &refs[i].object, soon(&clock)).expect("read");
        let head = commit_of(0).expect("main's commit");
        assert_eq!(commit_of(1), None, "a tag of a file names no commit");
        let tagged = commit_of(2).expect("an annotated tag's commit");
        assert_ne!(tagged, refs[2].object);

        let top = store.directory(&name, &head, &[], soon(&clock)).expect("read").expect("the top");
        assert_eq!(top.iter().map(|e| (e.path.as_str(), e.kind.as_str())).collect::<Vec<_>>(), [("a.txt", "blob"), ("dir", "tree")]);
        let deep = store.directory(&name, &head, &["dir", "deep"], soon(&clock)).expect("read").expect("a directory");
        assert_eq!(deep[0].path, "b c.txt");
        for none in [&["a.txt"][..], &["nope"], &["dir", "nope"]] {
            assert!(store.directory(&name, &head, none, soon(&clock)).expect("read").is_none(), "{none:?}");
        }
        let id = deep[0].object.as_str();
        assert_eq!(store.sizes(&name, &[id, &"0".repeat(40)], soon(&clock)).expect("sizes"), [Some(4), None]);
        assert_eq!(store.blob(&name, id, 4, soon(&clock)).expect("blob"), b"two\n");
        assert!(matches!(store.blob(&name, id, 3, soon(&clock)), Err(Failure::TooLarge)));

        let first = store.commits(&name, &head, None, 1, soon(&clock)).expect("log");
        assert_eq!(
            (first.commits[0].subject.as_str(), first.commits[0].author.as_str(), first.more),
            ("second still the subject", "t", true)
        );
        assert_eq!(first.commits[0].parents, std::slice::from_ref(&tagged));
        let rest = store.commits(&name, &head, Some(&head), 1, soon(&clock)).expect("log");
        assert_eq!((rest.commits[0].id.clone(), rest.more), (tagged.clone(), false));
        assert_eq!(store.commits(&name, &head, Some(&tagged), 5, soon(&clock)).expect("log"), Commits::default());
        for cursor in ["--all", "main", &"0".repeat(40)] {
            assert!(matches!(store.commits(&name, &head, Some(cursor), 1, soon(&clock)), Err(Failure::Cursor)), "{cursor}");
        }
        for option in ["--all", "main", "HEAD~1"] {
            assert!(store.commit_of(&name, option, soon(&clock)).is_err(), "{option}");
            assert!(store.directory(&name, option, &[], soon(&clock)).is_err(), "{option}");
            assert!(store.commits(&name, option, None, 1, soon(&clock)).is_err(), "{option}");
        }
    }

    #[test]
    fn a_read_past_its_deadline_is_stopped() {
        let scratch = Scratch::new("git-browse-late");
        let (store, name) = mirror(&scratch);
        let clock = Fake::at_unix(0);
        let late = Deadline { clock: &clock, at: clock.now() };
        assert!(matches!(store.browse_refs(&name, late), Err(Failure::Timeout)));
    }
}

#[cfg(test)]
mod props {
    use super::*;

    fn read(chunks: &[&[u8]]) -> Vec<[String; 5]> {
        let mut records = Records::default();
        let pieces = chunks.iter().flat_map(|chunk| chunk.split_inclusive(|b| *b == 0));
        pieces.filter_map(|piece| records.piece(piece).expect("short fields")).collect()
    }

    /// Torn anywhere, or into single bytes, the records are the same: empty fields and characters of several bytes
    /// included.
    #[test]
    fn records_survive_any_tear() {
        let log = "a1\0\x001\0Zo\u{eb}\0first\0b2\0a1 c3\x002\0\0\u{2603} second\0".as_bytes();
        let whole = read(&[log]);
        assert_eq!(whole.len(), 2);
        assert_eq!(whole[1], ["b2", "a1 c3", "2", "", "\u{2603} second"].map(str::to_owned));
        for i in 0..=log.len() {
            for j in i..=log.len() {
                assert_eq!(read(&[&log[..i], &log[i..j], &log[j..]]), whole, "{i} {j}");
            }
        }
        assert_eq!(read(&log.chunks(1).collect::<Vec<_>>()), whole);
    }

    #[test]
    fn a_field_has_a_longest() {
        let mut records = Records::default();
        assert!(records.piece(&vec![b'x'; MAX_FIELD]).expect("at the cap").is_none());
        assert!(matches!(records.piece(b"x"), Err(Failure::TooLarge)));
    }
}
