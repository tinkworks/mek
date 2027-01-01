//! Masks what looks like a secret in a job's log before mek stores it, shows it in a check (#550) or quotes it
//! in an issue (#41).
//!
//! A check on a public repository can be read by anyone, and an issue's text goes out in notification emails at
//! once. GitHub masks the secrets a workflow is given as `***`; a log from mek's own machines comes as the job
//! wrote it, and what is made from a secret (a token minted while the job runs, a secret in base64, a private key
//! the job prints) is masked by neither. So the shapes such values take are replaced with [`MASK`]:
//!
//! - tokens with a known start ([`PREFIXES`]): GitHub's, AWS access keys, Slack's, GitLab's, Fly's, Google's, JWTs;
//! - a PEM private key block, from its `-----BEGIN` line through its `-----END` line, or to the log's end, and then
//!   [`UNENDED`] says so;
//! - the value after a name with one of the ends in [`NAMES`] and an `=` or a `:`, or after a `--` flag so named;
//!   the word after `Bearer`; what an `Authorization` or `Cookie` header holds; the user and password in a URL;
//! - a run of at least 32 hex digits, but not of exactly 40, a commit's id, nor a digest that is named as one
//!   (`sha256:…`); and a run of at least 32 base64 characters with a capital, a small letter and a digit in it,
//!   with the shorter lines that end it when it is wrapped.
//!
//! Four things a reader needs look like that and stay:
//!
//! - tear's replay value after `PBT_REPLAY=`, when its frame and checksum are right ([`is_replay`]);
//! - a Rust symbol, as a linker prints it: a whole legacy one with its hash, or a whole v0 one ([`in_symbol`]). A
//!   secret would have to be a name within a symbol; a token with a known start is masked there too;
//! - the right side of `key == other`, when it is a name in a program ([`Line::is_compared`]), and the left side is
//!   called `key` and no more: what an `api_key`, a `token` or a `password` is compared with is masked;
//! - the files after `--key` in mek's own `mek tool once` ([`own_keys`]). A secret would have to be the directory of a
//!   `Cargo.lock` or a `rust-toolchain`.
//!
//! Terminal colors, control and invisible characters and bytes that are no UTF-8 are taken out first: within a
//! token they would hide it. Work and memory stay in proportion to the log, whatever is in it.
//!
//! erk, the platform's scrubber (docs/platform.md), reads the same text and finds more kinds of token, by their format,
//! their place or how random they look; what either finds is masked. Of what erk takes only for looking random, the
//! four above stay. A text that erk can't scan is [`Unjudged`]: nothing of it is shown. The rules here stay beside erk
//! 0.1.0 because it finds neither a bare run of hex digits, a wrapped secret's last lines, a key block without its end,
//! nor a token shorter than its kind's.
//!
//! It masks too much rather than too little, and it is no guarantee.
//!
//! What mek keeps of a box run is masked in place instead ([`Masking`]), a `*` for each byte, as its follower goes on
//! from a byte offset after a restart.

#![deny(clippy::arithmetic_side_effects)]

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use std::ops::Range;

/// What a masked value is replaced with.
pub(crate) const MASK: &str = "[masked]";

/// Where a token of a known kind starts; at least [`MIN_AFTER_PREFIX`] characters follow.
const PREFIXES: &[&str] = &[
    "AIza",
    "AKIA",
    "ASIA",
    "eyJ",
    "fm2_",
    "fo1_",
    "gho_",
    "ghp_",
    "ghr_",
    "ghs_",
    "ghu_",
    "github_pat_",
    "glpat-",
    "sk-ant-",
    "sk-proj-",
    "sk_live_",
    "xapp-",
    "xoxa-",
    "xoxb-",
    "xoxe-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
];

const MIN_AFTER_PREFIX: usize = 16;

/// The ends of a name whose value is masked, in small letters.
const NAMES: &[&str] =
    &["_auth", "_pass", "_pat", "credential", "credentials", "key", "passphrase", "passwd", "password", "pwd", "secret", "token"];

/// The ends of a header's name whose whole value is masked, in small letters.
const HEADERS: &[&str] = &["authorization", "cookie"];

/// Values that say there is no secret, or what type it has: kept, in small letters.
const PLAIN: &[&str] = &["&str", "***", "false", "nil", "none", "null", "str", "string", "true", "undefined"];

/// What a digest is called just before it.
const DIGESTS: &[&str] = &["checksum", "digest", "integrity", "sha-256", "sha256", "sha384", "sha512"];

/// The shortest run of hex digits or of base64 that is masked.
const MIN_RUN: usize = 32;

/// How far into a URL a password with a `/` in it is looked for.
const MAX_USERINFO: usize = 256;

/// The fewest bytes of a line with something to mask, unless the lines before say so: `key=x`, `://a@`.
const SHORTEST: usize = 5;

/// How mek's own command for each cargo job starts, as the log quotes it, and the files it names (`commands.rs`).
const ONCE: &str = "`mek tool once";
const ONCE_KEYS: &[&str] = &["Cargo.lock", "rust-toolchain", "rust-toolchain.toml"];

/// The longest right side of a `==` that stays.
const MAX_COMPARED: usize = 64;

/// The last line of a text that ends within a private key, when lines were left out for it.
const UNENDED: &str = "[masked] The rest is hidden: a private key begins above, and no line ends it.\n";

/// What is shown in place of a log that couldn't be masked.
pub(crate) const UNJUDGED: &str = "mek couldn't look through this job's log for secrets, so the log isn't shown.";

/// Why a text wasn't masked: erk couldn't scan it. Nothing of the text may be shown then. Holds no byte of it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Unjudged(String);

impl std::fmt::Display for Unjudged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "erk couldn't scan it: {}", self.0)
    }
}

/// `log` with what looks like a secret replaced with [`MASK`].
pub(crate) fn scrub(log: &str) -> Result<String, Unjudged> {
    masked(log.as_bytes())
}

/// How the lines start that say why a tool failed: Bazel's, cargo's and rustc's.
const ERRORS: &[&str] = &["ERROR:", "FAILED:", "FATAL:", "error:", "error["];

/// The longest piece of an error's line that [`Errors`] keeps.
const MAX_ERROR: usize = 1_000;

/// The first lines of `text` that start as an error does ([`ERRORS`]), at most `room` bytes of them.
fn first_errors(text: &str, mut room: usize) -> String {
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        // Bazel redraws a line after a carriage return.
        let line = line.trim_start_matches('\r');
        if !ERRORS.iter().any(|start| line.starts_with(start)) {
            continue;
        }
        let line = line.trim_end();
        let end = (0..=line.len().min(MAX_ERROR)).rev().find(|end| line.is_char_boundary(*end)).unwrap_or(0);
        // The first that doesn't fit ends it: what is kept has no gap.
        let Some(left) = room.checked_sub(end.saturating_add(1)) else { break };
        room = left;
        out.push_str(line.get(..end).unwrap_or_default());
        out.push('\n');
    }
    out
}

/// The end of `log`, at most `max` bytes, with what looks like a secret replaced with [`MASK`], whether something
/// before it was left out, and the first lines of that which start as an error does, at most `errors` bytes of them.
/// All of `log` is masked and only then cut, so a secret at the cut, or in a key block that began before it, is masked
/// too. The cut is after a line's end if there is one to cut at.
pub(crate) fn scrub_tail_and_errors(log: &[u8], max: usize, errors: usize) -> Result<(String, bool, String), Unjudged> {
    let mut out = masked(log)?;
    let from = end_from(&out, max);
    let first = first_errors(out.get(..from).unwrap_or_default(), errors);
    out.drain(..from);
    Ok((out, from > 0, first))
}

/// All of `log`, with what erk and the rules here find replaced with [`MASK`]. Both read the same text.
fn masked(log: &[u8]) -> Result<String, Unjudged> {
    let text = cleaned(log).text;
    let mut masker = Masker::default();
    let marks = marks(&text, 0, &mut masker)?;
    let mut out = String::with_capacity(text.len());
    let mut at = 0usize;
    for Mark { range, gone } in marks {
        out.push_str(text.get(at..range.start).unwrap_or_default());
        if !gone {
            out.push_str(MASK);
        }
        at = range.end;
    }
    out.push_str(text.get(at..).unwrap_or_default());
    if masker.hidden {
        out.push_str(UNENDED);
    }
    Ok(out)
}

/// A stretch of a text to hide.
struct Mark {
    range: Range<usize>,
    /// Left out whole, a line within a private key block, rather than shown as [`MASK`].
    gone: bool,
}

/// What erk and `masker` find in `text` from `from`, a line's start, in order; none overlaps another. What is before that
/// only erk reads.
fn marks(text: &str, from: usize, masker: &mut Masker) -> Result<Vec<Mark>, Unjudged> {
    // One scanner for each text, as erk asks: its placeholders, which aren't shown, would link two of them.
    let scan = erk_scan::Scanner::default().scan(text.as_bytes()).map_err(|error| Unjudged(error.to_string()))?;
    // In order, and none overlaps another.
    let found: Vec<Found> = scan.report.findings().iter().map(|f| Found { random: f.kind().name() == RANDOM, range: f.range() }).collect();
    let mut found = found.as_slice();
    let mut out = Vec::new();
    let mut start = 0usize;
    for line in text.split_inclusive('\n') {
        let end = start.saturating_add(line.len());
        // Those that end before this line are done; one that goes on into the next lines stays.
        found = found.get(found.iter().take_while(|f| f.range.end <= start).count()..).unwrap_or_default();
        let here = found.iter().take_while(|f| f.range.start < end);
        let here: Vec<Found> = here
            .map(|f| Found { random: f.random, range: f.range.start.saturating_sub(start)..f.range.end.min(end).saturating_sub(start) })
            .collect();
        if start >= from {
            masker.line(line, start, &here, &mut out);
        }
        start = end;
    }
    Ok(out)
}

/// The most of a log that is masked at once in place, but for a longer line: between two, masking can stop.
const PIECE: usize = 256 << 10;

/// How much of what is masked already erk reads again before a piece: the name of a value that is on the next lines.
const CONTEXT: usize = 2 << 10;

/// How far a log that still grows was masked in place, and what the next of it has to know. Holds no byte of the log
/// but the start of a PEM header.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Masking {
    /// The bytes before this are masked.
    at: usize,
    /// A private key block is open there.
    in_key: bool,
    wrapped: Option<Wrapped>,
    /// The line there began before it: a secret may be cut in two, so the rest of the line is hidden.
    cut: bool,
    /// How that line ended, when that may be the start of a PEM header or is a [`BELOW`].
    header: String,
}

