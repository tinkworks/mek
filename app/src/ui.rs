//! The app's look, in Operate mode: dense, calm and exact. Flat sections divided by rules, no
//! gradients, no glass, no nested cards. Agent text, mek's computed facts, people's claims and
//! strangers' words each have a style of their own, everywhere.

use mek_ux::{ACTIONS, Action};
use rune::{Color, El, ScrollSpec, TextStyle, Tx, col, el, row, text};

use crate::State;
use crate::activity::Status;

/// The window's form, from its logical width. Every layout rule below reads it; no surface
/// decides its own breakpoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Form {
    /// Under 600: bottom navigation, one column, 44-point targets.
    Phone,
    /// 600 to 1024: a navigation rail; side panels below 900 go under the main column.
    Tablet,
    /// 1024 to 1280: the sidebar; a side column moves under the main one when it would leave it
    /// too narrow.
    Small,
    /// 1280 and up.
    Wide,
}

pub fn form_for(w: f32) -> Form {
    if w < 600.0 {
        Form::Phone
    } else if w < 1024.0 {
        Form::Tablet
    } else if w < 1280.0 {
        Form::Small
    } else {
        Form::Wide
    }
}

/// The height a list row takes, and the height above a surface's first list (the top bar, the
/// title, the question and its cards' share), for `budget`.
pub const LIST_ROW_H: f32 = 40.0;
pub const ABOVE_LISTS: f32 = 360.0;

/// How many list rows fit a window `h` tall, on a phone or not. The one place the cut-off is
/// worked out: a phone shows three; a taller window shows what fits.
pub fn fit_rows(h: f32, phone: bool) -> usize {
    if phone {
        return crate::fold::BUDGET;
    }
    let rows = ((h - ABOVE_LISTS) / LIST_ROW_H).floor();
    if rows.is_finite() && rows > 0.0 { rows as usize } else { 0 }
}

/// How many of `n` ranked items a list shows here: every one when they fit the window's height,
/// with no fold; otherwise what fits, and "N more" at the bottom. Read through `rune::memo`, so
/// a list rebuilds when the window's height changes.
pub fn budget(n: usize) -> usize {
    crate::fold::cut_for(n, fit_rows(height(), phone()))
}

/// List rows that fit this window (see `fit_rows`).
pub fn rows_here() -> usize {
    fit_rows(height(), phone())
}

/// Whether the window has the height to lay secondary sections out as plain content, open, with
/// no disclosure: anything but a phone, at least 720 points tall.
pub fn roomy() -> bool {
    !phone() && height() >= 720.0
}

/// The pane being drawn, while the shell draws one of several (`crate::panes`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Drawing {
    pub id: u32,
    /// Whether it has the focus: only the focused pane fills its primary button.
    pub focused: bool,
    /// Its size in points, when it shares the window with other panes: every layout rule then
    /// reads the pane's size, not the window's.
    pub size: Option<(f32, f32)>,
}

thread_local! {
    static DRAWING: std::cell::Cell<Option<Drawing>> = const { std::cell::Cell::new(None) };
}

/// Draws `f` as pane `d`: `width`, `height` and `form` read the pane while it runs.
pub fn drawing_pane<R>(d: Drawing, f: impl FnOnce() -> R) -> R {
    let before = DRAWING.with(|x| x.replace(Some(d)));
    let r = f();
    DRAWING.with(|x| x.set(before));
    r
}

/// The pane being drawn, if the shell is drawing one.
pub fn drawing() -> Option<Drawing> {
    DRAWING.with(|x| x.get())
}

/// The width surfaces lay out in, read so the view (or the memo it is in) rebuilds when the
/// window's changes: the window's, or the pane's when it shares the window.
pub fn width() -> f32 {
    let w = rune::memo::window_width().unwrap_or(1440.0);
    drawing().and_then(|d| d.size).map_or(w, |s| s.0)
}

/// The window's height, or the pane's; outside a view build, a desktop's.
pub fn height() -> f32 {
    let h = rune::memo::window_size().map_or(900.0, |(_, h)| h);
    drawing().and_then(|d| d.size).map_or(h, |s| s.1)
}

/// The window's own width, whatever pane is being drawn: the shell's navigation reads it.
pub fn window_width() -> f32 {
    rune::memo::window_width().unwrap_or(1440.0)
}

/// The form of the window itself, for the shell's navigation.
pub fn window_form() -> Form {
    form_for(window_width())
}

pub fn form() -> Form {
    form_for(width())
}

pub fn phone() -> bool {
    form() == Form::Phone
}

thread_local! {
    static TABS_ON_TOP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Sets where the tab list is for this frame's build: a row on top, or a sidebar.
pub fn set_tabs_on_top(top: bool) {
    TABS_ON_TOP.with(|c| c.set(top));
}

/// Whether the tab list is a row at the top of a window this wide: always on a phone, and
/// from a tablet up when the person chose it (owner, 2026-12-18).
pub fn tabs_on_top(f: Form) -> bool {
    f == Form::Phone || TABS_ON_TOP.with(std::cell::Cell::get)
}

thread_local! {
    static TERM: std::cell::Cell<mek_ux::term::Term> = const { std::cell::Cell::new(mek_ux::term::Term::ChangeRequest) };
}

/// Sets the word for a proposed change for this frame's build: the person's ([`crate::State::term`]).
pub fn set_term(term: mek_ux::term::Term) {
    TERM.with(|c| c.set(term));
}

/// The word this frame says for a proposed change.
pub fn term() -> mek_ux::term::Term {
    TERM.with(std::cell::Cell::get)
}

/// A label of mek-ux's tables in the person's word (owner, 2026-12-19): "Changes" reads "Pull
/// requests" to one who picked those. Every label that names a change goes through this.
pub fn say(label: &'static str) -> &'static str {
    term().say(label)
}

/// The height of the tab list's row at the top.
pub const TAB_ROW_H: f32 = 48.0;

/// The tab list's width in each form: none where it is a row at the top, a sidebar
/// elsewhere, narrower on a tablet.
pub fn nav_w(f: Form) -> f32 {
    if tabs_on_top(f) {
        return 0.0;
    }
    match f {
        Form::Phone => 0.0,
        Form::Tablet => 160.0,
        Form::Small | Form::Wide => 196.0,
    }
}

/// The spacing scale, on a 4-point base. Every gap and padding in the app is one of these.
pub mod sp {
    pub const X1: f32 = 4.0;
    pub const X2: f32 = 8.0;
    pub const X3: f32 = 12.0;
    pub const X4: f32 = 16.0;
    pub const X6: f32 = 24.0;
    pub const X8: f32 = 32.0;
}

/// The content's side padding.
pub fn pad() -> f32 {
    if phone() { sp::X4 } else { sp::X6 }
}

/// The width a surface lays out in: the window's less the tab list, or a pane's, less padding.
pub fn content_w() -> f32 {
    let nav = if drawing().is_some_and(|d| d.size.is_some()) { 0.0 } else { nav_w(form()) };
    (width() - nav - 2.0 * pad()).max(0.0)
}

/// The height of something pressed: 44 points on a phone, at least 36 on a tablet.
pub fn hit(h: f32) -> f32 {
    match form() {
        Form::Phone => h.max(44.0),
        Form::Tablet => h.max(36.0),
        _ => h,
    }
}

/// A list row's height: on a phone a row is a title line over a meta line.
pub fn row_h(h: f32) -> f32 {
    if phone() { h.max(32.0) + 24.0 } else { h }
}

/// The toolbar action a surface fills (owner, 2026-12-17: one primary per screen). None: each
/// screen's one filled button is the one that opens its question's choices (`ask`).
pub fn primary(_surface: &str) -> Option<&'static str> {
    None
}

/// Actions that remove, cancel or take away: a danger button, never the filled one.
pub fn danger(id: &str) -> bool {
    matches!(id, "change.close" | "ci.cancel" | "issues.close" | "security.dismiss" | "settings.archive" | "settings.revoke")
}

/// The one corner radius: every box, button, pill, field and sheet (owner, 2026-12-17). A dot is a
/// circle and a bar thinner than twice this is a capsule.
pub const RADIUS: f32 = 8.0;

/// The palette for one theme.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pal {
    pub dark: bool,
    pub bg: Color,
    pub side: Color,
    pub raised: Color,
    pub line: Color,
    pub ink: Color,
    pub muted: Color,
    pub faint: Color,
    pub accent: Color,
    pub on_accent: Color,
    pub ok: Color,
    pub bad: Color,
    pub warn: Color,
    pub agent: Color,
    pub agent_bg: Color,
    pub fact: Color,
    pub fact_bg: Color,
    pub stranger: Color,
    pub stranger_bg: Color,
    pub sel: Color,
}

