//! A pull request's changed files, one file's diff with its review threads, and its conversation
//! (`mek_ux::wire`).
//!
//! The diff and the conversation are rows, built once when an answer comes; only the rows in view are drawn.
//! Paths, patches, names and bodies are strangers' text: all of it is drawn as text.

use mek_ux::wire;
use rune::{El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};

use super::code::{CHAR_W, LINE_CHARS, LINE_H, entry, more, spread};
use super::{LINES, Load, Page, Real, act, ago, joined, note};
use crate::State;
use crate::marks::{self, Kind};
use crate::ui::{self, Btn, Pal, t};

/// The changed files read so far.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Files {
    pub list: wire::PullFiles,
    /// The page that listed each file of `list.files`, which its patch is asked with.
    pub pages: Vec<u32>,
}

impl Files {
    pub fn new(list: wire::PullFiles) -> Files {
        Files { pages: vec![list.page; list.files.len()], list }
    }

    pub(super) fn extend(&mut self, more: wire::PullFiles) {
        self.pages.extend(std::iter::repeat_n(more.page, more.files.len()));
        self.list.files.extend(more.files);
        self.list.next = more.next;
        self.list.truncated = more.truncated;
    }
}

/// The conversation a diff's threads come from, read beside its patch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Talk {
    /// Not asked for: the screen shown isn't a diff.
    #[default]
    None,
    /// The request's number.
    Asked(u64),
    Read(wire::Conversation),
    Failed(String),
}

/// One row of a diff or of the conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// The same for the same thing however many rows come before it.
    pub key: String,
    pub what: What,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    /// The mirror's or GitHub's `@@` line.
    Hunk(String),
    /// A line of a hunk: its number before and after, and `+`, `-` or a space.
    Line { old: Option<u64>, new: Option<u64>, mark: char, text: String },
    /// A line of ours: where threads are, what isn't shown.
    Note(String),
    /// The way to reply under a thread, by its first comment.
    Reply(u64),
    /// Who said what follows, and when; `thread` for a comment on the diff.
    By { line: String, thread: bool },
    /// A piece of a body.
    Said { kind: Kind, text: String, thread: bool },
}

/// The rows of the screen shown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rows {
    pub rows: Vec<Row>,
    /// The widest line of the patch, in monospaced characters, and the digits of its largest number.
    pub widest: usize,
    pub digits: usize,
    /// Whether any line of the patch was cut.
    pub cut: bool,
}

impl Rows {
    fn push(&mut self, key: String, what: What) {
        self.rows.push(Row { key, what });
    }

    fn note(&mut self, key: impl Into<String>, line: impl Into<String>) {
        self.push(key.into(), What::Note(line.into()));
    }

    /// A body without its marks ([`marks`]), in pieces small enough to lay out.
    fn said(&mut self, key: &str, body: &str, truncated: bool, thread: bool) {
        let mut piece = 0;
        for (kind, said) in marks::blocks(body) {
            for lines in said.split('\n').collect::<Vec<_>>().chunks(LINES) {
                self.push(format!("{key}-{piece}"), What::Said { kind, text: lines.join("\n"), thread });
                piece += 1;
            }
        }
        if truncated {
            self.note(format!("{key}-cut"), "This goes on: only its beginning is shown.");
        }
    }
}

fn who(author: &wire::Author) -> String {
    match (author.login.as_str(), author.bot) {
        ("", _) => "a deleted account".to_owned(),
        (login, true) => format!("{login} (bot)"),
        (login, false) => login.to_owned(),
    }
}

/// `-a,b +c,d` of a `@@` line: the first old and new line numbers.
fn starts(header: &str) -> Option<(u64, u64)> {
    let mut parts = header.strip_prefix("@@ -")?.split(' ');
    let number = |range: &str| range.split(',').next()?.parse::<u64>().ok();
    let old = number(parts.next()?)?;
    let new = number(parts.next()?.strip_prefix('+')?)?;
    Some((old, new))
}

