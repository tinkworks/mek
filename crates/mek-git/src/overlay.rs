//! Commits that GitHub doesn't have, made beside a mirror and never in it (#45): files sent before their push, as a
//! commit on one the mirror has, and its merge into the target.
//!
//! An [`Overlay`] is a bare repository of its own that borrows the mirror's objects (git's alternates). Its new objects
//! are only in its own directory, so whoever can read any object of the mirror by its id still can't read work that
//! isn't pushed, and they are gone when the overlay is dropped.
//!
//! The same files on the same commits make the same ids: names and dates in the commits are constants.

use crate::{Error, Name, Store, git, hex, run, run_with_writer};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;

/// Where the overlays are under a store's root. No owner is it: a [`Name`]'s part never starts with `.`.
const DIR: &str = ".unpushed";

/// The branch the change's commit is on, in the overlay alone.
const BRANCH: &str = "refs/heads/unpushed";

/// What a change does to one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    Delete,
    Write { mode: &'static str, bytes: Vec<u8> },
}

/// A repository over a mirror, deleted when dropped.
#[derive(Debug)]
pub struct Overlay {
    store: Store,
    name: Name,
    root: PathBuf,
}

impl Store {
    /// Deletes every overlay, those a mek that stopped left behind: for its start, before it makes one.
    ///
    /// # Errors
    /// [`Error::Dir`] if they couldn't be deleted.
    pub fn clear_overlays(&self) -> Result<(), Error> {
        let path = self.root.join(DIR);
        match std::fs::remove_dir_all(&path) {
            Err(source) if source.kind() != std::io::ErrorKind::NotFound => Err(Error::Dir { path, source }),
            _ => Ok(()),
        }
    }

    /// An empty overlay over `name`'s mirror. `key` (letters and digits) names it: one left there by a mek that
    /// stopped is replaced, so a caller uses one key of a repository once at a time.
    ///
    /// # Errors
    /// [`Error::Id`] for another key; [`Error`] if the directory couldn't be made or git failed.
    pub fn overlay(&self, name: &Name, key: &str) -> Result<Overlay, Error> {
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Error::Id(key.escape_debug().to_string()));
        }
        // `+` is in no name and no key, so two repositories never share one.
        let root = self.root.join(DIR).join(format!("{}+{}+{key}", name.owner, name.repo));
        let dir = |source| Error::Dir { path: root.clone(), source };
        match std::fs::remove_dir_all(&root) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(dir(error)),
            _ => {}
        }
        // From here a failure drops it, and with it what was made.
        let overlay = Overlay { store: Store::new(root.clone()), name: name.clone(), root: root.clone() };
        let path = overlay.store.path(name);
        std::fs::create_dir_all(&path).map_err(dir)?;
        run("init", git(&path).args(["init", "--bare", "--quiet"]))?;
        // Absolute: git reads a relative one from the overlay's own objects.
        let objects = std::fs::canonicalize(self.path(name).join("objects")).map_err(dir)?;
        let mut line = objects.into_os_string();
        line.push("\n");
        std::fs::write(path.join("objects/info/alternates"), line.as_encoded_bytes()).map_err(dir)?;
        Ok(overlay)
    }
}

impl Overlay {
    /// The overlay as a store, to read its commits and the mirror's from.
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The commit of `base`'s files with `edits` made to them. One `git fast-import`, which reads the
    /// contents as they are written: no copy of them is made.
    ///
    /// # Errors
    /// [`Error::Id`] for a base that isn't hex or a path with a line break; [`Error`] if git failed, as it does
    /// without `base`.
    pub fn commit(&self, base: &str, edits: &[(String, Edit)]) -> Result<String, Error> {
        let mut start = format!("commit {BRANCH}\ncommitter {WHO} <{EMAIL}> 0 +0000\ndata 0\nfrom {}\n", hex(base)?);
        // Deletions first: a directory may have become a file.
        for (path, edit) in edits {
            if *edit == Edit::Delete {
                start.push_str(&format!("D {}\n", quoted(path)?));
            }
        }
        let mut writes = Vec::new();
        for (path, edit) in edits {
            if let Edit::Write { mode, bytes } = edit {
                writes.push((format!("M {mode} inline {}\ndata {}\n", quoted(path)?, bytes.len()), bytes));
            }
        }
        let path = self.store.path(&self.name);
        let mut import = git(&path);
        import.args(["fast-import", "--quiet", "--done", "--date-format=raw"]);
        run_with_writer("fast-import", &mut import, |stdin| {
            stdin.write_all(start.as_bytes())?;
            for (head, bytes) in writes {
                stdin.write_all(head.as_bytes())?;
                stdin.write_all(bytes)?;
                stdin.write_all(b"\n")?;
            }
            stdin.write_all(b"done\n")
        })?;
        id(&run("rev-parse", git(&path).args(["rev-parse", "--verify", BRANCH]))?.stdout)
    }

