//! The verdict's summary within GitHub's limit: the bytes after the table are shared among the jobs, so one
//! job's log can't hide the rest. Every failed job stays in the table, and every job keeps its heading.
//!
//! Counting is in bytes, a cut never splits a character, and a cut never leaves a fenced block open: the
//! rest of the summary would be read as part of the log.

#![deny(clippy::arithmetic_side_effects)]

/// The most a check's summary may hold, in bytes: GitHub refuses a longer `output.summary` with a 422. Counting
/// characters let a summary of jobs' logs with `✅` and `🔍` in them through at over 65,535 bytes, and simee 4420's
/// verdict went unposted (2026-12-19, 18:42 UTC).
pub(crate) const MAX: usize = 65_535;

/// What a cut summary ends with, when something was cut.
const NOTE: &str = "\n\n…cut here: GitHub takes at most 65,535 bytes. Every job's answer is in mek's app.";
/// What stands in a job's part when its text didn't fit, and in a log where its start was cut.
const CUT: &str = "…cut: this job's answer is in mek's app.\n";
const EARLIER: &str = "…earlier lines cut: the whole log is in mek's app.\n";
/// The heading that ends the run's text, where the table starts: mek's own, never cut.
pub(crate) const JOBS: &str = "## Jobs\n\n";
const HEADER: &str = "| Job | Result | | Time |\n| --- | --- | --- | --- |\n";
/// The longest name or title in the table when it must be made small.
const SMALL: usize = 80;

/// A job's line in the table.
pub(crate) struct Row {
    pub failed: bool,
    pub name: String,
    pub line: String,
}

/// A job's part of the summary: its heading, what it said and where it ends.
pub(crate) struct Section {
    pub start: String,
    pub body: String,
    pub end: String,
}

/// The run's text, the table and the jobs' parts, in at most [`MAX`] bytes. `prefix` ends where the table starts.
pub(crate) fn assemble(prefix: &str, rows: &[Row], sections: Vec<Section>) -> String {
    let room = MAX.saturating_sub(NOTE.len());
    let mut cut = false;
    let mut head = String::new();
    let all = |rows: &mut dyn Iterator<Item = &Row>| rows.map(|r| r.line.as_str()).collect::<String>();
    let (said, heading) = prefix.strip_suffix(JOBS).map_or((prefix, ""), |said| (said, JOBS));
    let allowed = (room / 4).saturating_sub(heading.len());
    let said = if said.len() > allowed {
        cut = true;
        head_cut(said, allowed)
    } else {
        said.to_owned()
    };
    let table = |lines: String| format!("{said}{heading}{HEADER}{lines}");
    head.push_str(&table(all(&mut rows.iter())));
    if head.len() > room {
        // Only the failed jobs, whole; the others as a count.
        cut = true;
        let others = rows.iter().filter(|r| !r.failed).count();
        let note = if others == 0 { String::new() } else { format!("| {others} other jobs are in mek's app | | | |\n") };
        head = table(all(&mut rows.iter().filter(|r| r.failed)) + &note);
    }
    if head.len() > room {
        // Their names, small.
        let small = |r: &Row| format!("| `{}` | failed | | |\n", clip(&r.name.replace(['`', '|', '\n', '\r'], " "), SMALL));
        head = table(rows.iter().filter(|r| r.failed).map(small).collect());
    }
    if head.len() > room {
        // As many of those lines as fit, whole.
        let mut kept = String::new();
        for line in head.split_inclusive('\n') {
            if kept.len().saturating_add(line.len()) > room {
                break;
            }
            kept.push_str(line);
        }
        head = kept;
    }
    let mut left = room.saturating_sub(head.len());
    // What each part must keep, whatever the others hold: its heading, its end and a mark that it was cut.
    let floor = |s: &Section| s.start.len().saturating_add(s.end.len()).saturating_add(CUT.len());
    let mut kept: Vec<Section> = Vec::new();
    let mut floors = 0usize;
    for section in sections {
        let next = floors.saturating_add(floor(&section));
        if next > left {
            cut = true;
            continue;
        }
        floors = next;
        kept.push(section);
    }
    left = left.saturating_sub(floors);
    let extra: Vec<usize> = kept.iter().map(|s| s.body.len().saturating_sub(CUT.len())).collect();
    let shares = share(&extra, left);
    let mut out = head;
    for (section, share) in kept.iter().zip(shares) {
        let allowed = CUT.len().saturating_add(share);
        let body = if section.body.len() <= allowed {
            section.body.clone()
        } else {
            cut = true;
            fit(&section.body, allowed)
        };
        out.push_str(&section.start);
        out.push_str(&body);
        out.push_str(&section.end);
    }
    if cut {
        out.push_str(NOTE);
    }
    // Within MAX by the sizes above: the table and the headings never pass through a cut.
    out
}