/// mek's themes: a near-black or paper canvas, quiet strokes and one blue accent, so it sits beside
/// a terminal as one tool. Agent, fact and stranger take the terminal palette's magenta, cyan and
/// yellow (owner, 2026-12-17).
pub fn pal(dark: bool) -> Pal {
    let c = Color::srgb;
    if dark {
        Pal {
            dark,
            bg: c(0x0c0e11),
            side: c(0x131519),
            raised: c(0x1e2023),
            line: c(0x2e3135),
            ink: c(0xe6edf3),
            muted: c(0x82878c),
            faint: c(0x666a6f),
            accent: c(0x3485fa),
            on_accent: c(0x0d1117),
            ok: c(0x3fb950),
            bad: c(0xff7b72),
            warn: c(0xd29922),
            agent: c(0xbc8cff),
            agent_bg: c(0x221c33),
            fact: c(0x39c5cf),
            fact_bg: c(0x122a2d),
            stranger: c(0xe3b341),
            stranger_bg: c(0x27241f),
            sel: c(0x142134),
        }
    } else {
        Pal {
            dark,
            bg: c(0xf6f7f9),
            side: c(0xeceef2),
            raised: c(0xfafbfc),
            line: c(0xe7e9eb),
            ink: c(0x1f2328),
            muted: c(0x696d71),
            faint: c(0x878a8e),
            accent: c(0x0667d8),
            on_accent: c(0xffffff),
            ok: c(0x116329),
            bad: c(0xcf222e),
            warn: c(0x9d5c00),
            agent: c(0x8250df),
            agent_bg: c(0xf1ebfc),
            fact: c(0x1b7c83),
            fact_bg: c(0xe3f1f2),
            stranger: c(0x9d5c00),
            stranger_bg: c(0xf5ede5),
            sel: c(0xe6effc),
        }
    }
}

/// How sure a line is: the color of what it says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Bad,
    Warn,
    Plain,
}

impl Tone {
    pub fn color(self, p: &Pal) -> Color {
        match self {
            Tone::Ok => p.ok,
            Tone::Bad => p.bad,
            Tone::Warn => p.warn,
            Tone::Plain => p.ink,
        }
    }
}

// The type scale: four sizes (12, 14, 16, 20) at three weights. No all-caps labels.

/// Running text and list rows.
pub fn body() -> TextStyle {
    TextStyle::new(14.0, 400.0)
}
/// Meta lines: a time, a count, a source.
pub fn small() -> TextStyle {
    TextStyle::new(12.0, 400.0)
}
/// Buttons, tabs and the names of things.
pub fn label() -> TextStyle {
    TextStyle::new(14.0, 500.0)
}
/// A row's title when it leads.
pub fn strong() -> TextStyle {
    TextStyle::new(14.0, 600.0)
}
/// Small labels above a group, in sentence case.
pub fn meta() -> TextStyle {
    TextStyle::new(12.0, 500.0)
}
/// Code, hashes and measurements only.
pub fn mono() -> TextStyle {
    TextStyle::new(13.0, 400.0).mono()
}
/// The one line each surface answers first.
pub fn headline() -> TextStyle {
    TextStyle::new(16.0, 500.0)
}
/// A surface's name.
pub fn title() -> TextStyle {
    TextStyle::new(20.0, 600.0)
}

/// Text in `style`, each code word in it (a path, a directory, a file, a sha: `mek_ux::text`) in
/// the monospaced font, wherever it appears (owner, 2026-12-18). Text that is all code takes the
/// monospaced font as its own.
pub fn words(s: impl Into<String>, style: TextStyle) -> El {
    let s = s.into();
    let ranges = mek_ux::text::code_ranges(&s);
    if ranges.first() == Some(&(0, s.len())) {
        return text(s).font(style.mono());
    }
    let spans: Vec<rune::Span> = ranges.into_iter().map(|(a, b)| rune::Span::new(a, b).mono()).collect();
    let e = text(s).font(style);
    if spans.is_empty() { e } else { e.spans(spans) }
}

/// A line of text that never wraps.
pub fn t(s: impl Into<String>, style: TextStyle, c: Color) -> El {
    words(s, style).color(c).truncate()
}

/// A paragraph.
pub fn para(s: impl Into<String>, c: Color) -> El {
    words(s, body()).color(c).wrap().w_full()
}

/// The moment the sample data is as of: 2026-12-17 10:42 UTC, in milliseconds since
/// 1970. Sample moments are minutes before it; live ones will carry their own.
pub const SAMPLE_NOW: i64 = 1_797_504_120_000;

/// The sample moment `minutes` before [`SAMPLE_NOW`] (after it, when negative).
pub const fn ago_min(minutes: i64) -> i64 {
    SAMPLE_NOW - minutes * 60_000
}

/// A moment as a chip: how long ago, small; its full date and time on the viewer's clock on hover
/// or focus (owner, 2026-12-18).
pub fn when(at: i64, p: &Pal) -> El {
    let short = mek_ux::when::ago(SAMPLE_NOW, at);
    let lt = rune::LocalTime::at(at);
    let full = mek_ux::when::full(&mek_ux::when::Clock {
        year: lt.year,
        month: lt.month,
        day: lt.day,
        hour: lt.hour,
        minute: lt.minute,
        second: lt.second,
        offset: lt.offset,
    });
    row()
        .h(20.0)
        .px(sp::X2)
        .center_y()
        .radius(RADIUS)
        .fill(p.ink.alpha(0.06))
        .focusable(true)
        .test_id(WHEN_ID)
        .label(format!("{short}, {full}"))
        .help(full)
        .child(text(short).font(meta()).color(p.muted))
}

/// Words, then a moment's chip: "#77, opened by mek  37 min ago".
pub fn with_when(words_text: impl Into<String>, at: i64, style: TextStyle, c: Color, p: &Pal) -> El {
    row().gap(sp::X2).center_y().min_w(0.0).child(t(words_text, style, c).shrink()).child(when(at, p))
}

/// The test id of a moment's chip.
pub const WHEN_ID: &str = "when";

pub fn code(s: impl Into<String>, c: Color) -> El {
    text(s.into()).font(mono()).color(c).truncate()
}

pub fn dot(c: Color) -> El {
    el().size(7.0, 7.0).radius(3.5).fill(c)
}

pub fn spacer() -> El {
    el().grow(1.0)
}

