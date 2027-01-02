//! The one way mek reads a repository's TOML, which anyone who can open a pull request can write: within [`MAX_BYTES`],
//! [`MAX_LEVELS`] and [`MAX_SIZE`], counted before anything is parsed. What is over a limit is unread, never empty: who
//! asks says that it couldn't check, or answers for every crate.

use serde::de::DeserializeOwned;
use toml_parser::lexer::TokenKind;

/// The longest text. The largest manifest of simee, mek, nagz and grotz has 34 KB, and the largest `repo-rules.toml`
/// 19 KB (`git ls-tree -l`, 2027-01-01).
pub(crate) const MAX_BYTES: usize = 512 << 10;

/// The most keys and brackets inside each other, all counted together: `a.b = [{ c = 1 }]` under `[d]` has 6.
/// Of 7,924 TOML files on one machine, tinkworks' repositories and crates of crates.io, the deepest manifest has 8 levels
/// (tables and lists inside each other, by Python's `tomllib`, 2027-01-01).
pub(crate) const MAX_LEVELS: usize = 64;

/// The most that one text may hold, over ten times the most of any manifest of simee, mek, nagz and grotz: 6,184, 455 and
/// 36,233, all simee's root one (2027-01-02, [`check`] on each `Cargo.toml` of `git archive origin/main`).
pub(crate) const MAX_SIZE: Size = Size { tokens: 1 << 16, parts: 5_000, paths: 512 << 10 };

/// The most that the manifests of one workspace may hold together. simee's 104 have 35,293, 3,469 and 470,055 (the same
/// way).
pub(crate) const MAX_TOGETHER: Size = Size { tokens: 384 << 10, parts: 40_000, paths: 5 << 20 };

/// What a text holds, for what is made of it: a text of few bytes can hold many small things.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Size {
    /// All that the lexer tells apart, spaces and line ends too.
    pub(crate) tokens: usize,
    /// The dots and opening brackets: at most one table or list each.
    pub(crate) parts: usize,
    /// The bytes of each key outside brackets, written out with its table's name once for each of its parts, and
    /// [`NAME`] more for each name: one-unit compares keys so.
    pub(crate) paths: usize,
}

/// What a name takes beside its text.
const NAME: usize = 32;

impl Size {
    pub(crate) fn plus(self, other: Size) -> Size {
        Size {
            tokens: self.tokens.saturating_add(other.tokens),
            parts: self.parts.saturating_add(other.parts),
            paths: self.paths.saturating_add(other.paths),
        }
    }

    pub(crate) fn within(self, most: Size) -> bool {
        self.tokens <= most.tokens && self.parts <= most.parts && self.paths <= most.paths
    }
}

/// Why a text has no value.
#[derive(Debug)]
pub(crate) enum Unread {
    /// It is over a limit.
    Limit,
    /// It isn't TOML, or not what was asked for.
    Toml,
}

/// Parses `text` if it is within the limits.
pub(crate) fn parse<T: DeserializeOwned>(text: &str) -> Result<T, Unread> {
    check(text).map_err(|_| Unread::Limit)?;
    toml::from_str(text).map_err(|_| Unread::Toml)
}

/// What `text` holds if it is within the limits, also for a library that parses it itself. An error says which limit it
/// is over.
pub(crate) fn check(text: &str) -> Result<Size, String> {
    if text.len() > MAX_BYTES {
        return Err(format!("it is over {} KiB", MAX_BYTES >> 10));
    }
    measure(text, MAX_LEVELS, MAX_SIZE).map_err(|over| match over {
        Over::Levels => format!("it has over {MAX_LEVELS} keys and brackets inside each other"),
        Over::Size => "it has more keys, values and brackets than mek reads of one file".to_owned(),
    })
}

/// The limit that a text is over.
#[derive(Debug, PartialEq, Eq)]
enum Over {
    Levels,
    Size,
}

