//! A repository's code on mek's server: its branches and tags, one directory, one file and a ref's commits,
//! read from mek's mirror of it (`mek_ux::wire`). These read what `mek code view` would; `mek` has no command
//! yet that lists branches, tags or commits.
//!
//! An address ends in a word of ours and keeps the ref and the path in its query, so any name (dots, spaces,
//! slashes, `%`, `#`) survives a reload: the server takes a last segment with a dot for a file's name.
//! Everything read is drawn as plain text.

use mek_ux::wire;
use rune::{El, GrowthSpec, Tx, col, el, row, text};

use super::{Data, Load, Page, Real, ago, button, joined, note, open, short};
use crate::State;
use crate::ui::{self, Btn, Pal, t};

/// The most characters of one line drawn, so a minified file's one line can still be laid out.
pub(super) const LINE_CHARS: usize = 2000;
/// A line's height, and one monospaced character's width at [`ui::mono`]'s size, a little over.
pub(super) const LINE_H: f32 = 20.0;
pub(super) const CHAR_W: f32 = 8.0;
/// The most characters of a ref's name on its button, which doesn't shrink; the refs' list has it all.
const REF_CHARS: usize = 28;

/// Which of a repository's code screens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Code {
    /// A directory, from the top; empty for the top.
    Tree(String),
    File(String),
    Commits,
    /// The branches and tags to pick from.
    Refs,
}

/// A file as it is drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub file: wire::File,
    /// The text's lines, tabs as spaces, each cut at [`LINE_CHARS`].
    pub lines: Vec<String>,
    /// The widest line, in monospaced characters.
    pub widest: usize,
    /// Whether any line was cut.
    pub cut: bool,
}

impl Shown {
    pub fn new(file: wire::File) -> Shown {
        let mut widest = 0;
        let mut cut = false;
        let lines = file.text.as_deref().unwrap_or_default().lines();
        let lines = lines
            .map(|line| {
                let (out, wide, long) = spread(line);
                widest = widest.max(wide);
                cut |= long;
                out
            })
            .collect();
        Shown { file, lines, widest, cut }
    }
}

/// A line as it is drawn: tabs as spaces, cut at [`LINE_CHARS`]; with its width in monospaced characters and
/// whether it was cut.
pub(super) fn spread(line: &str) -> (String, usize, bool) {
    let mut out = String::new();
    let mut wide = 0;
    for c in line.chars() {
        if wide >= LINE_CHARS {
            out.push('…');
            return (out, wide, true);
        }
        if c == '\t' {
            let spaces = 4 - wide % 4;
            out.extend(std::iter::repeat_n(' ', spaces));
            wide += spaces;
        } else {
            out.push(c);
            // Most characters past ASCII that code holds are as wide as one or two.
            wide += if c.is_ascii() { 1 } else { 2 };
        }
    }
    (out, wide, false)
}

/// `%XX` back to text; `None` for what isn't such an encoding of text without control characters.
pub(super) fn decoded(value: &str) -> Option<String> {
    let mut out = Vec::with_capacity(value.len());
    let mut rest = value.bytes();
    let digit = |b: Option<u8>| char::from(b?).to_digit(16);
    while let Some(byte) = rest.next() {
        if byte == b'%' {
            let (high, low) = (digit(rest.next())?, digit(rest.next())?);
            out.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).ok().filter(|text| !text.chars().any(char::is_control))
}

/// The code screen `what` (the address's last segment) and its query name.
pub(super) fn parse(repo: String, what: &str, query: &str) -> Option<Page> {
    let (mut at, mut path) = (None, String::new());
    for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match key {
            "ref" => at = Some(decoded(value)?).filter(|r| !r.is_empty()),
            "path" => path = decoded(value)?,
            _ => {}
        }
    }
    let view = match what {
        "tree" => Code::Tree(path),
        "file" if path.is_empty() => Code::Tree(path),
        "file" => Code::File(path),
        "commits" => Code::Commits,
        "refs" => Code::Refs,
        _ => return None,
    };
    Some(Page::Code { repo, at, view })
}