impl Masking {
    /// Of a log whose first `at` bytes are masked and whose next line is whole.
    #[must_use]
    pub fn after(at: usize) -> Masking {
        Masking { at, ..Masking::default() }
    }

    /// As it is for a log whose first `at` bytes are masked, when what they said about the next ones is lost.
    #[must_use]
    pub fn amid(at: usize) -> Masking {
        Masking { at, cut: true, ..Masking::default() }
    }

    /// Masks the rest of `log` in place: each byte of what looks like a secret becomes a `*`, and every other byte and
    /// every line's end stays where it was, so that an offset into the log holds for the masked one. A piece that erk
    /// can't scan, and all that is left once `late` says so, becomes `*` whole; `false` then.
    ///
    /// With `more` the log goes on later: the word it ends within is hidden, as the start of a secret doesn't look like
    /// one, and so is the rest of that line when it comes.
    pub fn mask(&mut self, log: &mut [u8], more: bool, late: &dyn Fn() -> bool) -> bool {
        let mut judged = true;
        self.finish_line(log);
        while let Some(rest) = log.get(self.at..).filter(|rest| !rest.is_empty()) {
            let late = late();
            let len = if late { rest.len() } else { piece(rest) };
            let end = self.at.saturating_add(len);
            let Some(log) = log.get_mut(..end) else { break };
            let ends = log.ends_with(b"\n");
            if late || !self.piece(log, more && !ends) {
                judged = false;
                let rest = log.get_mut(self.at..).unwrap_or_default();
                let text = String::from_utf8_lossy(rest).into_owned();
                hide(rest);
                self.in_key = open_after(&text, self.in_key);
                self.wrapped = None;
                self.header = if ends { String::new() } else { header(&text).to_owned() };
            }
            (self.cut, self.at) = (!ends, end);
        }
        judged
    }

    /// Hides what is left of a line that was cut.
    fn finish_line(&mut self, log: &mut [u8]) {
        let Some(rest) = log.get_mut(self.at..).filter(|rest| self.cut && !rest.is_empty()) else { return };
        let end = rest.iter().position(|b| *b == b'\n');
        let mut len = end.map_or(rest.len(), |end| end.saturating_add(1));
        let text = cleaned(rest.get(..len).unwrap_or_default()).text;
        // A YAML value on the lines below, whose name was in this one: they are the indented ones.
        let joined = format!("{}{text}", self.header);
        if BELOW.iter().any(|sign| joined.trim_end().ends_with(sign)) {
            let below = rest.get(len..).unwrap_or_default().split_inclusive(|b| *b == b'\n');
            let below = below.take_while(|line| matches!(line.first(), Some(b' ' | b'\t' | b'\r' | b'\n')));
            len = len.saturating_add(below.map(<[u8]>::len).sum());
        }
        let (line, _) = rest.split_at_mut(len);
        self.in_key = open_after(&joined, self.in_key);
        let word = text.trim();
        if !word.is_empty() {
            self.wrapped = word.bytes().all(token_byte).then_some(Wrapped::Base64);
        }
        self.cut = !line.ends_with(b"\n");
        self.header = if self.cut { header(&joined).to_owned() } else { String::new() };
        hide(line);
        self.at = self.at.saturating_add(len);
    }

    /// Masks the rest of `log`, whole lines but perhaps for the last; `false`, and nothing done, when erk can't scan it.
    fn piece(&mut self, log: &mut [u8], more: bool) -> bool {
        // From a line's start, at most `CONTEXT` before.
        let near = self.at.saturating_sub(CONTEXT);
        let before = log.get(near..self.at).unwrap_or_default();
        let skip = if near == 0 { 0 } else { before.iter().position(|b| *b == b'\n').map_or(before.len(), |end| end.saturating_add(1)) };
        let log = log.get_mut(near.saturating_add(skip)..).unwrap_or_default();
        let from = cleaned(log.get(..self.at.saturating_sub(near).saturating_sub(skip)).unwrap_or_default()).text.len();
        let clean = cleaned(log);
        let mut masker = Masker { in_key: self.in_key, hidden: false, wrapped: self.wrapped };
        let Ok(marks) = marks(&clean.text, from, &mut masker) else { return false };
        (self.in_key, self.wrapped) = (masker.in_key, masker.wrapped);
        // erk takes the sign itself for a value, and needs it to know the lines below for one.
        let sign = |mark: &&Mark| clean.text.get(mark.range.clone()).is_some_and(|text| BELOW.contains(&text.trim()));
        let mut hidden: Vec<Range<usize>> = marks.iter().filter(|mark| !sign(mark)).map(|mark| clean.raw(&mark.range)).collect();
        self.header.clear();
        if more {
            let line = clean.text.rfind('\n').map_or(0, |end| end.saturating_add(1));
            let last = clean.text.get(line..).unwrap_or_default();
            header(last).clone_into(&mut self.header);
            let word = last.char_indices().rfind(|(_, c)| c.is_whitespace()).map_or(0, |(at, c)| at.saturating_add(c.len_utf8()));
            // A sign alone, such as the `|` before a YAML value, tells erk what the next line is.
            if last.get(word..).is_some_and(|word| word.len() > 2 || word.contains(char::is_alphanumeric)) {
                // To the end: a character or an escape may be cut there too.
                hidden.push(clean.raw(&(line.saturating_add(word)..clean.text.len())).start..log.len());
            }
        }
        for range in hidden.into_iter().chain(clean.unseen) {
            hide(log.get_mut(range).unwrap_or_default());
        }
        true
    }
}

/// How much of `log` to mask at once: whole lines, at most [`PIECE`] bytes of them, or one longer line.
fn piece(log: &[u8]) -> usize {
    let Some((first, rest)) = log.split_at_checked(PIECE) else { return log.len() };
    if let Some(end) = first.iter().rposition(|b| *b == b'\n') {
        return end.saturating_add(1);
    }
    rest.iter().position(|b| *b == b'\n').map_or(log.len(), |end| PIECE.saturating_add(end).saturating_add(1))
}

/// Puts a `*` in place of every byte but a line's end.
fn hide(bytes: &mut [u8]) {
    for b in bytes.iter_mut().filter(|b| !matches!(b, b'\r' | b'\n')) {
        *b = b'*';
    }
}

/// Whether a private key block is open after `text`, when `open` says so before it.
fn open_after(text: &str, open: bool) -> bool {
    let private = |at: usize| text.get(at..).is_some_and(|rest| rest.contains("PRIVATE KEY"));
    match (text.rfind("-----BEGIN"), text.rfind("-----END")) {
        (Some(begin), Some(end)) if begin < end => false,
        (Some(begin), _) => open || private(begin),
        (None, Some(_)) => false,
        (None, None) => open,
    }
}

/// What ends a line in YAML whose value is on the lines below.
const BELOW: &[&str] = &["|", ">", "|-", ">-", "|+", ">+"];

/// The end of `text` that may be the start of a PEM header, and nothing else: capitals, spaces and dashes; or that is a
/// [`BELOW`].
fn header(text: &str) -> &str {
    const LONGEST: usize = 64;
    if let Some(sign) = BELOW.iter().find(|sign| text.trim_end().ends_with(**sign)) {
        return sign;
    }
    for tag in ["-----BEGIN ", "-----END "] {
        let whole = text.rfind(tag).and_then(|at| text.get(at..));
        if let Some(found) = whole.filter(|t| t.len() <= LONGEST && t.bytes().all(|b| b.is_ascii_uppercase() || matches!(b, b' ' | b'-'))) {
            return found;
        }
        let part = (1..tag.len()).rev().filter_map(|len| tag.get(..len)).find(|part| text.ends_with(part));
        if let Some(found) = part.and_then(|part| text.get(text.len().saturating_sub(part.len())..)) {
            return found;
        }
    }
    ""
}

/// Whether anything in `text` looks like a secret, or it can't be told.
#[must_use]
pub fn may_hold_secret(text: &str) -> bool {
    let clean = cleaned(text.as_bytes());
    !clean.unseen.is_empty() || marks(&clean.text, 0, &mut Masker::default()).map_or(true, |marks| !marks.is_empty())
}

/// `text` as it may be stored: masked as a job's log is, or only that it couldn't be.
#[must_use]
pub fn masked_text(text: &str) -> String {
    scrub(text).unwrap_or_else(|_| "[hidden: mek couldn't look through this text for secrets]".to_owned())
}

/// erk's name for what it takes for a secret only because it looks random.
const RANDOM: &str = "high-entropy";

/// What erk found: its bytes, and whether only for looking random.
struct Found {
    random: bool,
    range: Range<usize>,
}

/// Whether all of `range` of `line` is in `kept`, what [`runs`] knows and left.
fn is_kept(line: &str, kept: &[(usize, usize)], range: &Range<usize>) -> bool {
    line.get(range.clone()).is_some_and(|secret| {
        secret.bytes().zip(range.start..).all(|(b, at)| {
            let run = kept.get(kept.partition_point(|(_, end)| *end <= at));
            !token_byte(b) || run.is_some_and(|(start, _)| *start <= at)
        })
    })
}

/// Where the last `max` bytes of `out` begin, or a little after.
fn end_from(out: &str, max: usize) -> usize {
    let Some(from) = out.len().checked_sub(max).filter(|from| *from > 0) else { return 0 };
    let at = (from..=out.len()).find(|at| out.is_char_boundary(*at)).unwrap_or(out.len());
    let rest = out.get(at..).unwrap_or_default();
    let whole = out.get(..at).is_some_and(|before| before.ends_with('\n'));
    let next = rest.find('\n').map(|end| end.saturating_add(1)).filter(|next| !whole && *next < rest.len());
    at.saturating_add(next.unwrap_or(0))
}

/// A log as a reader sees it, and where that was in the log.
#[derive(Default)]
struct Cleaned {
    text: String,
    /// Where a stretch of the text starts that the log has in one piece, and where it starts there.
    from: Vec<(usize, usize)>,
    /// What an escape sequence in the log holds and no reader sees: a title, a link. Nothing looked through it.
    unseen: Vec<Range<usize>>,
}

