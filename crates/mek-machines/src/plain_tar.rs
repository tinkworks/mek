//! Reads a tar as it goes to the `tar` that unpacks it, and lets through only what a set of compiled dependencies may be
//! (docs/machines.md, "Compiled dependencies"): plain files and directories at paths inside `target/`, each path once in all
//! the set's parts, with no special mode bits and no more files than [`MAX_ENTRIES`]. Nothing that isn't is ever unpacked:
//! a header is judged before its first byte goes on.
//!
//! What it reads is what our own packing writes: POSIX's format, with a pax header for what ustar's fields can't hold. It
//! refuses whatever two readers of tar could take for different things, such as a header whose checksum is wrong, which GNU's
//! skips, or a number in another form than octal digits.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeSet;
use std::io::{Error, Write};
use std::sync::{Arc, Mutex};

use mek_core::clock::lock;

const BLOCK: usize = 512;

/// The most files and directories in a set. Spectra's `desktop`, the largest measured, has 3,349 files (2027-01-01).
const MAX_ENTRIES: usize = 200_000;

/// The longest a pax header may be: a path and some times.
const MAX_PAX: usize = 16 << 10;

/// What a pax header may say besides the path: times, owners and what macOS's tar notes of the file, none of which changes
/// what is unpacked where.
const PAX: [&str; 12] = [
    "LIBARCHIVE.creationtime",
    "SCHILY.dev",
    "SCHILY.fflags",
    "SCHILY.ino",
    "SCHILY.nlink",
    "atime",
    "ctime",
    "gid",
    "gname",
    "mtime",
    "uid",
    "uname",
];

/// The paths of a set so far, in all its parts.
#[derive(Clone, Default)]
pub struct Seen(Arc<Mutex<BTreeSet<String>>>);

/// Passes a tar on to `to`, whole entries' headers first looked at.
pub struct Plain<W> {
    to: W,
    seen: Seen,
    /// The header that is coming, or the pax header after it.
    held: Vec<u8>,
    next: Next,
    /// What the pax header before the next entry says of it.
    pax: Option<Pax>,
}

/// What a pax header says that matters here.
struct Pax {
    /// The entry's path, in place of its header's.
    path: Option<String>,
}

enum Next {
    Header,
    /// A pax header of this length, and its padding.
    Pax(usize),
    /// So much of a file, with its padding.
    Content(u64),
    /// Nothing but zeros.
    End,
}

impl<W: Write> Plain<W> {
    pub fn new(to: W, seen: Seen) -> Plain<W> {
        Plain { to, seen, held: Vec::new(), next: Next::Header, pax: None }
    }

    /// Takes what it can of `bytes` and passes it on, or keeps it until the rest of its header came.
    fn take(&mut self, bytes: &[u8]) -> Result<usize, String> {
        let whole = match self.next {
            Next::End if bytes.iter().any(|b| *b != 0) => return Err("something comes after its end".to_owned()),
            // tar may have closed its end by now: it has read all it unpacks.
            Next::End => {
                let _ = self.to.write_all(bytes);
                return Ok(bytes.len());
            }
            Next::Content(left) => {
                let n = usize::try_from(left).unwrap_or(usize::MAX).min(bytes.len());
                let n = self.pass(&bytes[..n])?;
                let left = left.saturating_sub(u64::try_from(n).unwrap_or(u64::MAX));
                self.next = if left == 0 { Next::Header } else { Next::Content(left) };
                return Ok(n);
            }
            Next::Header => BLOCK,
            Next::Pax(length) => padded(length).ok_or("a pax header too long")?,
        };
        let n = whole.saturating_sub(self.held.len()).min(bytes.len());
        self.held.extend_from_slice(&bytes[..n]);
        if self.held.len() == whole {
            let held = std::mem::take(&mut self.held);
            self.next = match self.next {
                Next::Pax(length) => {
                    self.pax = Some(pax(&held[..length])?);
                    Next::Header
                }
                _ => self.header(&held)?,
            };
            self.pass(&held)?;
        }
        Ok(n)
    }

    fn pass(&mut self, bytes: &[u8]) -> Result<usize, String> {
        self.to.write_all(bytes).map(|()| bytes.len()).map_err(|e| format!("passing it on: {e}"))
    }