pub(super) fn url(base: &str, repo: &str, at: Option<&str>, view: &Code) -> String {
    let (what, path) = match view {
        Code::Tree(path) => ("tree", path.as_str()),
        Code::File(path) => ("file", path.as_str()),
        Code::Commits => ("commits", ""),
        Code::Refs => ("refs", ""),
    };
    let query: Vec<String> = [("ref", at.unwrap_or_default()), ("path", path)]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(key, value)| format!("{key}={}", wire::encoded(value)))
        .collect();
    let query = if query.is_empty() { String::new() } else { format!("?{}", query.join("&")) };
    format!("{base}/{repo}/{what}{query}")
}

/// What a code screen reads.
pub(super) fn reads(repo: &str, at: Option<&str>, view: &Code) -> String {
    match view {
        Code::Tree(path) => wire::tree(repo, at, path, None),
        Code::File(path) => wire::file(repo, at, path),
        Code::Commits => wire::commits(repo, at, None),
        Code::Refs => wire::refs(repo, None),
    }
}

pub(super) fn read(view: &Code, body: &str) -> Option<Data> {
    Some(match view {
        Code::Tree(_) => Data::Tree(serde_json::from_str(body).ok()?),
        Code::File(_) => Data::File(Shown::new(serde_json::from_str(body).ok()?)),
        Code::Commits => Data::Commits(serde_json::from_str(body).ok()?),
        Code::Refs => Data::Refs(serde_json::from_str(body).ok()?),
    })
}

/// The request for the page after the one shown, when there is one.
pub(super) fn next(repo: &str, at: Option<&str>, data: &Data) -> Option<String> {
    match data {
        Data::Tree(tree) => tree.next.as_deref().map(|after| wire::tree(repo, at, &tree.path, Some(after))),
        Data::Commits(commits) => commits.next.as_deref().map(|before| wire::commits(repo, at, Some(before))),
        Data::Refs(refs) => refs.next.as_deref().map(|after| wire::refs(repo, Some(after))),
        _ => None,
    }
}

/// Puts the next page after the one shown; why not, when it can't go there.
pub(super) fn extend(data: &mut Data, more: Data) -> Option<String> {
    match (data, more) {
        (Data::Tree(tree), Data::Tree(more)) => {
            if more.commit != tree.commit {
                return Some("The branch moved since this was read. Refresh to read it again.".to_owned());
            }
            tree.entries.extend(more.entries);
            tree.next = more.next;
        }
        (Data::Commits(commits), Data::Commits(more)) => {
            commits.commits.extend(more.commits);
            commits.next = more.next;
        }
        (Data::Refs(refs), Data::Refs(more)) => {
            refs.refs.extend(more.refs);
            refs.next = more.next;
        }
        _ => {}
    }
    None
}

fn page(repo: &str, at: Option<&str>, view: Code) -> Page {
    Page::Code { repo: repo.to_owned(), at: at.map(str::to_owned), view }
}

/// A ref as a person says it, with what it is.
fn named(reference: &str) -> String {
    if let Some(name) = reference.strip_prefix("refs/heads/") {
        format!("Branch {name}")
    } else if let Some(name) = reference.strip_prefix("refs/tags/") {
        format!("Tag {name}")
    } else {
        format!("Ref {reference}")
    }
}

pub(super) fn title(view: &Code) -> String {
    match view {
        Code::Tree(path) if path.is_empty() => "Code".to_owned(),
        Code::Tree(path) | Code::File(path) => path.rsplit('/').next().unwrap_or(path).to_owned(),
        Code::Commits => "Commits".to_owned(),
        Code::Refs => "Branches and tags".to_owned(),
    }
}

/// The breadcrumbs under the repository's: the top of the tree and each directory on the way, each with its key.
pub(super) fn above(repo: &str, at: Option<&str>, view: &Code) -> Vec<(String, String, Page)> {
    let mut up = Vec::new();
    let path = match view {
        Code::Tree(path) | Code::File(path) if !path.is_empty() => path.as_str(),
        Code::Tree(_) => return up,
        _ => "",
    };
    up.push(("crumb-code".to_owned(), "Code".to_owned(), page(repo, at, Code::Tree(String::new()))));
    let parts: Vec<&str> = path.split('/').collect();
    for depth in 1..parts.len() {
        let to = page(repo, at, Code::Tree(parts[..depth].join("/")));
        up.push((format!("crumb-path-{depth}"), parts[depth - 1].to_owned(), to));
    }
    up
}