/// What `text` holds, or that it is over `most`, or has more than `levels` keys and brackets inside each other: those of
/// the table's header, each part of a dotted key, and each open bracket. The lexer is the one `toml` uses: a comment and a
/// string are one token each.
///
/// What closes nothing takes nothing away, a header that doesn't end stays open, and the longest key of an open bracket
/// counts until it closes, as the parser can keep a key past a comma. So text that isn't TOML counts as no less than what is
/// written in it. It can count more, as for the dot of a number. The value can still have about twice the levels: each name of a
/// header can be a list of tables by an earlier header, which is two levels for one name.
fn measure(text: &str, levels: usize, most: Size) -> Result<Size, Over> {
    // What closes each open bracket, the dots since it opened or since its last comma, and the most there were of them.
    let mut open: Vec<(TokenKind, usize, usize)> = Vec::new();
    // Of the table's header, of the line's key outside every bracket, and of all that is open.
    let (mut table, mut key, mut inside) = (0usize, 0usize, 0usize);
    // The names of the table's header and of the line's key, in bytes with `NAME` for each, and the key's parts.
    let (mut table_names, mut key_names, mut key_parts) = (0usize, 0usize, 1usize);
    let (mut in_header, mut line_start) = (false, true);
    let mut size = Size::default();
    for token in toml_parser::Source::new(text).lex() {
        let kind = token.kind();
        size.tokens = size.tokens.saturating_add(1);
        match kind {
            TokenKind::LeftSquareBracket | TokenKind::LeftCurlyBracket => {
                size.parts = size.parts.saturating_add(1);
                if open.is_empty() && line_start && kind == TokenKind::LeftSquareBracket {
                    (in_header, table, table_names) = (true, 0, 0);
                }
                let close = if kind == TokenKind::LeftSquareBracket { TokenKind::RightSquareBracket } else { TokenKind::RightCurlyBracket };
                open.push((close, 0, 0));
                inside = inside.saturating_add(1);
            }
            TokenKind::RightSquareBracket | TokenKind::RightCurlyBracket => {
                if let Some((_, _, dots)) = open.pop_if(|(close, _, _)| *close == kind) {
                    // A header's levels stay, for what is under it.
                    if !in_header {
                        inside = inside.saturating_sub(dots.saturating_add(1));
                    } else if open.is_empty() {
                        (in_header, table, inside) = (false, inside, 0);
                    }
                }
            }
            TokenKind::Dot => {
                size.parts = size.parts.saturating_add(1);
                if let Some((_, dots, longest)) = open.last_mut() {
                    *dots = dots.saturating_add(1);
                    if dots > longest {
                        *longest = *dots;
                        inside = inside.saturating_add(1);
                    }
                } else {
                    (key, key_parts) = (key.saturating_add(1), key_parts.saturating_add(1));
                }
            }
            TokenKind::Equals if open.is_empty() => {
                key = key.saturating_add(1);
                size.paths = size.paths.saturating_add(table_names.saturating_add(key_names).saturating_mul(key_parts));
            }
            TokenKind::Comma => {
                if let Some((_, dots, _)) = open.last_mut() {
                    *dots = 0;
                }
            }
            TokenKind::Newline if open.is_empty() => (key, key_names, key_parts) = (0, 0, 1),
            TokenKind::Atom | TokenKind::BasicString | TokenKind::LiteralString => {
                let name = token.span().len().saturating_add(NAME);
                if in_header {
                    table_names = table_names.saturating_add(name);
                } else if open.is_empty() {
                    key_names = key_names.saturating_add(name);
                }
            }
            _ => {}
        }
        if table.saturating_add(key).saturating_add(inside) > levels {
            return Err(Over::Levels);
        }
        if !size.within(most) {
            return Err(Over::Size);
        }
        line_start = match kind {
            TokenKind::Newline => open.is_empty(),
            TokenKind::Whitespace => line_start,
            _ => false,
        };
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `text` has exactly `n` levels.
    fn has(text: &str, n: usize) -> bool {
        measure(text, n, MAX_SIZE).is_ok() && measure(text, n.saturating_sub(1), MAX_SIZE) == Err(Over::Levels)
    }

    #[test]
    fn keys_and_brackets_count_together() {
        for (text, levels) in [
            ("a = 1", 1),
            ("a.b.c = 1", 3),
            ("a = [1, 2, 3]", 2),
            ("[a]\nb = 1", 2),
            ("[a.b]\nc.d = { e.f = [1] }", 7),
            ("[[a.b]]\nc = 1", 4),
            (" [ a . b ] # [[[[\nc = 1", 3),
            ("[a.b.c]\n[d]\ne = 1", 3),
            ("a = { b.c = 1, d.e = 1, f.g = 1 }", 3),
            ("a = { b = 1, c.d.e = 1, f.g = 1 }", 4),
            ("a = [{ b.c = 1 }, { b.c = 1 }]", 4),
            ("a = [\n  { b = 1 },\n  { b = 1 },\n]\nc = 1", 3),
            ("a.b.c = 1\nd = 1", 3),
        ] {
            assert!(has(text, levels), "{text}");
        }
    }

    #[test]
    fn strings_and_comments_count_as_nothing() {
        for text in [
            "a = '[[[[.{{{{'",
            "a = \"]]]].\\\"{{{{\"",
            "a = '''\n[[[[\n'''",
            "a = \"\"\"\n[[[[\n\\\"\"\" {{{{\"\"\"",
            "# [[[[{{{{\na = 1 # [[[[",
            "'[[[[.a.b' = 1",
        ] {
            assert!(has(text, 1), "{text}");
        }
        assert!(has("a = [ # ]\n [ # ]\n [ '''\n]''' ]]]", 4), "a bracket in a comment or a string closes nothing");
    }

    #[test]
    fn a_bracket_that_closes_nothing_takes_nothing_away() {
        assert!(has("a = [}{]]{ 1", 4));
        assert!(has("]]]]]\na = [[1]]", 3));
        assert!(has("[a.b\nc = [1]", 3), "a header that doesn't end stays open");
    }

    /// The parser keeps the key before a comma that has no value.
    #[test]
    fn a_comma_takes_nothing_away() {
        assert!(has("x = {a.a.a , = {a.a.a , = {a.a.a , = 1", 10));
        assert!(has("x = {a.a.a , = {b.b , b", 6));
        let text = format!("x = {}", "{a.a.a , = ".repeat(MAX_LEVELS / 3 + 1));
        assert!(matches!(parse::<toml::Table>(&text), Err(Unread::Limit)));
    }

    #[test]
    fn a_size_counts_what_a_text_holds() {
        let size = |text: &str| check(text).expect("within the limits");
        // Each name has its own bytes and `NAME`; the end of the text is a token too.
        assert_eq!(size("a = 1"), Size { tokens: 6, parts: 0, paths: 33 });
        assert_eq!(size("a.b = 1"), Size { tokens: 8, parts: 1, paths: 2 * 66 });
        assert_eq!(size("[t]\na.b = 1\nc = 1").paths, 3 * 33 * 2 + 2 * 33, "the table's name with each key");
        assert_eq!(size("[t]\n[u]\na = 1").paths, 2 * 33, "only its own table's");
        assert_eq!(size("a = [{ b.c = [1] }]"), Size { tokens: 20, parts: 4, paths: 33 });
    }

    #[test]
    fn a_small_text_that_holds_too_much_is_over_a_limit() {
        let lines = |n: usize, line: &dyn Fn(usize) -> String| (0..n).map(line).collect::<String>();
        let dotted = |n: usize| lines(n, &|i| format!("k{i}{} = 1\n", ".b".repeat(50)));
        let short = |n: usize| lines(n, &|i| format!("k{i}=1\n"));
        let in_long = |n: usize| format!("[{}]\n{}", "t".repeat(10_000), short(n));
        let values = |n: usize| format!("a = [{}]", "1,".repeat(n));
        let tables = |n: usize| format!("a = [{}]", "{},".repeat(n));
        for (of, fits, over) in [
            (&dotted as &dyn Fn(usize) -> String, 5, 7),
            (&short, 13_000, 17_000),
            (&in_long, 50, 53),
            (&values, 32_000, 33_000),
            (&tables, 4_900, 5_000),
        ] {
            assert!(parse::<toml::Table>(&of(fits)).is_ok(), "{fits}");
            assert!(of(over).len() < MAX_BYTES);
            assert!(matches!(parse::<toml::Table>(&of(over)), Err(Unread::Limit)), "{over}");
        }
    }

    #[test]
    fn each_limit_lets_its_last_value_through() {
        let keys = |n: usize| format!("{} = 1", vec!["a"; n].join("."));
        let lists = |n: usize| format!("a = {}{}", "[".repeat(n - 1), "]".repeat(n - 1));
        let mixed = |n: usize| format!("[a.b]\nc.d = {{ e.f = {}{} }}", "[".repeat(n - 6), "]".repeat(n - 6));
        for of in [&keys as &dyn Fn(usize) -> String, &lists, &mixed] {
            assert!(parse::<toml::Table>(&of(MAX_LEVELS)).is_ok());
            assert!(matches!(parse::<toml::Table>(&of(MAX_LEVELS + 1)), Err(Unread::Limit)));
        }
        let long = |n: usize| format!("a = 1{}", " ".repeat(n - 5));
        assert!(parse::<toml::Table>(&long(MAX_BYTES)).is_ok());
        assert!(matches!(parse::<toml::Table>(&long(MAX_BYTES + 1)), Err(Unread::Limit)));
        assert!(matches!(parse::<toml::Table>("a = = 1"), Err(Unread::Toml)));
    }
}