/// A tag: tinted, borderless, in sentence case. Only where its color means something.
pub fn pill(s: impl Into<String>, c: Color) -> El {
    row().h(20.0).px(sp::X2).center_y().radius(RADIUS).fill(c.alpha(0.14)).child(t(s, meta(), c))
}

/// The action with this id. Panics on an id `mek_ux::ACTIONS` doesn't have: the tests run every one.
pub fn action(id: &str) -> &'static Action {
    ACTIONS.iter().find(|a| a.id == id).unwrap_or_else(|| panic!("no action {id}"))
}

/// A button's weight. One `Primary` per screen; the rest are quiet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Btn {
    /// Filled with the accent. The screen's one main action.
    Primary,
    /// An outline in the quiet stroke.
    Secondary,
    /// An outline in the error color, for what removes or cancels.
    Danger,
}

/// The test id every primary button carries, so the tests can count them.
pub const PRIMARY_ID: &str = "primary";

/// A button's look, without its press: `button` and the inbox's verbs share it. In a pane
/// without the focus, a primary is drawn quiet: the screen keeps one filled button.
pub fn btn(key: String, text_label: &str, kind: Btn, p: &Pal) -> El {
    let kind = if kind == Btn::Primary && drawing().is_some_and(|d| !d.focused) { Btn::Secondary } else { kind };
    let (fill, fg, edge) = match kind {
        Btn::Primary => (p.accent, p.on_accent, p.accent),
        Btn::Secondary => (Color::TRANSPARENT, p.ink, p.line),
        Btn::Danger => (Color::TRANSPARENT, p.bad, p.bad.alpha(0.45)),
    };
    let b = row()
        .key(key)
        .role("button")
        .focusable(true)
        .h(hit(32.0))
        .px(sp::X3)
        .center_y()
        .radius(RADIUS)
        .fill(fill)
        .border(1.0, edge)
        .hover(p.ink.alpha(0.06))
        .child(t(text_label, label(), fg));
    if kind == Btn::Primary { b.test_id(PRIMARY_ID) } else { b }
}

/// A button for an action of `ACTIONS`: its label, and a press that dispatches its id.
pub fn button(id: &'static str, p: &Pal, kind: Btn) -> El {
    let a = action(id);
    let label = say(a.label);
    let help = match a.key {
        Some(k) => format!("{label}  ·  {k}  ·  {}", a.cli()),
        None => format!("{label}  ·  {}", a.cli()),
    };
    btn(format!("act-{id}"), label, kind, p).label(label).help(help).on_press(move |_: &mut State, tx: &mut Tx| tx.dispatch_action(id))
}

/// The actions on `surface`, behind one quiet "Actions" button.
/// Actions that only take you somewhere: a row, a key or the palette opens them, never a button
/// (owner, 2026-12-17: buttons are for verbs that change something).
pub const NAVIGATES: &[&str] = &[
    "change.diff",
    "change.list",
    "change.stack",
    "ci.log",
    "ci.runs",
    "ci.view",
    "ci.why",
    "code.refs",
    "code.search",
    "inbox.resume",
    "inbox.sessions",
    "issues.view",
    "queue.flaky",
    "repo.search",
    "security.advisories",
    "security.advisory",
    "security.view",
    "settings.access",
    "settings.history",
    "settings.value",
];

/// Whether `surface` asks a question with choices: its primary is in the answer.
pub fn asks(surface: &str) -> bool {
    crate::choices::question(surface).is_some_and(|q| !q.choices.is_empty())
}

pub fn navigates(id: &str) -> bool {
    NAVIGATES.contains(&id)
}

pub fn toolbar(s: &State, surface: &str, p: &Pal) -> El {
    let prim = primary(surface);
    let rest: Vec<&'static Action> = ACTIONS.iter().filter(|a| a.surface() == surface && Some(a.id) != prim && !navigates(a.id)).collect();
    let open = s.is_open("actions-more");
    let mut bar = row().key(format!("toolbar-{surface}")).gap(sp::X2).center_y();
    // Every action is a step in, behind "Actions": the question leads.
    if open {
        for a in &rest {
            bar = bar.child(button(a.id, p, if danger(a.id) { Btn::Danger } else { Btn::Secondary }));
        }
    }
    if !rest.is_empty() {
        bar = bar.child(
            btn("actions-more".into(), if open { "Fewer actions" } else { "Actions" }, Btn::Secondary, p)
                .label(if open { "Fewer actions" } else { "More actions" })
                .expanded(open)
                .on_press(|s: &mut State| s.toggle_open("actions-more")),
        );
    }
    if let Some(id) = prim {
        bar = bar.child(button(id, p, Btn::Primary));
    }
    bar
}

/// A surface's head: its name, then its actions. A phone puts the actions behind the head's
/// menu, with the primary action in the bottom bar; it drops the context line.
///
/// A surface that asks a question has its one primary in the answer, so its head carries no
/// "Actions" button: its other actions are in the palette (owner, 2026-12-17).
pub fn head(s: &State, title_text: &str, context: &str, surface: &str, p: &Pal) -> El {
    let title_el = t(title_text, title(), p.ink);
    let asks = asks(surface);
    let has_actions = !asks && ACTIONS.iter().any(|a| a.surface() == surface && !navigates(a.id));
    match form() {
        Form::Wide => {
            let r = row().key("surface-head").w_full().gap(sp::X3);
            let name = [title_el, t(context, small(), p.muted).shrink()];
            if has_actions && s.is_open("actions-more") {
                // Opened, a long set of actions takes more lines of the room beside the title,
                // not more width than the window. The title stays at the first of them.
                r.items_start()
                    .child(row().gap(sp::X3).h(hit(32.0)).center_y().shrink().children(name))
                    .child(toolbar(s, surface, p).flex_wrap().justify_end().w(0.0).min_w(240.0).grow(1.0))
            } else {
                r.center_y().children(name).child(spacer()).children(has_actions.then(|| toolbar(s, surface, p)))
            }
        }
        Form::Small | Form::Tablet => {
            let mut c = col()
                .key("surface-head")
                .w_full()
                .gap(sp::X2)
                .child(row().w_full().gap(sp::X3).center_y().child(title_el).child(t(context, small(), p.muted).shrink()));
            if has_actions {
                c = c.child(toolbar(s, surface, p).flex_wrap().w_full());
            }
            c
        }
        Form::Phone => {
            let mut top = row().key("surface-head").w_full().gap(sp::X2).center_y().child(title_el.grow(1.0).shrink());
            if !asks && ACTIONS.iter().any(|a| a.surface() == surface && Some(a.id) != primary(surface)) {
                top = top.child(
                    btn("actions-menu".into(), "Actions", Btn::Secondary, p)
                        .label("Actions")
                        .on_press(|s: &mut State| s.sheet = Some(crate::Sheet::Actions)),
                );
            }
            top
        }
    }
}

/// A state of the one activity model: its icon in its color. The word is its accessible name;
/// `status_word` shows it where it adds meaning.
pub fn status(st: Status, p: &Pal) -> El {
    let c = status_color(st, p);
    row().role("img").label(st.word()).help(st.word()).center_y().child(t(st.icon(), body(), c))
}

/// A state with its word, for a detail view.
pub fn status_word(st: Status, p: &Pal) -> El {
    let c = status_color(st, p);
    row().gap(sp::X1).center_y().child(t(st.icon(), small(), c)).child(t(st.word(), meta(), c))
}