impl Cleaned {
    /// Adds `text`, which is at `raw` in the log.
    fn push(&mut self, text: &str, raw: usize) {
        let goes_on = self.from.last().is_some_and(|(at, from)| self.text.len().saturating_sub(*at).saturating_add(*from) == raw);
        if !goes_on {
            self.from.push((self.text.len(), raw));
        }
        self.text.push_str(text);
    }

    /// Where the log has `range` of the text, with all that is between its first and last byte there.
    fn raw(&self, range: &Range<usize>) -> Range<usize> {
        let raw = |at: usize| {
            let before = self.from.partition_point(|(start, _)| *start <= at).checked_sub(1);
            before.and_then(|i| self.from.get(i)).map_or(0, |(start, from)| at.saturating_sub(*start).saturating_add(*from))
        };
        let start = raw(range.start);
        start..range.end.checked_sub(1).filter(|last| *last >= range.start).map_or(start, |last| raw(last).saturating_add(1))
    }
}

/// `log` without what a reader doesn't see; most lines are plain ASCII and stay as they are.
fn cleaned(log: &[u8]) -> Cleaned {
    let mut out = Cleaned { text: String::with_capacity(log.len()), ..Cleaned::default() };
    let mut raw = 0usize;
    for line in log.split_inclusive(|b| *b == b'\n') {
        let plain = line.iter().all(|b| matches!(b, b' '..=b'~' | b'\t' | b'\r' | b'\n'));
        match std::str::from_utf8(line) {
            Ok(line) if plain => out.push(line, raw),
            Ok(line) => clean(line, raw, &mut out),
            Err(_) => clean(&same_length(line), raw, &mut out),
        }
        raw = raw.saturating_add(line.len());
    }
    out
}

/// `line` with a NUL, which [`clean`] takes out, for each byte that is no UTF-8.
fn same_length(line: &[u8]) -> String {
    let mut out = String::with_capacity(line.len());
    for chunk in line.utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(chunk.invalid().iter().map(|_| '\0'));
    }
    out
}

/// Puts `line`, which is at `raw` in the log, after `out` without what a reader doesn't see: terminal escapes, control
/// characters but for tabs and line ends, and characters that are invisible or reorder text.
fn clean(line: &str, raw: usize, out: &mut Cleaned) {
    let mut rest = line;
    let place = |rest: &str| raw.saturating_add(line.len().saturating_sub(rest.len()));
    // Whether an operating system command (a title, a link) may still end in this line: looked for once in vain.
    let mut ends = true;
    while let Some(at) = rest.find('\x1b') {
        visible(rest.get(..at).unwrap_or_default(), place(rest), out);
        rest = rest.get(at.saturating_add(1)..).unwrap_or_default();
        let bytes = rest.as_bytes();
        let skipped = match bytes.first() {
            // Colors and cursor moves: parameters, which are digits and signs, then one letter.
            Some(b'[') => {
                let parameters = bytes.iter().skip(1).take_while(|b| (0x20..0x40).contains(*b)).count();
                let end = parameters.saturating_add(1);
                end.saturating_add(usize::from(bytes.get(end).is_some_and(|b| (0x40..0x7f).contains(b))))
            }
            Some(b']') if ends => {
                let bell = rest.find(['\x07', '\x1b']);
                ends = bell.is_some();
                if let Some(bell) = bell {
                    let start = place(rest);
                    out.unseen.push(start.saturating_add(1)..start.saturating_add(bell));
                }
                bell.unwrap_or(1)
            }
            Some(b']' | b'\\' | b'7' | b'8' | b'=' | b'>') => 1,
            Some(b'(' | b')') => 1usize.saturating_add(usize::from(bytes.get(1).is_some_and(u8::is_ascii_graphic))),
            _ => 0,
        };
        rest = rest.get(skipped..).unwrap_or_default();
    }
    visible(rest, place(rest), out);
}

fn visible(text: &str, raw: usize, out: &mut Cleaned) {
    let hidden = |c: char| {
        (c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
            || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{fffd}')
    };
    let mut at = raw;
    for seen in text.split_inclusive(hidden) {
        let shown = seen.strip_suffix(hidden).unwrap_or(seen);
        if !shown.is_empty() {
            out.push(shown, at);
        }
        at = at.saturating_add(seen.len());
    }
}

/// What the lines so far say about the next one.
#[derive(Default)]
struct Masker {
    /// Within a private key block.
    in_key: bool,
    /// A line that isn't blank was left out of the block that is open.
    hidden: bool,
    /// The line before was one masked run and nothing else, all hex digits or not: a wrapped secret may go on.
    wrapped: Option<Wrapped>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum Wrapped {
    Hex,
    Base64,
}

impl Masker {
    /// Adds the secrets of `line`, which is at `start` in the text, and what erk `found` in it, to `out`.
    fn line(&mut self, line: &str, start: usize, found: &[Found], out: &mut Vec<Mark>) {
        let text = line.strip_suffix('\n').unwrap_or(line);
        if text.len() < SHORTEST && found.is_empty() && !self.in_key && self.wrapped.is_none() {
            return;
        }
        let mut mark = |from: usize, to: usize, gone| {
            out.push(Mark { range: start.saturating_add(from)..start.saturating_add(to), gone });
        };
        let last = |what| text.rfind(what);
        // Whether a block that is open in this line is still open after it.
        let open = match (last("-----BEGIN"), last("-----END")) {
            (Some(begin), Some(end)) => begin > end,
            (_, end) => end.is_none(),
        };
        if self.in_key {
            self.in_key = open;
            self.hidden = open && (self.hidden || !text.trim().is_empty());
            mark(0, line.len(), true);
            return;
        }
        let begin = text.find("-----BEGIN").filter(|at| text.get(*at..).is_some_and(|rest| rest.contains("PRIVATE KEY")));
        if let Some(at) = begin {
            for (from, to) in secrets(text.get(..at).unwrap_or_default(), found) {
                mark(from, to, false);
            }
            mark(at, text.len(), false);
            self.in_key = open;
            self.wrapped = None;
            return;
        }
        let word = text.trim();
        let hex = word.bytes().all(|b| b.is_ascii_hexdigit());
        let goes_on = match self.wrapped {
            Some(Wrapped::Base64) => word.bytes().all(token_byte),
            Some(Wrapped::Hex) => hex,
            None => false,
        };
        if goes_on && !word.is_empty() {
            mark(0, text.len(), false);
        } else {
            let one_run = word.len() >= MIN_RUN && word.bytes().all(token_byte) && !runs(word).secret.is_empty();
            self.wrapped = one_run.then_some(if hex { Wrapped::Hex } else { Wrapped::Base64 });
            for (from, to) in secrets(text, found) {
                mark(from, to, false);
            }
        }
    }
}

/// The byte ranges of one line's secrets and of what erk `found` in it, in order; those that touch are one.
fn secrets(line: &str, found: &[Found]) -> Vec<(usize, usize)> {
    let runs = runs(line);
    let mut masked = named_values(line);
    masked.extend(urls(line));
    masked.extend(runs.secret);
    for Found { random, range } in found {
        let end = range.end.min(line.len());
        if range.start < end && !(*random && is_kept(line, &runs.kept, &(range.start..end))) {
            masked.push((range.start, end));
        }
    }
    masked.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (start, end) in masked {
        match out.last_mut() {
            Some((_, last)) if start <= *last => *last = end.max(*last),
            _ => out.push((start, end)),
        }
    }
    out
}

/// Whether `b` can be part of a token: base64, its URL-safe kind, and `-`, `_`.
fn token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-')
}

/// Where a value ends that no quote opened.
#[derive(Clone, Copy)]
enum Until {
    /// A space, a quote or a separator.
    Separator,
    /// A space: a variable's assignment at a line's start, as `env` prints it.
    Space,
    /// This quote, or the line's end: a header.
    Quote(Option<u8>),
}

/// One line, read for values that are named.
struct Line<'a> {
    text: &'a str,
    /// In small letters.
    lower: &'a [u8],
}

impl Line<'_> {
    fn byte(&self, at: usize) -> Option<u8> {
        self.lower.get(at).copied()
    }

    fn skip(&self, at: usize, what: &[u8]) -> usize {
        self.lower.iter().enumerate().skip(at).find(|(_, b)| !what.contains(b)).map_or(self.lower.len(), |(i, _)| i)
    }

    /// Where the word (letters, digits, `_`, `-`) that holds `at` starts.
    fn word_start(&self, at: usize) -> usize {
        let before = self.lower.get(..at).unwrap_or_default();
        before.iter().rposition(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))).map_or(0, |i| i.saturating_add(1))
    }

    /// The end of what a quote opened just before `start`. One that was escaped (JSON in a string) ends at the next.
    fn quoted_end(&self, start: usize, quote: u8, escaped: bool) -> usize {
        let mut at = start;
        while let Some(b) = self.byte(at) {
            if b == quote {
                return at;
            }
            at = at.saturating_add(if b == b'\\' && !escaped { 2 } else { 1 });
        }
        self.lower.len()
    }

    /// The value from `at`, quoted or not; `None` when there is none, or nothing to hide in it.
    fn value(&self, at: usize, until: Until) -> Option<(usize, usize)> {
        let opened = self.skip(at, b"\\");
        if let Some(quote) = self.byte(opened).filter(|b| matches!(b, b'"' | b'\'')) {
            let start = opened.saturating_add(1);
            return self.worth(start, self.quoted_end(start, quote, opened > at));
        }
        let rest = self.lower.get(at..).unwrap_or_default();
        let mut end = at.saturating_add(if rest.starts_with(MASK.as_bytes()) { MASK.len() } else { 0 });
        while let Some(b) = self.byte(end) {
            let stops = match until {
                Until::Separator => b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b',' | b';' | b'&' | b')' | b']' | b'}'),
                Until::Space => b.is_ascii_whitespace(),
                Until::Quote(quote) => Some(b) == quote || b == b'\r',
            };
            if stops {
                break;
            }
            end = end.saturating_add(1);
        }
        // `Some("…")`: what is quoted belongs to the value.
        if let Some(quote) = self.byte(end).filter(|b| matches!(b, b'"' | b'\''))
            && end > at
            && end.checked_sub(1).and_then(|i| self.byte(i)) == Some(b'(')
        {
            end = self.quoted_end(end.saturating_add(1), quote, false).saturating_add(1);
        }
        self.worth(at, end)
    }

    fn worth(&self, start: usize, end: usize) -> Option<(usize, usize)> {
        let end = end.min(self.lower.len());
        let value = self.text.get(start..end).unwrap_or_default();
        let plain = value == MASK || PLAIN.iter().any(|plain| value.eq_ignore_ascii_case(plain));
        (end > start && !plain).then_some((start, end))
    }

    /// Where the value of a name that ends at `end` starts, after its `=` or `:`.
    fn assigned(&self, end: usize) -> Option<usize> {
        let sign = self.skip(self.skip(end, b"\\\"'"), b" \t");
        match self.byte(sign)? {
            // `token::tests` is a path.
            b':' if self.byte(sign.saturating_add(1)) == Some(b':') => None,
            // `:=`, `=>` and `==` too.
            b'=' | b':' => Some(self.skip(sign, b" \t:=>")),
            _ => None,
        }
    }

    /// Whether ` == ` and a name in a program follow a `key` that ends at `end`: `key == other`, `self.key == map::first(a)`.
    /// What is quoted, has a digit, or mixes small letters and capitals in a word is no such name. A password can be all
    /// small letters, so any other name on the left (`token`, `api_key`) has what follows it masked.
    fn is_compared(&self, end: usize) -> bool {
        let Some(right) = self.text.get(end..).and_then(|rest| rest.strip_prefix(" == ")) else { return false };
        if self.lower.get(self.word_start(end)..end) != Some(b"key".as_slice()) {
            return false;
        }
        let stops = |b: &u8| b.is_ascii_whitespace() || matches!(b, b',' | b';' | b')' | b']' | b'}');
        let len = right.bytes().take(MAX_COMPARED.saturating_add(1)).position(|b| stops(&b)).unwrap_or(right.len());
        let Some(name) = right.get(..len).filter(|name| name.len() <= MAX_COMPARED) else { return false };
        // A message quotes code in backticks.
        let name = name.strip_suffix('`').unwrap_or(name);
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.bytes().all(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'.' | b':' | b'('))
            && name
                .split(['_', '.', ':', '('])
                .all(|word| word.bytes().all(|b| b.is_ascii_lowercase()) || word.bytes().all(|b| b.is_ascii_uppercase()))
    }

    /// Whether only what may stand before a variable's assignment is before `at`.
    fn starts_line(&self, at: usize) -> bool {
        at < 32 && matches!(self.text.get(..at).map(str::trim), Some("" | "+" | "export" | "declare -x"))
    }
}