/// What each of `sizes` gets of `budget`, the smaller ones first: none more than it asked for, the sum no more
/// than `budget`, and one that doesn't get all it asked for gets at least `budget / sizes.len()`.
pub(crate) fn share(sizes: &[usize], budget: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|i| sizes.get(*i).copied().unwrap_or(0));
    let mut shares = vec![0usize; sizes.len()];
    let mut left = budget;
    for (done, i) in order.iter().enumerate() {
        let count = sizes.len().saturating_sub(done).max(1);
        let size = sizes.get(*i).copied().unwrap_or(0);
        let got = size.min(left.checked_div(count).unwrap_or(0));
        if let Some(slot) = shares.get_mut(*i) {
            *slot = got;
        }
        left = left.saturating_sub(got);
    }
    shares
}

/// `text` in at most `max` bytes, its end kept when it holds a fenced block (a log's end is what says why a job
/// failed), its start otherwise; no character split and no fence open.
fn fit(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    // A block left open in the text itself has no end to keep.
    let block = if open_fence(text).is_some() { None } else { last_block(text) };
    let Some(block) = block else {
        let room = max.saturating_sub(CUT.len());
        return format!("{}{CUT}", head_cut(text, room));
    };
    let whole = |s: String| if s.len() <= max { s } else { format!("{}{CUT}", head_cut(text, max.saturating_sub(CUT.len()))) };
    let (before, content, after) = (&text[..block.opener], &text[block.content..block.close], &text[block.close..]);
    let opener = &text[block.opener..block.content];
    let fixed = opener.len().saturating_add(EARLIER.len()).saturating_add(after.len());
    let spare = max.saturating_sub(fixed);
    // What came before the log keeps half of what is left, at most.
    let said = if before.len() <= spare / 2 { before.to_owned() } else { head_cut(before, spare / 2) };
    let room = spare.saturating_sub(said.len());
    if content.len() <= room {
        return whole(format!("{said}{opener}{content}{after}"));
    }
    let mut start = content.len().saturating_sub(room);
    while !content.is_char_boundary(start) {
        start = start.saturating_add(1);
    }
    // Whole lines when there are some.
    if content.get(..start).is_some_and(|s| !s.ends_with('\n'))
        && let Some(line) = content.get(start..).and_then(|rest| rest.find('\n'))
    {
        let next = start.saturating_add(line).saturating_add(1);
        if next < content.len() {
            start = next;
        }
    }
    whole(format!("{said}{opener}{EARLIER}{}{after}", content.get(start..).unwrap_or_default()))
}

/// The start of `text` in at most `max` bytes, as Markdown that stands by itself when something was cut: a fence
/// left open is closed on its own line, with its own character and length, and a blank line follows, so that
/// whatever comes next starts a block of its own.
fn head_cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut keep = max;
    loop {
        while !text.is_char_boundary(keep) {
            keep = keep.saturating_sub(1);
        }
        let cut = text.get(..keep).unwrap_or_default();
        let mut closed = cut.to_owned();
        if let Some(fence) = open_fence(cut) {
            if !closed.ends_with('\n') {
                closed.push('\n');
            }
            closed.push_str(&fence);
        }
        while !closed.is_empty() && !closed.ends_with("\n\n") {
            closed.push('\n');
        }
        if closed.len() <= max {
            return closed;
        }
        if keep == 0 {
            return String::new();
        }
        keep = keep.saturating_sub(closed.len().saturating_sub(max).max(1));
    }
}

