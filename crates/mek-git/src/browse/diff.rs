//! What changed between two commits of a mirror: the files with their counts, and one file's hunks.
//!
//! As in [`super`], no text from a request reaches git: the two commits are hex ids, and the only names given to
//! git are those it listed itself, as literal pathspecs after `--`. Attributes' drivers and text conversions are off.

use super::{Deadline, Failure, capped};
use crate::{Name, Store, git, hex};
use std::process::Command;

/// The most the list of changes may print: some 30,000 files.
const MAX_CHANGES: usize = 8 << 20;
/// What a patch's headers may add to its hunks: two names of the longest path, twice, and modes and ids.
const MAX_HEADERS: usize = 64 << 10;

/// One changed file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// Its name after the change; before it for a removed file. Bytes that aren't UTF-8 are replaced.
    pub path: String,
    /// Its earlier name, when it was renamed.
    pub previous: Option<String>,
    /// git's letter: `A`, `D`, `M`, `R` or `T`.
    pub status: char,
    /// Lines added and removed; `None` for a binary file.
    pub lines: Option<(u64, u64)>,
    /// Whether a name isn't UTF-8, so that its patch can't be asked of git by name.
    pub unreadable: bool,
}

/// One file's hunks, from the first `@@`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Patch {
    /// Empty when no line changed, as for a pure rename.
    Text(String),
    /// The file is binary, or isn't UTF-8.
    Binary,
    /// Longer than the caller reads, in bytes or in lines.
    TooLarge,
}

/// `git diff` of two commits with what a stranger's repository can't change.
fn diff(store: &Store, name: &Name, from: &str, to: &str, format: &[&str]) -> Result<Command, Failure> {
    let (from, to) = (hex(from)?, hex(to)?);
    let mut command = git(&store.path(name));
    command.args(["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--find-renames", "--diff-algorithm=myers"]);
    command.args(["--indent-heuristic", "--submodule=short"]).args(format).args([from, to, "--"]);
    Ok(command)
}

impl Store {
    /// The files that differ between the commits `from` and `to` (hex ids), renames found, in git's order. For a
    /// pull request `from` is the merge base and `to` its head.
    ///
    /// # Errors
    /// [`Failure`].
    pub fn changes(&self, name: &Name, from: &str, to: &str, deadline: Deadline<'_>) -> Result<Vec<Change>, Failure> {
        let command = diff(self, name, from, to, &["--raw", "--numstat", "--no-abbrev", "-z"])?;
        parse(&capped("diff", command, Vec::new(), deadline, MAX_CHANGES)?)
    }

    /// The hunks of `change`, one of [`Store::changes`]' of the same two commits: at most `bytes` of them and
    /// `lines` lines.
    ///
    /// # Errors
    /// [`Failure`].
    pub fn patch(
        &self,
        name: &Name,
        from: &str,
        to: &str,
        change: &Change,
        (bytes, lines): (usize, usize),
        deadline: Deadline<'_>,
    ) -> Result<Patch, Failure> {
        // A name that isn't text can't be given back to git as it was: its hunks aren't sent either.
        if change.lines.is_none() || change.unreadable {
            return Ok(Patch::Binary);
        }
        // Asked before git prints it: a huge diff isn't read to be thrown away.
        let changed = change.lines.map_or(0, |(added, removed)| added.saturating_add(removed));
        if u64::try_from(lines).is_ok_and(|most| changed > most) {
            return Ok(Patch::TooLarge);
        }
        // `--unified` also asks for a patch, so only here.
        let mut command = diff(self, name, from, to, &["--unified=3"])?;
        let names: Vec<&str> = [Some(change.path.as_str()), change.previous.as_deref()].into_iter().flatten().collect();
        for path in &names {
            command.arg(format!(":(top,literal){path}"));
            // A directory of the same name on the other side isn't this file.
            let below = format!("{path}/");
            if !names.iter().any(|other| other.starts_with(&below)) {
                command.arg(format!(":(top,exclude,literal){below}"));
            }
        }
        match capped("diff", command, Vec::new(), deadline, bytes.saturating_add(MAX_HEADERS)) {
            Ok(output) => Ok(hunks(&output, (bytes, lines))),
            Err(Failure::TooLarge) => Ok(Patch::TooLarge),
            Err(failure) => Err(failure),
        }
    }
}