    /// What comes after this header, if the entry may be in a set.
    fn header(&mut self, block: &[u8]) -> Result<Next, String> {
        if block.iter().all(|b| *b == 0) {
            return if self.pax.is_none() { Ok(Next::End) } else { Err("a pax header of no entry".to_owned()) };
        }
        let field = |from: usize, to: usize| block.get(from..to).unwrap_or_default();
        let sum = block.iter().enumerate().map(|(at, b)| if (148..156).contains(&at) { u64::from(b' ') } else { u64::from(*b) });
        if octal(field(148, 156)) != Some(sum.fold(0, u64::saturating_add)) {
            return Err("a header with a wrong checksum".to_owned());
        }
        if field(257, 265) != b"ustar\x0000" {
            return Err("a header that isn't POSIX's".to_owned());
        }
        let (mode, size) =
            (octal(field(100, 108)).ok_or("a mode that is no number")?, octal(field(124, 136)).ok_or("a size that is no number")?);
        let kind = field(156, 157);
        if kind == b"x" {
            let length = usize::try_from(size).ok().filter(|length| (1..=MAX_PAX).contains(length));
            return match (length, &self.pax) {
                (Some(length), None) => Ok(Next::Pax(length)),
                _ => Err("a pax header that is empty, too long or one of two".to_owned()),
            };
        }
        let named = if let Some(path) = self.pax.take().and_then(|pax| pax.path) {
            path
        } else {
            let text = |field: &[u8]| {
                let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
                std::str::from_utf8(field.get(..end).unwrap_or_default())
                    .map(str::to_owned)
                    .map_err(|_| "a path that isn't text".to_owned())
            };
            let (name, before) = (text(field(0, 100))?, text(field(345, 500))?);
            if before.is_empty() { name } else { format!("{before}/{name}") }
        };
        let (directory, path) = match kind {
            b"0" if !named.ends_with('/') => (false, named.as_str()),
            b"5" => (true, named.strip_suffix('/').unwrap_or(&named)),
            _ => return Err(format!("{named:?} is a link or no file")),
        };
        if directory && size > 0 {
            return Err(format!("{named:?} is a directory with content"));
        }
        if mode & !0o777 != 0 {
            return Err(format!("{named:?} has a special mode"));
        }
        let inside =
            path == "target" || path.starts_with("target/") || (!directory && !path.contains('/') && path.starts_with(crate::built::MADE));
        if !inside || path.contains(['\0', '\\', '\n']) || path.split('/').any(|part| matches!(part, "" | "." | "..")) {
            return Err(format!("{named:?} isn't a path in target/"));
        }
        let mut seen = lock(&self.seen.0);
        if !seen.insert(path.to_owned()) {
            return Err(format!("{named:?} is in it twice"));
        }
        if seen.len() > MAX_ENTRIES {
            return Err(format!("it has more than {MAX_ENTRIES} files"));
        }
        let blocks = u64::try_from(BLOCK).unwrap_or(u64::MAX);
        let content = size.div_ceil(blocks).checked_mul(blocks).ok_or("a size that is too large")?;
        Ok(if content == 0 { Next::Header } else { Next::Content(content) })
    }

    /// Whether the tar that went through was a whole one.
    ///
    /// # Errors
    /// When it wasn't.
    pub fn ended(&self) -> Result<(), String> {
        if matches!(self.next, Next::End) { Ok(()) } else { Err("it ends before its end".to_owned()) }
    }
}

impl<W: Write> Write for Plain<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.take(bytes).map_err(Error::other)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.to.flush()
    }
}

/// `length` with the padding to a whole block.
fn padded(length: usize) -> Option<usize> {
    length.div_ceil(BLOCK).checked_mul(BLOCK)
}

/// A header's number: octal digits, then spaces or NULs to the end.
fn octal(field: &[u8]) -> Option<u64> {
    let digits = field.iter().take_while(|b| (b'0'..=b'7').contains(*b)).count();
    let (number, rest) = field.split_at_checked(digits)?;
    if digits == 0 || !rest.iter().all(|b| matches!(b, 0 | b' ')) {
        return None;
    }
    u64::from_str_radix(std::str::from_utf8(number).ok()?, 8).ok()
}