/// The bytes of the `--key FILE`s that directly follow the line's first [`ONCE`], each file one of [`ONCE_KEYS`], in a
/// directory or not. Empty without one. What another program is given as its `--key` is before or after that.
fn own_keys(text: &str) -> Range<usize> {
    let Some((_, mut rest)) = text.split_once(ONCE) else { return 0..0 };
    let start = text.len().saturating_sub(rest.len());
    while let Some(given) = rest.strip_prefix(" --key ") {
        let (file, _) = given.split_once(' ').unwrap_or((given, ""));
        let name = file.rsplit_once('/').map_or(file, |(_, name)| name);
        let path = file.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'));
        if !path || !ONCE_KEYS.contains(&name) {
            break;
        }
        rest = given.get(file.len()..).unwrap_or_default();
    }
    start..text.len().saturating_sub(rest.len())
}

/// The byte ranges of values named as secrets, of headers that hold one, and of the word after `Bearer`.
fn named_values(text: &str) -> Vec<(usize, usize)> {
    let lower = text.to_ascii_lowercase();
    let line = Line { text, lower: lower.as_bytes() };
    let mut out: Vec<(usize, usize)> = Vec::new();
    // Without one of these a name has no value: most short lines are done here.
    let assigns = text.bytes().any(|b| matches!(b, b'=' | b':'));
    let flags = text.contains('-') && text.contains("--");
    let names = if assigns || flags { NAMES } else { &[] };
    let headers = if assigns { HEADERS } else { &[] };
    let own = if flags { own_keys(text) } else { 0..0 };
    // A name's values, in order. One that starts within the last isn't read: it is masked, and reading every one
    // to the line's end would take time in the square of a long line's length.
    let mut each = |name: &str, value: &dyn Fn(usize, usize) -> Option<(usize, Until)>| {
        let mut read = 0usize;
        for (at, _) in lower.match_indices(name) {
            let Some((start, until)) = value(at, at.saturating_add(name.len())).filter(|(start, _)| *start >= read) else { continue };
            if let Some((start, end)) = line.value(start, until) {
                out.push((start, end));
                read = end;
            }
        }
    };
    for name in names {
        each(name, &|at, end| {
            if line.is_compared(end) {
                return None;
            }
            if let Some(start) = line.assigned(end) {
                let variable = line.byte(end) == Some(b'=') && line.starts_line(line.word_start(at));
                return Some((start, if variable { Until::Space } else { Until::Separator }));
            }
            // `--token VALUE`, but not `--token --other`.
            let start = line.skip(end, b" \t");
            let flag = start > end && lower.get(line.word_start(at)..).is_some_and(|word| word.starts_with("--"));
            (flag && !own.contains(&start) && line.byte(start) != Some(b'-')).then_some((start, Until::Separator))
        });
    }
    for name in headers {
        each(name, &|at, end| {
            let start = line.assigned(end)?;
            let quote = line.word_start(at).checked_sub(1).and_then(|i| line.byte(i)).filter(|b| matches!(b, b'"' | b'\''));
            Some((start, Until::Quote(quote)))
        });
    }
    each("bearer ", &|_, end| Some((line.skip(end, b" \t"), Until::Separator)));
    out
}

/// The byte ranges of the user and password in URLs. `git@` alone is no secret.
fn urls(line: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (at, sign) in line.match_indices("://") {
        let start = at.saturating_add(sign.len());
        let rest = line.get(start..).unwrap_or_default();
        let host =
            rest.find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | '`' | '<' | '>')).unwrap_or(rest.len());
        let authority = rest.get(..host).unwrap_or_default();
        let user = authority.rfind('@').or_else(|| {
            // A `/` in the password, not escaped as it should be: what follows the `:` is no port then.
            let (_, port) = authority.split_once(':')?;
            if port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let near = rest.char_indices().take_while(|(i, c)| *i < MAX_USERINFO && !c.is_whitespace() && !matches!(c, '"' | '\''));
            near.filter(|(_, c)| *c == '@').last().map(|(i, _)| i)
        });
        let Some(user) = user.filter(|user| *user > 0) else { continue };
        if !matches!(rest.get(..user), Some("git" | MASK)) {
            out.push((start, start.saturating_add(user)));
        }
    }
    out
}

/// The byte ranges of a line's runs of token bytes that were looked at, each kind in order.
#[derive(Default)]
struct Runs {
    /// Those that look like a secret.
    secret: Vec<(usize, usize)>,
    /// Those that only look random and are known: a symbol's, a digest, a commit's id, a replay value.
    kept: Vec<(usize, usize)>,
}

fn runs(line: &str) -> Runs {
    let bytes = line.as_bytes();
    let mut out = Runs::default();
    let mut at = 0usize;
    // The end of the last legacy symbol, which `$` and `.` part into several runs, and how far one was looked for: a
    // start within that isn't tried, so that a line of many starts is read once.
    let (mut symbol, mut read) = (0usize, 0usize);
    while at < bytes.len() {
        if !bytes.get(at).copied().is_some_and(token_byte) {
            at = at.saturating_add(1);
            continue;
        }
        let start = at;
        while bytes.get(at).copied().is_some_and(token_byte) {
            at = at.saturating_add(1);
        }
        let run = line.get(start..at).unwrap_or_default();
        if let Some(names) = run.strip_prefix("__ZN").or_else(|| run.strip_prefix("_ZN")).filter(|_| start >= read) {
            let names = at.saturating_sub(names.len());
            let (len, whole) = legacy_names(line.get(names..).unwrap_or_default());
            read = names.saturating_add(len);
            symbol = if whole { read } else { symbol };
        }
        let replay = run.strip_prefix("PBT_REPLAY=").is_some_and(is_replay);
        if run.len() < MIN_AFTER_PREFIX || replay {
            if replay || at <= symbol {
                out.kept.push((start, at));
            }
            continue;
        }
        let known = PREFIXES.iter().filter_map(|prefix| {
            let from = run.find(prefix)?;
            (run.len().saturating_sub(from).saturating_sub(prefix.len()) >= MIN_AFTER_PREFIX).then_some(from)
        });
        let known = known.min().map(|from| start.saturating_add(from));
        // In `NAME=value` only the value is looked at for hex digits, and masked.
        let name = run.trim_end_matches('=').rfind('=').map_or(0, |i| i.saturating_add(1));
        let value = start.saturating_add(name);
        let text = run.get(name..).unwrap_or_default();
        let named = in_symbol(run, at, symbol);
        let random = run.len() >= MIN_RUN && !named && looks_random(run, text, line.get(..value).unwrap_or_default());
        // The start of a known token can be in the middle of longer base64 by chance.
        if let Some(from) = known.into_iter().chain(random.then_some(value)).min() {
            out.secret.push((from, at));
        } else if named || is_digest(text, line.get(..value).unwrap_or_default()) {
            out.kept.push((start, at));
        }
    }
    out
}

/// Whether `value` is a whole replay value of tear's (`tpbt2_`): base64 of `TPBT`, the version 2, a flag byte, a seed of
/// 8 bytes, the choices, and the CRC-32C of all that. Another value passes by chance less than once in 2^64.
fn is_replay(value: &str) -> bool {
    let Some(bytes) = value.strip_prefix("tpbt2_").and_then(|frame| URL_SAFE_NO_PAD.decode(frame).ok()) else { return false };
    let Some((frame, sum)) = bytes.split_last_chunk::<4>() else { return false };
    frame.len() >= 14 && frame.starts_with(b"TPBT\x02") && crc32c(frame) == u32::from_be_bytes(*sum)
}

/// The Castagnoli CRC of 32 bits.
fn crc32c(bytes: &[u8]) -> u32 {
    let bit = |crc: u32, _| if crc & 1 == 1 { (crc >> 1) ^ 0x82f6_3b78 } else { crc >> 1 };
    !bytes.iter().fold(u32::MAX, |crc, b| (0..8).fold(crc ^ u32::from(*b), bit))
}