/// `text` in at most `max` bytes, cut at a character.
fn clip(text: &str, max: usize) -> &str {
    let mut keep = max.min(text.len());
    while !text.is_char_boundary(keep) {
        keep = keep.saturating_sub(1);
    }
    text.get(..keep).unwrap_or_default()
}

/// `text` for a table cell or a heading: no longer than `max` bytes, a character at the end whole.
pub(crate) fn small(text: &str, max: usize) -> String {
    if text.len() <= max { text.to_owned() } else { format!("{}…", clip(text, max.saturating_sub(3))) }
}

/// The fence of the fenced block that `text` ends inside, if it does.
pub(crate) fn open_fence(text: &str) -> Option<String> {
    blocks(text).1
}

/// Where a closed fenced block is: its opening line, what is inside and its closing line, as offsets.
struct Block {
    opener: usize,
    content: usize,
    close: usize,
}

fn last_block(text: &str) -> Option<Block> {
    blocks(text).0
}

/// The last closed block, and the fence of one left open (Common Mark: backticks or tildes, three or more, up to
/// three spaces in; a closing fence is the same character, no shorter, with nothing after it).
fn blocks(text: &str) -> (Option<Block>, Option<String>) {
    let (mut last, mut open): (Option<Block>, Option<(String, usize, usize)>) = (None, None);
    let mut at = 0usize;
    for line in text.split_inclusive('\n') {
        let line_start = at;
        at = at.saturating_add(line.len());
        let trimmed = line.trim_end_matches(['\n', '\r']);
        let indent = trimmed.len().saturating_sub(trimmed.trim_start_matches(' ').len());
        if indent > 3 {
            continue;
        }
        let rest = trimmed.trim_start_matches(' ');
        let Some(mark) = rest.chars().next().filter(|c| matches!(c, '`' | '~')) else { continue };
        let run = rest.chars().take_while(|c| *c == mark).count();
        if run < 3 {
            continue;
        }
        let after = rest.get(run..).unwrap_or_default();
        match &open {
            Some((fence, opener, content)) => {
                if fence.starts_with(mark) && run >= fence.len() && after.trim().is_empty() {
                    last = Some(Block { opener: *opener, content: *content, close: line_start });
                    open = None;
                }
            }
            None => {
                if mark == '~' || !after.contains('`') {
                    open = Some((mark.to_string().repeat(run), line_start, at));
                }
            }
        }
    }
    (last, open.map(|(fence, _, _)| fence))
}

/// The longest run of backticks a log keeps: its fence is one longer, so that a cut can always close it.
const RUN: usize = 6;

/// `text` with no run of backticks longer than [`RUN`].
fn capped(text: &str) -> String {
    let mut run = 0usize;
    text.chars()
        .filter(|c| {
            run = if *c == '`' { run.saturating_add(1) } else { 0 };
            run <= RUN
        })
        .collect()
}