/// The patch's rows, in order.
fn hunks(patch: &str, out: &mut Rows) {
    let (mut old, mut new) = (0_u64, 0_u64);
    let mut largest = 0;
    for (i, line) in patch.lines().enumerate() {
        let key = format!("p{i}");
        if line.starts_with("@@") {
            (old, new) = starts(line).unwrap_or((old, new));
            out.push(key, What::Hunk(spread(line).0));
            continue;
        }
        let mut rest = line.chars();
        let mark = rest.next().unwrap_or(' ');
        // "\ No newline at end of file" is about the line above and has no number.
        if mark == '\\' {
            out.note(key, rest.as_str().trim());
            continue;
        }
        let (text, wide, long) = spread(rest.as_str());
        out.widest = out.widest.max(wide);
        out.cut |= long;
        let at_old = (mark != '+').then_some(old);
        let at_new = (mark != '-').then_some(new);
        if at_old.is_some() {
            old = old.saturating_add(1);
        }
        if at_new.is_some() {
            new = new.saturating_add(1);
        }
        largest = largest.max(at_old.unwrap_or(0)).max(at_new.unwrap_or(0));
        out.push(key, What::Line { old: at_old, new: at_new, mark, text });
    }
    out.digits = largest.to_string().len();
}

/// One thread's rows, under a line that says where it is when that isn't the line above.
fn thread(index: usize, thread: &wire::Thread, place: Option<String>, now: i64, reply: bool, out: &mut Rows) {
    if let Some(place) = place {
        out.note(format!("t{index}"), place);
    }
    for comment in &thread.comments {
        let key = format!("t{index}-{}", comment.id);
        let line = joined([Some(who(&comment.author)), ago(now, comment.created_ms)]);
        out.push(key.clone(), What::By { line, thread: true });
        out.said(&key, &comment.body, comment.body_truncated, true);
    }
    if let Some(first) = thread.comments.first().filter(|_| reply) {
        out.push(format!("t{index}-reply"), What::Reply(first.id));
    }
}

/// Where a thread that isn't at a line of the hunks is.
fn elsewhere(thread: &wire::Thread) -> String {
    let side = if thread.side == "left" { " before the change" } else { "" };
    match (thread.on_file, thread.line, thread.original_line) {
        (true, ..) => "On the whole file:".to_owned(),
        (false, Some(line), _) => format!("On line {line}{side}, which these hunks don't show:"),
        (false, None, Some(line)) => format!("Outdated: was on line {line}{side}, which the diff no longer has:"),
        (false, None, None) => "Outdated: the diff no longer has its line:".to_owned(),
    }
}

/// The diff: what is about the file as a whole, then the hunks, each thread under the last line it is on.
fn diff(pull: &wire::PullPatch, talk: &Talk, now: i64, reply: bool) -> Rows {
    let mut out = Rows::default();
    hunks(pull.patch.as_deref().unwrap_or_default(), &mut out);
    let lines = std::mem::take(&mut out.rows);
    let conversation = match talk {
        Talk::Read(conversation) => Some(conversation),
        Talk::Failed(why) => {
            out.note("talk", format!("The comments on this diff couldn't be read. {why}"));
            None
        }
        _ => {
            out.note("talk", "The comments on this diff are on their way.");
            None
        }
    };
    if conversation.is_some_and(|c| c.truncated) {
        out.note("talk-cut", "GitHub has more comments than are shown.");
    }
    let here: Vec<(usize, &wire::Thread)> =
        conversation.map_or_else(Vec::new, |c| c.threads.iter().enumerate().filter(|(_, t)| t.path == pull.file.path).collect());
    let mut at: std::collections::HashMap<(bool, u64), Vec<usize>> = std::collections::HashMap::new();
    for row in &lines {
        if let What::Line { old, new, .. } = row.what {
            for place in [old.map(|n| (true, n)), new.map(|n| (false, n))].into_iter().flatten() {
                at.entry(place).or_default();
            }
        }
    }
    for (slot, (index, one)) in here.iter().enumerate() {
        match one.line.and_then(|line| at.get_mut(&(one.side == "left", line))) {
            Some(threads) if !one.on_file => threads.push(slot),
            _ => thread(*index, one, Some(elsewhere(one)), now, reply, &mut out),
        }
    }
    for row in lines {
        let under = match row.what {
            What::Line { old, new, .. } => [old.map(|n| (true, n)), new.map(|n| (false, n))],
            _ => [None, None],
        };
        out.rows.push(row);
        for place in under.into_iter().flatten() {
            for slot in at.get_mut(&place).map(std::mem::take).unwrap_or_default() {
                if let Some((index, one)) = here.get(slot) {
                    let place = one.start_line.filter(|s| Some(*s) != one.line).zip(one.line);
                    thread(*index, one, place.map(|(from, to)| format!("On lines {from} to {to}:")), now, reply, &mut out);
                }
            }
        }
    }
    out
}

