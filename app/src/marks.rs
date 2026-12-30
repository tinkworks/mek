//! The little Markdown that mek writes in a check's summary, read into headings, lines and code, so the app
//! shows what it says and not its marks. All of it is still drawn as text: nothing in it becomes a link.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Heading,
    Plain,
    /// Inside a fence: a log, exactly as written.
    Code,
}

/// `text` as blocks, in order. A blank line outside a fence ends a block.
pub fn blocks(text: &str) -> Vec<(Kind, String)> {
    let mut out: Vec<(Kind, String)> = Vec::new();
    // Whether the next line may join the last block.
    let mut open = false;
    let mut fence: Option<(char, usize)> = None;
    for line in text.lines() {
        if let Some((mark, length)) = fence {
            match opens(line) {
                Some((m, n, after)) if m == mark && n >= length && after.trim().is_empty() => {
                    fence = None;
                    open = false;
                }
                _ => push(&mut out, &mut open, Kind::Code, line),
            }
        } else if let Some((mark, length, _)) = opens(line) {
            fence = Some((mark, length));
            open = false;
        } else {
            match read(line.trim()) {
                Some((Kind::Heading, said)) => {
                    out.push((Kind::Heading, said));
                    open = false;
                }
                Some((kind, said)) => push(&mut out, &mut open, kind, &said),
                // The rule under a table's head doesn't end the table.
                None => open &= line.trim().starts_with('|'),
            }
        }
    }
    out
}

fn push(out: &mut Vec<(Kind, String)>, open: &mut bool, kind: Kind, line: &str) {
    match out.last_mut() {
        Some((last, said)) if *open && *last == kind => {
            said.push('\n');
            said.push_str(line);
        }
        _ => out.push((kind, line.to_owned())),
    }
    *open = true;
}

/// A line that opens a fence: its mark, how many, and what follows.
fn opens(line: &str) -> Option<(char, usize, &str)> {
    let rest = line.trim_start_matches(' ');
    if line.len() - rest.len() > 3 {
        return None;
    }
    let mark = rest.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let length = rest.chars().take_while(|c| *c == mark).count();
    // As in Common Mark, a backtick fence can't have a backtick after it: that line is text.
    let after = &rest[length..];
    (length >= 3 && !(mark == '`' && after.contains('`'))).then_some((mark, length, after))
}

/// A line outside a fence without its marks; `None` for one that says nothing.
fn read(line: &str) -> Option<(Kind, String)> {
    let bare = |s: &str| s.replace('`', "").replace("<code>", "").replace("</code>", "").trim().to_owned();
    if line.is_empty() || line == "</details>" {
        return None;
    }
    if let Some(summary) = line.strip_prefix("<details><summary>").and_then(|s| s.strip_suffix("</summary>")) {
        return Some((Kind::Heading, bare(summary)));
    }
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if let Some(heading) = (1..=6).contains(&hashes).then(|| line[hashes..].strip_prefix(' ')).flatten() {
        return Some((Kind::Heading, bare(heading)));
    }
    if let Some(heading) = line.strip_prefix("**").and_then(|s| s.strip_suffix("**")) {
        return Some((Kind::Heading, bare(heading)));
    }
    // A table's row: its cells on a line, and nothing for the rule under its head.
    if let Some(row) = line.strip_prefix('|').and_then(|s| s.strip_suffix('|')) {
        if row.chars().all(|c| matches!(c, '-' | ':' | '|' | ' ')) {
            return None;
        }
        let cells: Vec<String> = row.split('|').map(bare).filter(|c| !c.is_empty()).collect();
        return Some((Kind::Plain, cells.join(" · ")));
    }
    let mut said = bare(line);
    // Bold within a line: only in pairs, so a lone `**` of a glob stays.
    if said.matches("**").count() % 2 == 0 {
        said = said.replace("**", "");
    }
    Some((Kind::Plain, said))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(kind: Kind, text: &str) -> (Kind, String) {
        (kind, text.to_owned())
    }

    #[test]
    fn a_summary_loses_its_marks() {
        let text = "**Jobs**\n\n```\ntest: passed\n`x` | y\n```\n\n## Jobs\n\n| Job | Result | | Time |\n| --- | --- | --- | --- |\n| `test` | passed | Done | |\n\n<details><summary><code>test</code>: Passed</summary>\n\nRoot `Cargo.lock` unchanged\n\n</details>";
        assert_eq!(
            blocks(text),
            [
                said(Kind::Heading, "Jobs"),
                said(Kind::Code, "test: passed\n`x` | y"),
                said(Kind::Heading, "Jobs"),
                said(Kind::Plain, "Job · Result · Time\ntest · passed · Done"),
                said(Kind::Heading, "test: Passed"),
                said(Kind::Plain, "Root Cargo.lock unchanged"),
            ]
        );
    }

    #[test]
    fn a_fence_ends_only_at_its_own_kind() {
        assert_eq!(blocks("````\n```\n~~~~\n\n````\nafter"), [said(Kind::Code, "```\n~~~~\n"), said(Kind::Plain, "after")]);
        assert_eq!(blocks("```\nnever closed"), [said(Kind::Code, "never closed")]);
        assert_eq!(blocks("```cargo test``` failed"), [said(Kind::Plain, "cargo test failed")]);
    }

    #[test]
    fn bold_within_a_line_is_dropped_in_pairs() {
        assert_eq!(blocks("**Failed: 1** Also `a`"), [said(Kind::Plain, "Failed: 1 Also a")]);
        assert_eq!(blocks("in src/**"), [said(Kind::Plain, "in src/**")]);
    }
}