/// The ref shown, which leads to the others, and the way to its commits.
pub(super) fn tools(real: &Real, repo: &str, at: Option<&str>, view: &Code, p: &Pal) -> Option<El> {
    if *view == Code::Refs {
        return None;
    }
    // The ref mek read, by full name: what a default ref turned out to be.
    let read = match &real.load {
        Load::Ready(Data::Tree(tree)) => Some(tree.reference.as_str()),
        Load::Ready(Data::File(shown)) => Some(shown.file.reference.as_str()),
        Load::Ready(Data::Commits(commits)) => Some(commits.reference.as_str()),
        _ => None,
    };
    let mut label = read.or(at).map_or_else(|| "Default branch".to_owned(), named);
    if let Some((cut, _)) = label.char_indices().nth(REF_CHARS) {
        label.truncate(cut);
        label.push('…');
    }
    let go = |key: &'static str, label: &str, to: Page| {
        row().shrink().min_w(0.0).child(ui::btn(key.to_owned(), label, Btn::Secondary, p).on_press(move |s: &mut State, tx: &mut Tx| {
            open(s, to.clone(), tx);
        }))
    };
    let mut tools = row().key("real-code-tools").w_full().gap(ui::sp::X2).center_y().flex_wrap().child(go(
        "real-ref",
        &label,
        page(repo, read.or(at), Code::Refs),
    ));
    if *view != Code::Commits {
        tools = tools.child(go("real-commits", "Commits", page(repo, read.or(at), Code::Commits)));
    } else {
        tools = tools.child(go("real-files", "Files", page(repo, read.or(at), Code::Tree(String::new()))));
    }
    Some(tools)
}

/// A row with a name and one line, which leads to `to` when there is somewhere to go.
pub(super) fn entry(key: String, name: String, line: String, to: Option<Page>, p: &Pal) -> El {
    let goes = to.is_some();
    let mut r = row()
        .key(key)
        .label(format!("{name}, {line}"))
        .w_full()
        .min_h(ui::hit(36.0))
        .py(ui::sp::X1)
        .px(ui::sp::X2)
        .gap(ui::sp::X3)
        .center_y()
        .radius(ui::RADIUS);
    if let Some(to) = to {
        r = r.role("link").focusable(true).hover(p.ink.alpha(0.05)).on_press(move |s: &mut State, tx: &mut Tx| open(s, to.clone(), tx));
    }
    r.child(col().grow(1.0).shrink().min_w(0.0).child(t(name, ui::strong(), if goes { p.accent } else { p.ink })).child(t(
        line,
        ui::small(),
        p.muted,
    )))
}

/// The end of a paged list: why the next page didn't come, its shape while it does, or the button for it.
pub(super) fn more(real: &Real, mut c: El, there_is_more: bool, label: &str, p: &Pal) -> El {
    if let Some(why) = &real.older_failed {
        c = c.child(note("real-older-failed", why.clone(), p));
    }
    if real.older {
        c = c.child(super::placeholder(p));
    } else if there_is_more {
        c = c.child(button("real-older", label, Btn::Secondary, p, |s: &mut State| {
            if let Some(real) = &mut s.real {
                real.read_older();
            }
        }));
    }
    c
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{}.{} KiB", bytes / 1024, bytes % 1024 * 10 / 1024),
        _ => format!("{}.{} MiB", bytes / 1_048_576, bytes % 1_048_576 * 10 / 1_048_576),
    }
}

pub(super) fn tree(real: &Real, repo: &str, tree: &wire::Tree, p: &Pal) -> El {
    if tree.entries.is_empty() {
        return note("real-empty", "This directory is empty.", p);
    }
    let mut c = col().key("real-tree").w_full().gap(ui::sp::X1);
    for e in &tree.entries {
        let path = if tree.path.is_empty() { e.name.clone() } else { format!("{}/{}", tree.path, e.name) };
        let (name, view) = match e.kind.as_str() {
            "directory" => (format!("{}/", e.name), Some(Code::Tree(path))),
            "submodule" => (e.name.clone(), None),
            _ => (e.name.clone(), Some(Code::File(path))),
        };
        let line = joined([Some(e.kind.clone()), e.size.map(size)]);
        let to = view.map(|view| page(repo, Some(&tree.reference), view));
        c = c.child(entry(format!("entry-{}", e.name), name, line, to, p));
    }
    more(real, c, tree.next.is_some(), "More entries", p)
}