/// Whether the run of token bytes that ends at `end` is a part of a legacy symbol that ends at `symbol`, or a whole v0
/// symbol (`_R…`); either may have an offset after it, `+0x1f`.
fn in_symbol(run: &str, end: usize, symbol: usize) -> bool {
    let offset = run.rsplit_once("+0x").filter(|(_, hex)| (1..=8).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()));
    let name = offset.map_or(run, |(name, _)| name);
    let end = end.saturating_sub(run.len()).saturating_add(name.len());
    // macOS puts one more `_` before a symbol. Only letters, digits and `_`: what the crate takes after a `.` is no symbol.
    let v0 = name.strip_prefix('_').filter(|rest| rest.starts_with("_R")).unwrap_or(name);
    end <= symbol
        // Something in a crate (`N`) or an instance of it (`I`). The other kinds are parts of a symbol, and a crate
        // alone is what a random value is likeliest to read as.
        || ((v0.starts_with("_RN") || v0.starts_with("_RI"))
            && v0.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && rustc_demangle::try_demangle(v0).is_ok())
}

/// How much of `text`, what follows a `_ZN`, reads as a legacy Rust symbol, and whether that is a whole one: names that
/// each say their length, the last one `h` and 16 hex digits, and `E`.
fn legacy_names(text: &str) -> (usize, bool) {
    let (mut at, mut last) = (0usize, "");
    let mut next = |at: usize| {
        let rest = text.get(at..)?;
        let digits = rest.bytes().take(5).take_while(u8::is_ascii_digit).count();
        let len: usize = rest.get(..digits)?.parse().ok()?;
        last = rest.get(digits..)?.get(..len)?;
        at.checked_add(digits)?.checked_add(len)
    };
    while let Some(end) = next(at) {
        at = end;
    }
    let hash = last.strip_prefix('h').unwrap_or_default();
    let hashed = hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let named = |names: &str| names.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'.'));
    let whole = hashed && text.get(at..).is_some_and(|rest| rest.starts_with('E')) && text.get(..at).is_some_and(named);
    (at.saturating_add(usize::from(whole)), whole)
}

/// Whether `value` is at least [`MIN_RUN`] hex digits, or `run`, which it ends, is base64 with a capital, a small
/// letter and a digit; but not if it is a digest ([`is_digest`]).
fn looks_random(run: &str, value: &str, before: &str) -> bool {
    let has = |f: fn(&u8) -> bool| run.as_bytes().iter().any(f);
    if is_digest(value, before) {
        return false;
    }
    if value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return value.len() >= MIN_RUN;
    }
    has(u8::is_ascii_uppercase) && has(u8::is_ascii_lowercase) && has(u8::is_ascii_digit)
}

/// Whether `value` is a commit's id (40 hex digits), a digest that `before` calls one, or npm's and the web's:
/// `sha512-` and base64.
fn is_digest(value: &str, before: &str) -> bool {
    if value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return value.len() == 40 || (matches!(value.len(), 64 | 96 | 128) && names_digest(before));
    }
    let integrity = [("sha256-", 44), ("sha384-", 64), ("sha512-", 88)];
    integrity.iter().any(|(name, len)| value.strip_prefix(name).is_some_and(|digest| digest.len() == *len))
}

/// Whether what stands before a value calls it a digest.
fn names_digest(before: &str) -> bool {
    let before = before.trim_end_matches([' ', ':', '=', '"', '\'', '(', '`']).as_bytes();
    DIGESTS.iter().any(|name| {
        let from = before.len().checked_sub(name.len());
        from.and_then(|from| before.get(from..)).is_some_and(|end| end.eq_ignore_ascii_case(name.as_bytes()))
    })
}

#[cfg(test)]
#[expect(clippy::arithmetic_side_effects, reason = "sizes of the tests' own")]
mod tests {
    use super::*;

    fn scrub(log: &str) -> String {
        super::scrub(log).expect("erk scans it")
    }

    fn scrub_tail_and_errors(log: &[u8], max: usize, errors: usize) -> (String, bool, String) {
        super::scrub_tail_and_errors(log, max, errors).expect("erk scans it")
    }

    fn scrub_tail(log: &[u8], max: usize) -> (String, bool) {
        let (tail, cut, _) = scrub_tail_and_errors(log, max, 0);
        (tail, cut)
    }

    /// Each shape, made at run time so the file itself holds no token that a scanner would flag.
    fn shapes() -> Vec<(String, String)> {
        let tail = "A1b2C3d4E5f6G7h8I9j0K1l2M3n4";
        let mut out: Vec<(String, String)> = ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_11AB_"]
            .iter()
            .map(|prefix| (format!("cloning with {prefix}{tail} now"), format!("{prefix}{tail}")))
            .collect();
        let aws = format!("AKIA{}", "Q".repeat(16));
        out.push((format!("aws_access_key_id {aws} set"), aws));
        let slack = format!("xoxb-{}", "1234567890-abcdef");
        out.push((format!("posting as {slack}"), slack));
        for named in [
            "API_KEY=hunter2secretvalue",
            "token: hunter2secretvalue",
            "\"password\": \"hunter2secretvalue\"",
            "DB_PASSWD = hunter2secretvalue",
        ] {
            out.push((format!("env {named}"), "hunter2secretvalue".to_owned()));
        }
        out.push(("Authorization: Bearer hunter2secretvalue".to_owned(), "hunter2secretvalue".to_owned()));
        out.push(("> authorization: Basic c2VjcmV0dmFsdWU".to_owned(), "c2VjcmV0dmFsdWU".to_owned()));
        let hex41 = format!("{}a", "0123456789".repeat(4));
        out.push((format!("id {hex41}"), hex41));
        let hex = "0123456789abcdef".repeat(3);
        out.push((format!("digest {hex}"), hex));
        let base64 = "aGVsbG8gd29ybGQ1MjM0NTY3ODkwQUJDREVGR0hJSktM".to_owned();
        out.push((format!("export X={base64}"), base64.clone()));
        out.push((format!("echo {base64} | base64 -d"), base64));
        out
    }

    #[test]
    fn every_token_shape_is_masked() {
        for (line, secret) in shapes() {
            let scrubbed = scrub(&line);
            assert!(!scrubbed.contains(&secret), "{secret} left in {scrubbed}");
            assert!(scrubbed.contains(MASK), "{scrubbed}");
        }
    }

    #[test]
    fn a_private_key_block_is_masked_whole_also_without_its_end() {
        let body = "MIIEowIBAAKCAQEA0Z3VS5JJcds3xfn\nabcdefGHIJKL0123\n";
        let log = format!("step 1\nkey: -----BEGIN RSA PRIVATE KEY-----\n{body}-----END RSA PRIVATE KEY-----\nstep 2\n");
        assert_eq!(scrub(&log), format!("step 1\nkey: {MASK}\nstep 2\n"));
        let cut = format!("step 1\n-----BEGIN OPENSSH PRIVATE KEY-----\n{body}");
        assert_eq!(scrub(&cut), format!("step 1\n{MASK}\n{UNENDED}"));
    }

    /// A failed test that prints a key's first line hides what comes after it, and the text says so (#556).
    #[test]
    fn a_key_without_its_end_says_that_the_rest_is_hidden() {
        let begin = "-----BEGIN PRIVATE KEY-----";
        let log = format!("ok\n  left: \"{begin}\"\n right: \"\"\n\ntest result: FAILED\n");
        let shown = format!("ok\n  left: \"{MASK}\n{UNENDED}");
        assert_eq!(scrub(&log), shown);
        assert_eq!(scrub(&scrub(&log)), shown, "masked again it stays");
        assert_eq!(scrub_tail(log.as_bytes(), UNENDED.len()), (UNENDED.to_owned(), true), "it is in the log's end");
        // Nothing was left out, or the block ended.
        for whole in [begin.to_owned(), format!("{begin}\n \n"), format!("{begin}\nQUJD\n-----END PRIVATE KEY-----\nok\n")] {
            assert!(!scrub(&whole).contains(UNENDED), "{whole}");
        }
        let two = format!("{begin}\nQUJD\n-----END PRIVATE KEY-----\n{begin}\n");
        assert_eq!(scrub(&two), format!("{MASK}\n{MASK}\n"), "the second block hid nothing");
    }

    /// tear's own replay value: what its failure report prints, and what `PBT_REPLAY` takes.
    fn replay() -> String {
        let tape = tear_pbt::tape::PlainTape::default();
        tear_pbt::token::encode_token(0x5EED_5EED_5EED_5EED, &tape)
    }

    #[test]
    fn a_replay_value_stays() {
        let token = replay();
        assert!(token.len() >= MIN_RUN && token.starts_with("tpbt2_"), "{token}");
        for line in [
            format!("  Replay natively:   PBT_REPLAY={token} cargo test props::a_key_is_read"),
            format!("PBT_REPLAY={token}"),
            format!("run `PBT_REPLAY={token}`"),
        ] {
            assert_eq!(scrub(&line), line);
        }
    }

    #[test]
    fn what_only_looks_like_a_replay_value_is_masked() {
        let token = replay();
        let github = format!("ghp_{}", "Z1b2Y3d4".repeat(5));
        let mut changed = token.clone();
        let last = if changed.pop() == Some('A') { 'Q' } else { 'A' };
        changed.push(last);
        for (name, value) in [
            ("PBT_REPLAY", format!("tpbt2_{}", "Z1b2Y3d4".repeat(5))),
            ("PBT_REPLAY", "Z1b2Y3d4".repeat(5)),
            ("PBT_REPLAY", github.clone()),
            ("PBT_REPLAY", format!("tpbt2_{github}")),
            ("PBT_REPLAY", format!("{token}{github}")),
            ("PBT_REPLAY", format!("{token}=")),
            ("PBT_REPLAY", format!("{token}/{github}")),
            ("PBT_REPLAY", changed),
            ("PBT_REPLAY", token[..token.len() - 4].to_owned()),
            ("PBT_REPLAY", token.replace("tpbt2_", "tpbt1_")),
            ("MY_PBT_REPLAY", token.clone()),
            ("PBT_REPLAY_TOKEN", token.clone()),
            ("REPLAY", token.clone()),
        ] {
            let shown = scrub(&format!("{name}={value} cargo test"));
            assert!(shown.contains(MASK) && !shown.contains(&value), "{name}={value}: {shown}");
        }
        assert!(!scrub(&format!("a {token} b")).contains(&token), "without its name");
        assert_eq!(scrub(&format!("PBT_REPLAY={token},{github}")), format!("PBT_REPLAY={token},{MASK}"));
    }