pub fn status_color(st: Status, p: &Pal) -> Color {
    match st {
        Status::Idle => p.faint,
        Status::Working => p.accent,
        Status::Blocked => p.warn,
        Status::Done => p.ok,
        Status::Error => p.bad,
    }
}

/// A folded line: a short label and a count ("main red · 40"). Pressing it opens the rows one
/// step away, with why they were folded.
pub fn fold_line(key: &'static str, text_line: String, why: &str, open: bool, p: &Pal) -> El {
    let head = row()
        .key(key)
        .role("button")
        .label(text_line.clone())
        .help(why.to_string())
        .expanded(open)
        .focusable(true)
        .w_full()
        .h(hit(32.0))
        .px(sp::X2)
        .gap(sp::X2)
        .center_y()
        .radius(RADIUS)
        .hover(p.ink.alpha(0.04))
        .on_press(move |s: &mut State| s.toggle_open(key))
        .child(t(if open { "▾" } else { "▸" }, small(), p.faint))
        .child(t(text_line, body(), p.muted).grow(1.0).shrink());
    if open && !why.is_empty() {
        col()
            .key(format!("{key}-open"))
            .w_full()
            .child(head)
            .child(row().w_full().pl(sp::X6).pb(sp::X1).child(words(why.to_string(), small()).color(p.faint).wrap().w_full()))
    } else {
        head
    }
}

/// Something a tap away: a quiet "▸ label" line that opens `inner` under it.
pub fn more(s: &State, key: &'static str, label_text: &str, inner: impl FnOnce() -> El, p: &Pal) -> El {
    if roomy() {
        // Room to show it: plain content under a quiet heading, nothing to toggle.
        return col()
            .key(format!("{key}-more"))
            .w_full()
            .gap(sp::X2)
            .child(t(label_text, meta(), p.muted).key(format!("{key}-head")).role("heading"))
            .child(col().key(format!("{key}-body")).w_full().child(inner()));
    }
    let open = s.is_open(key);
    let head = row()
        .key(key)
        .role("button")
        .label(label_text.to_string())
        .expanded(open)
        .focusable(true)
        .w_full()
        .h(hit(32.0))
        .gap(sp::X2)
        .center_y()
        .radius(RADIUS)
        .hover(p.ink.alpha(0.04))
        .on_press(move |s: &mut State| s.toggle_open(key))
        .child(t(if open { "▾" } else { "▸" }, small(), p.faint))
        .child(t(label_text, label(), p.muted).grow(1.0).shrink());
    let c = col().key(format!("{key}-more")).w_full().gap(sp::X2).child(head);
    if open { c.child(col().key(format!("{key}-body")).w_full().child(inner())) } else { c }
}