/// The comments and reviews, oldest first; those with no time last.
fn talked(conversation: &wire::Conversation, now: i64) -> Rows {
    let mut out = Rows::default();
    if conversation.truncated {
        out.note("talk-cut", "GitHub has more than is shown here.");
    }
    let comments = conversation.comments.iter().map(|c| {
        let line = joined([Some(who(&c.author)), Some("commented".to_owned()), ago(now, c.created_ms)]);
        (c.created_ms, format!("c{}", c.id), line, &c.body, c.body_truncated)
    });
    let reviews = conversation.reviews.iter().map(|r| {
        let state = match r.state.as_str() {
            "approved" => "approved",
            "changes_requested" => "requested changes",
            "dismissed" => "reviewed, since dismissed",
            _ => "reviewed",
        };
        let line = joined([Some(who(&r.author)), Some(state.to_owned()), ago(now, r.submitted_ms)]);
        (r.submitted_ms, format!("r{}", r.id), line, &r.body, r.body_truncated)
    });
    let mut all: Vec<_> = comments.chain(reviews).collect();
    all.sort_by_key(|(at, ..)| at.unwrap_or(i64::MAX));
    if all.is_empty() {
        out.note("none", "No comments or reviews.");
    }
    for (_, key, line, body, truncated) in all {
        out.push(key.clone(), What::By { line, thread: false });
        out.said(&key, body, truncated, false);
    }
    let threads = conversation.threads.len();
    if threads > 0 {
        let s = if threads == 1 { "" } else { "s" };
        out.note("threads", format!("{threads} thread{s} on the diff: each is shown at its line in Files."));
    }
    out
}

/// Builds the rows of the screen shown from what it read.
pub(super) fn lay(real: &mut Real) {
    real.rows = match &real.load {
        Load::Ready(super::Data::Patch(patch)) => diff(patch, &real.talk, real.now_ms, real.can_write()),
        Load::Ready(super::Data::Conversation(conversation)) => talked(conversation, real.now_ms),
        _ => Rows::default(),
    };
}

/// That the pull request's head isn't the one this was opened from.
pub(super) fn moved(real: &Real, p: &Pal) -> Option<El> {
    real.moved.then(|| {
        col()
            .key("real-moved")
            .role("status")
            .w_full()
            .gap(ui::sp::X2)
            .pb(ui::sp::X2)
            .child(ui::para("The pull request moved: this is of another head than the one you were reading.", p.ink))
            // The button goes with the screen read again, so the focus goes to the one that stays.
            .child(row().child(ui::btn("real-moved-refresh".to_owned(), "Refresh", Btn::Secondary, p).on_press(
                |s: &mut State, tx: &mut Tx| {
                    if let Some(real) = &mut s.real {
                        real.refresh();
                        tx.focus(act::REFRESH, true);
                    }
                },
            )))
    })
}

