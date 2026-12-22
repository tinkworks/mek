//! Masks what looks like a secret in a job's log before mek stores it, shows it in a check (#550) or quotes it
//! in an issue (#41).
//!
//! A check on a public repository can be read by anyone, and an issue's text goes out in notification emails at
//! once. GitHub masks the secrets a workflow is given as `***`; a log from mek's own machines comes as the job
//! wrote it, and what is made from a secret (a token minted while the job runs, a secret in base64, a private key
//! the job prints) is masked by neither. So the shapes such values take are replaced with [`MASK`]:
//!
//! - tokens with a known start ([`PREFIXES`]): GitHub's, AWS access keys, Slack's, GitLab's, Fly's, Google's, JWTs;
//! - a PEM private key block, from its `-----BEGIN` line through its `-----END` line, or to the log's end;
//! - the value after a name with one of the ends in [`NAMES`] and an `=` or a `:`, or after a `--` flag so named;
//!   the word after `Bearer`; what an `Authorization` or `Cookie` header holds; the user and password in a URL;
//! - a run of at least 32 hex digits, but not of exactly 40, a commit's id, nor a digest that is named as one
//!   (`sha256:…`); and a run of at least 32 base64 characters with a capital, a small letter and a digit in it,
//!   with the shorter lines that end it when it is wrapped.
//!
//! Terminal colours, control and invisible characters and bytes that are no UTF-8 are taken out first: within a
//! token they would hide it. Work and memory stay in proportion to the log, whatever is in it.
//!
//! It masks too much rather than too little, and it is no guarantee: erk, the platform's scrubber
//! (docs/platform.md), replaces it when it lands.

#![deny(clippy::arithmetic_side_effects)]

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

/// `log` with what looks like a secret replaced with [`MASK`].
pub(crate) fn scrub(log: &str) -> String {
    scrub_tail(log.as_bytes(), usize::MAX).0
}

/// The end of `log`, at most `max` bytes, with what looks like a secret replaced with [`MASK`], and whether
/// something before it was left out. All of `log` is masked and only then cut, so a secret at the cut, or in a key
/// block that began before it, is masked too. The cut is after a line's end if there is one to cut at.
pub(crate) fn scrub_tail(log: &[u8], max: usize) -> (String, bool) {
    let mut masker = Masker::default();
    let mut out = String::new();
    let mut cut = false;
    for line in log.split_inclusive(|b| *b == b'\n') {
        masker.line(&clean(&String::from_utf8_lossy(line)), &mut out);
        // Now and then, so that what is kept stays small and is moved seldom.
        if out.len() > max.saturating_mul(4) {
            cut |= keep_end(&mut out, max);
        }
    }
    cut |= keep_end(&mut out, max);
    (out, cut)
}

/// Cuts `out` to its last `max` bytes or a little fewer, and says whether it did.
fn keep_end(out: &mut String, max: usize) -> bool {
    let Some(from) = out.len().checked_sub(max).filter(|from| *from > 0) else { return false };
    let at = (from..=out.len()).find(|at| out.is_char_boundary(*at)).unwrap_or(out.len());
    let rest = out.get(at..).unwrap_or_default();
    let whole = out.get(..at).is_some_and(|before| before.ends_with('\n'));
    let next = rest.find('\n').map(|end| end.saturating_add(1)).filter(|next| !whole && *next < rest.len());
    out.drain(..at.saturating_add(next.unwrap_or(0)));
    true
}

/// `line` without what a reader doesn't see: terminal escapes, control characters but for tabs and line ends,
/// characters that are invisible or reorder text, and what stands for bytes that were no UTF-8.
fn clean(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    // Whether an operating system command (a title, a link) may still end in this line: looked for once in vain.
    let mut ends = true;
    while let Some(at) = rest.find('\x1b') {
        visible(rest.get(..at).unwrap_or_default(), &mut out);
        rest = rest.get(at.saturating_add(1)..).unwrap_or_default();
        let bytes = rest.as_bytes();
        let skipped = match bytes.first() {
            // Colours and cursor moves: parameters, then one letter.
            Some(b'[') => {
                let parameters = bytes.iter().skip(1).take_while(|b| (0x20..0x40).contains(*b)).count();
                let end = parameters.saturating_add(1);
                end.saturating_add(usize::from(bytes.get(end).is_some_and(|b| (0x40..0x7f).contains(b))))
            }
            Some(b']') if ends => {
                let bell = rest.find(['\x07', '\x1b']);
                ends = bell.is_some();
                bell.unwrap_or(1)
            }
            Some(b']' | b'\\' | b'7' | b'8' | b'=' | b'>') => 1,
            Some(b'(' | b')') => bytes.len().min(2),
            _ => 0,
        };
        rest = rest.get(skipped..).unwrap_or_default();
    }
    visible(rest, &mut out);
    out
}