/// One of a few ways to show the same content (a lens, a saved view): a quiet "Label: current ▸"
/// line that opens its options in place, one per line, and closes on a pick. Never a row of tabs:
/// the app has one tab list (owner, 2026-12-17).
pub fn pick_one(
    s: &State,
    key: &'static str,
    label_text: &str,
    options: &[&'static str],
    current: usize,
    pick: fn(&mut State, usize),
    p: &Pal,
) -> El {
    let open = s.is_open(key);
    let cur = options.get(current).copied().unwrap_or("");
    let head = row()
        .key(key)
        .role("button")
        .label(format!("{label_text}: {cur}"))
        .help(format!("Show by {}", options.join(", ")))
        .expanded(open)
        .focusable(true)
        .h(hit(32.0))
        .px(sp::X2)
        .gap(sp::X2)
        .center_y()
        .radius(RADIUS)
        .hover(p.ink.alpha(0.04))
        .on_press(move |s: &mut State| s.toggle_open(key))
        .child(t(if open { "▾" } else { "▸" }, small(), p.faint))
        .child(t(format!("{label_text}: {cur}"), label(), p.muted));
    if !open {
        return head;
    }
    let mut list = col().key(format!("{key}-options")).role("radiogroup").label(label_text.to_string()).w_full().pl(sp::X6).gap(1.0);
    for (i, name) in options.iter().enumerate() {
        let on = i == current;
        list = list.child(
            row()
                .key(format!("{key}-{i}"))
                .role("radio")
                .label(*name)
                .checked(on)
                .focusable(true)
                .h(hit(28.0))
                .px(sp::X2)
                .center_y()
                .radius(RADIUS)
                .fill(if on { p.sel } else { Color::TRANSPARENT })
                .hover(p.ink.alpha(0.04))
                .on_press(move |s: &mut State| {
                    pick(s, i);
                    s.toggle_open(key);
                })
                .child(t(*name, body(), if on { p.ink } else { p.muted })),
        );
    }
    col().key(format!("{key}-pick")).w_full().gap(sp::X1).child(head).child(list)
}

/// A main column and a side column. The side sits beside the main column only while the main
/// one keeps `min_main` points; otherwise it goes under it, folded behind "Details". `fill` is for
/// a main column that is a list or a diff and takes the height left; stacked, it gets a box of
/// its own.
#[allow(clippy::too_many_arguments)]
pub fn split(s: &State, key: &'static str, main: El, side: El, side_w: f32, min_main: f32, fill: bool, p: &Pal) -> El {
    if PANE.with(|x| x.get()) {
        // Beside a pane: the side goes to the pane (or the tablet's side sheet).
        SIDE.with(|x| *x.borrow_mut() = Some(col().key(format!("{key}-side")).w_full().gap(sp::X4).child(side)));
        return if fill {
            col().key(key.to_string()).w_full().h((height() * 0.6).max(320.0)).child(main)
        } else {
            col().key(key.to_string()).w_full().gap(sp::X4).child(main)
        };
    }
    let f = form();
    let cw = content_w();
    let sw = if f == Form::Wide { side_w } else { side_w.min(cw * 0.4).max(280.0) };
    let beside = match f {
        Form::Phone => false,
        Form::Tablet if width() < 900.0 && min_main >= 400.0 => false,
        _ => cw - sw - sp::X6 >= min_main,
    };
    if beside {
        let side =
            col().key(format!("{key}-side")).w(sw).gap(sp::X4).pl(sp::X6).border_sides([0.0, 0.0, 0.0, 1.0], p.line).child(side.w_full());
        if fill {
            row()
                .key(key.to_string())
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .gap(sp::X6)
                .child(col().grow(1.0).shrink().h_full().min_w(0.0).child(main))
                .child(side.h_full().min_h(0.0).scroll(ScrollSpec { stick_bottom: false }))
        } else {
            col().key(key.to_string()).w_full().grow(1.0).shrink().min_h(0.0).scroll(ScrollSpec { stick_bottom: false }).child(
                row()
                    .w_full()
                    .gap(sp::X6)
                    .items_start()
                    .child(col().grow(1.0).shrink().min_w(0.0).gap(sp::X4).pr(sp::X1).child(main))
                    .child(side),
            )
        }
    } else {
        let main = if fill { col().w_full().h((height() * 0.6).max(300.0)).child(main) } else { col().w_full().gap(sp::X4).child(main) };
        col()
            .key(key.to_string())
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .gap(sp::X4)
            .scroll(ScrollSpec { stick_bottom: false })
            .child(main)
            .child(more(s, key, "Details", || col().key(format!("{key}-side")).w_full().gap(sp::X4).child(side.w_full()), p))
    }
}

/// A box for something wider than a phone (code, a diff, a job graph): it scrolls sideways in
/// its own box, never the page.
pub fn wide(key: &str, min_w: f32, inner: El) -> El {
    if form() == Form::Wide && content_w() >= min_w {
        inner
    } else {
        row().key(format!("{key}-x")).w_full().min_h(0.0).scroll_x().child(inner.w(min_w))
    }
}

/// The one line that answers first: a few words, with the tone's dot. No box.
pub fn answer(line: impl Into<String>, tone: Tone, p: &Pal) -> El {
    row()
        .key("answer")
        .w_full()
        .py(sp::X1)
        .gap(sp::X2)
        .center_y()
        .child(dot(tone.color(p)))
        .child(words(line.into(), headline()).color(p.ink).wrap().grow(1.0).shrink())
}

/// A section: a small sentence-case heading over its rows, divided from the next by space.
pub fn section(key: &str, title_text: &str, p: &Pal) -> El {
    col().key(key.to_string()).w_full().gap(sp::X1).child(row().w_full().pt(sp::X2).pb(sp::X1).child(t(title_text, meta(), p.muted)))
}

/// A key and its value on one line.
pub fn kv(k: &str, v: impl Into<String>, p: &Pal) -> El {
    if phone() {
        return col().w_full().py(sp::X1).child(t(k, small(), p.muted)).child(words(v.into(), body()).color(p.ink).wrap().w_full());
    }
    row().w_full().h(28.0).gap(sp::X3).center_y().child(t(k, small(), p.muted).w(key_w())).child(t(v, body(), p.ink).grow(1.0).shrink())
}

/// A key and a moment's chip on one line, with words after it if any: "Waiting on you  12 min ago".
pub fn kv_when(k: &str, at: i64, after: &str, p: &Pal) -> El {
    let mut v = row().gap(sp::X2).center_y().child(when(at, p));
    if !after.is_empty() {
        v = v.child(t(after, body(), p.ink).shrink());
    }
    if phone() {
        return col().w_full().py(sp::X1).gap(sp::X1).child(t(k, small(), p.muted)).child(v);
    }
    row().w_full().h(28.0).gap(sp::X3).center_y().child(t(k, small(), p.muted).w(key_w())).child(v.grow(1.0).shrink())
}

/// The width of a key column.
fn key_w() -> f32 {
    if form() == Form::Wide { 160.0 } else { 128.0 }
}

/// What an agent wrote: a tint of its own, naming the agent and the grant it acted under.
pub fn agent_text(agent: &str, grant: &str, body_text: &str, p: &Pal) -> El {
    col()
        .w_full()
        .py(sp::X2)
        .px(sp::X3)
        .gap(sp::X1)
        .radius(RADIUS)
        .fill(p.agent_bg)
        .child(
            row()
                .gap(sp::X2)
                .center_y()
                .w_full()
                .child(t("Agent", meta(), p.agent))
                .child(t(agent, meta(), p.agent).shrink())
                .child(t(format!("under {grant}"), small(), p.muted).shrink()),
        )
        .child(words(body_text.to_string(), body()).color(p.ink).wrap().w_full())
}

/// What mek computed itself: facts, apart from anyone's claims.
pub fn facts(title_text: &str, rows: &[(&str, String)], p: &Pal) -> El {
    facts_el(title_text, rows.iter().map(|(k, v)| (*k, Fact::Words(v.clone()))).collect(), p)
}

/// The value of one fact: words, or a moment's chip with words after it.
pub enum Fact {
    Words(String),
    At(i64, String),
}

impl From<String> for Fact {
    fn from(s: String) -> Self {
        Fact::Words(s)
    }
}

impl From<&str> for Fact {
    fn from(s: &str) -> Self {
        Fact::Words(s.to_string())
    }
}

/// `facts`, where a value may be a moment.
pub fn facts_el(title_text: &str, rows: Vec<(&str, Fact)>, p: &Pal) -> El {
    let mut c =
        col().w_full().py(sp::X2).px(sp::X3).gap(sp::X1).radius(RADIUS).fill(p.fact_bg).child(
            row().gap(sp::X2).center_y().child(t("Computed by mek", meta(), p.fact)).child(t(title_text, small(), p.muted).shrink()),
        );
    for (k, v) in rows {
        let value = match v {
            Fact::Words(v) if phone() => words(v, body()).color(p.ink).wrap().w_full(),
            Fact::Words(v) => t(v, body(), p.ink).grow(1.0).shrink(),
            Fact::At(at, after) => {
                let mut r = row().gap(sp::X2).center_y().min_w(0.0).child(when(at, p));
                if !after.is_empty() {
                    r = r.child(t(after, body(), p.ink).shrink());
                }
                r.grow(1.0).shrink()
            }
        };
        c = c.child(if phone() {
            col().w_full().py(sp::X1).gap(sp::X1).child(t(k, small(), p.muted)).child(value)
        } else {
            row().w_full().h(28.0).gap(sp::X3).center_y().child(t(k, small(), p.muted).w(key_w())).child(value)
        });
    }
    c
}

/// A person's claim, labeled as theirs.
pub fn claim(author: &str, body_text: &str, p: &Pal) -> El {
    col().w_full().gap(sp::X1).child(t(author, meta(), p.muted)).child(para(body_text, p.ink))
}

/// `claim`, with when it was written.
pub fn claim_at(author: &str, at: i64, body_text: &str, p: &Pal) -> El {
    col().w_full().gap(sp::X1).child(with_when(author, at, meta(), p.muted, p)).child(para(body_text, p.ink))
}

/// A stranger's words: shown as untrusted, and never sent to an agent.
pub fn untrusted(from: &str, body_text: &str, p: &Pal) -> El {
    col()
        .w_full()
        .py(sp::X2)
        .px(sp::X3)
        .gap(sp::X1)
        .radius(RADIUS)
        .fill(p.stranger_bg)
        .border(1.0, p.stranger.alpha(0.6))
        .border_dash(4.0, 3.0)
        .help("never sent to an agent")
        .child(row().gap(sp::X2).center_y().w_full().child(t("Untrusted", meta(), p.stranger)).child(t(from, small(), p.stranger).shrink()))
        .child(para(body_text, p.ink))
}

/// The saved view the pane being drawn shows (a pin of `mek_ux::nav::VIEWS`), under its surface's
/// question: its name, the command that lists the same, and "Show all", which drops the filter.
pub fn saved_line(s: &State, reads: (&str, &str), p: &Pal) -> Option<El> {
    let v = s.saved()?;
    Some(
        row()
            .key("saved-view")
            .w_full()
            .gap(sp::X2)
            .center_y()
            .flex_wrap()
            .child(t(v.title, strong(), p.ink))
            .child(t(v.cli(reads), mono(), p.fact).shrink())
            .child(spacer())
            .child(btn("saved-clear".into(), "Show all", Btn::Secondary, p).label("Show all").on_press(|s: &mut State| s.saved = None)),
    )
}

/// A thin meter: `frac` of the width filled. Flat color, no gradient.
pub fn meter(key: &str, frac: f32, c: Color, p: &Pal) -> El {
    let frac = frac.clamp(0.0, 1.0);
    row()
        .key(key.to_string())
        .w_full()
        .h(6.0)
        .radius(3.0)
        .fill(p.line)
        .child(el().h(6.0).radius(3.0).fill(c).grow(frac.max(0.0001)))
        .child(el().h(6.0).grow((1.0 - frac).max(0.0001)))
}

/// A number as a sparkline shows it on hover: no trailing zeros.
pub fn num(v: f32) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The height of a sparkline.
pub const SPARK_H: f32 = 16.0;

/// A trend, small and inline, with no axes: one bar per value, scaled to the largest. Each bar
/// gives its exact value on hover or focus; the whole gives the latest as its accessible name.
pub fn sparkline(values: &[f32], c: Color) -> El {
    let max = values.iter().copied().fold(0.0_f32, f32::max).max(f32::EPSILON);
    let last = values.last().copied().unwrap_or(0.0);
    let mut r = row()
        .role("img")
        .label(format!("trend of {}, latest {}", values.len(), num(last)))
        .help(format!("latest {}", num(last)))
        .h(SPARK_H)
        .gap(1.0)
        .items_end()
        .test_id("sparkline");
    for (i, v) in values.iter().enumerate() {
        let h = (v / max * SPARK_H).clamp(1.0, SPARK_H);
        let shade = if i + 1 == values.len() { c } else { c.alpha(0.55) };
        r = r.child(el().w(3.0).h(h).fill(shade).help(num(*v)));
    }
    r
}

/// The test id of a list row, so the tests can count what a screen shows.
pub const ROW_ID: &str = "row";

/// A table row of fixed-width cells; a width of 0 grows. On a phone, a stacked row: the growing
/// cell (or the first) as a title line, and at most two short cells as a meta line.
pub fn cells(cols: &[(f32, El)]) -> El {
    if phone() {
        let title_at = cols.iter().position(|(w, _)| *w == 0.0).unwrap_or(0);
        let mut meta_line = row().w_full().gap(sp::X2).center_y().min_h(0.0);
        for (_, c) in cols.iter().cloned().enumerate().filter(|(n, _)| *n != title_at).map(|(_, c)| c).take(2) {
            meta_line = meta_line.child(c.shrink());
        }
        let head = cols.get(title_at).map(|(_, c)| c.clone()).unwrap_or_else(el);
        return col().test_id(ROW_ID).w_full().py(sp::X2).gap(sp::X1).child(row().w_full().child(head.grow(1.0).shrink())).child(meta_line);
    }
    let mut r = row().test_id(ROW_ID).w_full().h(32.0).gap(sp::X3).center_y();
    for (w, c) in cols.iter().cloned() {
        r = r.child(if w == 0.0 { c.grow(1.0).shrink() } else { row().w(w).center_y().child(c.shrink()) });
    }
    r
}

/// A clickable row that selects item `i` of the current surface.
pub fn select_row(key: String, i: usize, selected: bool, p: &Pal, inner: El) -> El {
    row()
        .key(key)
        .test_id(ROW_ID)
        .w_full()
        .px(sp::X2)
        .center_y()
        .role("option")
        .a11y_selected(selected)
        .radius(RADIUS)
        .fill(if selected { p.sel } else { Color::TRANSPARENT })
        .hover(p.ink.alpha(0.04))
        .on_press(move |s: &mut State| s.select(i))
        .child(inner.grow(1.0).shrink())
}

/// A toggle for a view option (an overlay, a lens): chrome, not an action.
pub fn toggle(key: &str, label_text: &str, on: bool, p: &Pal, f: fn(&mut State)) -> El {
    row()
        .key(key.to_string())
        .role("switch")
        .label(label_text.to_string())
        .checked(on)
        .focusable(true)
        .h(hit(28.0))
        .px(sp::X2)
        .gap(sp::X2)
        .center_y()
        .radius(RADIUS)
        .fill(if on { p.sel } else { Color::TRANSPARENT })
        .on_press(move |s: &mut State| f(s))
        .child(t(label_text, label(), if on { p.ink } else { p.muted }))
}

/// The key that opens what is behind surface `chunk`'s question.
pub fn deeper_key(chunk: &str) -> &'static str {
    match chunk {
        "inbox" => "inbox-deeper",
        "repo" => "repo-deeper",
        "code" => "code-deeper",
        "search" => "search-deeper",
        "change" => "change-deeper",
        "review" => "review-deeper",
        "ci" => "ci-deeper",
        "queue" => "queue-deeper",
        "pipeline" => "pipeline-deeper",
        "issues" => "issues-deeper",
        "security" => "security-deeper",
        "billing" => "billing-deeper",
        "settings" => "settings-deeper",
        _ => "deeper",
    }
}