pub(super) fn files(real: &Real, repo: &str, number: u64, files: &Files, p: &Pal) -> El {
    let list = &files.list;
    let mut c = col().key("real-files-changed").w_full().gap(ui::sp::X1).children(moved(real, p));
    if list.files.is_empty() {
        c = c.child(note("real-empty", "This pull request changes no file.", p));
    } else {
        let line = format!("{} of {} changed, on the head {}", list.files.len(), list.total, super::short(&list.head));
        c = c.child(t(line, ui::small(), p.muted));
    }
    for (file, page) in list.files.iter().zip(&files.pages) {
        let name = match &file.previous_path {
            Some(previous) => format!("{previous} to {}", file.path),
            None => file.path.clone(),
        };
        let lines = if file.binary { "no lines to count".to_owned() } else { format!("+{} -{}", file.additions, file.deletions) };
        let line = joined([Some(file.status.clone()), Some(lines)]);
        let to = Page::Diff { repo: repo.to_owned(), number, path: file.path.clone(), page: *page };
        c = c.child(entry(format!("changed-{}", file.path), name, line, Some(to), p));
    }
    if list.truncated {
        c = c.child(note("real-truncated", "GitHub lists no more files than these.", p));
    }
    more(real, c, list.next.is_some() && !real.moved, "More files", p)
}

/// The rows, only those in view built. `width` is the least they are drawn at.
fn virtual_list(real: &Real, width: Option<f32>, p: &Pal) -> El {
    let pad = ui::pad();
    let digits = real.rows.digits.max(1);
    let gutter = digits as f32 * CHAR_W + ui::sp::X2;
    // A comment wraps at the window, not at the longest line of code beside it.
    let read = (ui::width() - 2.0 * pad).clamp(200.0, 720.0);
    let pal = *p;
    // A line's numbers are a button only for who may comment on it.
    let picks = real.can_write() && matches!(real.page, Page::Diff { .. });
    let rows = col()
        .key("real-rows")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            real.rows.rows.len(),
            LINE_H,
            |s: &State, i| s.real.as_ref().and_then(|r| r.rows.rows.get(i)).map(|r| r.key.clone()).unwrap_or_default().into(),
            move |s: &State, i| {
                let Some(one) = s.real.as_ref().and_then(|r| r.rows.rows.get(i)) else { return el() };
                let p = &pal;
                let base = row().w_full().px(pad);
                let said = |child: El, thread: bool| {
                    let mut c = col().w_full().max_w(read).px(ui::sp::X2).child(child);
                    if thread {
                        c = c.fill(p.ink.alpha(0.05));
                    }
                    c
                };
                match &one.what {
                    What::Hunk(line) => base
                        .h(LINE_H)
                        .center_y()
                        .fill(p.accent.alpha(0.10))
                        .child(text(line.clone()).font(ui::mono()).color(p.muted).selectable(true)),
                    What::Line { old, new, mark, text: line } => {
                        let number = |n: &Option<u64>| {
                            let shown = n.map_or_else(String::new, |n| n.to_string());
                            el().w(gutter).child(text(format!("{shown:>digits$}")).font(ui::mono()).color(p.faint))
                        };
                        let fill = match mark {
                            '+' => Some(p.ok.alpha(0.16)),
                            '-' => Some(p.bad.alpha(0.16)),
                            _ => None,
                        };
                        let mut r = base.h(LINE_H).center_y();
                        if let Some(fill) = fill {
                            r = r.fill(fill);
                        }
                        let numbers = row().child(number(old)).child(number(new));
                        // The new file's line, or the old one's for a line taken out.
                        let at = new.map(|n| (n, wire::Side::Right)).or(old.map(|n| (n, wire::Side::Left)));
                        let numbers = match at.filter(|_| picks) {
                            Some((n, side)) => numbers
                                .key(format!("pick-{}", one.key))
                                .role("button")
                                .label(format!("Comment on line {n}"))
                                .focusable(true)
                                .h(LINE_H)
                                .hover(p.accent.alpha(0.2))
                                .on_press(act::pick_line(n, side)),
                            None => numbers,
                        };
                        r.child(numbers)
                            .child(el().w(2.0 * CHAR_W).child(text(mark.to_string()).font(ui::mono()).color(p.muted)))
                            .child(text(line.clone()).font(ui::mono()).color(p.ink).selectable(true))
                    }
                    What::Reply(comment) => {
                        let comment = *comment;
                        let b = ui::btn(format!("reply-{comment}"), "Reply", Btn::Secondary, p).on_press(move |s: &mut State| {
                            if let Some(real) = &mut s.real {
                                real.reply_to(comment);
                            }
                        });
                        base.child(said(row().w_full().py(ui::sp::X1).child(b), true))
                    }
                    What::Note(line) => base.child(said(col().w_full().py(ui::sp::X1).child(ui::para(line.clone(), p.muted)), false)),
                    What::By { line, thread } => {
                        base.child(said(col().w_full().pt(ui::sp::X2).child(t(line.clone(), ui::strong(), p.ink)), *thread))
                    }
                    What::Said { kind, text: body, thread } => {
                        let font = match kind {
                            Kind::Heading => ui::strong(),
                            Kind::Plain => ui::body(),
                            Kind::Code => ui::mono(),
                        };
                        let body = text(body.clone()).font(font).color(p.ink).wrap().selectable(true).w_full();
                        base.child(said(col().w_full().py(ui::sp::X1).child(body), *thread))
                    }
                }
            },
        )
        .virtual_rows_version(real.drawn);
    match width {
        Some(width) => rows.min_w(width),
        None => rows,
    }
}