/// What a pax header's records say (`<length> <key>=<value>\n`); refused when it says anything that isn't
/// in [`PAX`], such as another size or a link's target.
fn pax(mut records: &[u8]) -> Result<Pax, String> {
    let bad = || "a pax header that isn't one".to_owned();
    let mut path = None;
    while !records.is_empty() {
        let space = records.iter().position(|b| *b == b' ').ok_or_else(bad)?;
        let digits = std::str::from_utf8(records.get(..space).unwrap_or_default()).map_err(|_| bad())?;
        let plain = !digits.is_empty() && !digits.starts_with('0') && digits.bytes().all(|b| b.is_ascii_digit());
        let length: usize = digits.parse().ok().filter(|_| plain).ok_or_else(bad)?;
        let (record, rest) = records.split_at_checked(length).ok_or_else(bad)?;
        let said = record.get(space.saturating_add(1)..).and_then(|said| said.strip_suffix(b"\n")).ok_or_else(bad)?;
        let (key, value) = std::str::from_utf8(said).ok().and_then(|said| said.split_once('=')).ok_or_else(bad)?;
        if key == "path" {
            if path.replace(value.to_owned()).is_some() {
                return Err("a pax header with two paths".to_owned());
            }
        } else if !PAX.contains(&key) {
            return Err(format!("a pax header with {key:?}"));
        }
        records = rest;
    }
    Ok(Pax { path })
}

#[cfg(test)]
#[expect(clippy::arithmetic_side_effects, reason = "sizes of the tests' own")]
mod tests {
    use super::*;

    /// A header for `name` of this kind, size and mode.
    fn header(name: &str, kind: u8, size: usize, mode: &str) -> Vec<u8> {
        let mut block = vec![0u8; BLOCK];
        let mut put = |at: usize, text: &[u8]| block[at..at + text.len()].copy_from_slice(text);
        put(0, name.as_bytes());
        put(100, mode.as_bytes());
        put(124, format!("{size:011o}").as_bytes());
        put(156, &[kind]);
        put(257, b"ustar\x0000");
        summed(block)
    }

    fn summed(mut block: Vec<u8>) -> Vec<u8> {
        block[148..156].fill(b' ');
        let sum: u64 = block.iter().map(|b| u64::from(*b)).sum();
        block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        block
    }

    fn entry(name: &str, kind: u8, content: &[u8]) -> Vec<u8> {
        let mut all = header(name, kind, content.len(), "0000644");
        all.extend(content);
        all.resize(all.len().next_multiple_of(BLOCK), 0);
        all
    }

    fn whole(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut all = entries.concat();
        all.extend([0; 2 * BLOCK]);
        all
    }

    fn record(said: &str) -> Vec<u8> {
        let length = (said.len() + 3..said.len() + 9).find(|n| n.to_string().len() + 2 + said.len() == *n).expect("a length");
        format!("{length} {said}\n").into_bytes()
    }

    /// What went on of `tar`, given in pieces of `size`.
    fn through(tar: &[u8], size: usize, seen: &Seen) -> Result<Vec<u8>, String> {
        let mut plain = Plain::new(Vec::new(), seen.clone());
        for piece in tar.chunks(size.max(1)) {
            plain.write_all(piece).map_err(|e| e.to_string())?;
        }
        plain.ended()?;
        Ok(plain.to)
    }

    fn refused(tar: &[u8], why: &str) {
        let said = through(tar, 700, &Seen::default()).expect_err(why);
        assert!(said.contains(why), "{said:?}, not {why:?}");
    }

    #[test]
    fn files_and_directories_in_target_go_through_as_they_are() {
        let long = format!("target/debug/build/{}/out", "a".repeat(120));
        let tar = whole(&[
            entry("mek-built-0", b'0', b"said"),
            entry("target/debug/build/serde/", b'5', b""),
            entry("target/debug/build/serde/x", b'0', &[7; 513]),
            entry("target/debug/build/serde/empty", b'0', b""),
            entry("PaxHeader/x", b'x', &[record("mtime=1.25"), record(&format!("path={long}"))].concat()),
            entry("target/debug/build/aaa", b'0', b"y"),
        ]);
        for size in [1, 511, 512, 4096, tar.len()] {
            assert_eq!(through(&tar, size, &Seen::default()).as_deref(), Ok(&tar[..]), "{size}");
        }
    }