/// The hunks of what `git diff` printed for one file, without the headers: GitHub's `patch`.
fn hunks(output: &[u8], (bytes, lines): (usize, usize)) -> Patch {
    let mut patch = Vec::new();
    let (mut inside, mut binary, mut count) = (false, false, 0_usize);
    for line in output.split_inclusive(|b| *b == b'\n') {
        // A hunk's lines begin with ` `, `+`, `-`, `\` or `@`.
        if line.starts_with(b"diff --git ") {
            inside = false;
        } else if line.starts_with(b"@@") {
            inside = true;
        }
        if inside {
            count = count.saturating_add(1);
            patch.extend_from_slice(line);
        } else if line.starts_with(b"Binary files ") {
            binary = true;
        }
    }
    if patch.len() > bytes || count > lines {
        return Patch::TooLarge;
    }
    if patch.ends_with(b"\n") {
        patch.pop();
    }
    match String::from_utf8(patch) {
        Ok(text) if !binary && !text.contains('\0') => Patch::Text(text),
        _ => Patch::Binary,
    }
}

/// `git diff --raw --numstat -z`: every raw record (`:modes ids status`, then one name, or two for a rename), then
/// a count record for each in the same order (`added removed name`, or an empty name and then the two).
fn parse(output: &[u8]) -> Result<Vec<Change>, Failure> {
    let bad = || Failure::Git(crate::Error::Read("git's list of changes isn't as documented".to_owned()));
    let Some(output) = output.strip_suffix(&[0]) else { return if output.is_empty() { Ok(Vec::new()) } else { Err(bad()) } };
    let mut fields = output.split(|b| *b == 0);
    let mut changes: Vec<Change> = Vec::new();
    let mut counted = 0_usize;
    while let Some(field) = fields.next() {
        if field.starts_with(b":") && counted == 0 {
            let status = field.rsplit(|b| *b == b' ').next().and_then(|s| s.first()).ok_or_else(bad)?;
            let mut unreadable = false;
            let mut name = |bytes: &[u8]| {
                unreadable |= std::str::from_utf8(bytes).is_err();
                String::from_utf8_lossy(bytes).into_owned()
            };
            let first = name(fields.next().ok_or_else(bad)?);
            let (path, previous) =
                if matches!(status, b'R' | b'C') { (name(fields.next().ok_or_else(bad)?), Some(first)) } else { (first, None) };
            changes.push(Change { path, previous, status: char::from(*status), lines: None, unreadable });
        } else {
            let change = changes.get_mut(counted).ok_or_else(bad)?;
            let mut parts = field.splitn(3, |b| *b == b'\t');
            let (Some(added), Some(removed), Some(name)) = (parts.next(), parts.next(), parts.next()) else { return Err(bad()) };
            if name.is_empty() {
                fields.next().ok_or_else(bad)?;
                fields.next().ok_or_else(bad)?;
            }
            let number = |bytes: &[u8]| std::str::from_utf8(bytes).ok().and_then(|text| text.parse::<u64>().ok());
            change.lines = match (added, removed) {
                (b"-", b"-") => None,
                _ => Some((number(added).ok_or_else(bad)?, number(removed).ok_or_else(bad)?)),
            };
            counted = counted.saturating_add(1);
        }
    }
    if counted != changes.len() {
        return Err(bad());
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_core::clock::{Clock as _, System};
    use mek_testkit::Scratch;
    use std::fmt::Write as _;
    use std::time::Duration;

    /// A mirror with two commits, and their ids: the second renames, edits, removes and adds.
    fn mirror(scratch: &Scratch) -> (Store, Name, String, String) {
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let work = |args: &[&str]| {
            let mut command = git(&source.join(".git"));
            command.arg("--work-tree").arg(&source).args(args);
            command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
            command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
            let output = crate::run("test", &mut command).expect("git in the remote");
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        let write = |path: &str, bytes: &[u8]| {
            let path = source.join(path);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
            std::fs::write(path, bytes).expect("write");
        };
        let mut long = String::new();
        for n in 0..40 {
            writeln!(long, "line {n}").expect("a string");
        }
        work(&["init", "--quiet", "--initial-branch=main"]);
        write("old name.txt", long.as_bytes());
        write("[a]", b"glob\n");
        write("a", b"a\n");
        write("turns", b"a file\n");
        write("bin", &[0, 1, 2]);
        work(&["add", "."]);
        work(&["commit", "--quiet", "-m", "first"]);
        let first = work(&["rev-parse", "HEAD"]);
        std::fs::remove_file(source.join("old name.txt")).expect("remove");
        write("new/name.txt", long.replace("line 20\n", "line twenty\n").as_bytes());
        write("[a]", b"glob!\n");
        write("a", b"a!\n");
        std::fs::remove_file(source.join("turns")).expect("remove");
        write("turns/inside", b"inside\n");
        write("bin", &[0, 3]);
        write("big", "x\n".repeat(200).as_bytes());
        work(&["add", "-A"]);
        work(&["commit", "--quiet", "-m", "second"]);
        let second = work(&["rev-parse", "HEAD"]);
        let store = Store::new(scratch.join("mirror"));
        let name = Name::parse("o/r").expect("a name");
        store.fetch(&System, &name, source.to_str().expect("UTF-8"), None).expect("fetch");
        (store, name, first, second)
    }

    #[test]
    fn changes_are_listed_with_renames_and_each_patch_is_its_files_alone() {
        let scratch = Scratch::new("git-diff");
        let (store, name, first, second) = mirror(&scratch);
        let clock = System;
        let deadline = Deadline { clock: &clock, at: clock.now().checked_add(Duration::from_secs(60)).expect("later") };
        let changes = store.changes(&name, &first, &second, deadline).expect("changes");
        let listed: Vec<_> = changes.iter().map(|c| (c.status, c.path.as_str(), c.previous.as_deref(), c.lines)).collect();
        assert_eq!(
            listed,
            [
                ('M', "[a]", None, Some((1, 1))),
                ('M', "a", None, Some((1, 1))),
                ('A', "big", None, Some((200, 0))),
                ('M', "bin", None, None),
                ('R', "new/name.txt", Some("old name.txt"), Some((1, 1))),
                ('D', "turns", None, Some((0, 1))),
                ('A', "turns/inside", None, Some((1, 0))),
            ]
        );
        let patch = |path: &str, limits| {
            let change = changes.iter().find(|c| c.path == path).expect("a change");
            store.patch(&name, &first, &second, change, limits, deadline).expect("a patch")
        };
        let most = (1 << 16, 1000);
        // `[a]` is a name, not a pattern that also matches `a`.
        assert_eq!(patch("[a]", most), Patch::Text("@@ -1 +1 @@\n-glob\n+glob!".to_owned()));
        assert_eq!(patch("turns", most), Patch::Text("@@ -1 +0,0 @@\n-a file".to_owned()));
        let Patch::Text(renamed) = patch("new/name.txt", most) else { panic!("text") };
        assert!(renamed.starts_with("@@ -18,7 +18,7 @@") && renamed.contains("-line 20\n+line twenty"), "{renamed}");
        assert_eq!(patch("bin", most), Patch::Binary);
        assert_eq!(patch("big", (1 << 16, 100)), Patch::TooLarge);
        assert_eq!(patch("big", (100, 1000)), Patch::TooLarge);
        for option in ["--all", "main", "HEAD~1"] {
            assert!(store.changes(&name, option, &second, deadline).is_err(), "{option}");
            assert!(store.changes(&name, &first, option, deadline).is_err(), "{option}");
        }
        assert!(store.changes(&name, &first, &"0".repeat(40), deadline).is_err());
    }
}

#[cfg(test)]
mod props {
    use super::*;

    /// Cut anywhere, git's list is refused or read, never more than it says.
    #[test]
    fn a_torn_list_never_reads_as_more() {
        let listed = b":100644 100644 a b M\0x\0:100644 100644 a b R090\0y\0z\0:100644 100644 a b M\0b\0\
            1\t2\tx\x000\t0\t\0y\0z\0-\t-\tb\0";
        let whole = parse(listed).expect("whole");
        assert_eq!(whole.iter().map(|c| c.lines).collect::<Vec<_>>(), [Some((1, 2)), Some((0, 0)), None]);
        for cut in 1..listed.len() {
            if let Ok(changes) = parse(&listed[..cut]) {
                assert!(changes.len() <= whole.len(), "{cut}");
            }
        }
        assert_eq!(parse(b"").expect("nothing changed"), Vec::<Change>::new());
    }
}