    /// The merge of `change` into `target`, as GitHub makes a pull request's: `target` is its first parent. `None` when
    /// they conflict.
    ///
    /// # Errors
    /// [`Error`] if git failed; [`Error::Id`] for an id that isn't hex.
    pub fn merge(&self, target: &str, change: &str) -> Result<Option<String>, Error> {
        let (target, change, path) = (hex(target)?, hex(change)?, self.store.path(&self.name));
        let mut merge = git(&path);
        merge.args(["merge-tree", "--write-tree", "--no-messages", target, change]);
        let output = merge.output().map_err(|source| Error::Start { what: "merge-tree", source })?;
        let tree = match output.status.code() {
            Some(0) => id(&output.stdout)?,
            // It exits with 1 for a commit that isn't there too, and then it printed no tree.
            Some(1) if id(&output.stdout).is_ok() => return Ok(None),
            _ => {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().chars().take(2000).collect();
                return Err(Error::Git { what: "merge-tree", status: output.status.to_string(), stderr });
            }
        };
        let mut commit = git(&path);
        constant(&mut commit).args(["commit-tree", "-m", "unpushed", "-p", target, "-p", change, &tree]);
        id(&run("commit-tree", &mut commit)?.stdout).map(Some)
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.root) {
            tracing::warn!(%error, "couldn't delete an overlay of unpushed files; the next one of its worktree does");
        }
    }
}

const WHO: &str = "mek";
const EMAIL: &str = "mek@localhost";

/// The same author, committer and date for every commit.
fn constant(command: &mut Command) -> &mut Command {
    for who in ["AUTHOR", "COMMITTER"] {
        command.env(format!("GIT_{who}_NAME"), WHO).env(format!("GIT_{who}_EMAIL"), EMAIL).env(format!("GIT_{who}_DATE"), "@0 +0000");
    }
    command
}

/// An object's id, as git printed it on its first line: a conflict's files follow.
fn id(stdout: &[u8]) -> Result<String, Error> {
    let text = String::from_utf8_lossy(stdout);
    let id = hex(text.lines().next().unwrap_or_default())?;
    if id.len() < 40 { Err(Error::Id(id.to_owned())) } else { Ok(id.to_owned()) }
}