/// The choices a desktop or tablet shows before the fold.
pub const FIRST_CHOICES: usize = 3;

/// The fold over a surface's choices past the first three: one per surface, so opening it on one
/// leaves another's closed.
pub fn choices_more_key(chunk: &str) -> &'static str {
    match chunk {
        "inbox" => "inbox-choices-more",
        "repo" => "repo-choices-more",
        "code" => "code-choices-more",
        "search" => "search-choices-more",
        "change" => "change-choices-more",
        "review" => "review-choices-more",
        "ci" => "ci-choices-more",
        "queue" => "queue-choices-more",
        "pipeline" => "pipeline-choices-more",
        "issues" => "issues-choices-more",
        "security" => "security-choices-more",
        "billing" => "billing-choices-more",
        "settings" => "settings-choices-more",
        _ => "choices-more",
    }
}

/// A thin mark beside a line of code, in a diff's gutter: who wrote the line, or whether a test ran
/// it. A transparent one keeps the column.
pub fn gutter_mark(c: Color, help: &str) -> El {
    let r = row().w(12.0).h(20.0).justify_center().center_y().child(row().w(3.0).h(16.0).fill(c));
    if help.is_empty() { r } else { r.help(help.to_string()) }
}

/// A screen's first view: its one question, an optional sparkline or status under it, and the one
/// filled button that opens the choices. Tapping the question goes one level deeper, into
/// `deeper`: everything else, built only when opened.
pub fn ask(s: &State, chunk: &str, under: Option<El>, deeper: impl FnOnce() -> El, p: &Pal) -> El {
    ask_q(s, chunk, crate::choices::question(chunk), under, deeper, p)
}

/// The readable width of the center column, and the right pane's width by form: at least
/// its form's width, and whatever the center leaves, up to `PANE_MAX`. Past that, the two sit
/// together in the middle.
pub const CENTER_MAX: f32 = 720.0;
pub const PANE_MAX: f32 = 560.0;
pub fn pane_w(f: Form) -> f32 {
    let least = match f {
        Form::Wide => 380.0,
        Form::Small => 300.0,
        _ => return 0.0,
    };
    (content_w() - CENTER_MAX - sp::X8).clamp(least, PANE_MAX)
}

thread_local! {
    /// Set while `ask_q` builds a surface's body beside a pane: `split` then hands its side column
    /// here instead of laying it out, and `ask_q` puts it in the right pane or the side sheet.
    static PANE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SIDE: std::cell::RefCell<Option<El>> = const { std::cell::RefCell::new(None) };
}