/// The line over a diff, and the diff, which scrolls both ways by itself.
pub(super) fn patch(real: &Real, pull: &wire::PullPatch, key: String, p: &Pal) -> El {
    let file = &pull.file;
    let cut = real.rows.cut;
    let what = joined([
        Some(file.status.clone()),
        file.previous_path.as_ref().map(|previous| format!("was {previous}")),
        (!file.binary).then(|| format!("+{} -{}", file.additions, file.deletions)),
        Some(format!("head {}", super::short(&pull.head))),
        cut.then(|| format!("lines over {LINE_CHARS} characters are cut")),
    ]);
    let pad = ui::pad();
    let mut top =
        col().key("real-patch-what").w_full().px(pad).py(ui::sp::X1).children(moved(real, p)).child(t(what, ui::small(), p.muted));
    let why = match pull.omitted.as_deref() {
        Some("binary") => Some("There are no lines to show: a binary file, an empty one or a change of mode."),
        Some("too_large") => Some("This diff is too large to show here."),
        Some(_) => Some("mek didn't send this file's diff."),
        None if pull.patch.as_deref().unwrap_or_default().is_empty() => Some("No line of this file changed."),
        None => None,
    };
    if let Some(why) = why {
        top = top.child(note("real-omitted", why, p));
    }
    let digits = real.rows.digits.max(1) as f32;
    let width = 2.0 * (digits * CHAR_W + ui::sp::X2) + (real.rows.widest.min(LINE_CHARS + 1) as f32 + 2.0) * CHAR_W + 2.0 * pad;
    col()
        .key("real-patch")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .child(top)
        .child(col().key(key).w_full().grow(1.0).shrink().min_h(0.0).scroll_xy().child(virtual_list(real, Some(width), p)))
}

pub(super) fn conversation(real: &Real, key: String, p: &Pal) -> El {
    let list = row().w_full().justify_center().child(col().w_full().max_w(720.0 + 2.0 * ui::pad()).child(virtual_list(real, None, p)));
    col().key(key).w_full().grow(1.0).shrink().min_h(0.0).scroll(ScrollSpec { stick_bottom: false }).child(list)
}