fn visible(text: &str, out: &mut String) {
    let hidden = |c: char| {
        (c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
            || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{fffd}')
    };
    out.extend(text.chars().filter(|c| !hidden(*c)));
}

/// What the lines so far say about the next one.
#[derive(Default)]
struct Masker {
    /// Within a private key block.
    in_key: bool,
    /// The line before was one masked run and nothing else, all hex digits or not: a wrapped secret may go on.
    wrapped: Option<Wrapped>,
}

#[derive(Clone, Copy, PartialEq)]
enum Wrapped {
    Hex,
    Base64,
}

impl Masker {
    /// Puts `line`, its secrets masked, after `out`.
    fn line(&mut self, line: &str, out: &mut String) {
        let (text, end) = line.strip_suffix('\n').map_or((line, ""), |text| (text, "\n"));
        let last = |what| text.rfind(what);
        // Whether a block that is open in this line is still open after it.
        let open = match (last("-----BEGIN"), last("-----END")) {
            (Some(begin), Some(end)) => begin > end,
            (_, end) => end.is_none(),
        };
        if self.in_key {
            self.in_key = open;
            return;
        }
        let begin = text.find("-----BEGIN").filter(|at| text.get(*at..).is_some_and(|rest| rest.contains("PRIVATE KEY")));
        if let Some(at) = begin {
            scrub_line(text.get(..at).unwrap_or_default(), out);
            out.push_str(MASK);
            out.push_str(end);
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
            out.push_str(MASK);
        } else {
            let one_run = word.len() >= MIN_RUN && word.bytes().all(token_byte) && !runs(word).is_empty();
            self.wrapped = one_run.then_some(if hex { Wrapped::Hex } else { Wrapped::Base64 });
            scrub_line(text, out);
        }
        out.push_str(end);
    }
}

/// Puts one line, its secrets masked, after `out`.
fn scrub_line(line: &str, out: &mut String) {
    let mut masked = named_values(line);
    masked.extend(urls(line));
    masked.extend(runs(line));
    masked.sort_unstable();
    let mut at = 0usize;
    for (start, end) in masked {
        if end <= at {
            continue;
        }
        if start >= at {
            out.push_str(line.get(at..start).unwrap_or_default());
            out.push_str(MASK);
        }
        at = end;
    }
    out.push_str(line.get(at..).unwrap_or_default());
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

    /// Whether only what may stand before a variable's assignment is before `at`.
    fn starts_line(&self, at: usize) -> bool {
        at < 32 && matches!(self.text.get(..at).map(str::trim), Some("" | "+" | "export" | "declare -x"))
    }
}

/// The byte ranges of values named as secrets, of headers that hold one, and of the word after `Bearer`.
fn named_values(text: &str) -> Vec<(usize, usize)> {
    let lower = text.to_ascii_lowercase();
    let line = Line { text, lower: lower.as_bytes() };
    let mut out: Vec<(usize, usize)> = Vec::new();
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
    for name in NAMES {
        each(name, &|at, end| {
            if let Some(start) = line.assigned(end) {
                let variable = line.byte(end) == Some(b'=') && line.starts_line(line.word_start(at));
                return Some((start, if variable { Until::Space } else { Until::Separator }));
            }
            // `--token VALUE`, but not `--token --other`.
            let start = line.skip(end, b" \t");
            let flag = start > end && lower.get(line.word_start(at)..).is_some_and(|word| word.starts_with("--"));
            (flag && line.byte(start) != Some(b'-')).then_some((start, Until::Separator))
        });
    }
    for name in HEADERS {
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

/// The byte ranges of runs of token bytes that look like a secret.
fn runs(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut at = 0usize;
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
        if run.len() < MIN_AFTER_PREFIX {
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
        let random = run.len() >= MIN_RUN && looks_random(run, run.get(name..).unwrap_or_default(), line.get(..value).unwrap_or_default());
        // The start of a known token can be in the middle of longer base64 by chance.
        if let Some(from) = known.into_iter().chain(random.then_some(value)).min() {
            out.push((from, at));
        }
    }
    out
}

/// Whether `value` is at least [`MIN_RUN`] hex digits but no commit's id (40) and no named digest, or `run`, which
/// it ends, is base64 with a capital, a small letter and a digit.
fn looks_random(run: &str, value: &str, before: &str) -> bool {
    let has = |f: fn(&u8) -> bool| run.as_bytes().iter().any(f);
    if value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return value.len() >= MIN_RUN && value.len() != 40 && !(matches!(value.len(), 64 | 96 | 128) && names_digest(before));
    }
    // npm's and the web's digests: `sha512-` and base64.
    let integrity = [("sha256-", 44), ("sha384-", 64), ("sha512-", 88)];
    if integrity.iter().any(|(name, len)| value.strip_prefix(name).is_some_and(|digest| digest.len() == *len)) {
        return false;
    }
    has(u8::is_ascii_uppercase) && has(u8::is_ascii_lowercase) && has(u8::is_ascii_digit)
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
        assert_eq!(scrub(&cut), format!("step 1\n{MASK}\n"));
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
            "ssh://git@github.com/o/r and http://localhost:8080/@scope/a".to_owned(),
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

    /// A colour, an invisible character or a stray byte in a token doesn't hide it, nor leave a part of it.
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
    fn a_key_block_that_starts_on_anothers_line_is_masked() {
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
        ] {
            let line = part.repeat((1 << 20) / part.len());
            assert!(scrub_tail(line.as_bytes(), 1_000).0.len() <= 1_000, "{part}");
        }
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
    }
}