    /// From what rustc 1.100.1 and the linkers of macOS and Linux print of a program that calls what isn't there.
    const V0: &str = "_RNvMNtCs8nJtbtylot8_1l5outerINtB2_7Reader2INtNtCsknDr5v74dwp_5alloc3vec3VechEE18next_value_of_kindB4_";
    const LEGACY: &str = "_ZN4core3ptr67drop_glue$LT$l..outer..Reader2$LT$alloc..vec..Vec$LT$u8$GT$$GT$$GT$17h6259884de95c9568E";
    const CALL_ONCE: &str = "_ZN4core3ops8function6FnOnce9call_once17h264ec10ccb021f8fE";

    #[test]
    fn a_linkers_symbols_stay() {
        for symbol in [V0, LEGACY, CALL_ONCE] {
            for line in [
                format!("rust-lld: error: undefined symbol: {symbol}"),
                format!("            _{symbol} in l.61a3be0bd82d7388-cgu.0.rcgu.o"),
                format!("  \"_{symbol}\", referenced from:"),
                format!("l.rs:(.text.{symbol}+0x1c): undefined reference to `{symbol}'"),
                format!("/usr/bin/ld: l.o: in function `{symbol}':"),
                format!("{symbol}.llvm.1234567890123456789"),
            ] {
                assert_eq!(scrub(&line), line);
            }
        }
    }

    #[test]
    fn what_only_looks_like_a_symbol_is_masked() {
        let random = "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8";
        let github = format!("ghp_{}", "Z1b2Y3d4".repeat(5));
        for word in [
            format!("_R{random}"),
            format!("_RNv{random}"),
            format!("_ZN{random}"),
            format!("_ZN{random}E"),
            // Names, but no hash, or one that is none.
            format!("_ZN36{random}E"),
            format!("_ZN36{random}17hA259884de95c9568E"),
            format!("_ZN36{random}16h259884de95c9568E"),
            format!("_ZN38a:{random}17h6259884de95c9568E"),
            // A length that isn't the name's.
            format!("_ZN35{random}17h6259884de95c9568E"),
            format!("_RNvC1l35{random}"),
            format!("_RC36{random}"),
            format!("_RMC36{random}l"),
            format!("_RYlC36{random}"),
            // More than a symbol.
            format!("{V0}{random}"),
            format!("{CALL_ONCE}{random}"),
            format!("{V0}/{random}"),
            format!("{V0}.{random}"),
            format!("{CALL_ONCE}.{random}"),
            format!("{V0}+0x{random}"),
            format!("{V0}+0x123456789"),
            format!("x{CALL_ONCE}"),
            format!("X={V0}"),
            // A token with a known start within a name.
            format!("_ZN{}{github}17h6259884de95c9568E", github.len()),
            format!("_RNvC1l{}{github}", github.len()),
        ] {
            let shown = scrub(&format!("symbol {word} here"));
            assert!(shown.contains(MASK) && !shown.contains(random) && !shown.contains(&github), "{word}: {shown}");
        }
        assert_eq!(scrub(&format!("api_key: {V0}")), format!("api_key: {MASK}"));
        assert_eq!(scrub(&format!("{random}\n{V0}\n")), format!("{MASK}\n{MASK}\n"), "a wrapped secret goes on");
    }

    #[test]
    fn the_right_side_of_a_comparison_stays() {
        for line in [
            "assertion failed: key == other",
            "assertion failed: self.key == expected_key.as_str()",
            "assert!(key == EMPTY_KEY);",
            "    if key == map::first(a) {",
            "error: `key == other`",
        ] {
            assert_eq!(scrub(line), line);
        }
    }

    #[test]
    fn what_a_name_is_compared_with_is_masked_unless_it_is_a_name() {
        let long = "x".repeat(MAX_COMPARED + 1);
        for (line, left) in [
            ("key == \"hunter\"", "key == \"[masked]\""),
            ("key == 'hunter'", "key == '[masked]'"),
            ("key == \\\"hunter\\\"", "key == \\\"[masked]\""),
            ("key == hunter2", "key == [masked]"),
            ("key == hunTer", "key == [masked]"),
            ("key == Hunter", "key == [masked]"),
            ("key == hunter-value", "key == [masked]"),
            ("key == hunter`value", "key == [masked]"),
            ("key == hunter=", "key == [masked]"),
            ("key == hünter", "key == [masked]"),
            ("key == from(\"hunter\")", "key == [masked])"),
            ("key==hunter", "key==[masked]"),
            ("key= =hunter", "key= =[masked]"),
            ("key = hunter", "key = [masked]"),
            ("key === hunter", "key === [masked]"),
            ("key ==  hunter", "key ==  [masked]"),
            ("key => hunter", "key => [masked]"),
            ("\"key\" == hunter", "\"key\" == [masked]"),
            ("key == LONG", "key == [masked]"),
            ("key == token=hunter", "key == [masked]"),
            // In letters alone, but the name on the left is a secret's.
            ("token == hunter", "token == [masked]"),
            ("assertion failed: password == correcthorse", "assertion failed: password == [masked]"),
            ("self.token == expected", "self.token == [masked]"),
            ("API_KEY == HUNTER", "API_KEY == [masked]"),
            ("x-api-key == hunter", "x-api-key == [masked]"),
            ("authorization == hunter", "authorization == [masked]"),
        ] {
            assert_eq!(scrub(&line.replace("LONG", &long)), left, "{line}");
        }
        // What masks by its own shape still does.
        let hex = "abcdefab".repeat(4);
        assert_eq!(scrub(&format!("key == {hex}")), format!("key == {MASK}"));
    }

    /// The files that name the cache of mek's own `cargo fetch`, in the log of most cargo jobs.
    #[test]
    fn the_keys_of_meks_own_command_stay() {
        let options = serde_json::json!({ "workspace": "desktop" });
        let command = crate::commands::command("test", options.as_object()).expect("a command");
        let once: Vec<String> = command.prepare.iter().map(|argv| argv.join(" ")).filter(|line| line.contains(" once ")).collect();
        assert!(once.len() >= 2 && once.iter().all(|line| line.contains("--key ")), "{once:?}");
        let other = "mek tool once --key desktop/Cargo.lock --key rust-toolchain --stamp CARGO_HOME -- sh -c cargo fetch".to_owned();
        for line in once.iter().chain([&other]).map(|line| format!("mek job: `{line}` took 0.25 s")) {
            assert_eq!(scrub(&line), line);
        }
    }

    #[test]
    fn the_key_of_another_command_is_masked() {
        for (line, left) in [
            ("tool --key Cargo.lock", "tool --key [masked]"),
            ("`tool once --key Cargo.lock`", "`tool once --key [masked]"),
            ("mek tool once --key Cargo.lock", "mek tool once --key [masked]"),
            ("`mek tool other --key Cargo.lock`", "`mek tool other --key [masked]"),
            ("`mek tool once --key hunter`", "`mek tool once --key [masked]"),
            ("`mek tool once --key hunter/x --key Cargo.lock x`", "`mek tool once --key [masked] --key [masked] x`"),
            ("`mek tool once --key Cargo.lock2 x`", "`mek tool once --key [masked] x`"),
            ("`mek tool once --key hun:ter/Cargo.lock x`", "`mek tool once --key [masked] x`"),
            ("`mek tool once --key=Cargo.lock x`", "`mek tool once --key=[masked] x`"),
            ("tool --token hunter2 `mek tool once --key Cargo.lock x`", "tool --token [masked] `mek tool once --key Cargo.lock x`"),
            ("tool --key hunter2 `mek tool once`", "tool --key [masked] `mek tool once`"),
            ("`mek tool once --token Cargo.lock x`", "`mek tool once --token [masked] x`"),
            (
                "`mek tool once --key Cargo.lock --stamp X -- sign --key rust-toolchain x`",
                "`mek tool once --key Cargo.lock --stamp X -- sign --key [masked] x`",
            ),
            (
                "`mek tool once --key Cargo.lock x` `mek tool once --key Cargo.lock x`",
                "`mek tool once --key Cargo.lock x` `mek tool once --key [masked] x`",
            ),
        ] {
            assert_eq!(scrub(line), left);
        }
        let token = format!("ghp_{}", "Z1b2Y3d4".repeat(5));
        assert!(!scrub(&format!("`mek tool once --key {token}/Cargo.lock x`")).contains(&token));
    }

    /// The shortest line of each kind that has something to mask: none is passed over for its length.
    #[test]
    fn short_lines_are_masked() {
        for (line, left) in [("key=x", "key=[masked]"), ("pwd:x", "pwd:[masked]"), ("://a@", "://[masked]@"), ("--key x", "--key [masked]")]
        {
            assert_eq!(scrub(line), left);
        }
        let run = "0123456789ab".repeat(5);
        assert_eq!(scrub(&format!("{run}\nab\n\nab\n")), format!("{MASK}\n{MASK}\n\nab\n"), "the end of a wrapped secret, and after it");
        assert_eq!(scrub("-----BEGIN PRIVATE KEY-----\nab\n\n-----END PRIVATE KEY-----\nab\n"), format!("{MASK}\nab\n"));
    }

    #[test]
    fn ordinary_log_lines_stay_as_they_are() {
        for line in [
            "   Compiling mek v0.1.0 (/home/runner/work/mek/mek)",
            "error[E0425]: cannot find value `key` in this scope",
            "test api::tests::a_token_is_refused ... ok",
            "thread 'main' panicked at src/lib.rs:12:5:",
            "Some(\"monkey\") == None",
            "***",
            "HEAD is now at 0123456789abcdef0123456789abcdef01234567 Merge pull request",
            "the basic idea of the test",
        ] {
            assert_eq!(scrub(line), line);
        }
    }