/// `ask` with a question the surface worked out from live state.
///
/// Phone: one column; the question, and a filled button that opens the choices as a sheet;
/// tapping the question goes deeper. Tablet: the center column with the cards inline in two
/// columns and the body under them; selecting a row opens its detail as a side sheet. Desktop:
/// the center column, capped at a readable width, and a right pane that previews the focused
/// card's evidence and the selected item's detail.
pub fn ask_q(s: &State, chunk: &str, q: Option<crate::choices::Question>, under: Option<El>, deeper: impl FnOnce() -> El, p: &Pal) -> El {
    let f = form();
    if f == Form::Phone {
        return ask_phone(s, chunk, q, under, deeper, p);
    }
    let key = deeper_key(chunk);
    let text_line = q.as_ref().map_or(String::new(), |q| q.text.clone());
    let tone = question_tone(q.as_ref(), p);
    PANE.with(|x| x.set(true));
    let body = deeper();
    PANE.with(|x| x.set(false));
    let side = SIDE.with(|x| x.borrow_mut().take());
    let mut center =
        col().key(format!("{chunk}-ask")).w_full().max_w(CENTER_MAX).grow(1.0).shrink().min_w(0.0).min_h(0.0).gap(sp::X4).child(
            row()
                .key("answer")
                .role("heading")
                .label(text_line.clone())
                .w_full()
                .gap(sp::X2)
                .center_y()
                .child(dot(tone))
                .child(words(text_line, headline()).color(p.ink).wrap().grow(1.0).shrink()),
        );
    if let Some(u) = under {
        center = center.child(u);
    }
    let cards = q.as_ref().map_or(&[][..], |q| &q.choices[..]);
    if !cards.is_empty() {
        let two = f == Form::Tablet;
        // At most three before a fold (owner, 2026-12-17): the rest, a click away, in place.
        let more_key = choices_more_key(chunk);
        let open = s.is_open(more_key);
        let shown = if open { cards.len() } else { cards.len().min(FIRST_CHOICES) };
        let mut grid = row().key("choices").w_full().gap(sp::X3).flex_wrap().items_start();
        for (i, c) in cards.iter().enumerate().take(shown) {
            let card = crate::choice_card(i, c, i == 0, p);
            grid = grid.child(if two { card.w(((content_w().min(CENTER_MAX) - sp::X3) / 2.0).max(200.0)) } else { card });
        }
        center = center.child(grid);
        if cards.len() > FIRST_CHOICES {
            let rest = cards.len() - FIRST_CHOICES;
            let line = format!("{rest} more {}", if rest == 1 { "choice" } else { "choices" });
            center = center.child(fold_line(more_key, line, "Three come first; the rest change less, or wait.", open, p));
        }
    }
    center = center.child(col().key(format!("{key}-body")).w_full().grow(1.0).shrink().min_h(0.0).gap(sp::X4).child(body));
    match f {
        Form::Tablet => {
            let mut c = col()
                .key(format!("{chunk}-frame"))
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .child(center.scroll(ScrollSpec { stick_bottom: false }));
            if s.detail_open()
                && let Some(side) = side
            {
                c = c.child(side_sheet(side, p));
            }
            c
        }
        _ => {
            let mut pane = col()
                .key("detail-pane")
                .role("complementary")
                .label("Detail")
                .w(pane_w(f))
                .h_full()
                .min_h(0.0)
                .padding(sp::X4)
                .gap(sp::X4)
                .radius(RADIUS)
                .fill(p.ink.alpha(0.025))
                .scroll(ScrollSpec { stick_bottom: false });
            if !cards.is_empty() {
                // Only a card on screen is previewed: a preview past the fold falls back to the first.
                let on_screen = if s.is_open(choices_more_key(chunk)) { cards.len() } else { cards.len().min(FIRST_CHOICES) };
                let i = s.preview().filter(|i| *i < on_screen).unwrap_or(0);
                pane = pane.child(crate::evidence_view(&cards[i], false, p));
            }
            if let Some(side) = side {
                pane = pane.child(side.w_full());
            }
            row()
                .key(format!("{chunk}-frame"))
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .gap(sp::X8)
                .items_start()
                .justify_center()
                .child(center.h_full().scroll(ScrollSpec { stick_bottom: false }))
                .child(pane)
        }
    }
}

/// A tablet's detail: a sheet over the right half, closed by its button or the scrim. In a pane
/// that shares the window it stays inside the pane and is no modal: each pane keeps its own
/// detail, and the window has at most one modal side sheet (the lone pane's).
fn side_sheet(side: El, p: &Pal) -> El {
    let shared = drawing().is_some_and(|d| d.size.is_some());
    let w = if shared { (width() * 0.6).min(width()) } else { (width() * 0.5).max(320.0) };
    let sheet = col()
        .key("detail-sheet")
        .role(if shared { "complementary" } else { "dialog" })
        .label("Detail")
        .w(w)
        .h_full()
        .padding(if shared { sp::X4 } else { sp::X6 })
        .gap(sp::X4)
        .fill(p.bg)
        .border_sides([0.0, 0.0, 0.0, 1.0], p.line)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(
            btn("detail-close".into(), "Close", Btn::Secondary, p)
                .label("Close the detail")
                .on_press(|s: &mut State| s.detail_open = false),
        )
        .child(side.w_full());
    if shared {
        return row().key("detail-inset").absolute(0.0, 0.0).w_full().h_full().justify_end().child(sheet);
    }
    row()
        .key("detail-scrim")
        .absolute(0.0, 0.0)
        .w(width())
        .h(height())
        .justify_end()
        .fill(p.ink.alpha(0.12))
        .child(sheet.modal(true, |s: &mut State| s.detail_open = false))
}

fn question_tone(q: Option<&crate::choices::Question>, p: &Pal) -> Color {
    match q {
        Some(q) if q.alarm => p.bad,
        Some(q) if !q.choices.is_empty() || q.waits => p.warn,
        _ => p.ok,
    }
}

/// The phone's first view: the question, which goes deeper when tapped, and the filled button that
/// opens the choices as a sheet.
fn ask_phone(s: &State, chunk: &str, q: Option<crate::choices::Question>, under: Option<El>, deeper: impl FnOnce() -> El, p: &Pal) -> El {
    let key = deeper_key(chunk);
    let open = s.is_open(key);
    let text_line = q.as_ref().map_or(String::new(), |q| q.text.clone());
    let tone = question_tone(q.as_ref(), p);
    let mut c = col().key(format!("{chunk}-ask")).w_full().grow(1.0).shrink().min_h(0.0).gap(sp::X4).child(
        row()
            .key("answer")
            .role("button")
            .label(text_line.clone())
            .help(if open { "Back to the question" } else { "Go deeper" })
            .expanded(open)
            .focusable(true)
            .w_full()
            .min_h(hit(32.0))
            .gap(sp::X2)
            .center_y()
            .radius(RADIUS)
            .hover(p.ink.alpha(0.04))
            .on_press(move |s: &mut State| s.toggle_open(key))
            .child(dot(tone))
            .child(words(text_line, headline()).color(p.ink).wrap().grow(1.0).shrink())
            .child(t(if open { "▾" } else { "›" }, body(), p.faint)),
    );
    if let Some(u) = under {
        c = c.child(u);
    }
    if let Some(q) = q.filter(|q| !q.choices.is_empty()) {
        c = c.child(
            btn("decide".into(), q.verb, Btn::Primary, p)
                .justify_center()
                .label(format!("{}: {} choices", q.verb, q.choices.len()))
                .help("Opens the choices, each with its evidence")
                .on_press(|s: &mut State| {
                    s.evidence = None;
                    s.sheet = Some(crate::Sheet::Choices);
                }),
        );
    }
    if open { c.child(col().key(format!("{key}-body")).w_full().grow(1.0).shrink().min_h(0.0).gap(sp::X4).child(deeper())) } else { c }
}

/// A first-use hint: one line on a concept, shown until dismissed, then never again.
pub fn hint(s: &State, concept: &'static str, line: &str, p: &Pal) -> Option<El> {
    if s.hints_seen.contains(&concept) {
        return None;
    }
    Some(
        row()
            .key(format!("hint-{concept}"))
            .role("note")
            .w_full()
            .min_h(hit(32.0))
            .px(sp::X3)
            .gap(sp::X2)
            .center_y()
            .radius(RADIUS)
            .fill(p.sel)
            .child(words(line.to_string(), small()).color(p.ink).wrap().grow(1.0).shrink())
            .child(
                row()
                    .key(format!("hint-{concept}-ok"))
                    .role("button")
                    .label("Dismiss hint")
                    .help("Dismiss hint")
                    .focusable(true)
                    .h(hit(28.0))
                    .px(sp::X2)
                    .center_y()
                    .radius(RADIUS)
                    .hover(p.ink.alpha(0.06))
                    .on_press(move |s: &mut State| s.dismiss_hint(concept))
                    .child(t("Got it", label(), p.accent)),
            ),
    )
}