pub(super) fn refs(real: &Real, repo: &str, at: Option<&str>, refs: &wire::Refs, p: &Pal) -> El {
    if refs.refs.is_empty() {
        return note("real-empty", "This repository has no branch or tag.", p);
    }
    let mut c = col().key("real-refs").w_full().gap(ui::sp::X1);
    for r in &refs.refs {
        let short_name = r.name.strip_prefix("refs/heads/").or_else(|| r.name.strip_prefix("refs/tags/")).unwrap_or(&r.name);
        let default = (refs.default.as_deref() == Some(r.name.as_str())).then(|| "default".to_owned());
        let shown = at.is_some_and(|at| at == r.name || at == short_name).then(|| "shown".to_owned());
        let line = joined([Some(r.kind.clone()), default, shown]);
        let to = page(repo, Some(&r.name), Code::Tree(String::new()));
        c = c.child(entry(format!("ref-{}", r.name), short_name.to_owned(), line, Some(to), p));
    }
    more(real, c, refs.next.is_some(), "More branches and tags", p)
}

pub(super) fn commits(real: &Real, commits: &wire::Commits, p: &Pal) -> El {
    if commits.commits.is_empty() {
        return note("real-empty", "No commits.", p);
    }
    let mut c = col().key("real-commit-list").w_full().gap(ui::sp::X1);
    for commit in &commits.commits {
        let line = joined([
            Some(short(&commit.id).to_owned()),
            Some(commit.author.clone()),
            ago(real.now_ms, Some(commit.committed_ms)),
            (commit.parents.len() > 1).then(|| "merge".to_owned()),
        ]);
        c = c.child(entry(format!("commit-{}", commit.id), commit.subject.clone(), line, None, p));
    }
    more(real, c, commits.next.is_some(), "Older commits", p)
}

/// The line over a file, and the file: its lines, only those in view built. Scrolls both ways by itself.
pub(super) fn file(real: &Real, shown: &Shown, key: String, p: &Pal) -> El {
    let file = &shown.file;
    let count = shown.lines.len();
    let what = joined([
        (file.kind != "file").then(|| file.kind.clone()),
        Some(size(file.size)),
        file.text.is_some().then(|| if count == 1 { "1 line".to_owned() } else { format!("{count} lines") }),
        Some(short(&file.commit).to_owned()),
        shown.cut.then(|| format!("lines over {LINE_CHARS} characters are cut")),
    ]);
    let pad = ui::pad();
    let top = col()
        .key("real-file")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .child(col().key("real-file-what").w_full().px(pad).py(ui::sp::X1).child(t(what, ui::small(), p.muted)));
    let why = match file.omitted.as_deref() {
        Some("binary") => Some("This file isn't text, so it isn't shown."),
        Some("too_large") => Some("This file is too large to show here."),
        Some(_) => Some("mek didn't send this file's text."),
        None if count == 0 => Some("This file is empty."),
        None => None,
    };
    if let Some(why) = why {
        return top.child(col().w_full().px(pad).child(note("real-omitted", why, p)));
    }
    let digits = count.to_string().len();
    let gutter = digits as f32 * CHAR_W + ui::sp::X3;
    let width = gutter + shown.widest as f32 * CHAR_W + 2.0 * pad;
    let (muted, ink) = (p.faint, p.ink);
    let rows = col()
        .key("real-lines")
        .w_full()
        .min_w(width)
        .growth(GrowthSpec::default())
        .virtual_rows(
            count,
            LINE_H,
            |_: &State, i| format!("line-{i}").into(),
            move |s: &State, i| {
                let line = match s.real.as_ref().map(|r| &r.load) {
                    Some(Load::Ready(Data::File(shown))) => shown.lines.get(i).cloned().unwrap_or_default(),
                    _ => String::new(),
                };
                row()
                    .h(LINE_H)
                    .w_full()
                    .px(pad)
                    .center_y()
                    .child(el().w(gutter).child(text(format!("{:>digits$}", i + 1)).font(ui::mono()).color(muted)))
                    .child(text(line).font(ui::mono()).color(ink).selectable(true))
            },
        )
        // The rows' names change only with what was read, so a long file isn't gone through on each frame.
        .virtual_rows_version(real.asked);
    top.child(col().key(key).w_full().grow(1.0).shrink().min_h(0.0).scroll_xy().child(rows))
}