    /// What a log holds beside the shapes above: each line, and what may not be left of it.
    #[test]
    fn values_that_logs_name_are_masked() {
        let secret = "hunter2,se)cret";
        for (line, left) in [
            ("psql postgres://app:SECRET@db.example/x failed", "psql postgres://[masked]@db.example/x failed"),
            ("psql postgres://app:hunter2/secret@db.example/x", "psql postgres://[masked]@db.example/x"),
            ("remote: https://hunter2secret@example.com/o/r", "remote: https://[masked]@example.com/o/r"),
            ("> Authorization: token SECRET", "> Authorization: [masked]"),
            ("curl -H \"Authorization: token SECRET\" https://example.com", "curl -H \"Authorization: [masked]\" https://example.com"),
            ("Proxy-Authorization: Basic SECRET", "Proxy-Authorization: [masked]"),
            ("{\"authorization\": \"SECRET\", \"a\": 1}", "{\"authorization\": \"[masked]\", \"a\": 1}"),
            ("set-cookie: a=SECRET; Path=/", "set-cookie: [masked]"),
            ("DB_PASS=SECRET", "DB_PASS=[masked]"),
            ("export API_TOKEN=SECRET", "export API_TOKEN=[masked]"),
            ("+ API_TOKEN=SECRET cargo test", "+ API_TOKEN=[masked] cargo test"),
            ("GET /x?token=hunter2&page=2", "GET /x?token=[masked]&page=2"),
            ("{\\\"password\\\":\\\"SECRET\\\",\\\"a\\\":1}", "{\\\"password\\\":\\\"[masked]\",\\\"a\\\":1}"),
            (r#"{"password":"hunt\"er2"}"#, r#"{"password":"[masked]"}"#),
            ("Login { password: Some(\"SECRET\") }", "Login { password: [masked]) }"),
            ("'password' => 'SECRET',", "'password' => '[masked]',"),
            ("password := \"SECRET\"", "password := \"[masked]\""),
            ("tool --token hunter2 --quiet", "tool --token [masked] --quiet"),
        ] {
            assert_eq!(scrub(&line.replace("SECRET", secret)), left, "{line}");
        }
    }

    #[test]
    fn what_people_need_from_a_log_stays() {
        let digest = "0123456789abcdef".repeat(4);
        let commit = "0123456789abcdef0123456789abcdef01234567";
        for line in [
            format!("Digest: sha256:{digest}"),
            format!("pulled example/image@sha256:{digest}"),
            format!("checksum = \"{digest}\""),
            format!("tool.tar.gz has SHA-256 {digest}"),
            format!("integrity sha512-{}==", "aB3".repeat(28) + "aB"),
            format!("GITHUB_SHA={commit}"),
            format!("https://github.com/o/r/commit/{commit}"),
            "test token::tests::a_secret::is_refused ... ok".to_owned(),
            "ssh://git@github.com/o/r and http://localhost:8080/scope/a".to_owned(),
            "password: None, token: null".to_owned(),
            "tool --token --quiet".to_owned(),
        ] {
            assert_eq!(scrub(&line), line);
        }
        // A digest's length alone, or a secret's name before it, is no reason to show it.
        for line in [format!("id {digest}"), format!("token: sha256:{digest}"), format!("X={digest}")] {
            assert!(!scrub(&line).contains(&digest), "{line}");
        }
    }

    /// A color, an invisible character or a stray byte in a token doesn't hide it, nor leave a part of it.
    #[test]
    fn what_a_reader_does_not_see_hides_no_secret() {
        let (a, b) = ("ghp_A1b2C3d4", "E5f6G7h8I9j0K1l2");
        for between in ["\x1b[31m", "\x1b[0;1;32m", "\x1b]0;title\x07", "\x1b]8;;x\x1b\\", "\x1b(B", "\0", "\x08", "\u{200b}", "\u{ad}"] {
            assert_eq!(scrub(&format!("with {a}{between}{b} now")), format!("with {MASK} now"), "{between:?}");
        }
        let bytes = [b"with ", a.as_bytes(), b"\xff\xc3", b.as_bytes(), b" now \xc3\xa9"].concat();
        assert_eq!(scrub_tail(&bytes, 1_000).0, format!("with {MASK} now é"));
        assert_eq!(scrub("\x1b[1mtoken\x1b[0m: hunter2"), format!("token: {MASK}"));
        assert_eq!(scrub("\x1b]unended"), "unended");
        assert_eq!(scrub("a\x1b[ \x1b"), "a");
    }

    #[test]
    fn a_wrapped_secret_is_masked_to_its_last_line() {
        let line = "aGVsbG8gd29ybGQ1MjM0NTY3ODkwQUJDREVGR0hJSktM";
        assert_eq!(scrub(&format!("{line}\n{line}\nc2hvcnQ=\nall is well\n")), format!("{MASK}\n{MASK}\n{MASK}\nall is well\n"));
        let hex = "0123456789ab".repeat(5);
        assert_eq!(scrub(&format!("{hex}\n0123ab\ndone\n")), format!("{MASK}\n{MASK}\ndone\n"));
        assert_eq!(scrub(&format!("{hex}\ndone\n")), format!("{MASK}\ndone\n"));
    }

    /// Two blocks on one line, and one that a certificate comes before.
    #[test]
    fn a_key_block_that_starts_on_another_line_is_masked() {
        let (begin, end) = ("-----BEGIN PRIVATE KEY-----", "-----END PRIVATE KEY-----");
        assert_eq!(scrub(&format!("{begin}\nQUJD\n{end}{begin}\nQUJD\n{end}\nok\n")), format!("{MASK}\nok\n"));
        let certificate = "-----BEGIN CERTIFICATE-----QUJD-----END CERTIFICATE-----";
        assert_eq!(scrub(&format!("{certificate}{begin}\nQUJD\n{end}\nok\n")), format!("{MASK}\nok\n"));
    }

    #[test]
    fn a_key_block_that_starts_before_the_cut_is_masked() {
        let log = format!("-----BEGIN PRIVATE KEY-----\n{}-----END PRIVATE KEY-----\nok\n", "QUJD\n".repeat(1_000));
        assert_eq!(scrub_tail(log.as_bytes(), 100), (format!("{MASK}\nok\n"), false));
    }

    #[test]
    fn the_end_starts_with_a_whole_line_when_there_is_one() {
        let (_, _, errors) = scrub_tail_and_errors(b"\rERROR: a\nx\nerror[E1]: b\n x ERROR: no\nERROR: end\n", 12, 100);
        assert_eq!(errors, "ERROR: a\nerror[E1]: b\n", "what the end has isn't said twice");
        assert_eq!(scrub_tail_and_errors(b"ERROR: a\nERROR: long\nERROR: b\nend\n", 4, 20).2, "ERROR: a\n", "the first ones, no gap");
        let many = "ERROR: x\n".repeat(1_000);
        assert_eq!(scrub_tail_and_errors(many.as_bytes(), 90, 9 * 995).2.len(), 9 * 990, "each once, however often it was cut");
        let long = format!("ERROR: {}\nend\n", "é".repeat(MAX_ERROR));
        assert!(scrub_tail_and_errors(long.as_bytes(), 4, 9_000).2.len() <= MAX_ERROR + 1);
        let secret = "ERROR: API_TOKEN=hunter2hunter2 refused\nend\n";
        assert_eq!(scrub_tail_and_errors(secret.as_bytes(), 4, 9_000).2, format!("ERROR: API_TOKEN={MASK} refused\n"));
        assert_eq!(scrub_tail(b"one\ntwo\nthree\n", 9), ("three\n".to_owned(), true));
        assert_eq!(scrub_tail(b"one\ntwo\nthree\n", 10), ("two\nthree\n".to_owned(), true));
        assert_eq!(scrub_tail("ééé".as_bytes(), 3), ("é".to_owned(), true));
        assert_eq!(scrub_tail(b"one\n", 4), ("one\n".to_owned(), false));
        let many = "a line\n".repeat(10_000);
        assert_eq!(scrub_tail(many.as_bytes(), 14), ("a line\na line\n".to_owned(), true));
    }

    /// Each of these lines takes minutes or more if a name, a quote, a URL or an escape is read to the line's end each time
    /// it occurs; nextest stops a test that hangs.
    #[test]
    fn a_long_line_takes_time_in_proportion_to_its_length() {
        for part in [
            "key=",
            "key='",
            "key=\\\"",
            "cookie:",
            "authorization: '",
            "bearer \"",
            "token ",
            "--key ",
            "://a:b",
            "://a:b@",
            "\x1b]",
            "-",
            "Some(\"key:",
            "`mek tool once --key Cargo.lock",
            " --key Cargo.lock",
            "PBT_REPLAY=tpbt2_",
            "PBT_REPLAY=tpbt2_AAAA ",
            "key == ",
            "key == a",
            "key == a(\"",
            "_ZN",
            "._ZN4",
            "._ZN9xxxx",
            "._ZN1a1a",
            "_RNvC",
            " _RNvC1a",
            " _RB_",
        ] {
            let line = part.repeat((1 << 20) / part.len());
            let mut out = Vec::new();
            Masker::default().line(&cleaned(line.as_bytes()).text, 0, &[], &mut out);
            // erk's own time is in proportion too, but many times the rules': a shorter line, for a debug build.
            let line = part.repeat((1 << 16) / part.len());
            assert!(scrub_tail(line.as_bytes(), 1_000).0.len() <= 1_000, "{part}");
        }
    }

    /// What only erk finds.
    #[test]
    fn erk_finds_what_the_rules_here_do_not() {
        for (line, secret) in [
            (format!("using npm_{} now", "a1b2c3d4e5f6".repeat(3)), "a1b2c3d4"),
            (format!("posted to https://hooks.slack.com/services/{}", "T0A1B2C3/B0A1B2C3/a1b2c3d4e5f6"), "a1b2c3d4"),
            ("password: |\n  hunter2secret\n  more2secret\nname: x\n".to_owned(), "more2secret"),
        ] {
            let shown = scrub(&line);
            assert!(shown.contains(MASK) && !shown.contains(secret), "{shown}");
        }
    }

    #[test]
    fn what_erk_cannot_scan_is_not_judged() {
        let limit = erk_scan::Limits::DEFAULT_MAX_HITS;
        let log = "password: abc\n".repeat(limit + 1);
        let why = super::scrub(&log).expect_err("more hits than erk takes");
        assert!(why.to_string().contains(&limit.to_string()), "{why}");
        assert_eq!(super::scrub_tail_and_errors(log.as_bytes(), 10, 10), Err(why));
    }

    /// Prints how long masking takes (docs/machines.md):
    /// `cargo nextest run --release -p mek-github --lib --run-ignored only --no-capture -E 'test(how_long_masking_takes)'`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn how_long_masking_takes() {
        let lines = "   Compiling mek-github v0.1.0 (/work/crates/mek-github)\n\
            \x20       PASS [   0.038s] ( 255/1538) mek-github scrub::tests::short_lines_are_masked\n\
            \x1b[1m\x1b[32m    Finished\x1b[0m `ci` profile [unoptimized] target(s) in 53.36s\n\
            Digest: sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n\
            + API_TOKEN=hunter2secret cargo test --locked --workspace\n";
        for size in [48 << 10, 1 << 20, 8 << 20] {
            let mut log = lines.repeat(size / lines.len() + 1);
            log.truncate(size);
            let once = || {
                let start = std::time::Instant::now();
                assert!(scrub_tail(log.as_bytes(), 48 << 10).0.contains(MASK));
                start.elapsed()
            };
            println!("{size} bytes: best of 5 {:?}", (0..5).map(|_| once()).min().expect("five"));
            let in_place = || {
                let mut log = log.clone().into_bytes();
                let start = std::time::Instant::now();
                assert!(Masking::default().mask(&mut log, true, &|| false));
                start.elapsed()
            };
            println!("{size} bytes in place: best of 5 {:?}", (0..5).map(|_| in_place()).min().expect("five"));
        }
    }