/// An empty list that teaches: one line, and the way on as a link.
pub fn empty(key: &str, line: &str, way: &str, p: &Pal, f: fn(&mut State)) -> El {
    col().key(key.to_string()).w_full().py(sp::X6).gap(sp::X3).items_start().child(t(line, headline(), p.muted)).child(
        row()
            .key(format!("{key}-go"))
            .role("link")
            .label(way.to_string())
            .focusable(true)
            .h(hit(28.0))
            .center_y()
            .radius(RADIUS)
            .hover(p.ink.alpha(0.05))
            .on_press(move |s: &mut State| f(s))
            .child(t(format!("{way} ›"), label(), p.accent)),
    )
}

/// A long list: only the rows on screen are built (`virtual_rows`), inside its own scroll view.
///
/// Rune builds those rows after the view, while it measures, when no pane is being drawn: each
/// row is built as the pane that built the list (`drawing_pane`), so it reads that pane's view
/// and width, not the focused pane's or the window's.
pub fn vlist<K, B>(key: &str, count: usize, row_h_desk: f32, row_key: K, build: B) -> El
where
    K: for<'a> Fn(&'a State, usize) -> std::borrow::Cow<'a, str> + 'static,
    B: Fn(&State, usize) -> El + 'static,
{
    // A `Copy` of three words, taken once per list build: no allocation.
    let d = drawing();
    let build = move |s: &State, i: usize| match d {
        Some(d) => drawing_pane(d, || build(s, i)),
        None => build(s, i),
    };
    col()
        .key(key.to_string())
        .role("listbox")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .scroll(rune::ScrollSpec { stick_bottom: false })
        .child(col().key(format!("{key}-rows")).w_full().growth(rune::GrowthSpec::default()).virtual_rows(
            count,
            row_h(row_h_desk),
            row_key,
            build,
        ))
}

/// Keys for folded lines, so each can be opened on its own.
pub const FOLD_KEYS: &[&str] = &["fold-a", "fold-b", "fold-c", "fold-d", "fold-e", "fold-f", "fold-g", "fold-h"];

/// A list folded to what needs action: its decisions as rows, the rest as one line per group,
/// "<group> · N", each opening its rows (virtual, in a box of their own).
pub fn folded_list(
    s: &State,
    key: &'static str,
    f: &crate::fold::Folded,
    row_h_desk: f32,
    build: fn(usize, bool, Pal) -> El,
    p: &Pal,
) -> El {
    let sel = s.selected();
    let mut c = col().key(key).role("listbox").w_full().gap(sp::X1);
    for &i in &f.shown {
        c = c.child(build(i, i == sel, *p));
    }
    let mut lines: Vec<(String, &'static str, Vec<usize>)> = Vec::new();
    if !f.over.is_empty() {
        lines.push((crate::fold::more_line(f.over.len()), "they rank below the ones above", f.over.clone()));
    }
    for g in &f.groups {
        lines.push((format!("{} · {}", g.group, g.members.len()), g.why, g.members.clone()));
    }
    for ((line, why, members), fk) in lines.into_iter().zip(FOLD_KEYS) {
        let open = s.is_open(fk);
        c = c.child(fold_line(fk, line, why, open, p));
        if open {
            let n = members.len();
            let h = row_h(row_h_desk);
            let dark = p.dark;
            let ph = phone();
            c = c.child(col().w_full().h((n.min(10) as f32) * h + 2.0).child(vlist(
                &format!("{key}-{fk}"),
                n,
                row_h_desk,
                {
                    let members = members.clone();
                    move |_s: &State, j| format!("{fk}-{}", members[j]).into()
                },
                move |s: &State, j| {
                    let i = members[j];
                    let on = s.selected() == i;
                    rune::memo(format!("{fk}-row-{i}"), (on, dark, ph), move || build(i, on, pal(dark)))
                },
            )));
        }
    }
    c
}

/// A row that leads somewhere: one click, tap or Enter opens it (the caller's `on_press`).
/// Pointing at it or focusing it only previews it, in the detail pane.
pub fn link_row(key: String, i: usize, selected: bool, p: &Pal, inner: El) -> El {
    // The pane this row is drawn in: pointing at a row in a pane without the focus previews it
    // there, not in the focused one.
    let pane = drawing().map(|d| d.id);
    row()
        .key(key)
        .test_id(ROW_ID)
        .w_full()
        .px(sp::X2)
        .center_y()
        .role("link")
        .focusable(true)
        .radius(RADIUS)
        .fill(if selected { p.sel } else { Color::TRANSPARENT })
        .hover(p.ink.alpha(0.05))
        .on_hover_change(move |s: &mut State, on: bool, _tx: &mut Tx| {
            if on {
                s.peek_at(pane, i);
            }
        })
        .chain_on_focus_within_change(move |s: &mut State, on: bool, _tx: &mut Tx| {
            if on {
                s.peek_at(pane, i);
            }
        })
        .child(inner.grow(1.0).shrink())
        .child(if phone() { t("›", body(), p.faint) } else { el() })
}

/// Where row `i` of a list leads.
pub type Go = fn(&mut State, usize, &mut Tx);

/// A ranked list: what fits shows (`budget`), the rest behind "N more" at the bottom, which opens
/// in place. Row `i` is keyed `{key}-{i}`. With `go`, a row opens its destination on one click
/// and only previews on hover or focus; without, a row selects (its detail is beside it).
pub fn rows(s: &State, key: &'static str, fold_key: &'static str, items: Vec<El>, why: &str, p: &Pal) -> El {
    rows_to(s, key, fold_key, items, why, None, p)
}

/// `rows`, where each row opens somewhere.
pub fn rows_to(s: &State, key: &'static str, fold_key: &'static str, items: Vec<El>, why: &str, go: Option<Go>, p: &Pal) -> El {
    let n = items.len();
    let shown = budget(n);
    let open = s.is_open(fold_key);
    let sel = s.selected();
    let mut c = col().key(key).role(if go.is_some() { "list" } else { "listbox" }).w_full().gap(sp::X1);
    let one = |i: usize, inner: El| match go {
        Some(go) => link_row(format!("{key}-{i}"), i, i == sel, p, inner).on_press(move |s: &mut State, tx: &mut Tx| go(s, i, tx)),
        None => select_row(format!("{key}-{i}"), i, i == sel, p, inner),
    };
    let mut items = items.into_iter().enumerate();
    for (i, inner) in items.by_ref().take(shown) {
        c = c.child(one(i, inner));
    }
    if n > shown {
        c = c.child(fold_line(fold_key, crate::fold::more_line(n - shown), why, open, p));
        if open {
            for (i, inner) in items {
                c = c.child(one(i, inner));
            }
        }
    }
    c
}

/// A short sample trend for a name: the same name, the same line.
pub fn sample_trend(name: &str, len: usize) -> Vec<f32> {
    let mut h: u32 = name.bytes().fold(2166136261, |h, b| (h ^ u32::from(b)).wrapping_mul(16777619));
    (0..len)
        .map(|_| {
            h ^= h << 13;
            h ^= h >> 17;
            h ^= h << 5;
            0.4 + (h % 600) as f32 / 1000.0
        })
        .collect()
}