/// A fenced block holding `text`, whose fence no line of `text` can end: longer than any run of backticks in it.
/// A run of more than six backticks in `text` is cut to six.
pub(crate) fn fenced(text: &str) -> String {
    let text = capped(text);
    let (mut longest, mut run) = (0usize, 0usize);
    for c in text.chars() {
        run = if c == '`' { run.saturating_add(1) } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest.saturating_add(1).max(3));
    format!("{fence}\n{text}\n{fence}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(failed: bool, name: &str, body: &str) -> Section {
        let (start, end) = if failed {
            (format!("\n### `{name}`: Failed\n\n"), "\n")
        } else {
            (format!("\n<details><summary><code>{name}</code>: Passed</summary>\n\n"), "\n\n</details>\n")
        };
        Section { start, body: body.to_owned(), end: end.to_owned() }
    }

    fn row(failed: bool, name: &str) -> Row {
        Row { failed, name: name.to_owned(), line: format!("| `{name}` | {} | Done | |\n", if failed { "failed" } else { "passed" }) }
    }

    fn log(lines: usize) -> String {
        fenced(&"✅ a line of the log 🔍\n".repeat(lines))
    }

    /// The test of #418: three failed jobs, each with a log of 48 KiB, and a passing one.
    #[test]
    fn three_failed_logs_of_48_kib_all_show() {
        let rows = [row(true, "a"), row(true, "b"), row(true, "c"), row(false, "d")];
        let long = format!("Why.\n\n{}", fenced(&"x".repeat(48 * 1024)));
        let sections = vec![
            section(true, "a", &format!("A.\n\n{long}")),
            section(true, "b", &format!("B.\n\n{long}")),
            section(true, "c", &format!("C.\n\n{long}")),
            section(false, "d", "Time: 1.00 s in all."),
        ];
        let out = assemble("## Jobs\n\n", &rows, sections);
        assert!(out.len() <= MAX, "{}", out.len());
        for part in ["A.\n\n", "B.\n\n", "C.\n\n", "Time: 1.00 s in all."] {
            assert!(out.contains(part), "{part} in {out:.300}");
        }
        assert_eq!(out.matches(EARLIER).count(), 3, "each log lost its start, none its end");
        assert!(open_fence(&out).is_none());
    }

    #[test]
    fn a_log_with_a_fence_in_it_stays_in_its_block() {
        let text = "x\n```\n## Not a heading\n````\n~~~\n``````````\n";
        let block = fenced(text);
        assert!(block.starts_with("```````\n"), "{block}");
        assert!(open_fence(&block).is_none());
        let (found, _) = blocks(&block);
        let found = found.expect("one block");
        assert_eq!(&block[found.content..found.close], format!("{}\n", capped(text)));
    }

    #[test]
    fn a_cut_closes_the_fence_and_keeps_characters_whole() {
        let cut = head_cut("```\n✅🔍✅🔍", 9);
        assert!(cut.len() <= 9 && open_fence(&cut).is_none(), "{cut:?}");
        assert_eq!(head_cut("🔍🔍", 6), "🔍\n\n");
        assert_eq!(head_cut("🔍🔍", 5), "");
        assert_eq!(small("🔍🔍🔍", 8), "🔍…");
    }

    #[test]
    fn the_shares_are_fair() {
        assert_eq!(share(&[10, 100, 100], 150), [10, 70, 70]);
        assert_eq!(share(&[5, 5], 100), [5, 5]);
        assert_eq!(share(&[], 100), Vec::<usize>::new());
    }

    #[test]
    fn a_thousand_failed_jobs_are_all_named() {
        let rows: Vec<Row> = (0..1000).map(|i| row(true, &format!("job-{i}"))).collect();
        let sections = (0..1000).map(|i| section(true, &format!("job-{i}"), &log(30))).collect();
        let out = assemble("## Jobs\n\n", &rows, sections);
        assert!(out.len() <= MAX, "{}", out.len());
        for i in 0..1000 {
            assert!(out.contains(&format!("`job-{i}`")), "job-{i}");
        }
    }

    /// Which lines of `text` are inside a fenced block (a fence line itself isn't), by a scanner that doesn't share
    /// code with [`blocks`], and whether a fence is left open.
    fn scan(text: &str) -> (Vec<(String, bool)>, bool) {
        let mut open: Option<(char, usize)> = None;
        let mut lines = Vec::new();
        for line in text.split('\n') {
            let t = line.trim_end_matches('\r');
            let rest = t.trim_start_matches(' ');
            let indent_ok = t.len().saturating_sub(rest.len()) <= 3;
            let mark = rest.chars().next().filter(|c| *c == '`' || *c == '~');
            let run = mark.map_or(0, |m| rest.chars().take_while(|c| *c == m).count());
            let fence = indent_ok && run >= 3;
            match (open, mark) {
                (Some((m, n)), Some(c)) if fence && c == m && run >= n && rest[run..].trim().is_empty() => {
                    open = None;
                    lines.push((t.to_owned(), false));
                }
                (Some(_), _) => lines.push((t.to_owned(), true)),
                (None, Some(c)) if fence && (c == '~' || !rest[run..].contains('`')) => {
                    open = Some((c, run));
                    lines.push((t.to_owned(), false));
                }
                _ => lines.push((t.to_owned(), false)),
            }
        }
        (lines, open.is_some())
    }

    /// A job's text from numbers: lines of text, and blocks of both kinds and several lengths, the last one maybe open.
    fn body_of(picks: &[u64]) -> String {
        let mut out = String::new();
        for (i, p) in picks.iter().enumerate() {
            let (mark, len) = (if p & 1 == 0 { '`' } else { '~' }, usize::try_from(p >> 1 & 3).unwrap_or(0).saturating_add(3));
            let fence = mark.to_string().repeat(len);
            match p >> 3 & 3 {
                0 => out.push_str(&format!("text-{i} ✅ 🔍\n")),
                1 => out.push_str(&format!("{fence}\n@code-{i}a ✅\n@code-{i}b 🔍\n{fence}\n")),
                2 => out.push_str(&format!("text-{i}\n\n{fence}rs\n@code-{i}a\n{fence}\n@mention text-{i}b\n")),
                _ if i.saturating_add(1) == picks.len() => out.push_str(&format!("{fence}\n@code-{i}a 🔍\n@code-{i}b")),
                _ => out.push_str(&format!("{fence}\n@code-{i}a\n{fence}\n\n")),
            }
        }
        out
    }

    /// Property: a body cut at every length is Markdown closed by itself, and what was in a block before stays in one.
    #[test]
    fn a_cut_body_is_closed_and_keeps_its_code_in_code() {
        use tear_pbt::prelude::*;
        use tear_pbt::property;
        property(gens::vec(gens::u64_range(0..=u64::MAX), 1..=8), |_cx, picks: Vec<u64>| {
            let body = body_of(&picks);
            let block = body;
            for max in CUT.len()..=block.len() {
                let cut = fit(&block, max);
                prop_assert!(cut.len() <= max, "{} of {max}", cut.len());
                let (lines, open) = scan(&cut);
                prop_assert!(!open || cut == block, "open at {max}: {cut:?}");
                for (line, inside) in &lines {
                    prop_assert!(*inside || !line.starts_with("@code"), "{line:?} left its block at {max}: {cut:?}");
                }
                let head = head_cut(&block, max);
                prop_assert!(head.len() <= max && (head == block || !scan(&head).1), "head at {max}: {head:?}");
                for (line, inside) in &scan(&head).0 {
                    prop_assert!(*inside || !line.starts_with("@code"), "{line:?} left its block in head at {max}");
                }
                if head.len() < block.len() && !head.is_empty() {
                    prop_assert!(head.ends_with("\n\n"), "no blank line after a cut: {head:?}");
                }
            }
        })
        .check();
    }

    /// The run's own text past a quarter of the room, with blocks in it: the table and the headings stay headings.
    #[test]
    fn a_long_prefix_leaves_the_table_and_headings_alone() {
        for tail in ["", "\n```\n@code-open", "\n~~~~\n@code-open\n```"] {
            let prefix = format!("Why.\n\n{}{tail}\n\n{JOBS}", "- refused call\n".repeat(2000));
            let rows = [row(true, "a"), row(true, "b")];
            let sections = vec![section(true, "a", &log(5)), section(true, "b", &format!("x\n\n{}", log(5)))];
            let out = assemble(&prefix, &rows, sections);
            assert!(out.len() <= MAX);
            let (lines, open) = scan(&out);
            assert!(!open, "{tail:?}");
            for name in ["a", "b"] {
                assert!(lines.iter().any(|(l, inside)| !inside && l == &format!("### `{name}`: Failed")), "heading {name}: {tail:?}");
                assert!(lines.iter().any(|(l, inside)| !inside && l.starts_with(&format!("| `{name}` |"))), "row {name}");
            }
            assert!(lines.iter().any(|(l, inside)| !inside && l == "| Job | Result | | Time |"));
            assert!(lines.iter().any(|(l, inside)| !inside && l == "## Jobs"), "the heading of the jobs: {tail:?}");
        }
    }

    /// Property (tear-pbt): whatever the logs hold and however many jobs there are, the summary is within
    /// the limit, names every failed job, and has no fence open.
    mod props {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        /// What a log is made of: characters of 1 to 4 bytes, fences of both kinds, headings and ends of lines.
        const PIECES: &[&str] = &[
            "a",
            "ß",
            "✅",
            "🔍",
            "\n",
            "\r\n",
            "`",
            "```",
            "````",
            "~~~",
            "```\n",
            "\n```",
            "   ```",
            "    ```",
            "## h\n",
            "</details>\n",
            "|",
        ];

        fn text(picks: &[u64], times: usize) -> String {
            picks
                .iter()
                .map(|p| PIECES[usize::try_from(*p).unwrap_or(0).checked_rem(PIECES.len()).unwrap_or(0)])
                .collect::<String>()
                .repeat(times)
        }

        #[test]
        fn any_jobs_fit_and_every_failed_one_is_named() {
            // A job from one number: failed or not, how many times its log repeats, and the pieces of it.
            property(gens::vec(gens::u64_range(0..=u64::MAX), 0..=24), |_cx, jobs: Vec<u64>| {
                let (mut rows, mut sections) = (Vec::new(), Vec::new());
                for (i, n) in jobs.iter().enumerate() {
                    let (failed, name) = (n % 2 == 1, format!("job-{i}"));
                    let picks: Vec<u64> = (0..20).map(|k| n.rotate_left(k * 3) >> 5).collect();
                    let log = fenced(&text(&picks, usize::try_from(n >> 8 & 0x3ff).unwrap_or(1)));
                    rows.push(row(failed, &name));
                    sections.push(section(failed, &name, &format!("Said.\n\n{log}")));
                }
                let out = assemble("Why.\n\n## Jobs\n\n", &rows, sections);
                prop_assert!(out.len() <= MAX, "{} bytes", out.len());
                prop_assert!(open_fence(&out).is_none(), "a fence is open");
                let (lines, _) = scan(&out);
                for (i, n) in jobs.iter().enumerate() {
                    if n % 2 == 1 {
                        prop_assert!(out.contains(&format!("| `job-{i}` |")), "job-{i} is not in the table");
                        let heading = format!("### `job-{i}`: Failed");
                        prop_assert!(lines.iter().any(|(l, inside)| !inside && *l == heading), "job-{i} has no heading");
                    }
                }
            })
            .check();
        }

        /// Property: nothing in a log ends its block, and the block comes back whole.
        #[test]
        fn a_log_cannot_leave_its_fence() {
            property((gens::vec(gens::u64_range(0..=u64::MAX), 0..=60), gens::u64_range(0..=5)), |_cx, (picks, times): (Vec<u64>, u64)| {
                let log = text(&picks, usize::try_from(times).unwrap_or(1));
                let block = fenced(&log);
                prop_assert!(open_fence(&block).is_none());
                let (found, _) = blocks(&block);
                let found = found.expect("a block");
                prop_assert_eq!(&block[found.content..found.close], format!("{}\n", capped(&log)));
                prop_assert_eq!(found.opener, 0);
            })
            .check();
        }

        /// Property: `share` never gives more than asked or than there is, and is fair.
        #[test]
        fn shares_are_fair() {
            property(
                (gens::vec(gens::u64_range(0..=10_000), 0..=20), gens::u64_range(0..=50_000)),
                |_cx, (sizes, budget): (Vec<u64>, u64)| {
                    let sizes: Vec<usize> = sizes.iter().map(|s| usize::try_from(*s).unwrap_or(0)).collect();
                    let budget = usize::try_from(budget).unwrap_or(0);
                    let shares = share(&sizes, budget);
                    prop_assert!(shares.iter().sum::<usize>() <= budget);
                    for (size, got) in sizes.iter().zip(&shares) {
                        prop_assert!(got <= size);
                        prop_assert!(
                            *got >= (*size).min(budget.checked_div(sizes.len()).unwrap_or(0)),
                            "{got} of {size}, {budget} among {}",
                            sizes.len()
                        );
                    }
                },
            )
            .check();
        }
    }
}
