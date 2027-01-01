//! What of a client's command git may see: only ids that a branch or a tag of the mirror still reaches.
//!
//! In protocol v2 `git upload-pack` serves any object it has to whoever names its id. A mirror has more than its
//! branches and tags reach: commits of a deleted or force-pushed branch, the merge commits mek fetched for pull requests,
//! and what packs from object storage bring along. So a command is read here, strictly, and written anew:
//!
//! - a `want` that no branch or tag reaches refuses the whole command, with the words git has for an id it doesn't know:
//!   the answer doesn't tell whether the mirror has the object;
//! - a `have` or a `shallow` is left out, as one git doesn't know: a pack could otherwise be made of differences from
//!   the object, and a deepening fetch would bring its parents. [`NOTHING`] stands for the `have`s left out, since git
//!   answers a request without any by sending a pack at once, which a client that sent some doesn't expect;
//! - anything this doesn't know refuses the command.

use crate::browse::{Deadline, Failure, capped, streamed};
use crate::{Name, Store, git};
use bytes::Bytes;
use std::collections::HashSet;

/// The most that git may print of the commits no ref reaches: some 200,000.
const MAX_UNREACHED: usize = 8 << 20;

/// The id of no object: git knows it nowhere.
const NOTHING: &str = "0000000000000000000000000000000000000000";

/// The longest line read, without its newline: git's packets have at most 65,516 bytes after their length, and [`write`]
/// ends each line with a newline. A longer one could be written with a length of five digits, of which git reads four
/// and takes the rest of the line for packets that nobody checked.
const MAX_LINE: usize = 65_515;

/// Why a command isn't given to git.
#[derive(Debug, thiserror::Error)]
pub(super) enum Refused {
    /// Not one command of protocol v2 that mek serves.
    #[error("not a request mek takes")]
    Malformed,
    /// No branch or tag reaches this id, whether or not the mirror has it.
    #[error("not our ref {0}")]
    NotOurs(String),
    /// The mirror couldn't be asked.
    #[error("could not check the request: {0}")]
    Unchecked(#[from] Failure),
}

impl Refused {
    /// The answer, as git itself refuses: one error packet, which the client shows.
    pub(super) fn packet(&self) -> Bytes {
        let why = match self {
            Refused::Malformed | Refused::NotOurs(_) => format!("upload-pack: {self}"),
            Refused::Unchecked(_) => "mek can't check this request now: try again".to_owned(),
        };
        let mut out = Vec::new();
        write(&mut out, format!("ERR {why}").as_bytes());
        out.into()
    }
}

/// One packet of a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Packet<'a> {
    Flush,
    Delimiter,
    Line(&'a [u8]),
}

/// The next packet of `body`, and the rest; `None` for anything else.
fn packet(body: &[u8]) -> Option<(Packet<'_>, &[u8])> {
    let (length, rest) = body.split_at_checked(4)?;
    if !length.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    match usize::from_str_radix(std::str::from_utf8(length).ok()?, 16).ok()? {
        0 => Some((Packet::Flush, rest)),
        1 => Some((Packet::Delimiter, rest)),
        // An empty line (4) is none of git's.
        length => {
            let (line, rest) = rest.split_at_checked(length.checked_sub(4).filter(|length| *length > 0)?)?;
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            (line.len() <= MAX_LINE).then_some((Packet::Line(line), rest))
        }
    }
}

/// Adds `line` to `out` as a packet. Every line here was read from one, so it has at most [`MAX_LINE`] bytes, or is short.
fn write(out: &mut Vec<u8>, line: &[u8]) {
    out.extend_from_slice(format!("{:04x}", line.len().saturating_add(5)).as_bytes());
    out.extend_from_slice(line);
    out.push(b'\n');
}

/// A line of a `fetch`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Line<'a> {
    Want(String),
    /// `have` or `shallow`, and its id.
    Known(&'static str, String),
    Other(&'a [u8]),
}

/// A command, read.
#[derive(Debug, PartialEq, Eq)]
enum Command<'a> {
    LsRefs,
    Fetch { capabilities: Vec<&'a [u8]>, lines: Vec<Line<'a>> },
}

/// The one command `body` is, to its last byte.
fn read(body: &[u8]) -> Option<Command<'_>> {
    let (mut capabilities, mut arguments, mut delimited) = (Vec::new(), Vec::new(), false);
    let mut rest = body;
    loop {
        let (next, after) = packet(rest)?;
        rest = after;
        match next {
            Packet::Flush => break,
            Packet::Delimiter if delimited => return None,
            Packet::Delimiter => delimited = true,
            Packet::Line(line) if delimited => arguments.push(line),
            Packet::Line(line) => capabilities.push(line),
        }
    }
    if !rest.is_empty() {
        return None;
    }
    let mut commands = capabilities.iter().filter_map(|line| line.strip_prefix(b"command="));
    match (commands.next()?, commands.next()) {
        (b"ls-refs", None) => Some(Command::LsRefs),
        (b"fetch", None) => Some(Command::Fetch { lines: arguments.into_iter().map(line).collect::<Option<_>>()?, capabilities }),
        _ => None,
    }
}