/// `path` quoted for fast-import, whose commands are lines.
fn quoted(path: &str) -> Result<String, Error> {
    if path.is_empty() || path.contains(['\n', '\r', '\0']) {
        return Err(Error::Id(path.escape_debug().to_string()));
    }
    Ok(format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\"")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Blob;
    use crate::tests::{head, remote};
    use mek_core::clock::System;
    use mek_testkit::Scratch;
    use std::path::Path;

    fn write(text: &str) -> Edit {
        Edit::Write { mode: "100644", bytes: text.as_bytes().to_vec() }
    }

    /// A store with a mirror of a repository that has `a.txt` ("one"), and its one commit.
    fn mirror(scratch: &Scratch) -> (Store, Name, String) {
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let url = remote(&source);
        let (store, name) = (Store::new(scratch.join("git")), Name::parse("o/r").expect("a name"));
        store.fetch(&System, &name, &url, None).expect("mirror");
        (store, name, head(&source, "HEAD"))
    }

    fn paths(store: &Store, name: &Name, at: &str) -> Vec<String> {
        store.tree(name, at).expect("tree").into_iter().map(|e| format!("{} {}", e.mode, e.path)).collect()
    }

    #[test]
    fn a_change_is_merged_beside_the_mirror_and_leaves_nothing() {
        let scratch = Scratch::new("overlay");
        let (store, name, base) = mirror(&scratch);
        let overlay = store.overlay(&name, "k1").expect("overlay");
        let odd = "dir/a \"quoted\\ é\".txt";
        let edits = [
            ("a.txt".to_owned(), Edit::Delete),
            // What was a file is a directory, and a binary file has line breaks and no last one.
            ("a.txt/b".to_owned(), Edit::Write { mode: "100755", bytes: b"\0x\ndone\n\xff".to_vec() }),
            (odd.to_owned(), write("two")),
            ("gone".to_owned(), Edit::Delete),
        ];
        let change = overlay.commit(&base, &edits).expect("commit");
        assert_eq!(paths(overlay.store(), &name, &change), ["100755 a.txt/b".to_owned(), format!("100644 {odd}")]);
        let read = overlay.store().reader(&name).expect("reader").read(&change, "a.txt/b", 100).expect("read");
        assert_eq!(read, Blob::Bytes(b"\0x\ndone\n\xff".to_vec()));

        // The target moved on meanwhile.
        let target = overlay.commit(&base, &[("c.txt".to_owned(), write("three"))]).expect_err("the branch is there");
        assert!(matches!(target, Error::Git { .. }), "one change for one overlay: {target}");
        let other = store.overlay(&name, "k2").expect("overlay");
        let target = other.commit(&base, &[("c.txt".to_owned(), write("three"))]).expect("commit");
        let change = other_change(&other, &base);
        let merge = other.merge(&target, &change).expect("merge").expect("no conflict");
        assert_eq!(paths(other.store(), &name, &merge), ["100644 a.txt", "100644 c.txt", "100644 d.txt"]);
        assert_eq!(other.store().changed(&name, &target, &merge).expect("changed"), ["d.txt"]);

        // The mirror has none of it, and nothing is left.
        for id in [&change, &target, &merge] {
            assert!(!store.has(&name, &[id]).expect("has"), "the mirror has {id}");
        }
        drop((overlay, other));
        let left = std::fs::read_dir(scratch.join("git").join(DIR)).expect("read").count();
        assert_eq!(left, 0);
    }

    /// Another commit on `base`, in the same overlay: its branch is moved away first.
    fn other_change(overlay: &Overlay, base: &str) -> String {
        run("update-ref", git(&overlay.store.path(&overlay.name)).args(["update-ref", "-d", BRANCH])).expect("update-ref");
        overlay.commit(base, &[("d.txt".to_owned(), write("four"))]).expect("commit")
    }

    /// One worktree's id can come with two repositories: neither takes the other's overlay away.
    #[test]
    fn two_repositories_have_their_own_overlays() {
        let scratch = Scratch::new("overlay-two");
        let (store, name, base) = mirror(&scratch);
        let other = Name::parse("o/other").expect("a name");
        store.fetch(&System, &other, scratch.join("remote").to_str().expect("UTF-8"), None).expect("mirror");
        let first = store.overlay(&name, "k").expect("overlay");
        let change = first.commit(&base, &[("b.txt".to_owned(), write("b"))]).expect("commit");
        drop(store.overlay(&other, "k").expect("overlay"));
        assert_eq!(paths(first.store(), &name, &change), ["100644 a.txt", "100644 b.txt"]);
    }

    #[test]
    fn a_conflict_is_no_merge() {
        let scratch = Scratch::new("overlay-conflict");
        let (store, name, base) = mirror(&scratch);
        let overlay = store.overlay(&name, "k").expect("overlay");
        let target = overlay.commit(&base, &[("a.txt".to_owned(), write("x\n"))]).expect("commit");
        run("update-ref", git(&overlay.store.path(&name)).args(["update-ref", "-d", BRANCH])).expect("update-ref");
        let change = overlay.commit(&base, &[("a.txt".to_owned(), write("y\n"))]).expect("commit");
        assert_eq!(overlay.merge(&target, &change).expect("merge"), None);
        assert!(overlay.merge(&target, &"0".repeat(40)).is_err(), "a commit that isn't there is no conflict");
    }

    /// The same files on the same commits have the same ids, and an overlay left behind is no trouble.
    #[test]
    fn the_same_files_have_the_same_id() {
        let scratch = Scratch::new("overlay-same");
        let (store, name, base) = mirror(&scratch);
        let made = || {
            let overlay = store.overlay(&name, "k").expect("overlay");
            let change = overlay.commit(&base, &[("b.txt".to_owned(), write("b"))]).expect("commit");
            let merge = overlay.merge(&base, &change).expect("merge").expect("no conflict");
            std::mem::forget(overlay);
            (change, merge)
        };
        assert_eq!(made(), made());
        let left = || std::fs::read_dir(scratch.join("git").join(DIR)).map_or(0, Iterator::count);
        assert_eq!(left(), 1);
        store.clear_overlays().expect("clear");
        assert_eq!(left(), 0);
        store.clear_overlays().expect("nothing to clear");
    }

    #[test]
    fn what_git_would_read_otherwise_is_refused() {
        let scratch = Scratch::new("overlay-refused");
        let (store, name, base) = mirror(&scratch);
        for key in ["", "..", "a/b"] {
            assert!(matches!(store.overlay(&name, key), Err(Error::Id(_))), "{key}");
        }
        let overlay = store.overlay(&name, "k").expect("overlay");
        for path in ["", "a\nM 100644 inline b"] {
            assert!(matches!(overlay.commit(&base, &[(path.to_owned(), write("x"))]), Err(Error::Id(_))), "{path:?}");
        }
        assert!(matches!(overlay.commit("--help", &[]), Err(Error::Id(_))));
        assert!(Path::new(&scratch.join("git")).exists());
    }
}