    #[test]
    fn what_no_set_has_is_refused_before_it_goes_on() {
        for (name, why) in [
            ("../escaped", "isn't a path"),
            ("target/../../escaped", "isn't a path"),
            ("/etc/passwd", "isn't a path"),
            ("target//x", "isn't a path"),
            ("target/./x", "isn't a path"),
            ("src/main.rs", "isn't a path"),
            ("target.x/y", "isn't a path"),
            ("mek-built-0/x", "isn't a path"),
        ] {
            refused(&whole(&[entry(name, b'0', b"x")]), why);
            refused(&whole(&[entry("p", b'x', &record(&format!("path={name}"))), entry("target/fine", b'0', b"x")]), why);
        }
        for kind in *b"1234567gLKSV\0" {
            if kind != b'5' {
                refused(&whole(&[entry("target/x", kind, b"")]), "a link or no file");
            }
        }
        refused(&whole(&[header("target/x", b'0', 0, "0004755")]), "a special mode");
        refused(&whole(&[entry("target/x/", b'5', b"x")]), "a directory with content");
        refused(&whole(&[entry("target/x", b'0', b"x"), entry("target/x", b'0', b"y")]), "twice");
        refused(&whole(&[entry("target/x", b'0', b"x"), entry("target/x/", b'5', b"")]), "twice");
        for said in ["size=9", "linkpath=x", "GNU.sparse.major=1", "hdrcharset=BINARY"] {
            refused(&whole(&[entry("p", b'x', &record(said)), entry("target/x", b'0', b"x")]), "a pax header with");
        }
        for records in [&b"5 a=b\n"[..], b"06 a=b\n", b"99 path=x\n", b"x", b"6 a=bc"] {
            refused(&whole(&[entry("p", b'x', records), entry("target/x", b'0', b"x")]), "a pax header");
        }
        refused(&whole(&[entry("p", b'x', &record("mtime=1"))]), "of no entry");
    }

    /// GNU's tar looks for the next header after one with a wrong checksum, so content could become entries.
    #[test]
    fn what_two_readers_could_take_for_different_things_is_refused() {
        let good = whole(&[entry("target/x", b'0', &entry("../escaped", b'0', b"x"))]);
        through(&good, 512, &Seen::default()).expect("a file may have a tar in it");
        let change = |at: usize, to: &[u8], sum: bool| {
            let mut tar = good.clone();
            tar[at..at + to.len()].copy_from_slice(to);
            if sum {
                let block = summed(tar[..BLOCK].to_vec());
                tar[..BLOCK].copy_from_slice(&block);
            }
            tar
        };
        refused(&change(0, b"T", false), "checksum");
        refused(&change(257, b"ustar  \0", true), "POSIX");
        refused(&change(124, &[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0], true), "a size");
        refused(&change(100, b"-000644", true), "a mode");
        refused(&good[..good.len() - 3 * BLOCK], "before its end");
        let mut after = good.clone();
        after.extend(entry("../escaped", b'0', b"x"));
        refused(&after, "after its end");
    }

    #[test]
    fn a_path_is_in_one_part_of_a_set_only() {
        let seen = Seen::default();
        let part = whole(&[entry("target/x", b'0', b"x")]);
        through(&part, 512, &seen).expect("the first");
        assert!(through(&part, 512, &seen).expect_err("the second").contains("twice"));
    }

    mod props {
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        use super::*;

        /// Whatever comes, and however it is cut: no panic, the same answer, and nothing goes on but what came.
        #[test]
        fn any_bytes_in_any_pieces_have_one_answer() {
            let given =
                gens::tuple((gens::u64_range(0..=2999), gens::u64_range(0..=255), gens::u64_range(0..=2999), gens::u64_range(1..=900)));
            property(given, |_cx, (at, byte, cut, size): (u64, u64, u64, u64)| {
                let int = |n: u64| usize::try_from(n).expect("small");
                let (at, cut, size) = (int(at), int(cut), int(size));
                let mut tar =
                    whole(&[entry("target/a/", b'5', b""), entry("p", b'x', &record("path=target/b")), entry("b", b'0', &[1; 600])]);
                if let Some(b) = tar.get_mut(at) {
                    *b = u8::try_from(byte).expect("a byte");
                }
                tar.truncate(tar.len().saturating_sub(cut));
                let at_once = through(&tar, tar.len(), &Seen::default());
                prop_assert_eq!(&through(&tar, size, &Seen::default()), &at_once);
                if let Ok(passed) = at_once {
                    prop_assert_eq!(passed, tar);
                }
            })
            .check();
        }
    }
}