/// An argument of `fetch`, if it is one mek knows: a new one could name an object too.
fn line(line: &[u8]) -> Option<Line<'_>> {
    if let Some(wanted) = line.strip_prefix(b"want ") {
        return Some(Line::Want(id(wanted)?));
    }
    for (word, prefix) in [("have", &b"have "[..]), ("shallow", b"shallow ")] {
        if let Some(known) = line.strip_prefix(prefix) {
            return Some(Line::Known(word, id(known)?));
        }
    }
    let word = line.split(|b| *b == b' ').next()?;
    let known = match word {
        b"deepen" | b"deepen-not" | b"deepen-since" | b"filter" => word.len() < line.len(),
        b"deepen-relative" | b"done" | b"include-tag" | b"no-progress" | b"ofs-delta" | b"sideband-all" | b"thin-pack"
        | b"wait-for-done" => word.len() == line.len(),
        _ => false,
    };
    known.then_some(Line::Other(line))
}

/// A whole object id in hex, as git prints it.
fn id(text: &[u8]) -> Option<String> {
    let whole = matches!(text.len(), 40 | 64) && text.iter().all(u8::is_ascii_hexdigit);
    whole.then(|| String::from_utf8_lossy(text).to_ascii_lowercase())
}

/// The `fetch` with only what `reached` has: refused for a `want` it lacks, without the other lines it lacks.
fn rewritten(capabilities: &[&[u8]], lines: &[Line<'_>], reached: &HashSet<String>) -> Result<Bytes, Refused> {
    let mut out = Vec::new();
    for capability in capabilities {
        write(&mut out, capability);
    }
    out.extend_from_slice(b"0001");
    let mut left_out = false;
    for line in lines {
        match line {
            Line::Want(id) if !reached.contains(id) => return Err(Refused::NotOurs(id.clone())),
            Line::Want(id) => write(&mut out, format!("want {id}").as_bytes()),
            Line::Known(word, id) if reached.contains(id) => write(&mut out, format!("{word} {id}").as_bytes()),
            Line::Known("have", _) if !left_out => {
                left_out = true;
                write(&mut out, format!("have {NOTHING}").as_bytes());
            }
            Line::Known(..) => {}
            Line::Other(line) => write(&mut out, line),
        }
    }
    out.extend_from_slice(b"0000");
    Ok(out.into())
}

/// The command to give git for the client's `body`. Blocks: call it off the async runtime.
pub(super) fn admit(store: &Store, name: &Name, body: &Bytes, deadline: Deadline<'_>) -> Result<Bytes, Refused> {
    match read(body).ok_or(Refused::Malformed)? {
        Command::LsRefs => Ok(body.clone()),
        Command::Fetch { capabilities, lines } => {
            let (mut wants, mut known) = (HashSet::new(), HashSet::new());
            for line in &lines {
                match line {
                    Line::Want(id) => drop(wants.insert(id.as_str())),
                    Line::Known(_, id) => drop(known.insert(id.as_str())),
                    Line::Other(_) => {}
                }
            }
            rewritten(&capabilities, &lines, &reached(store, name, &wants, &known, deadline)?)
        }
    }
}

/// Which of `wants` and `known` the mirror's branches and tags reach. An id that isn't here is none; nor is one of
/// `known` that is no commit and that no ref names, which only makes a pack larger.
fn reached(
    store: &Store,
    name: &Name,
    wants: &HashSet<&str>,
    known: &HashSet<&str>,
    deadline: Deadline<'_>,
) -> Result<HashSet<String>, Failure> {
    let refs = store.browse_refs(name, deadline)?.unwrap_or_default();
    let tips: HashSet<String> = refs.into_iter().map(|r| r.object).collect();
    // What the refs name themselves, as a clone asks for, needs no git.
    let mut reached: HashSet<String> = wants.union(known).filter(|id| tips.contains(**id)).map(|id| (*id).to_owned()).collect();
    let asked: HashSet<&str> = wants.union(known).copied().filter(|id| !tips.contains(*id)).collect();
    if asked.is_empty() {
        return Ok(reached);
    }

    let (mut commits, mut others) = (HashSet::new(), HashSet::new());
    let mut command = git(&store.path(name));
    command.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
    let input: String = asked.iter().flat_map(|id| [*id, "\n"]).collect();
    // An answer is an id of at most 64 characters, a type and a newline.
    let kinds = capped("cat-file", command, input.into_bytes(), deadline, asked.len().saturating_mul(80))?;
    for line in String::from_utf8_lossy(&kinds).lines() {
        match line.split_once(' ') {
            Some((_, "missing")) | None => {}
            Some((id, "commit")) => drop(commits.insert(id.to_owned())),
            Some((id, _)) if wants.contains(id) => drop(others.insert(id.to_owned())),
            Some(_) => {}
        }
    }

    if !commits.is_empty() {
        // git prints those of them that no ref reaches, with what only they reach.
        let mut command = git(&store.path(name));
        command.args(["rev-list", "--stdin"]);
        let input: String = tips.iter().flat_map(|tip| ["^", tip, "\n"]).chain(commits.iter().flat_map(|id| [id.as_str(), "\n"])).collect();
        let unreached = capped("rev-list", command, input.into_bytes(), deadline, MAX_UNREACHED)?;
        let unreached = String::from_utf8_lossy(&unreached);
        let unreached: HashSet<&str> = unreached.lines().collect();
        reached.extend(commits.into_iter().filter(|id| !unreached.contains(id.as_str())));
    }

    if !others.is_empty() {
        // A file, a directory or a tag inside a tag, as the checkout of a partial clone asks for. Only a walk of what the
        // refs reach finds them: newest first, and it ends with the last one found.
        let mut command = git(&store.path(name));
        command.args(["rev-list", "--objects", "--no-object-names", "--stdin"]);
        let input: String = tips.iter().flat_map(|tip| [tip, "\n"]).collect();
        let mut cut = Vec::new();
        streamed("rev-list", command, input.into_bytes(), deadline, &mut |chunk: &[u8]| {
            for piece in chunk.split_inclusive(|b| *b == b'\n') {
                cut.extend_from_slice(piece);
                let Some(line) = cut.strip_suffix(b"\n") else { continue };
                if let Some(found) = std::str::from_utf8(line).ok().and_then(|id| others.take(id)) {
                    reached.insert(found);
                }
                cut.clear();
            }
            Ok(!others.is_empty())
        })?;
    }
    Ok(reached)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn body(capabilities: &[&str], arguments: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for line in capabilities {
            write(&mut out, line.as_bytes());
        }
        out.extend_from_slice(b"0001");
        for line in arguments {
            write(&mut out, line.as_bytes());
        }
        out.extend_from_slice(b"0000");
        out
    }

    fn rewrite(arguments: &[&str], reached: &[&str]) -> Result<String, Refused> {
        let body = body(&["command=fetch", "agent=git/2"], arguments);
        let Some(Command::Fetch { capabilities, lines }) = read(&body) else { return Err(Refused::Malformed) };
        let reached = reached.iter().map(|id| (*id).to_owned()).collect();
        rewritten(&capabilities, &lines, &reached).map(|out| String::from_utf8_lossy(&out).into_owned())
    }

    #[test]
    fn a_want_is_reached_or_refused_and_other_ids_are_left_out() {
        let (want, have, shallow) = (format!("want {A}"), format!("have {B}"), format!("shallow {B}"));
        let all = [want.as_str(), &have, &shallow, "thin-pack", "deepen 2147483647", "filter blob:none", "done"];
        let text = |lines: &[&str]| String::from_utf8_lossy(&body(&["command=fetch", "agent=git/2"], lines)).into_owned();
        assert_eq!(rewrite(&all, &[A, B]).expect("reached"), text(&all));
        let nothing = format!("have {NOTHING}");
        assert_eq!(
            rewrite(&all, &[A]).expect("the want is"),
            text(&[&want, &nothing, "thin-pack", "deepen 2147483647", "filter blob:none", "done"])
        );
        assert!(matches!(rewrite(&all, &[B]), Err(Refused::NotOurs(id)) if id == A));
        // Once for all of them.
        assert_eq!(rewrite(&[&want, &have, &have], &[A]).expect("the want is"), text(&[&want, &nothing]));
        // Written as git reads it: in lower case.
        assert_eq!(rewrite(&[&want.to_uppercase().replace("WANT", "want")], &[A]).expect("reached"), text(&[&want]));
    }

    #[test]
    fn what_mek_doesnt_know_is_refused() {
        let long = format!("want {A} {B}");
        for odd in ["want HEAD", "want aaaa", &long, "want-ref refs/heads/main", "deepen", "done now", "packfile-uris https", "x"] {
            assert!(matches!(rewrite(&[odd], &[A]), Err(Refused::Malformed)), "{odd}");
        }
        for capabilities in [&["agent=git/2"][..], &["command=object-info"], &["command=ls-refs", "command=fetch"], &["command=fetch "]] {
            assert_eq!(read(&body(capabilities, &[])), None, "{capabilities:?}");
        }
        let fetch = body(&["command=fetch"], &["done"]);
        // A second command, which git would answer on a connection that stays.
        assert_eq!(read(&[fetch.clone(), fetch].concat()), None);
        assert_eq!(read(b"0012command=ls-refs0000"), None, "a length that lies");
        assert_eq!(read(b"0004"), None);
        assert_eq!(read(b"0002"), None);
        assert_eq!(read(b"+014command=ls-refs\n0000"), None);
        assert_eq!(read(b"0014command=ls-refs\n0000"), Some(Command::LsRefs));
    }

    /// A packet of `line` as a client may send it, up to what four digits can say.
    fn sent(line: &[u8]) -> Vec<u8> {
        [format!("{:04x}", line.len().saturating_add(4)).as_bytes(), line].concat()
    }

    /// A line too long for git is refused, wherever it is: written anew its length would have five digits, and git would
    /// read what follows the first 4,096 bytes as packets of their own.
    #[test]
    fn a_line_longer_than_gits_cant_hide_packets() {
        let hidden = [&b"0001"[..], &sent(format!("want {B}\n").as_bytes()), &sent(b"done\n"), b"0000"].concat();
        // With the length 10000 before it, git's first packet would be `1000`: a zero, then 4,091 bytes of the line.
        let mut long = b"agent=".to_vec();
        long.resize(4091, b'x');
        long.extend_from_slice(&hidden);
        long.resize(65_531, b'x');
        let fetch = |capability: &[u8], argument: &[u8]| {
            [&sent(b"command=fetch\n")[..], &sent(capability), b"0001", &sent(argument), b"0000"].concat()
        };
        assert_eq!(read(&fetch(&long, b"done\n")), None);
        let mut filter = b"filter ".to_vec();
        filter.resize(65_531, b'x');
        assert_eq!(read(&fetch(b"agent=git/2\n", &filter)), None);

        // The longest line git takes is read, and written as git reads it; one byte more isn't.
        for (length, newline, taken) in [(65_515, true, true), (65_515, false, true), (65_516, false, false), (65_516, true, false)] {
            filter.resize(length, b'x');
            let line = if newline { [&filter[..], b"\n"].concat() } else { filter.clone() };
            let body = fetch(b"agent=git/2\n", &line);
            let Some(Command::Fetch { capabilities, lines }) = read(&body) else {
                assert!(!taken, "{length} {newline}");
                continue;
            };
            assert!(taken, "{length} {newline}");
            let out = rewritten(&capabilities, &lines, &HashSet::new()).expect("no want");
            assert_eq!(read(&out), Some(Command::Fetch { capabilities, lines }), "{length} {newline}");
            assert!(out.windows(8).any(|w| w == b"fff0filt"), "65,520 with its own length, git's longest");
        }
    }

    #[test]
    fn a_refusal_is_a_packet_git_shows() {
        let packet = Refused::NotOurs(A.to_owned()).packet();
        assert_eq!(String::from_utf8_lossy(&packet), format!("004aERR upload-pack: not our ref {A}\n"));
    }
}

#[cfg(test)]
mod props {
    use super::*;
    use tear_pbt::prelude::*;
    use tear_pbt::property;

    /// A `fetch` of some lines, each known to mek.
    fn fetch(picks: &[u64]) -> Vec<u8> {
        let mut out = Vec::new();
        write(&mut out, b"command=fetch");
        out.extend_from_slice(b"0001");
        for pick in picks {
            let id = format!("{pick:040x}");
            match pick % 4 {
                0 => write(&mut out, format!("want {id}").as_bytes()),
                1 => write(&mut out, format!("have {id}").as_bytes()),
                2 => write(&mut out, format!("shallow {id}").as_bytes()),
                _ => write(&mut out, b"ofs-delta"),
            }
        }
        out.extend_from_slice(b"0000");
        out
    }

    /// Whole, a command reads back as it was written; cut anywhere, or with a byte changed, it never panics, and what
    /// is given to git names no id that isn't reached.
    #[test]
    fn a_torn_or_changed_command_never_names_what_isnt_reached() {
        property(gens::vec(gens::u64_range(0..=400), 0..=6), |_cx, picks: Vec<u64>| {
            let whole = fetch(&picks);
            let reached: HashSet<String> = picks.iter().filter(|p| *p % 8 < 4).map(|p| format!("{p:040x}")).collect();
            let check = |body: &[u8]| -> bool {
                let Some(Command::Fetch { capabilities, lines }) = read(body) else { return true };
                let Ok(out) = rewritten(&capabilities, &lines, &reached) else { return true };
                let Some(Command::Fetch { lines, .. }) = read(&out) else { return false };
                lines.iter().all(|line| match line {
                    Line::Want(id) | Line::Known(_, id) => id == NOTHING || reached.contains(id),
                    Line::Other(_) => true,
                })
            };
            prop_assert!(matches!(read(&whole), Some(Command::Fetch { lines, .. }) if lines.len() == picks.len()));
            prop_assert!(check(&whole));
            for at in 0..whole.len() {
                prop_assert!(read(whole.get(..at).unwrap_or_default()).is_none(), "cut at {at}");
                for byte in [b'0', b'1', b'5', b'f', b' ', b'\n', 0, 0xff] {
                    let mut changed = whole.clone();
                    changed[at] = byte;
                    prop_assert!(check(&changed), "{byte} at {at}");
                }
            }
        })
        .runs(40)
        .check();
    }
}