    /// `log` masked in place, all of it at once.
    fn in_place(log: &[u8]) -> Vec<u8> {
        let mut out = log.to_vec();
        assert!(Masking::default().mask(&mut out, false, &|| false));
        out
    }

    /// Masks `log` as two meks would, the first of which had only the bytes before `cut`.
    fn in_two(log: &[u8], cut: usize) -> Vec<u8> {
        let mut out = log[..cut].to_vec();
        let mut masking = Masking::default();
        assert!(masking.mask(&mut out, true, &|| false));
        let text = serde_json::to_string(&masking).expect("json");
        out.extend_from_slice(&log[cut..]);
        assert!(serde_json::from_str::<Masking>(&text).expect("json").mask(&mut out, false, &|| false));
        out
    }

    fn line_ends(log: &[u8]) -> Vec<usize> {
        (0..log.len()).filter(|at| log[*at] == b'\n').collect()
    }

    #[test]
    fn a_log_masked_in_place_keeps_every_other_byte_where_it_was() {
        let log = b"\x1b[32mok\x1b[0m \xff caf\xc3\xa9\nenv API_KEY=hunter2 done\r\nlast";
        let shown = b"\x1b[32mok\x1b[0m \xff caf\xc3\xa9\nenv API_KEY=******* done\r\nlast";
        assert_eq!(in_place(log).escape_ascii().to_string(), shown.escape_ascii().to_string());
        // What is invisible within a secret goes with it, and so does what no reader of the log would see.
        let log = "env API_KEY=hun\x1b[0mter\u{200b}2 ok\n\x1b]0;a title\x07seen\n";
        let shown = format!("env API_KEY={} ok\n\x1b]{}\x07seen\n", "*".repeat(14), "*".repeat(9));
        assert_eq!(String::from_utf8(in_place(log.as_bytes())).expect("text"), shown);
        for (line, secret) in shapes() {
            let shown = String::from_utf8(in_place(line.as_bytes())).expect("text");
            assert_eq!(shown.len(), line.len());
            assert!(!shown.contains(&secret), "{secret} left in {shown}");
        }
    }

    /// Wherever a deploy cuts the log, no more than three characters in a row of a secret are kept.
    #[test]
    fn a_secret_cut_in_two_anywhere_is_masked() {
        let body = "MIIEowIBAAKCAQEA0Z3VS5JJcds3xfnabcdefGHIJKL0123456789abcdefghijk\nshortendOfIt\n";
        let key = format!("a key:\n-----BEGIN RSA PRIVATE KEY-----\n{body}-----END RSA PRIVATE KEY-----\nafter it\n");
        let logs = shapes().into_iter().map(|(line, secret)| (format!("first\n{line}\nlast line\n"), vec![secret]));
        let secrets = body.lines().map(str::to_owned).collect();
        let named = (
            "password: |\n  hunter2secret\n  more2secret\nname: x\n".to_owned(),
            vec!["hunter2secret".to_owned(), "more2secret".to_owned()],
        );
        for (log, secrets) in logs.chain([(key, secrets), named]) {
            for cut in 0..=log.len() {
                let out = in_two(log.as_bytes(), cut);
                assert_eq!(line_ends(&out), line_ends(log.as_bytes()));
                let out = String::from_utf8(out).expect("text");
                assert_eq!(out.len(), log.len());
                for secret in &secrets {
                    let at = log.find(secret).expect("in the log");
                    assert!(out[at..at + secret.len()].split('*').all(|kept| kept.len() <= 3), "cut at {cut}: {out}");
                }
                assert!(cut + 20 > log.len() || out.lines().last() == log.lines().last(), "cut at {cut}, the end is hidden: {out}");
            }
        }
    }

    #[test]
    fn a_log_masked_in_pieces_is_masked_as_one() {
        let filler = "   Compiling a crate that says nothing\n".repeat(PIECE / 39 - 2);
        let body = "abcdefGHIJKLmnop\n".repeat(20);
        let log = format!("{filler}-----BEGIN PRIVATE KEY-----\n{body}-----END PRIVATE KEY-----\n{filler}{filler}end\n");
        let out = String::from_utf8(in_place(log.as_bytes())).expect("text");
        assert_eq!(out.len(), log.len());
        assert!(!out.contains("abcdef"));
        assert!(out.ends_with(&format!("{filler}{filler}end\n")));
    }

    #[test]
    fn what_cannot_be_judged_in_place_is_hidden_and_the_rest_goes_on() {
        // Too late after the first piece.
        let log = "a line of no matter\n".repeat(PIECE / 10);
        let asked = std::cell::Cell::new(0);
        let mut out = log.clone().into_bytes();
        let mut masking = Masking::default();
        let judged = masking.mask(&mut out, true, &|| {
            asked.set(asked.get() + 1);
            asked.get() > 1
        });
        assert!(!judged);
        let first = piece(log.as_bytes());
        assert_eq!(&out[..first], &log.as_bytes()[..first]);
        assert!(out[first..].iter().all(|b| matches!(b, b'*' | b'\n')));
        assert_eq!(line_ends(&out), line_ends(log.as_bytes()));
        // What comes later is judged again.
        out.extend_from_slice(b"on TOKEN=abc\n");
        assert!(masking.mask(&mut out, false, &|| false));
        assert!(out.ends_with(b"\non TOKEN=***\n"));
        // More hits than erk takes, in a line of their own piece.
        let many = format!("{}\nplain\n", format!("ghp_{} ", "a1B2".repeat(9)).repeat(erk_scan::Limits::DEFAULT_MAX_HITS + 1));
        let mut out = many.clone().into_bytes();
        let judged = Masking::default().mask(&mut out, false, &|| false);
        assert!(!judged, "erk takes more than that now");
        assert!(out.ends_with(b"*\nplain\n"));
    }

    #[test]
    fn a_log_whose_start_was_lost_hides_its_first_line() {
        let mut log = b"ter2secret and so on\nplain\n".to_vec();
        assert!(Masking::amid(0).mask(&mut log, false, &|| false));
        assert_eq!(log, format!("{}\nplain\n", "*".repeat(20)).into_bytes());
        let mut log = b"TOKEN=abc\nTOKEN=abc\n".to_vec();
        assert!(Masking::after(10).mask(&mut log, false, &|| false));
        assert_eq!(log, b"TOKEN=abc\nTOKEN=***\n");
    }

    #[test]
    fn a_command_line_with_a_secret_is_known() {
        assert!(!may_hold_secret("cargo test --workspace -- --nocapture"));
        assert!(may_hold_secret("curl -H Authorization: Bearer hunter2 https://a.example"));
        assert!(may_hold_secret("deploy --token hunter2"));
    }

    /// Properties (tear-pbt) over lines made of the pieces that masking looks at.
    mod props {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        const PIECES: &[&str] = &[
            " ",
            "\n",
            "\r",
            "\"",
            "'",
            "\\",
            "=",
            ":",
            "://",
            "/",
            "@",
            ",",
            "(",
            ")",
            "]",
            "é",
            "a",
            "7",
            "--",
            "\x1b",
            "\x1b[1m",
            "\x1b]",
            "\x07",
            "\0",
            "\u{fffd}",
            "key",
            "token",
            "API_PASS=",
            "cookie",
            "authorization: ",
            "bearer ",
            "Some(",
            "null",
            "sha256:",
            MASK,
            "[masked",
            "0123456789abcdef0123456789abcdef",
            "aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3",
            "https",
            "-----BEGIN PRIVATE KEY-----",
            "-----END PRIVATE KEY-----",
            "word",
            " == ",
            "PBT_REPLAY=tpbt2_",
            "_ZN1a17h0123456789abcdefE",
            "_RNvC1a1b",
            "+0x",
        ];

        fn text(choices: &[u64]) -> String {
            let len = u64::try_from(PIECES.len()).expect("small");
            choices.iter().map(|n| PIECES[usize::try_from(n % len).expect("small")]).collect()
        }

        /// A token between spaces is never shown, not even a part of it, whatever is around it and wherever the cut is.
        #[test]
        fn a_token_is_never_shown() {
            let around = || gens::vec(gens::u64_range(0..=u64::MAX), 0..=24);
            property((around(), around(), gens::u64_range(0..=200)), |_cx, (a, b, max): (Vec<u64>, Vec<u64>, u64)| {
                let log = format!("{} ghp_{} {}", text(&a), "Zq9".repeat(12), text(&b));
                let max = usize::try_from(max).expect("small");
                let (out, _) = scrub_tail(log.as_bytes(), max);
                prop_assert!(out.len() <= max && !out.contains("Zq9"), "{log:?} gave {out:?}");
                prop_assert!(!scrub(&log).contains("Zq9"), "{log:?}");
            })
            .check();
        }

        /// Nor in a log masked in place, which two meks did one after the other, and nothing in it moves.
        #[test]
        fn a_token_is_never_kept_in_place() {
            let around = || gens::vec(gens::u64_range(0..=u64::MAX), 0..=24);
            property((around(), around(), gens::u64_range(0..=400)), |_cx, (a, b, cut): (Vec<u64>, Vec<u64>, u64)| {
                let log = format!("{} ghp_{} {}", text(&a), "Zq9".repeat(12), text(&b)).into_bytes();
                let out = in_two(&log, usize::try_from(cut).expect("small").min(log.len()));
                prop_assert!(out.len() == log.len() && !out.windows(3).any(|w| w == b"Zq9"), "{log:?} cut at {cut} gave {out:?}");
                prop_assert!(out.iter().zip(&log).all(|(o, l)| o == l || (*o == b'*' && *l != b'\n')), "{log:?} gave {out:?}");
            })
            .check();
        }
    }
}
