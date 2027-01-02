// `deny`, not `forbid`: `#[rune::split]` emits `#[allow(unsafe_code)]` on its generated shim, and
// that is the only unsafe code in this crate.
#![deny(unsafe_code)]

//! mek's app, for the web and the desktop, built with Rune.
//!
//! The shell (navigation, the command palette, the keymap, routing and the toast) is all that
//! loads first. Each surface of [`mek_ux::SURFACES`] is a split chunk of its own
//! ([`surfaces`]), loaded the first time it opens and prefetched while the browser is idle. Every
//! button, key and palette row dispatches an action id of [`mek_ux::ACTIONS`]; until the backend
//! serves them, its handler only says which `mek` command would run.
//!
//! Those surfaces show sample data. On the web the app opens on [`real`] instead, which shows the
//! server's repositories, runs, jobs and logs; the sample surfaces are at `/app/?sample`.

pub mod account;
pub mod activity;
pub mod choices;
pub mod delight;
pub mod first_frame;
pub mod fold;
pub mod live;
pub mod marks;
pub mod org;
pub mod panes;
pub mod real;
pub mod session;
pub mod surfaces;
pub mod twin;
pub mod ui;
pub mod welcome;

use mek_ux::{ACTIONS, SURFACES, Scope, TABS};
use rune::lazy::{LazyError, LazyState, LazyView};
use rune::split::{SplitError, SplitSlot, slot};
use rune::{
    Align, App, AppSpec, Cx, El, Key, KeyEvent, Keymap, Mods, ScrollSpec, TextEdit, TextStyle, Tx, Waker, col, el, row, text_input,
};

use panes::{Dir, Node, PaneId};
use surfaces::Surface;
use ui::{Form, Pal, Tone, pal, t};

/// Where the app is served on the web: every route is under it.
pub const BASE: &str = "/app";

/// The sample tenant, until the backend is served.
pub const TENANT: &str = "northwind";
/// The sample repositories.
pub const REPOS: &[&str] = &["ledger", "gateway", "site"];

/// The top bar's repository tabs: the current one and the most recent others.
pub const RECENT: usize = 3;

/// The palette's own action: open it. Not a mek operation, so not in `ACTIONS`.
pub const PALETTE: &str = "app.palette";

/// What arranges the panes. They change only what this window shows, so they are the app's own
/// actions, like [`PALETTE`]: in the palette and the keymap, never in `ACTIONS`, which holds what
/// is also a `mek` command and an MCP tool (mek-ux's parity rule).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneAction {
    pub id: &'static str,
    pub label: &'static str,
    /// In Rune's keymap syntax.
    pub key: &'static str,
    /// The same under the pane prefix, where `key` is one stroke: a browser tab keeps Cmd-W for
    /// itself, so the prefix still closes a pane there.
    pub chord: Option<&'static str>,
}

/// The pane keys (owner, 2026-12-18): Cmd-D splits right, Shift-Cmd-D splits down and Cmd-W
/// closes the focused pane, as in a terminal, with Ctrl off macOS. The rest are one prefix,
/// Cmd-\ (Ctrl-\ off macOS), then a plain key, so none is a browser's or a desktop's. Each of the
/// three also has its chord under the prefix: a browser tab never hands Cmd-W to the page.
pub const PANE_PREFIX: &str = "mod+backslash";

pub const PANE_ACTIONS: &[PaneAction] = &[
    PaneAction { id: "app.pane.split-right", label: "Split right", key: "mod+d", chord: Some("mod+backslash right") },
    PaneAction { id: "app.pane.split-down", label: "Split down", key: "mod+shift+d", chord: Some("mod+backslash down") },
    PaneAction { id: "app.pane.maximize", label: "Maximize or restore the pane", key: "mod+backslash f", chord: None },
    PaneAction { id: "app.pane.close", label: "Close the pane", key: "mod+w", chord: Some("mod+backslash x") },
    PaneAction { id: "app.pane.next", label: "Next pane", key: "mod+backslash n", chord: None },
    PaneAction { id: "app.pane.previous", label: "Previous pane", key: "mod+backslash p", chord: None },
];

/// What Cmd-W dispatches: `app.pane.close`, or on the last pane closing the window.
pub const CLOSE_OR_WINDOW: &str = "app.pane.close-or-window";

/// Runs pane action `id` on the focused pane.
fn pane_action(s: &mut State, id: &str, tx: &mut Tx) -> bool {
    match id {
        "app.pane.split-right" => s.split(Dir::Right, tx),
        "app.pane.split-down" => s.split(Dir::Down, tx),
        "app.pane.maximize" => {
            s.panes.toggle_max();
        }
        // Cmd-W: the focused pane, or the window when it is the last (owner, 2026-12-18). Only
        // the key does this; the palette, the header and the chord close a pane and never the
        // window. On the web the window is the page: closing it would stop the app and leave a
        // blank canvas, and the browser closes its own tab on Cmd-W.
        CLOSE_OR_WINDOW if s.panes.len() == 1 => {
            if !cfg!(target_arch = "wasm32") {
                #[cfg(test)]
                {
                    s.window_closed = true;
                }
                tx.close_window();
            }
        }
        "app.pane.close" | CLOSE_OR_WINDOW => {
            let id = s.panes.focus();
            s.close_pane(id, tx);
        }
        "app.pane.next" => s.cycle_pane(true, tx),
        "app.pane.previous" => s.cycle_pane(false, tx),
        _ => return false,
    }
    true
}

/// Where the one tab list sits from a tablet up, chosen per person (owner, 2026-12-18): a
/// sidebar on the left, or a row at the top. Never both. A phone's is always a row at the top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabPlace {
    Side,
    Top,
}

/// The app's own action that moves the tab list. Like [`PALETTE`] and the panes, it changes only
/// what this window shows, so it is no `mek` command and not in `ACTIONS`.
pub const TABS_PLACE: &str = "app.tabs.place";

/// The app's own action that opens "Customize navigation": the preset and the pins. Like
/// [`TABS_PLACE`], it changes only what this person's tab list shows, so it is no `mek` command.
pub const NAV_CUSTOMIZE: &str = "app.nav.customize";

impl TabPlace {
    /// The other place, which the action moves the tab list to.
    pub fn other(self) -> Self {
        match self {
            Self::Side => Self::Top,
            Self::Top => Self::Side,
        }
    }

    /// What the action says it does from here.
    pub fn action_label(self) -> &'static str {
        match self {
            Self::Side => "Move the tabs to the top",
            Self::Top => "Move the tabs to the left",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    System,
    Light,
    Dark,
}

/// The command palette while it is open.
pub struct Palette {
    pub query: TextEdit,
    pub sel: usize,
}

/// A sheet over the bottom of a phone's screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sheet {
    /// The current surface's actions, past the primary one.
    Actions,
    /// You: your surfaces the bottom bar has no room for, the theme, and the menu.
    More,
    /// The current question's choices, as cards: on a phone a sheet, elsewhere a modal.
    Choices,
    /// The repository switcher: the org's directories as a tree, or a type-to-find field.
    Repos,
    /// What to create: an issue, a change, a repository.
    Create,
    /// Customize navigation: start from a persona's preset, then pin, unpin and reorder.
    Nav,
    /// Your sessions: the windows kept on your account ([`account`]).
    Sessions,
}

/// How a person moves between repositories, set per person: by the org's directories, or by
/// search alone (no tree, recent repositories), even where the org uses directories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoNav {
    ByDirectory,
    SearchOnly,
}

/// A route of the app: a surface and the values in its path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub surface: usize,
    pub level: Scope,
    pub owner: String,
    pub dir: String,
    pub repo: String,
    pub number: u32,
}

/// What a pane shows past its route: the rows selected, the lens, the folds open. Each pane
/// has its own, so two panes compare; a split copies it, and the two diverge from there.
#[derive(Clone, Debug, PartialEq)]
pub struct ViewState {
    pub sel: Vec<usize>,
    pub scope: usize,
    pub lens: usize,
    pub overlays: [bool; 4],
    pub detail_open: bool,
    pub preview: Option<usize>,
    pub repo_view: usize,
    pub open: Vec<&'static str>,
    pub saved: Option<&'static mek_ux::nav::View>,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            sel: vec![0; SURFACES.len()],
            scope: 3,
            lens: 0,
            overlays: [true; 4],
            detail_open: false,
            preview: None,
            repo_view: 0,
            open: Vec::new(),
            saved: None,
        }
    }
}

/// A pane's view: where it is, and how it shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct PaneView {
    pub route: Route,
    pub view: ViewState,
}

pub struct State {
    /// The panes and the view each shows. The focused pane's view is the fields below (`surface`
    /// to `number`, and `sel` to `open`), which every handler reads and writes; the layout keeps
    /// the others'. Views read them through `level`, `selected`, `is_open` and the like, which
    /// answer for the pane being drawn.
    pub panes: panes::Layout<PaneView>,
    /// Whether the phone's tab row shows every tab, past its first few.
    pub tabs_more: bool,
    /// Whether a tablet's or small desktop's tab row on top shows your tabs, past its scope's.
    pub yours_open: bool,
    /// What the tab list pins: a persona's preset, or the person's own list (`mek_ux::nav`).
    pub pins: mek_ux::nav::Pins,
    /// Whether the sidebar's "More" is open, past the pins.
    pub nav_more: bool,
    /// The saved view the focused pane's surface shows, if one (`mek_ux::nav::VIEWS`).
    pub saved: Option<&'static mek_ux::nav::View>,
    /// Every address set, and whether it was pushed (`true`) or replaced: what Back walks.
    #[cfg(test)]
    pub urls: Vec<(bool, String)>,
    /// Whether the last pane's close asked for the window to close.
    #[cfg(test)]
    pub window_closed: bool,
    /// The pane under the pointer: its header shows its buttons, as the focused one's does.
    pub pane_hover: Option<PaneId>,
    /// Index into `SURFACES` of the focused pane's surface.
    pub surface: usize,
    /// The scope it is shown at: you, the org, a directory, a repository or a change.
    pub level: Scope,
    pub owner: String,
    /// The directory, at directory scope.
    pub dir: String,
    pub repo: String,
    pub number: u32,
    /// One split slot per surface, in `SURFACES` order.
    pub slots: Vec<SplitSlot<Surface>>,
    pub theme: ThemeMode,
    /// Where the tab list sits from a tablet up.
    pub tab_place: TabPlace,
    /// What this person calls a proposed change; `None` until they pick ([`welcome`]).
    pub term: Option<mek_ux::term::Term>,
    /// The question after sign-up is showing ([`welcome::view`]).
    pub welcome: bool,
    /// The signed-in account, which keeps the word and the windows.
    pub account: account::Account,
    /// The server's runs, when the app shows those ([`real`]) and none of the sample surfaces.
    pub real: Option<real::Real>,
    /// Whether the sample surfaces say that their data is sample data: always, except in the unit
    /// tests of their layout.
    pub sample_banner: bool,
    /// Whether an address keeps `?sample`, so a reload stays on the sample surfaces.
    pub sample_url: bool,
    pub palette: Option<Palette>,
    /// What the last action said.
    pub toast: Option<String>,
    /// Every action id dispatched, oldest first.
    pub ran: Vec<&'static str>,
    /// An action the palette chose on another surface, dispatched once that surface is on screen.
    pub queued: Option<(&'static str, bool)>,
    /// The selected row of each surface, in `SURFACES` order.
    pub sel: Vec<usize>,
    /// Review: the scope shown, from the stack (0) down to a file (3).
    pub scope: usize,
    /// Review: the lens.
    pub lens: usize,
    /// Code: the overlays (coverage, blame, owners and rules, open changes).
    pub overlays: [bool; 4],
    /// The sheet open on a phone.
    pub sheet: Option<Sheet>,
    /// First-use hints dismissed, by concept: each shows once, then never again.
    pub hints_seen: Vec<&'static str>,
    /// Inbox: how many decisions `inbox.done` has cleared from the top.
    pub cleared: usize,
    /// The pipeline graph's camera (`None`: the whole graph fits), its viewport's size, its folded
    /// stages, the slowest path marked, the job being inspected (`None`: the first red one) and
    /// the pan where a drag began.
    pub pipe: Option<mek_ux::graph::Camera>,
    pub pipe_view: [f32; 2],
    pub pipe_folded: Vec<usize>,
    pub pipe_slowest: bool,
    pub pipe_job: Option<usize>,
    pub pipe_grab: [f32; 2],
    /// In the choices, the card whose evidence is open.
    pub evidence: Option<usize>,
    /// The card hovered or focused: the desktop's right pane previews its evidence.
    pub preview: Option<usize>,
    /// On a tablet, whether the side sheet with the selected item's detail is open.
    pub detail_open: bool,
    /// The last action run: its id, for Undo and for the drill-down that names its command.
    pub last: Option<&'static str>,
    /// The live model every surface renders from.
    pub feed: live::Feed,
    /// Where the feed's records come from: mek-fake's twin now, the server's push later.
    pub source: Box<dyn live::Source>,
    /// Whether the feed pulls at all: on in the app, off in unit tests, which drive it.
    pub live: bool,
    /// Whether the page is visible: a hidden page pulls nothing.
    pub visible: bool,
    /// While the pointer or focus is on a list, the ids it showed: new ones wait as "N new".
    pub held: Option<Vec<String>>,
    /// The next surface whose text `ahead` lays out.
    pub ahead: usize,
    /// Whether every surface's chunk has been asked for, after the first surface was up.
    pub warmed: bool,
    /// The moment being marked, and when it began (`delight`).
    pub delight: Option<(delight::Moment, f64)>,
    /// The time of the last poll, in seconds.
    pub now: f64,
    /// Whether the host asks for reduced motion, as of the last frame.
    pub reduced: bool,
    /// Whether main was red at the last pull, to mark it going green.
    pub main_red: bool,
    /// A repository was added and has had no green run yet.
    pub awaiting_first_green: bool,
    /// The folded lines opened, by key: raw activity, one step away.
    pub open: Vec<&'static str>,
    /// The organization: its repositories, and the directories some of them sit in.
    pub org: &'static org::Org,
    /// This person's way between repositories.
    pub repo_nav: RepoNav,
    /// Repositories at your scope: the saved view (yours, needs you, all).
    pub repo_view: usize,
    /// The switcher's type-to-find field.
    pub repo_query: TextEdit,
    /// Repositories visited, newest first: the top bar's tabs.
    pub recent: Vec<String>,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub fn new() -> Self {
        let mut s = Self {
            panes: panes::Layout::new(PaneView {
                route: Route {
                    surface: 0,
                    level: Scope::You,
                    owner: TENANT.into(),
                    dir: String::new(),
                    repo: REPOS[0].into(),
                    number: 412,
                },
                view: ViewState::default(),
            }),
            tabs_more: false,
            yours_open: false,
            pins: org::NORTHWIND.pins(),
            nav_more: false,
            saved: None,
            #[cfg(test)]
            urls: Vec::new(),
            #[cfg(test)]
            window_closed: false,
            pane_hover: None,
            surface: 0,
            level: Scope::You,
            owner: TENANT.into(),
            dir: String::new(),
            repo: REPOS[0].into(),
            number: 412,
            slots: SURFACES.iter().map(|sf| slot_for(sf.chunk).unwrap_or_else(|| panic!("no loader for {}", sf.chunk))).collect(),
            theme: ThemeMode::System,
            tab_place: TabPlace::Side,
            term: None,
            welcome: false,
            account: account::Account::default(),
            real: None,
            sample_banner: !cfg!(test),
            sample_url: false,
            palette: None,
            toast: None,
            ran: Vec::new(),
            queued: None,
            sel: vec![0; SURFACES.len()],
            scope: 3,
            lens: 0,
            overlays: [true; 4],
            sheet: None,
            open: Vec::new(),
            hints_seen: Vec::new(),
            warmed: false,
            ahead: 0,
            delight: None,
            now: 0.0,
            reduced: false,
            main_red: true,
            awaiting_first_green: false,
            org: &org::NORTHWIND,
            repo_nav: RepoNav::ByDirectory,
            repo_view: 0,
            repo_query: TextEdit::new(""),
            recent: REPOS.iter().map(|r| r.to_string()).collect(),
            cleared: 0,
            pipe: None,
            pipe_view: [0.0, 0.0],
            pipe_folded: Vec::new(),
            pipe_slowest: false,
            pipe_job: None,
            pipe_grab: [0.0, 0.0],
            evidence: None,
            preview: None,
            detail_open: false,
            last: None,
            feed: live::Feed::default(),
            source: Box::new(twin::Twin::new(twin::SEED)),
            live: !cfg!(test),
            visible: true,
            held: None,
        };
        #[cfg(target_arch = "wasm32")]
        {
            let url = rune::web::current_url().unwrap_or_default();
            if !real::is_sample(&url) {
                s.real = Some(real::Real::new(real::Page::parse(&url)));
            } else {
                s.sample_url = true;
                if welcome::is_welcome(&url) {
                    s.welcome = true;
                } else if let Some(r) = parse_route(&url) {
                    s.apply(r);
                    s.store();
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = &mut s;
        s
    }

    pub fn chunk(&self) -> &'static str {
        SURFACES[self.shown()].chunk
    }

    /// The surface being drawn: the focused pane's, another pane's while it draws, or one whose
    /// text is being laid out ahead.
    pub fn shown(&self) -> usize {
        AHEAD.get().or_else(|| self.other().map(|v| v.route.surface)).unwrap_or(self.surface)
    }

    /// The view of the pane being drawn, when it is not the focused one.
    fn other(&self) -> Option<&PaneView> {
        let d = ui::drawing()?;
        if d.id == self.panes.focus() { None } else { self.panes.view(d.id) }
    }

    /// The scope of the pane being drawn (the focused one's outside a view build). Surfaces read
    /// these and the view state below, so each pane shows its own view; handlers write the fields.
    pub fn level(&self) -> Scope {
        self.other().map_or(self.level, |v| v.route.level)
    }

    pub fn repo(&self) -> &str {
        self.other().map_or(self.repo.as_str(), |v| v.route.repo.as_str())
    }

    pub fn dir(&self) -> &str {
        self.other().map_or(self.dir.as_str(), |v| v.route.dir.as_str())
    }

    pub fn number(&self) -> u32 {
        self.other().map_or(self.number, |v| v.route.number)
    }

    /// Review: the scope shown, in the pane being drawn.
    pub fn scope(&self) -> usize {
        self.other().map_or(self.scope, |v| v.view.scope)
    }

    /// Review: the lens, in the pane being drawn.
    pub fn lens(&self) -> usize {
        self.other().map_or(self.lens, |v| v.view.lens)
    }

    /// Code: the overlays, in the pane being drawn.
    pub fn overlays(&self) -> [bool; 4] {
        self.other().map_or(self.overlays, |v| v.view.overlays)
    }

    /// Repositories: the saved view, in the pane being drawn.
    pub fn repo_view(&self) -> usize {
        self.other().map_or(self.repo_view, |v| v.view.repo_view)
    }

    /// The saved view the pane being drawn shows, if one.
    pub fn saved(&self) -> Option<&'static mek_ux::nav::View> {
        self.other().map_or(self.saved, |v| v.view.saved)
    }

    /// Whether the pane being drawn has its detail open (a tablet's side sheet).
    pub fn detail_open(&self) -> bool {
        self.other().map_or(self.detail_open, |v| v.view.detail_open)
    }

    /// The card the pane being drawn previews.
    pub fn preview(&self) -> Option<usize> {
        self.other().map_or(self.preview, |v| v.view.preview)
    }

    /// The focused pane's view, as a route.
    pub fn here(&self) -> Route {
        Route {
            surface: self.surface,
            level: self.level,
            owner: self.owner.clone(),
            dir: self.dir.clone(),
            repo: self.repo.clone(),
            number: self.number,
        }
    }

    /// The focused pane's view state.
    pub fn view_state(&self) -> ViewState {
        ViewState {
            sel: self.sel.clone(),
            scope: self.scope,
            lens: self.lens,
            overlays: self.overlays,
            detail_open: self.detail_open,
            preview: self.preview,
            repo_view: self.repo_view,
            open: self.open.clone(),
            saved: self.saved,
        }
    }

    fn apply_view(&mut self, v: ViewState) {
        self.sel = v.sel;
        self.scope = v.scope;
        self.lens = v.lens;
        self.overlays = v.overlays;
        self.detail_open = v.detail_open;
        self.preview = v.preview;
        self.repo_view = v.repo_view;
        self.open = v.open;
        self.saved = v.saved;
    }

    /// Keeps the focused pane's view in the layout, before the focus moves or a pane splits.
    pub fn store(&mut self) {
        let here = PaneView { route: self.here(), view: self.view_state() };
        let id = self.panes.focus();
        if let Some(v) = self.panes.view_mut(id) {
            *v = here;
        }
    }

    /// Takes up the focused pane's view after the focus moved: its surface, how it shows it, and
    /// its address, which replaces the one shown: a move of the focus is no step for Back.
    fn load_focused(&mut self, tx: &mut Tx) {
        let Some(v) = self.panes.view(self.panes.focus()).cloned() else { return };
        let i = v.route.surface;
        self.apply(v.route);
        self.apply_view(v.view);
        self.sheet = None;
        self.evidence = None;
        self.slots[i].load(tx);
        self.set_url(self.path(i), false, tx);
    }

    /// Puts `url` in the address bar: pushed, a step Back returns from, or in place of the one
    /// there.
    fn set_url(&mut self, url: String, push: bool, tx: &mut Tx) {
        let url = if self.sample_url { format!("{url}?sample") } else { url };
        let _ = if push { tx.push_url(&url) } else { tx.replace_url(&url) };
        #[cfg(test)]
        self.urls.push((push, url));
    }

    /// Focuses pane `id`: the tab list, the keys and the address follow it.
    pub fn focus_pane(&mut self, id: PaneId, tx: &mut Tx) {
        if id == self.panes.focus() {
            return;
        }
        self.store();
        if self.panes.set_focus(id) {
            self.load_focused(tx);
        }
    }

    /// Splits the focused pane: a copy of its view opens beside it or under it, focused, so the
    /// next tab chosen opens there. A phone shows one pane, so the view offers no split there.
    pub fn split(&mut self, dir: Dir, tx: &mut Tx) {
        self.store();
        if self.panes.split(dir).is_none() {
            self.toast = Some(format!("At most {} panes", panes::MAX_PANES));
            self.last = None;
        }
        tx.instant();
    }

    /// Closes pane `id`; its neighbor takes its space, and the focus if it had it.
    pub fn close_pane(&mut self, id: PaneId, tx: &mut Tx) {
        self.store();
        let had = id == self.panes.focus();
        if self.panes.close(id) && had {
            self.load_focused(tx);
        }
        if self.pane_hover == Some(id) {
            self.pane_hover = None;
        }
    }

    /// Moves the focus to the next pane, or the previous one.
    pub fn cycle_pane(&mut self, forward: bool, tx: &mut Tx) {
        self.store();
        let before = self.panes.focus();
        if self.panes.move_focus(forward) != before {
            self.load_focused(tx);
        }
    }

    pub fn dark(&self, cx: &Cx<State>) -> bool {
        match self.theme {
            ThemeMode::System => cx.system_dark(),
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
        }
    }

    /// Moves the tab list to its other place, with your tabs folded again.
    pub fn move_tabs(&mut self) {
        self.tab_place = self.tab_place.other();
        self.yours_open = false;
    }

    /// Makes `repo` the current repository; it leads the recent tabs.
    fn enter_repo(&mut self, repo: &str) {
        self.repo = repo.to_string();
        self.recent.retain(|r| r != repo);
        self.recent.insert(0, repo.to_string());
        self.recent.truncate(RECENT);
    }

    /// Opens `chunk` in `repo` and at change `number`, each when there is one: where a live record
    /// is.
    pub fn go_in(&mut self, repo: Option<&str>, number: Option<u32>, chunk: &str, tx: &mut Tx) {
        if let Some(repo) = repo {
            self.enter_repo(repo);
        }
        if let Some(n) = number {
            self.number = n;
        }
        self.go_chunk(chunk, tx);
    }

    /// Opens `repo`: it leads the recent tabs, which keep the current one and two more.
    pub fn go_repo(&mut self, repo: &str, tx: &mut Tx) {
        self.enter_repo(repo);
        self.sheet = None;
        self.repo_query = TextEdit::new("");
        if matches!(self.level, Scope::Repo | Scope::Change) {
            let i = self.surface;
            self.set_url(self.path(i), true, tx);
        } else {
            self.go_at(Scope::Repo, "repo", tx);
        }
    }

    /// Previews row `i`: the detail pane shows it; nothing opens.
    pub fn peek(&mut self, i: usize) {
        self.sel[self.surface] = i;
    }

    /// The view of pane `pane` when it is not the focused one, to write.
    fn other_mut(&mut self, pane: Option<PaneId>) -> Option<&mut PaneView> {
        let id = pane.filter(|id| *id != self.panes.focus())?;
        self.panes.view_mut(id)
    }

    /// Previews row `i` of the surface in pane `pane` (the focused one for `None`): pointing at a
    /// row in a pane without the focus previews it there, and changes no other pane.
    pub fn peek_at(&mut self, pane: Option<PaneId>, i: usize) {
        match self.other_mut(pane) {
            Some(v) => v.view.sel[v.route.surface] = i,
            None => self.sel[self.surface] = i,
        }
    }

    /// Previews card `i` in pane `pane`'s right pane (the focused one for `None`).
    pub fn preview_at(&mut self, pane: Option<PaneId>, i: usize) {
        match self.other_mut(pane) {
            Some(v) => v.view.preview = Some(i),
            None => self.preview = Some(i),
        }
    }

    pub fn select(&mut self, i: usize) {
        self.sel[self.surface] = i;
        self.detail_open = true;
    }

    /// The selected row of the surface being drawn, in its pane.
    pub fn selected(&self) -> usize {
        let i = self.shown();
        self.other().map_or(self.sel[i], |v| v.view.sel[i])
    }

    /// Whether the fold `key` is open in the pane being drawn.
    pub fn is_open(&self, key: &str) -> bool {
        self.other().map_or(&self.open, |v| &v.view.open).contains(&key)
    }

    pub fn toggle_open(&mut self, key: &'static str) {
        match self.open.iter().position(|k| *k == key) {
            Some(n) => {
                self.open.remove(n);
            }
            None => self.open.push(key),
        }
    }

    /// Pulls what the source has due and applies it. Returns whether anything changed.
    pub fn pull(&mut self, now: f64) -> bool {
        let rs = self.source.pull(now);
        self.feed.apply_all(rs)
    }

    /// Holds a list's order while the pointer or focus is on it, or lets it go.
    pub fn hold(&mut self, on: bool) {
        self.held = on.then(|| self.feed.decisions().iter().map(|r| r.id.clone()).collect());
    }

    pub fn dismiss_hint(&mut self, concept: &'static str) {
        if !self.hints_seen.contains(&concept) {
            self.hints_seen.push(concept);
        }
    }

    /// Runs action `id` from anywhere, such as a row's verb in the inbox: opens its surface when
    /// it is another, then dispatches it there.
    pub fn run(&mut self, id: &'static str, tx: &mut Tx) {
        choose(self, PaletteRow::Action(id), tx);
    }

    fn apply(&mut self, r: Route) {
        self.surface = r.surface;
        self.level = r.level;
        self.dir = r.dir;
        self.owner = r.owner;
        self.repo = r.repo;
        self.number = r.number;
    }

    /// The path of surface `i` at this state's scope, with its values.
    pub fn path(&self, i: usize) -> String {
        let route = tab_route(SURFACES[i].chunk, self.level).unwrap_or(SURFACES[i].route);
        fill(route, &self.owner, &self.dir, &self.repo, self.number)
    }

    /// Opens surface `i`: at this scope when it is one of its tabs, else at the scope of its first
    /// tab. Loads its chunk if it isn't, and puts its path in the address bar.
    pub fn go(&mut self, i: usize, tx: &mut Tx) {
        if i >= SURFACES.len() {
            return;
        }
        let chunk = SURFACES[i].chunk;
        if tab_route(chunk, self.level).is_none() {
            self.level = TABS.iter().find(|t| t.chunk == chunk).map_or(home_scope(chunk), |t| t.scope);
        }
        self.surface = i;
        self.saved = None;
        self.sheet = None;
        self.detail_open = false;
        self.preview = None;
        self.slots[i].load(tx);
        self.set_url(self.path(i), true, tx);
    }

    pub fn go_chunk(&mut self, chunk: &str, tx: &mut Tx) {
        if let Some(i) = SURFACES.iter().position(|s| s.chunk == chunk) {
            self.go(i, tx);
        }
    }

    /// Opens `chunk` as a tab of `level`.
    pub fn go_at(&mut self, level: Scope, chunk: &str, tx: &mut Tx) {
        self.level = level;
        self.go_chunk(chunk, tx);
    }

    /// Opens directory `dir`'s overview.
    pub fn go_dir(&mut self, dir: &str, tx: &mut Tx) {
        self.dir = dir.to_string();
        self.go_at(Scope::Dir, "dir", tx);
    }

    /// Opens change `number` of this repository.
    pub fn go_change(&mut self, number: u32, tx: &mut Tx) {
        self.number = number;
        self.go_at(Scope::Change, "change", tx);
    }
}

/// The route of `chunk`'s tab at `level`, if it is one.
pub fn tab_route(chunk: &str, level: Scope) -> Option<&'static str> {
    TABS.iter().find(|t| t.chunk == chunk && t.scope == level).map(|t| t.route)
}

/// The scope a surface that is no tab belongs to: search is yours, the pipeline a repository's.
fn home_scope(chunk: &str) -> Scope {
    match chunk {
        "pipeline" => Scope::Repo,
        _ => Scope::You,
    }
}

/// A route with its values filled in, under [`BASE`].
fn fill(route: &str, owner: &str, dir: &str, repo: &str, number: u32) -> String {
    let route = route.replace("{owner}", owner).replace("{dir}", dir).replace("{repo}", repo).replace("{number}", &number.to_string());
    if route == "/" { format!("{BASE}/") } else { format!("{BASE}{route}") }
}

/// The split slot that loads `chunk`. `None` for a name that is no surface.
pub fn slot_for(chunk: &str) -> Option<SplitSlot<Surface>> {
    use surfaces::*;
    Some(match chunk {
        "agents" => slot(load_agents),
        "billing" => slot(load_billing),
        "changes" => slot(load_changes),
        "dir" => slot(load_dir),
        "files" => slot(load_files),
        "insights" => slot(load_insights),
        "org" => slot(load_org),
        "people" => slot(load_people),
        "repos" => slot(load_repos),
        "change" => slot(load_change),
        "ci" => slot(load_ci),
        "code" => slot(load_code),
        "inbox" => slot(load_inbox),
        "issues" => slot(load_issues),
        "milestones" => slot(load_milestones),
        "pipeline" => slot(load_pipeline),
        "queue" => slot(load_queue),
        "repo" => slot(load_repo),
        "review" => slot(load_review),
        "search" => slot(load_search),
        "security" => slot(load_security),
        "settings" => slot(load_settings),
        _ => return None,
    })
}

/// Surface `i`'s own route with its values filled in, under [`BASE`].
pub fn path_for(i: usize, owner: &str, repo: &str, number: u32) -> String {
    fill(SURFACES[i].route, owner, org::NORTHWIND.dirs().next().unwrap_or(""), repo, number)
}

/// The route an address names, absolute or a path, or `None` when it is no route of the app.
/// Where two routes fit, the one with more literal parts wins ("/search" over "/{owner}"); a
/// `{dir}` part fits only a directory of the org, a `{repo}` part anything else.
pub fn parse_route(url: &str) -> Option<Route> {
    let path = match url.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
        None => url,
    };
    let path = path.split(['?', '#']).next().unwrap_or("/");
    let rest = path.strip_prefix(BASE)?;
    if !(rest.is_empty() || rest.starts_with('/')) {
        return None;
    }
    let got: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    let routes = TABS.iter().map(|t| (t.route, t.chunk, t.scope)).chain(
        SURFACES.iter().map(|s| (s.route, s.chunk, TABS.iter().find(|t| t.chunk == s.chunk).map_or(home_scope(s.chunk), |t| t.scope))),
    );
    let mut best: Option<(usize, Route)> = None;
    for (route, chunk, level) in routes {
        let want: Vec<&str> = route.split('/').filter(|p| !p.is_empty()).collect();
        if want.len() != got.len() {
            continue;
        }
        let Some(surface) = SURFACES.iter().position(|s| s.chunk == chunk) else { continue };
        let mut r = Route { surface, level, owner: TENANT.into(), dir: String::new(), repo: REPOS[0].into(), number: 412 };
        let is_dir = |g: &str| org::NORTHWIND.dirs().any(|d| d == g);
        let fits = want.iter().zip(&got).all(|(w, g)| match *w {
            "{owner}" => {
                r.owner = (*g).into();
                true
            }
            "{dir}" => {
                r.dir = (*g).into();
                is_dir(g)
            }
            "{repo}" => {
                r.repo = (*g).into();
                !is_dir(g)
            }
            "{number}" => g.parse().map(|n| r.number = n).is_ok(),
            lit => lit == *g,
        });
        let literal = want.iter().filter(|w| !w.starts_with('{')).count();
        if fits && best.as_ref().is_none_or(|(n, _)| literal > *n) {
            best = Some((literal, r));
        }
    }
    best.map(|(_, r)| r)
}

/// mek-ux writes keys as `cmd-shift-o` and `g c`; Rune's keymap as `mod+shift+o`. `cmd` is the
/// platform's primary modifier: Command on macOS, Control elsewhere.
pub fn rune_keys(key: &str) -> String {
    key.split(' ')
        .map(|stroke| stroke.split('-').map(|part| if part == "cmd" { "mod" } else { part }).collect::<Vec<_>>().join("+"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The keymap: every key of `ACTIONS`, each only on its own surface; the palette's and the
/// panes', everywhere.
pub fn keymap() -> Keymap {
    let mut km = Keymap::new().bind("mod+k", PALETTE);
    for a in PANE_ACTIONS {
        km = km.bind(a.key, if a.id == "app.pane.close" { CLOSE_OR_WINDOW } else { a.id });
        if let Some(chord) = a.chord {
            km = km.bind(chord, a.id);
        }
    }
    for a in ACTIONS {
        if let Some(k) = a.key {
            km = km.bind_when(&rune_keys(k), a.surface(), a.id);
        }
    }
    km
}

/// What an action does until the backend is served: say which command would run.
fn perform(s: &mut State, id: &str, tx: &mut Tx) -> bool {
    let Some(a) = ACTIONS.iter().find(|a| a.id == id) else { return false };
    s.ran.push(a.id);
    let reduced = s.reduced;
    let want = match a.id {
        "inbox.resume" => Some(account::Want::Resume),
        "inbox.sessions" => Some(account::Want::List),
        _ => None,
    };
    // Signed in, these read the account's windows; otherwise they only say their command.
    if want.is_some_and(|want| s.read_windows(want)) {
        return true;
    }
    match a.id {
        "inbox.done" => {
            s.cleared += 1;
            if s.cleared >= surfaces::INBOX_FIXED && s.feed.decisions().is_empty() {
                delight::mark(s, delight::Moment::InboxZero, reduced, tx);
            }
        }
        "change.merge" => delight::mark(s, delight::Moment::Merged, reduced, tx),
        "billing.limit" => delight::mark(s, delight::Moment::LimitRaised, reduced, tx),
        "repo.add" => s.awaiting_first_green = true,
        _ => {}
    }
    s.last = Some(a.id);
    s.toast = Some(format!("{} · Done", ui::say(a.label)));
    true
}

/// Takes back the last action, where the app can.
fn undo(s: &mut State) {
    if s.last.take() == Some("inbox.done") {
        s.cleared = s.cleared.saturating_sub(1);
    }
    s.toast = Some("Undone".into());
}

/// Chooses card `i` of the current question: closes the choices and runs its action.
fn choose_card(s: &mut State, i: usize, tx: &mut Tx) {
    let card = choices::question(s.chunk()).and_then(|q| q.choices.get(i).cloned());
    s.sheet = None;
    s.evidence = None;
    if let Some(id) = card.and_then(|c| c.action) {
        s.run(id, tx);
    }
}

/// The repository switcher. By directory: the org's tree, "payments / ledger". Search only (or an
/// org without directories): a type-to-find field and recent repositories, no tree. Both keep
/// the field; the person picks the mode here, and it stays theirs.
fn repos_view(s: &State, p: &Pal) -> El {
    let repo_row = |key: String, name: &'static str, indent: f32, s: &State| {
        let on = s.repo == name;
        row()
            .key(key)
            .role("option")
            .label(name)
            .a11y_selected(on)
            .focusable(true)
            .w_full()
            .h(ui::hit(32.0))
            .pl(ui::sp::X3 + indent)
            .center_y()
            .radius(ui::RADIUS)
            .fill(if on { p.sel } else { rune::Color::TRANSPARENT })
            .hover(p.ink.alpha(0.04))
            .help(s.org.path(name))
            .on_press(move |s: &mut State, tx: &mut Tx| s.go_repo(name, tx))
            .child(t(name, ui::body(), p.ink))
    };
    let field = text_input(&s.repo_query, ui::body())
        .color(p.ink)
        .key("repo-find")
        .w_full()
        .h(ui::hit(36.0))
        .px(ui::sp::X3)
        .align_y(Align::Center)
        .single_line()
        .radius(ui::RADIUS)
        .border(1.0, p.line)
        .placeholder("Find a repository", p.faint)
        .on_edit(|s: &mut State| &mut s.repo_query);
    let mut c = col().key("repo-switcher").w_full().gap(ui::sp::X3).child(field);
    let q = s.repo_query.text.trim().to_string();
    let tree = s.org.has_dirs() && s.repo_nav == RepoNav::ByDirectory && q.is_empty();
    if tree {
        let mut t_ = col().key("repo-tree").role("tree").w_full().gap(1.0);
        fn walk(
            nodes: &'static [org::Node],
            depth: f32,
            s: &State,
            p: &Pal,
            out: &mut Vec<El>,
            row_of: &dyn Fn(String, &'static str, f32, &State) -> El,
        ) {
            for n in nodes {
                match n {
                    org::Node::Dir(d) => {
                        out.push(
                            row()
                                .key(format!("repo-dir-{}", d.name))
                                .role("group")
                                .label(format!("{}/", d.name))
                                .help(if d.rules.is_empty() {
                                    String::new()
                                } else {
                                    format!("{} rules apply to every repository here", d.rules.len())
                                })
                                .w_full()
                                .h(28.0)
                                .pl(ui::sp::X3 + depth)
                                .center_y()
                                .child(t(format!("{}/", d.name), ui::meta(), p.muted)),
                        );
                        walk(d.children, depth + ui::sp::X4, s, p, out, row_of);
                    }
                    org::Node::Repo(r) => out.push(row_of(format!("repo-pick-{r}"), r, depth, s)),
                }
            }
        }
        let mut rows = Vec::new();
        walk(s.org.children, 0.0, s, p, &mut rows, &repo_row);
        for r in rows {
            t_ = t_.child(r);
        }
        c = c.child(t_);
    } else {
        let mut list = col().key("repo-list").role("listbox").w_full().gap(1.0);
        if q.is_empty() && s.org.has_dirs() {
            c = c.child(t("Recent", ui::meta(), p.muted));
            for r in s.recent.iter() {
                if let Some(name) = s.org.find(r).into_iter().find(|n| n == r) {
                    list = list.child(repo_row(format!("repo-pick-{name}"), name, 0.0, s));
                }
            }
        } else {
            for name in s.org.find(&q) {
                list = list.child(repo_row(format!("repo-pick-{name}"), name, 0.0, s));
            }
        }
        c = c.child(list);
    }
    if s.org.has_dirs() {
        let (label_text, next) = match s.repo_nav {
            RepoNav::ByDirectory => ("Search only", RepoNav::SearchOnly),
            RepoNav::SearchOnly => ("Use directories", RepoNav::ByDirectory),
        };
        c = c.child(
            ui::btn("repo-nav-mode".into(), label_text, ui::Btn::Secondary, p)
                .label(label_text)
                .help("How you move between repositories; only you see the change")
                .on_press(move |s: &mut State| s.repo_nav = next),
        );
    }
    c
}

/// A choice's evidence: its lines with the cited ones highlighted, then why. `back` adds the way
/// back to the cards (in the sheet); the desktop's right pane needs none.
pub(crate) fn evidence_view(c: &choices::Choice, back: bool, p: &Pal) -> El {
    let e = &c.evidence;
    let mut lines = col().key("evidence-lines").w_full().py(ui::sp::X2).gap(1.0).radius(ui::RADIUS).fill(p.raised);
    for (n, l) in e.lines.iter().enumerate() {
        let cited = e.cite.contains(&n);
        lines = lines.child(
            row()
                .key(format!("evidence-line-{n}"))
                .w_full()
                .px(ui::sp::X3)
                .min_h(22.0)
                .center_y()
                .fill(if cited { p.warn.alpha(0.18) } else { rune::Color::TRANSPARENT })
                .help(if cited { "cited" } else { "" })
                .child(t(*l, ui::mono(), if cited { p.ink } else { p.muted })),
        );
    }
    let mut body = col().key("evidence").w_full().gap(ui::sp::X3);
    if back {
        body = body.child(
            ui::btn("evidence-back".into(), "‹ Choices", ui::Btn::Secondary, p)
                .label("Back to the choices")
                .on_press(|s: &mut State| s.evidence = None),
        );
    }
    body.child(row().w_full().gap(ui::sp::X2).child(t(c.title, ui::strong(), p.ink)).child(t(e.source, ui::small(), p.muted).shrink()))
        .child(ui::wide("evidence", 560.0, lines))
        .child(ui::para(e.explain, p.ink))
}

/// One choice as a card: its title, the consequence, a button that takes it and a link to its
/// evidence. `primary` fills the button: the one card a screen recommends, where cards are
/// inline. Hovering or focusing a card previews its evidence in the desktop's right pane.
pub(crate) fn choice_card(i: usize, c: &choices::Choice, primary: bool, p: &Pal) -> El {
    let kind = if primary {
        ui::Btn::Primary
    } else if c.action.is_some_and(ui::danger) {
        ui::Btn::Danger
    } else {
        ui::Btn::Secondary
    };
    // Each pane's right pane previews its own cards: pointing at a card changes no other pane.
    let pane = ui::drawing().map(|d| d.id);
    col()
        .key(format!("choice-{i}"))
        .role("group")
        .label(c.title)
        .w_full()
        .padding(ui::sp::X4)
        .gap(ui::sp::X2)
        .radius(ui::RADIUS)
        .border(1.0, p.line)
        .on_hover_change(move |s: &mut State, on: bool, _tx: &mut Tx| {
            if on {
                s.preview_at(pane, i);
            }
        })
        .chain_on_focus_within_change(move |s: &mut State, on: bool, _tx: &mut Tx| {
            if on {
                s.preview_at(pane, i);
            }
        })
        .child(t(c.title, ui::strong(), p.ink))
        .child(text_wrap(c.subtitle, p.muted))
        .child(
            row()
                .w_full()
                .gap(ui::sp::X2)
                .center_y()
                .child(
                    ui::btn(format!("choose-{i}"), c.title, kind, p)
                        .label(format!("Choose: {}", c.title))
                        .help(c.subtitle)
                        .on_press(move |s: &mut State, tx: &mut Tx| choose_card(s, i, tx)),
                )
                .child(ui::spacer())
                .child(
                    row()
                        .key(format!("evidence-{i}"))
                        .role("link")
                        .label(format!("Evidence for {}", c.title))
                        .help(c.evidence.source)
                        .focusable(true)
                        .h(ui::hit(32.0))
                        .px(ui::sp::X2)
                        .center_y()
                        .radius(ui::RADIUS)
                        .hover(p.ink.alpha(0.05))
                        .on_press(move |s: &mut State| {
                            s.evidence = Some(i);
                            s.preview = Some(i);
                        })
                        .child(t("Evidence ›", ui::label(), p.accent)),
                ),
        )
}

/// The current question's cards, or one card's evidence with the cited lines highlighted.
fn choices_view(s: &State, p: &Pal) -> (El, String) {
    let Some(q) = choices::question(s.chunk()) else { return (el(), String::new()) };
    if let Some(i) = s.evidence
        && let Some(c) = q.choices.get(i)
    {
        return (evidence_view(c, true, p), c.title.to_string());
    }
    let mut cards = col().key("choices").w_full().gap(ui::sp::X3);
    for (i, c) in q.choices.iter().enumerate() {
        cards = cards.child(choice_card(i, c, false, p));
    }
    (cards, q.text.clone())
}

fn text_wrap(s: &str, c: rune::Color) -> El {
    ui::words(s.to_string(), ui::small()).color(c).wrap().w_full()
}

/// The palette's rows for a query, from a tablet up: actions first, then the surfaces to go to.
pub fn palette_rows(query: &str) -> Vec<PaletteRow> {
    palette_rows_at(query, false)
}

/// The palette's rows for a query; on a phone, which shows one pane, none that arranges panes.
pub fn palette_rows_at(query: &str, phone: bool) -> Vec<PaletteRow> {
    let q = query.trim().to_lowercase();
    let hit = |hay: &str| q.is_empty() || q.split_whitespace().all(|w| hay.to_lowercase().contains(w));
    let mut rows: Vec<PaletteRow> = ACTIONS
        .iter()
        .filter(|a| hit(&format!("{} {} {} {}", a.label, ui::say(a.label), a.id, a.cli())))
        .map(|a| PaletteRow::Action(a.id))
        .collect();
    rows.extend(
        SURFACES
            .iter()
            .enumerate()
            .filter(|(_, s)| hit(&format!("go to {} {}", s.title, ui::say(s.title))))
            .map(|(i, _)| PaletteRow::Go(i)),
    );
    if !phone && hit(&format!("tabs tab list sidebar left top row {TABS_PLACE}")) {
        rows.push(PaletteRow::TabsPlace);
    }
    if hit(&format!("customize navigation tabs sidebar pin unpin preset solo team admin {NAV_CUSTOMIZE}")) {
        rows.push(PaletteRow::Nav);
    }
    if hit(&format!("call them word settings change requests pull requests cr pr {}", welcome::TERM_SWITCH)) {
        rows.push(PaletteRow::Term);
    }
    if !phone {
        rows.extend(
            PANE_ACTIONS.iter().enumerate().filter(|(_, a)| hit(&format!("pane {} {}", a.label, a.id))).map(|(i, _)| PaletteRow::Pane(i)),
        );
    }
    if !q.is_empty() {
        rows.extend(
            FINDS.iter().enumerate().filter(|(_, f)| hit(&format!("{} {} {}", f.kind, f.text, f.cli))).map(|(i, _)| PaletteRow::Find(i)),
        );
        rows.extend(
            CONCEPTS
                .iter()
                .enumerate()
                .filter(|(_, c)| hit(&format!("{} {} {}", c.name, c.words, c.line)))
                .map(|(i, _)| PaletteRow::Concept(i)),
        );
    }
    rows
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteRow {
    Action(&'static str),
    Go(usize),
    /// A pane action of [`PANE_ACTIONS`]: it arranges the window, and runs no `mek` command.
    Pane(usize),
    /// [`TABS_PLACE`]: moves the tab list to the left or to the top.
    TabsPlace,
    /// [`NAV_CUSTOMIZE`]: opens "Customize navigation".
    Nav,
    /// [`welcome::TERM_SWITCH`]: says pull requests instead of change requests, or back.
    Term,
    /// An idea of the app, explained in a line; choosing it goes where it shows.
    Concept(usize),
    /// A thing found by name ([`FINDS`]): a change, code, a repository or an issue; choosing it opens it.
    Find(usize),
}

/// Where a found thing opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opens {
    /// A change, in its repository.
    Change(&'static str, u32),
    /// A repository's code, where its symbols' references are.
    Code(&'static str),
    /// A repository's overview.
    Repo(&'static str),
}

impl Opens {
    /// The surface it opens.
    pub const fn chunk(self) -> &'static str {
        match self {
            Opens::Change(..) => "change",
            Opens::Code(_) => "code",
            Opens::Repo(_) => "repo",
        }
    }
}

/// A thing the palette finds by name, with the `mek` command that shows the same: the read of the
/// surface it opens, or an action there.
pub struct Find {
    pub kind: &'static str,
    pub text: &'static str,
    pub cli: &'static str,
    pub opens: Opens,
}

/// What the palette searches besides its commands (sample data, as the surfaces' own): search and
/// commands in one list, each row naming the `mek` command it stands for.
pub const FINDS: &[Find] = &[
    Find { kind: "Change", text: "#412 Prorate invoices on plan change", cli: "mek pr view 412", opens: Opens::Change("ledger", 412) },
    Find { kind: "Change", text: "#418 Upgrade fastparse-x", cli: "mek pr view 418", opens: Opens::Change("ledger", 418) },
    Find { kind: "Change", text: "#77 Revert one hunk of #409", cli: "mek pr view 77", opens: Opens::Change("gateway", 77) },
    Find { kind: "Code", text: "fn charge_customer · ledger", cli: "mek code refs charge_customer", opens: Opens::Code("ledger") },
    Find { kind: "Repository", text: "ledger", cli: "mek repo view ledger", opens: Opens::Repo("ledger") },
    Find { kind: "Repository", text: "gateway", cli: "mek repo view gateway", opens: Opens::Repo("gateway") },
];

/// An idea the app relies on: its name, the words someone might type, one line, and where it
/// shows (a surface, and a folded line to open there).
pub struct Concept {
    pub name: &'static str,
    pub words: &'static str,
    pub line: &'static str,
    pub chunk: &'static str,
    pub open: &'static [&'static str],
}

/// The concepts the palette explains.
pub const CONCEPTS: &[Concept] = &[
    Concept { name: "Agents", words: "agent grant bot", line: "Agent text is tinted and names its grant", chunk: "change", open: &[] },
    Concept {
        name: "Coverage marks",
        words: "coverage gutter mutants test",
        line: "● covered, ◆ mutants killed, ○ no test ran",
        chunk: "code",
        open: &[],
    },
    Concept {
        name: "Folding",
        words: "fold folded hidden more",
        line: "Three items show; the rest fold by cause",
        chunk: "inbox",
        open: &["inbox-handled", "fold-0"],
    },
    Concept {
        name: "Reuse",
        words: "reuse reused cache proof",
        line: "Same inputs answer from an earlier pass",
        chunk: "ci",
        open: &["ci-proof"],
    },
    Concept {
        name: "Stacks",
        words: "stack stacked land queue",
        line: "Changes land bottom-up through the queue",
        chunk: "change",
        open: &["change-stack"],
    },
    Concept {
        name: "Untrusted text",
        words: "untrusted stranger outside",
        line: "A stranger's words, never sent to an agent",
        chunk: "issues",
        open: &[],
    },
];

/// Chooses a palette row: an action on this surface dispatches now; one on another surface
/// opens that surface first.
fn choose(s: &mut State, r: PaletteRow, tx: &mut Tx) {
    s.palette = None;
    match r {
        PaletteRow::Go(i) => s.go(i, tx),
        PaletteRow::Pane(i) => {
            pane_action(s, PANE_ACTIONS[i].id, tx);
        }
        PaletteRow::TabsPlace => s.move_tabs(),
        PaletteRow::Term => s.switch_term(),
        PaletteRow::Nav => s.sheet = Some(Sheet::Nav),
        PaletteRow::Find(i) => match FINDS[i].opens {
            Opens::Change(repo, n) => s.go_in(Some(repo), Some(n), "change", tx),
            Opens::Code(repo) => s.go_in(Some(repo), None, "code", tx),
            Opens::Repo(repo) => s.go_repo(repo, tx),
        },
        PaletteRow::Concept(i) => {
            let c = &CONCEPTS[i];
            s.go_chunk(c.chunk, tx);
            for key in c.open {
                if !s.is_open(key) {
                    s.toggle_open(key);
                }
            }
        }
        PaletteRow::Action(id) => {
            let surface = ui::action(id).surface();
            if surface != s.chunk() {
                s.go_chunk(surface, tx);
            }
            s.queued = Some((id, false));
        }
    }
}

/// A palette row's key.
fn palette_key(r: PaletteRow) -> String {
    match r {
        PaletteRow::Action(id) => format!("palette-row-{id}"),
        PaletteRow::Go(i) => format!("palette-go-{}", SURFACES[i].chunk),
        PaletteRow::Pane(i) => format!("palette-pane-{}", PANE_ACTIONS[i].id.trim_start_matches("app.pane.")),
        PaletteRow::TabsPlace => "palette-tabs-place".into(),
        PaletteRow::Nav => "palette-nav".into(),
        PaletteRow::Term => "palette-term".into(),
        PaletteRow::Find(i) => format!("palette-find-{i}"),
        PaletteRow::Concept(i) => format!("palette-concept-{i}"),
    }
}

/// Moves the palette's highlight with Up and Down, and keeps it in sight. Whether it took the key.
fn move_selection(s: &mut State, ev: &KeyEvent, phone: bool, tx: &mut Tx) -> bool {
    // With a modifier an arrow selects text or moves the caret, as in any field.
    let Some(pal) = s.palette.as_mut().filter(|_| ev.mods == Mods::default()) else { return false };
    let rows = palette_rows_at(&pal.query.text, phone);
    let last = rows.len().saturating_sub(1);
    pal.sel = match ev.key {
        Key::Down => pal.sel.saturating_add(1).min(last),
        Key::Up => pal.sel.min(last).saturating_sub(1),
        _ => return false,
    };
    if let Some(r) = rows.get(pal.sel) {
        tx.scroll_into_view_in("palette-scroll", palette_key(*r));
    }
    true
}

/// Chooses the palette's highlighted row, if a command matches.
fn choose_selected(s: &mut State, phone: bool, tx: &mut Tx) {
    let Some(pal) = &s.palette else { return };
    let rows = palette_rows_at(&pal.query.text, phone);
    if let Some(r) = rows.get(pal.sel.min(rows.len().saturating_sub(1))).copied() {
        choose(s, r, tx);
    }
}

fn open_palette(s: &mut State, tx: &mut Tx) -> bool {
    if s.palette.is_none() {
        s.palette = Some(Palette { query: TextEdit::new(""), sel: 0 });
        tx.focus("palette-input", false);
    }
    true
}

fn setup(s: &mut State, waker: Waker) {
    // The server's runs: read once now, then only when a person asks. No chunk is fetched.
    if let Some(real) = &mut s.real {
        real.waker = Some(waker);
        real.read();
        return;
    }
    for slot in &mut s.slots {
        slot.set_waker(waker.clone());
    }
    s.open_account(Some(waker));
    rune::split::prefetch_idle();
}

/// How often the live feed is pulled while the page is visible.
const LIVE_EVERY: std::time::Duration = std::time::Duration::from_millis(300);

fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    // Nothing is asked for here: only what was asked for is taken in, and nothing wakes it again.
    if let Some(real) = &mut s.real {
        return real.take();
    }
    let mut changed = s.take_account(tx);
    s.now = now;
    changed |= delight::expire(s);
    if s.live && s.visible {
        // One batch per poll: every record that arrived since, applied together.
        changed |= s.pull(now);
        tx.wake_after(LIVE_EVERY);
    }
    // main's moments follow main itself: red while any repository's main is, green when none is.
    // Before any main is heard of there is nothing green to celebrate.
    if !s.feed.series.health.is_empty() && s.feed.heard_main() {
        let red = s.feed.main_red();
        if s.main_red && !red {
            let m = if s.awaiting_first_green { delight::Moment::FirstGreen } else { delight::Moment::MainGreen };
            s.awaiting_first_green = false;
            let reduced = s.reduced;
            delight::mark(s, m, reduced, tx);
            changed = true;
        }
        s.main_red = red;
    }
    for slot in &mut s.slots {
        changed |= slot.poll(tx);
    }
    let all_ready = s.slots.iter().all(|x| matches!(x.state(), LazyState::Ready(_)));
    let current = &mut s.slots[s.surface];
    if matches!(current.state(), LazyState::Idle) {
        current.load(tx);
        changed = true;
    } else if s.warmed && s.ahead < SURFACES.len() && all_ready {
        // One surface's text per idle turn, laid out ahead of its first visit.
        while s.ahead < SURFACES.len() && s.ahead == s.surface {
            s.ahead += 1;
        }
        if s.ahead < SURFACES.len() {
            tx.prepare_text(ahead, None);
            s.ahead += 1;
            tx.wake_after(std::time::Duration::from_millis(50));
        }
    } else if !s.warmed && matches!(current.state(), LazyState::Ready(_)) {
        // Once the first surface is up, load every other chunk too: a chunk's first load blanks
        // the text of the screen for a moment, so it happens now, not on the click that opens it.
        s.warmed = true;
        for slot in &mut s.slots {
            if matches!(slot.state(), LazyState::Idle) {
                slot.load(tx);
            }
        }
        changed = true;
    }
    // A queued action waits one frame, so the surface it belongs to has its handlers on screen.
    match s.queued {
        Some((id, true)) => {
            s.queued = None;
            tx.dispatch_action(id);
            changed = true;
        }
        Some((id, false)) => {
            s.queued = Some((id, true));
            changed = true;
        }
        None => {}
    }
    changed
}

/// The address changed (back, forward, a link): the focused pane goes there.
fn on_url(s: &mut State, url: &str, tx: &mut Tx) {
    if let Some(real) = &s.real {
        let page = real::Page::parse(url);
        if page != real.page {
            real::show(s, page);
            real::keep_focus(tx);
        }
        return;
    }
    if let Some(r) = parse_route(url) {
        let i = r.surface;
        s.apply(r);
        s.store();
        s.slots[i].load(tx);
    }
}

/// The one tab list's groups (owner, 2026-12-17: one tab list, a left sidebar or a top row,
/// never both and never a second one inside a surface): the focused pane's scope's tabs, then
/// yours. At your scope the two are one group.
pub fn tab_groups(level: Scope) -> Vec<(Scope, Vec<&'static mek_ux::Tab>)> {
    let mut groups = Vec::new();
    if level != Scope::You {
        groups.push((level, mek_ux::tabs(level).collect()));
    }
    groups.push((Scope::You, mek_ux::tabs(Scope::You).collect()));
    groups
}

/// A group's heading in the sidebar: what the scope is.
fn group_name(s: &State, level: Scope) -> String {
    match level {
        Scope::You => "Yours".into(),
        Scope::Org => s.org.name.into(),
        Scope::Dir => format!("{}/", s.dir),
        Scope::Repo => s.repo.clone(),
        Scope::Change => format!("{} #{}", s.repo, s.number),
    }
}

/// The one tab list. On a tablet and a desktop, a sidebar on the left: the focused pane's
/// scope, then yours, each under its name. On a phone, one row under the top bar that scrolls
/// sideways, in the same order. Choosing a tab opens it in the focused pane.
fn tab_list(s: &State, p: &Pal) -> El {
    let wf = ui::window_form();
    if ui::tabs_on_top(wf) {
        return tab_row(s, wf == Form::Phone, p);
    }
    let mut list = col().w_full().gap(1.0).key("tabs").role("tablist").label("Tabs");
    if s.pins.list().is_some() {
        list = pinned_list(s, list, p);
    } else {
        for (n, (level, tabs)) in tab_groups(s.level).into_iter().enumerate() {
            list = list.child(group_head(s, n, level, p));
            let own = level == s.level;
            for tb in tabs {
                list = list.child(tab_item(s, tb, own, p).w_full().h(32.0).px(ui::sp::X3));
            }
        }
    }
    col()
        .key("nav")
        .role("navigation")
        .label("Tabs")
        .w(ui::nav_w(ui::window_form()))
        .h_full()
        .py(ui::sp::X2)
        .px(ui::sp::X1)
        .gap(ui::sp::X1)
        .fill(p.side)
        .border_sides([0.0, 1.0, 0.0, 0.0], p.line)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(row().key("wordmark").w_full().h(32.0).px(ui::sp::X3).center_y().child(t("mek", TextStyle::new(14.0, 700.0), p.ink)))
        .child(list)
}

/// A group's heading in the sidebar.
fn group_head(s: &State, n: usize, level: Scope, p: &Pal) -> El {
    row().key(format!("tabs-group-{n}")).w_full().h(28.0).px(ui::sp::X3).pt(if n > 0 { ui::sp::X2 } else { 0.0 }).center_y().child(t(
        group_name(s, level),
        ui::meta(),
        p.muted,
    ))
}

/// Whether `it` is what the focused pane shows: its tab, and its saved view or none.
fn is_open_item(s: &State, it: &mek_ux::nav::Item) -> bool {
    s.chunk() == it.tab.chunk && s.level == it.tab.scope && s.saved.map(|v| v.id) == it.view.map(|v| v.id)
}

/// The sidebar with pins (owner, 2026-12-18): the scope's name, the pinned tabs, the open tab
/// wherever it is, then "More" over the rest, and the way to change what is pinned.
fn pinned_list(s: &State, mut list: El, p: &Pal) -> El {
    let a = mek_ux::nav::arrange(s.level, &s.pins);
    list = list.child(group_head(s, 0, s.level, p));
    for tb in &a.shown {
        list = list.child(nav_item(s, *tb, tb.tab.scope == s.level, p).w_full().h(32.0).px(ui::sp::X3));
    }
    if !s.nav_more
        && let Some(tb) = a.more.iter().find(|tb| is_open_item(s, tb))
    {
        list = list.child(nav_item(s, *tb, tb.tab.scope == s.level, p).w_full().h(32.0).px(ui::sp::X3));
    }
    if !a.more.is_empty() {
        list = list.child(el().key("nav-rule").w_full().h(1.0).my(ui::sp::X2).fill(p.line));
        list = list.child(more_toggle(s.nav_more, a.more.len(), false, p).w_full().h(32.0));
        if s.nav_more {
            for tb in &a.more {
                list = list.child(nav_item(s, *tb, tb.tab.scope == s.level, p).w_full().h(32.0).px(ui::sp::X3));
            }
        }
    }
    list.child(nav_customize_button(p).w_full().h(32.0))
}

/// "More · N" over what no pin shows, or "Fewer" once open: the sidebar's (`top` false) or the
/// tab row's.
fn more_toggle(open: bool, n: usize, top: bool, p: &Pal) -> El {
    let (text_, label) =
        if open { ("Fewer".to_string(), "Fewer tabs".to_string()) } else { (format!("More · {n}"), format!("{n} more tabs")) };
    row()
        .key(if top { "tabs-more" } else { "nav-more" })
        .role("button")
        .label(label)
        .expanded(open)
        .focusable(true)
        .h(ui::hit(32.0))
        .px(ui::sp::X3)
        .center_y()
        .radius(ui::RADIUS)
        .hover(p.ink.alpha(0.05))
        .on_press(move |s: &mut State| {
            if top {
                s.tabs_more = !s.tabs_more;
            } else {
                s.nav_more = !s.nav_more;
            }
        })
        .child(t(text_, ui::body(), p.muted))
}

/// Opens "Customize navigation" ([`NAV_CUSTOMIZE`]).
fn nav_customize_button(p: &Pal) -> El {
    row()
        .key("nav-customize")
        .role("button")
        .label("Customize navigation")
        .focusable(true)
        .h(ui::hit(32.0))
        .px(ui::sp::X3)
        .center_y()
        .radius(ui::RADIUS)
        .hover(p.ink.alpha(0.05))
        .on_press(|s: &mut State| s.sheet = Some(Sheet::Nav))
        .child(t("Customize…", ui::body(), p.muted))
}

/// The tab row on top with pins: the pinned tabs, the open tab wherever it is, then "More" at
/// the row's end, which shows the rest in place.
fn pinned_row(s: &State, mut list: El, p: &Pal) -> (El, Option<El>) {
    let a = mek_ux::nav::arrange(s.level, &s.pins);
    for tb in &a.shown {
        list = list.child(nav_item(s, *tb, tb.tab.scope == s.level, p).h(ui::hit(32.0)).px(ui::sp::X3));
    }
    if s.tabs_more && !a.more.is_empty() {
        list = list.child(el().key("tabs-rule-1").w(1.0).h(20.0).mx(ui::sp::X2).fill(p.line));
    }
    for tb in &a.more {
        if s.tabs_more || is_open_item(s, tb) {
            list = list.child(nav_item(s, *tb, tb.tab.scope == s.level, p).h(ui::hit(32.0)).px(ui::sp::X3));
        }
    }
    let more = (!a.more.is_empty()).then(|| more_toggle(s.tabs_more, a.more.len(), true, p));
    (list, more)
}

/// The tab list as one row at the top. On a phone: Search first, always a tap away, then the
/// first few tabs (and the one open, wherever it is), then "More", which shows the rest in place
/// (PRODUCT: one to three items before a fold). From a tablet up, where a person chose the top:
/// the focused pane's scope's tabs, then yours apart by a rule, and the top bar keeps search.
/// Where a wide desktop's width is not there for both groups, yours fold into one "Yours" at
/// the row's end that shows them in place.
fn tab_row(s: &State, phone: bool, p: &Pal) -> El {
    let search = s.chunk() == "search";
    let mut list = row().gap(ui::sp::X1).center_y().key("tabs").role("tablist").label("Tabs");
    if phone {
        list = list.child(
            row()
                .key("nav-search")
                .role("tab")
                .label("Search")
                .a11y_selected(search)
                .focusable(true)
                .h(ui::hit(32.0))
                .px(ui::sp::X3)
                .center_y()
                .radius(ui::RADIUS)
                .fill(if search { p.sel } else { rune::Color::TRANSPARENT })
                .on_press(|s: &mut State, tx: &mut Tx| s.go_at(Scope::You, "search", tx))
                .child(t("Search", if search { ui::strong() } else { ui::body() }, if search { p.ink } else { p.muted })),
        );
    }
    if s.pins.list().is_some() {
        let (list, more) = pinned_row(s, list, p);
        return tab_row_frame(list, more, phone, p);
    }
    let all = !phone || s.tabs_more;
    let groups = tab_groups(s.level);
    // From a tablet to a small desktop, a second group (yours) waits behind "Yours".
    let foldable = !phone && groups.len() > 1 && ui::window_form() != Form::Wide;
    let fold_yours = foldable && !s.yours_open;
    let mut n = 0;
    let mut hidden = 0;
    for (g, (level, tabs)) in groups.into_iter().enumerate() {
        if g > 0 && fold_yours {
            hidden += tabs.len();
            continue;
        }
        if g > 0 && all {
            list = list.child(el().key(format!("tabs-rule-{g}")).w(1.0).h(20.0).mx(ui::sp::X2).fill(p.line));
            if !phone {
                list = list.child(t(group_name(s, level), ui::meta(), p.faint).key(format!("tabs-group-{g}")).pr(ui::sp::X1));
            }
        }
        let own = level == s.level;
        for tb in tabs {
            let on = s.chunk() == tb.chunk && s.level == tb.scope;
            n += 1;
            if all || n <= fold::BUDGET || on {
                list = list.child(tab_item(s, tb, own, p).h(ui::hit(32.0)).px(ui::sp::X3));
            } else {
                hidden += 1;
            }
        }
    }
    // "More" stays in reach at the row's end, outside what scrolls.
    let mut more = None;
    if (phone && (hidden > 0 || s.tabs_more)) || foldable {
        let open = if phone { s.tabs_more } else { s.yours_open };
        let (text_, label) = match (open, phone) {
            (true, true) => ("Fewer".to_string(), "Fewer tabs".to_string()),
            (false, true) => (format!("More · {hidden}"), "More tabs".to_string()),
            (true, false) => ("Fewer".to_string(), "Fewer tabs".to_string()),
            (false, false) => (format!("Yours · {hidden}"), format!("Yours · {hidden} tabs")),
        };
        more = Some(
            row()
                .key("tabs-more")
                .role("button")
                .label(label)
                .expanded(open)
                .focusable(true)
                .h(ui::hit(32.0))
                .px(ui::sp::X3)
                .center_y()
                .radius(ui::RADIUS)
                .on_press(move |s: &mut State| {
                    if phone {
                        s.tabs_more = !s.tabs_more;
                    } else {
                        s.yours_open = !s.yours_open;
                    }
                })
                .child(t(text_, ui::body(), p.muted)),
        );
    }
    tab_row_frame(list, more, phone, p)
}

/// The tab row's frame: what scrolls sideways, then "More" in reach at its end.
fn tab_row_frame(list: El, more: Option<El>, phone: bool, p: &Pal) -> El {
    row()
        .key("nav")
        .role("navigation")
        .label("Tabs")
        .w_full()
        .h(ui::TAB_ROW_H)
        .px(if phone { ui::sp::X2 } else { ui::sp::X4 })
        .center_y()
        .gap(ui::sp::X1)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .child(col().grow(1.0).shrink().min_w(0.0).scroll_x().child(list))
        .children(more)
}

/// One tab: its title, and a count only where it means something needs you. `own`: a tab of
/// the focused pane's scope (`tab-…`); else one of yours, below it (`nav-…`).
fn tab_item(s: &State, tb: &'static mek_ux::Tab, own: bool, p: &Pal) -> El {
    nav_item(s, mek_ux::nav::Item { tab: tb, view: None }, own, p)
}

/// One item of the tab list: a tab, or a saved view of its surface, which opens the surface with
/// its filter. Its key is `tab-…` or `nav-…` and the surface's or the view's id.
fn nav_item(s: &State, it: mek_ux::nav::Item, own: bool, p: &Pal) -> El {
    let tb = it.tab;
    let on = is_open_item(s, &it);
    let chunk = tb.chunk;
    let level = tb.scope;
    let view = it.view;
    let title = it.title();
    let id = it.id();
    let mut item = row()
        .key(if own { format!("tab-{id}") } else { format!("nav-{id}") })
        .role("tab")
        .label(ui::say(title))
        .a11y_selected(on)
        .focusable(true)
        .gap(ui::sp::X2)
        .center_y()
        .radius(ui::RADIUS)
        .fill(if on { p.sel } else { rune::Color::TRANSPARENT })
        .hover(p.ink.alpha(0.05))
        .on_hover_change(move |_: &mut State, entered: bool, tx: &mut Tx| {
            if entered {
                rune::split::prefetch(chunk);
            }
            tx.live_only();
        })
        .on_press(move |s: &mut State, tx: &mut Tx| {
            s.go_at(level, chunk, tx);
            s.saved = view;
        })
        .child(t(ui::say(title), if on { ui::strong() } else { ui::body() }, if on { p.ink } else { p.muted }))
        .children(view.is_none().then(|| badge_el(level, chunk, p)));
    if on {
        item = item.current(rune::Current::Page);
    }
    item
}

/// A sheet over the bottom of a phone's screen.
fn sheet_view(s: &State, p: &Pal) -> Option<El> {
    let which = s.sheet?;
    let mut list = col().w_full().gap(2.0);
    let title = match which {
        Sheet::Actions => {
            let primary = ui::primary(s.chunk());
            for a in ACTIONS.iter().filter(|a| a.surface() == s.chunk() && Some(a.id) != primary && !ui::navigates(a.id)) {
                let id = a.id;
                list = list.child(
                    row()
                        .key(format!("act-{id}"))
                        .role("button")
                        .label(ui::say(a.label))
                        .focusable(true)
                        .w_full()
                        .h(48.0)
                        .px(12.0)
                        .gap(10.0)
                        .center_y()
                        .radius(ui::RADIUS)
                        .hover(p.ink.alpha(0.05))
                        .on_press(move |s: &mut State, tx: &mut Tx| {
                            s.sheet = None;
                            tx.dispatch_action(id);
                        })
                        .help(a.cli())
                        .child(t(ui::say(a.label), ui::body(), if ui::danger(id) { p.bad } else { p.ink }).grow(1.0).shrink()),
                );
            }
            "Actions"
        }
        Sheet::Nav => {
            list = list.child(nav_sheet(s, p));
            return Some(sheet_frame(list, "Customize navigation", p));
        }
        Sheet::Sessions => {
            list = list.child(account::sheet(s, p));
            return Some(sheet_frame(list, "Your sessions", p));
        }
        Sheet::Repos => {
            list = list.child(repos_view(s, p));
            return Some(sheet_frame(list, "Repositories", p));
        }
        Sheet::Choices => {
            let (body, title) = choices_view(s, p);
            list = list.child(body);
            return Some(sheet_frame(list, &title, p));
        }
        Sheet::More => {
            list = list.child(
                row()
                    .key("you-org")
                    .role("link")
                    .label(s.org.name)
                    .focusable(true)
                    .w_full()
                    .h(48.0)
                    .px(12.0)
                    .center_y()
                    .radius(ui::RADIUS)
                    .hover(p.ink.alpha(0.05))
                    .on_press(|s: &mut State, tx: &mut Tx| s.go_at(Scope::Org, "org", tx))
                    .child(t(s.org.name, ui::body(), p.ink)),
            );
            list = list.child(theme_button(s, p).w_full().h(48.0));
            list = list.child(welcome::setting_button(s, p).w_full().h(48.0));
            list = list.child(nav_customize_button(p).w_full().h(48.0));
            // A phone's tabs are always a row on top: nothing to move there.
            if ui::window_form() != Form::Phone {
                list = list.child(tabs_place_button(s, p).w_full().h(48.0));
            }
            "You"
        }
        Sheet::Create => {
            for id in ["issues.create", "change.create", "repo.add"] {
                let a = ui::action(id);
                list = list.child(
                    row()
                        .key(format!("create-{id}"))
                        .role("button")
                        .label(ui::say(a.label))
                        .focusable(true)
                        .w_full()
                        .h(ui::hit(40.0))
                        .px(12.0)
                        .center_y()
                        .radius(ui::RADIUS)
                        .hover(p.ink.alpha(0.05))
                        .help(a.cli())
                        .on_press(move |s: &mut State, tx: &mut Tx| {
                            s.sheet = None;
                            s.run(id, tx);
                        })
                        .child(t(ui::say(a.label), ui::body(), p.ink)),
                );
            }
            "Create"
        }
    };
    Some(sheet_frame(list, title, p))
}

/// "Customize navigation" (owner, 2026-12-18): start from a persona's preset, then pin, unpin and
/// reorder. Everything not pinned stays behind "More" and in the palette, so nothing leaves the
/// app. The choice is the person's, kept in their session.
fn nav_sheet(s: &State, p: &Pal) -> El {
    use mek_ux::nav::{PRESETS, Pins, pinnable, title};
    let line = |key: String, label: String| row().key(key).role("button").label(label).focusable(true).center_y().radius(ui::RADIUS);
    let mut c = col().key("nav-sheet").w_full().gap(ui::sp::X1).child(t("Start from", ui::meta(), p.muted));
    for preset in PRESETS {
        let on = s.pins.preset_id() == Some(preset.id);
        c = c.child(
            line(format!("nav-preset-{}", preset.id), format!("{}: {}", preset.title, preset.who))
                .role("radio")
                .a11y_selected(on)
                .w_full()
                .min_h(ui::hit(40.0))
                .px(12.0)
                .gap(ui::sp::X2)
                .fill(if on { p.sel } else { rune::Color::TRANSPARENT })
                .hover(p.ink.alpha(0.05))
                .on_press(move |s: &mut State| {
                    s.pins = Pins::Preset(preset);
                    s.nav_more = false;
                })
                .child(t(preset.title, if on { ui::strong() } else { ui::body() }, p.ink))
                .child(t(preset.who, ui::small(), p.muted).shrink()),
        );
    }
    c = c.child(t("Pinned", ui::meta(), p.muted).pt(ui::sp::X3));
    match s.pins.list() {
        None => c = c.child(t("Every tab of where you are, then yours", ui::small(), p.muted).px(12.0)),
        Some([]) => c = c.child(t("Nothing pinned: every tab is under More", ui::small(), p.muted).px(12.0)),
        Some(list) => {
            for (n, chunk) in list.iter().copied().enumerate() {
                let name = title(chunk);
                let mut r = row().key(format!("nav-pin-{chunk}")).w_full().h(ui::hit(36.0)).px(12.0).gap(ui::sp::X1).center_y();
                r = r.child(t(name, ui::body(), p.ink).grow(1.0).shrink());
                if n > 0 {
                    r = r.child(
                        line(format!("nav-raise-{chunk}"), format!("Move {name} up"))
                            .h(ui::hit(32.0))
                            .px(ui::sp::X2)
                            .hover(p.ink.alpha(0.05))
                            .on_press(move |s: &mut State| s.pins.raise(chunk))
                            .child(t("Up", ui::label(), p.muted)),
                    );
                }
                r = r.child(
                    line(format!("nav-unpin-{chunk}"), format!("Unpin {name}"))
                        .h(ui::hit(32.0))
                        .px(ui::sp::X2)
                        .hover(p.ink.alpha(0.05))
                        .on_press(move |s: &mut State| s.pins.unpin(chunk))
                        .child(t("Unpin", ui::label(), p.muted)),
                );
                c = c.child(r);
            }
        }
    }
    let rest: Vec<&'static str> = pinnable().filter(|ch| s.pins.list().is_some_and(|l| !l.contains(ch))).collect();
    if !rest.is_empty() {
        c = c.child(t("Under More", ui::meta(), p.muted).pt(ui::sp::X3));
        let mut chips = row().key("nav-rest").w_full().gap(ui::sp::X1).flex_wrap();
        for chunk in rest {
            let name = title(chunk);
            chips = chips.child(
                line(format!("nav-add-{chunk}"), format!("Pin {name}"))
                    .h(ui::hit(32.0))
                    .px(ui::sp::X3)
                    .border(1.0, p.line)
                    .hover(p.ink.alpha(0.05))
                    .on_press(move |s: &mut State| s.pins.pin(chunk))
                    .child(t(format!("+ {name}"), ui::body(), p.ink)),
            );
        }
        c = c.child(chips);
    }
    c
}

/// A sheet's frame: the bottom of a phone's screen, or a modal in the middle elsewhere.
fn sheet_frame(list: El, title: &str, p: &Pal) -> El {
    let phone = ui::phone();
    let panel = col()
        .key("sheet")
        .role("dialog")
        .label(title.to_string())
        .w(if phone { ui::width() } else { 560.0_f32.min(ui::width() - 48.0) })
        .max_h(ui::height() * if phone { 0.85 } else { 0.8 })
        .px(ui::sp::X4)
        .pt(ui::sp::X2)
        .pb(ui::sp::X6)
        .gap(ui::sp::X2)
        .fill(p.bg)
        .radius(ui::RADIUS)
        .border(1.0, p.line)
        .modal(true, |s: &mut State| {
            s.sheet = None;
            s.evidence = None;
        })
        .on_key(|s: &mut State, ev: &KeyEvent, _tx: &mut Tx| {
            if ev.key == Key::Escape && s.evidence.is_some() {
                s.evidence = None;
                return true;
            }
            false
        })
        .child(
            row().w_full().min_h(44.0).gap(ui::sp::X2).center_y().child(text_wrap_strong(title, p.ink)).child(
                row()
                    .key("sheet-close")
                    .role("button")
                    .label("Close")
                    .focusable(true)
                    .h(44.0)
                    .px(12.0)
                    .center_y()
                    .on_press(|s: &mut State| {
                        s.sheet = None;
                        s.evidence = None;
                    })
                    .child(t("Close", ui::label(), p.muted)),
            ),
        )
        .child(col().w_full().shrink().min_h(0.0).scroll(ScrollSpec { stick_bottom: false }).child(list));
    let scrim = col().key("sheet-scrim").absolute(0.0, 0.0).w_full().h_full().items_center().fill(p.ink.alpha(0.18)).child(panel);
    if phone { scrim.justify_end() } else { scrim.justify_center() }
}

fn text_wrap_strong(s: &str, c: rune::Color) -> El {
    ui::words(s.to_string(), ui::headline()).color(c).wrap().grow(1.0).shrink()
}

/// A badge as drawn: a count in faint text, or a dot where the color says it ("red").
fn badge_el(level: Scope, chunk: &str, p: &Pal) -> El {
    match badge(level, chunk) {
        "red" => row().role("img").label("red").help("main is red").center_y().child(ui::dot(p.bad)),
        "" => el(),
        b => t(b, ui::small(), p.warn).help("Needs you"),
    }
}

/// What waits on you on a tab, from the sample data: a count only where it means "needs you",
/// never a raw total; a red dot where main is red.
fn badge(level: Scope, chunk: &str) -> &'static str {
    match (level, chunk) {
        (Scope::You, "inbox") => "6",
        (Scope::You | Scope::Repo, "changes") => "2",
        (Scope::You | Scope::Repo, "issues") => "2",
        (Scope::Org | Scope::Repo, "security") => "1",
        (Scope::Change, "review") => "3",
        (Scope::Repo, "queue") | (Scope::Change, "ci") => "red",
        _ => "",
    }
}

/// The breadcrumb: org / directory / repository / change, each a way to its scope; the last part
/// opens the switcher. Directories show only when the person chose to see them.
fn breadcrumb(s: &State, p: &Pal) -> El {
    let phone = ui::phone();
    let crumb = |key: String, text_: String, on: bool| {
        row()
            .key(key)
            .role("link")
            .label(text_.clone())
            .focusable(true)
            .h(ui::hit(28.0))
            .px(ui::sp::X1)
            .center_y()
            .radius(ui::RADIUS)
            .hover(p.ink.alpha(0.05))
            .child(t(text_, if on { ui::strong() } else { ui::body() }, if on { p.ink } else { p.muted }))
    };
    let sep = || t("/", ui::body(), p.faint);
    let mut c = row().key("breadcrumb").role("navigation").label("Breadcrumb").gap(ui::sp::X1).center_y().shrink().min_w(0.0);
    let deep = matches!(s.level, Scope::Repo | Scope::Change);
    let dirs: Vec<&'static str> = if deep {
        s.org.dirs_of(&s.repo).unwrap_or_default().iter().map(|d| d.name).collect()
    } else if s.level == Scope::Dir {
        vec![s.org.dir(&s.dir).map_or("", |d| d.name)]
    } else {
        Vec::new()
    };
    let show_dirs = s.repo_nav == RepoNav::ByDirectory && !phone;
    if !phone || s.level == Scope::Org || s.level == Scope::You {
        c = c.child(
            crumb("crumb-org".into(), s.org.name.into(), s.level == Scope::Org)
                .on_press(|s: &mut State, tx: &mut Tx| s.go_at(Scope::Org, "org", tx)),
        );
    }
    if show_dirs {
        for d in dirs {
            if d.is_empty() {
                continue;
            }
            c = c.child(sep()).child(
                crumb(format!("crumb-dir-{d}"), d.into(), s.level == Scope::Dir)
                    .on_press(move |s: &mut State, tx: &mut Tx| s.go_dir(d, tx)),
            );
        }
    } else if s.level == Scope::Dir && !phone {
        c = c.child(sep()).child(crumb(format!("crumb-dir-{}", s.dir), s.dir.clone(), true));
    }
    if deep {
        if !phone {
            c = c.child(sep());
        }
        c = c.child(
            crumb("crumb-repo".into(), s.repo.clone(), s.level == Scope::Repo)
                .on_press(|s: &mut State, tx: &mut Tx| s.go_at(Scope::Repo, "repo", tx)),
        );
    }
    if s.level == Scope::Change {
        c = c.child(sep()).child(
            crumb("crumb-change".into(), format!("#{}", s.number), true)
                .on_press(|s: &mut State, tx: &mut Tx| s.go_at(Scope::Change, "change", tx)),
        );
    }
    c.child(
        row()
            .key("switch-repo")
            .role("button")
            .label("Switch repository")
            .help(s.org.path(&s.repo))
            .focusable(true)
            .h(ui::hit(28.0))
            .min_w(if phone { 44.0 } else { 28.0 })
            .center_y()
            .justify_center()
            .radius(ui::RADIUS)
            .hover(p.ink.alpha(0.05))
            .on_press(|s: &mut State| s.sheet = Some(Sheet::Repos))
            .child(t("▾", ui::body(), p.muted)),
    )
}

fn top(s: &State, cx: &Cx<State>, p: &Pal) -> El {
    let f = ui::form();
    let phone = f == Form::Phone;
    let icon = |key: &str, glyph: &str, name: &str| {
        row()
            .key(key.to_string())
            .role("button")
            .label(name.to_string())
            .help(name.to_string())
            .focusable(true)
            .h(ui::hit(28.0))
            .min_w(ui::hit(28.0))
            .px(ui::sp::X2)
            .gap(ui::sp::X1)
            .center_y()
            .justify_center()
            .radius(ui::RADIUS)
            .hover(p.ink.alpha(0.05))
            .child(t(glyph.to_string(), ui::body(), p.muted))
    };
    let mut bar = row()
        .key("top")
        .role("banner")
        .w_full()
        .h(if phone { 52.0 } else { 48.0 })
        .px(if phone { ui::sp::X2 } else { ui::sp::X6 })
        .gap(if phone { ui::sp::X1 } else { ui::sp::X3 })
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.line)
        .child(breadcrumb(s, p));
    bar = bar.child(ui::spacer()).child(
        row()
            .key("open-palette")
            .role("button")
            .label("Search or run a command")
            .focusable(true)
            .w(match f {
                Form::Phone => 44.0,
                Form::Tablet => 180.0,
                _ => 280.0,
            })
            .h(ui::hit(28.0))
            .px(ui::sp::X3)
            .center_y()
            .radius(ui::RADIUS)
            .border(1.0, p.line)
            .on_press(|s: &mut State, tx: &mut Tx| {
                open_palette(s, tx);
            })
            .help("Search, go anywhere or run a command")
            .child(t(if phone { "" } else { "Search or run a command" }, ui::small(), p.faint).grow(1.0).shrink())
            .child(t(
                // As the keyboard in front of the reader has it, which a build for the web can't know.
                if phone { "⌕".to_owned() } else { cx.shortcut_label(PALETTE).unwrap_or_default() },
                ui::mono(),
                p.faint,
            )),
    );
    if !phone {
        bar = bar.child(icon("create", "+", "Create").on_press(|s: &mut State| s.sheet = Some(Sheet::Create))).child(
            icon("top-inbox", "Inbox", "Inbox: 6 need you")
                .on_press(|s: &mut State, tx: &mut Tx| s.go_at(Scope::You, "inbox", tx))
                .child(t(badge(Scope::You, "inbox"), ui::small(), p.warn)),
        );
    }
    bar.child(icon("avatar", "SR", "You: Sam Rivera").on_press(|s: &mut State| s.sheet = Some(Sheet::More)))
}

/// The theme: system, light or dark, in turn.
fn theme_button(s: &State, p: &Pal) -> El {
    let theme = match s.theme {
        ThemeMode::System => "Theme: system",
        ThemeMode::Light => "Theme: light",
        ThemeMode::Dark => "Theme: dark",
    };
    row()
        .key("theme")
        .role("button")
        .label(theme)
        .help(theme)
        .focusable(true)
        .h(ui::hit(32.0))
        .px(12.0)
        .center_y()
        .radius(ui::RADIUS)
        .hover(p.ink.alpha(0.05))
        .on_press(|s: &mut State| {
            s.theme = match s.theme {
                ThemeMode::System => ThemeMode::Light,
                ThemeMode::Light => ThemeMode::Dark,
                ThemeMode::Dark => ThemeMode::System,
            }
        })
        .child(t(theme, ui::body(), p.ink))
}

/// Moves the tab list to the left or to the top ([`TABS_PLACE`]).
fn tabs_place_button(s: &State, p: &Pal) -> El {
    let label = s.tab_place.action_label();
    row()
        .key("tabs-place")
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .h(ui::hit(32.0))
        .px(ui::sp::X3)
        .center_y()
        .radius(ui::RADIUS)
        .hover(p.ink.alpha(0.05))
        .on_press(|s: &mut State| s.move_tabs())
        .child(t(label, ui::body(), p.ink))
}

/// A surface whose chunk is still on its way: its title and the shape of its rows, never a
/// loading line (owner, 2026-12-19). The page preloads the opened surface's chunk beside main's
/// wasm (`web/index.html`), so this shows for a frame or two at most.
fn placeholder(title: &str, p: &Pal) -> El {
    col()
        .key("placeholder")
        .role("status")
        .label(format!("Opening {title}"))
        .w_full()
        .gap(10.0)
        .padding(4.0)
        .child(t(title, ui::title(), p.ink))
        .child(el().w(420.0).h(10.0).radius(ui::RADIUS).fill(p.line))
        .child(el().w(560.0).h(10.0).radius(ui::RADIUS).fill(p.line.alpha(0.7)))
        .child(el().w(380.0).h(10.0).radius(ui::RADIUS).fill(p.line.alpha(0.5)))
}

fn failed(title: &str, err: &LazyError<SplitError>, p: &Pal) -> El {
    let stale = matches!(err, LazyError::Load(SplitError::Stale { .. }));
    let (line, button) = if stale {
        ("mek was updated. Reload for the new version.".to_string(), "Reload")
    } else {
        (format!("{title} didn't load: {err}."), "Retry")
    };
    col().key("failed").w_full().gap(ui::sp::X4).child(ui::answer(line, Tone::Bad, p)).child(
        ui::btn("retry".into(), button, ui::Btn::Primary, p).label(button).on_press(move |s: &mut State, tx: &mut Tx| {
            let i = s.surface;
            if stale {
                s.slots[i].reload(tx);
            } else {
                s.slots[i].retry(tx);
            }
        }),
    )
}

fn toast(s: &State, p: &Pal) -> Option<El> {
    let msg = s.toast.clone()?;
    let mut bar = row()
        .key("toast")
        .role("status")
        .live_region(rune::LiveRegion::Polite)
        .w_full()
        .min_h(ui::hit(36.0))
        .px(ui::sp::X4)
        .gap(ui::sp::X3)
        .center_y()
        .fill(p.raised)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.line)
        .help(s.last.map(|id| format!("{} · MCP tool {}", ui::action(id).cli(), ui::action(id).tool())).unwrap_or_default())
        .child(t(msg, ui::body(), p.ink).grow(1.0).shrink());
    if s.last.is_some() {
        bar = bar.child(
            row()
                .key("toast-undo")
                .role("button")
                .label("Undo")
                .focusable(true)
                .h(ui::hit(32.0))
                .px(ui::sp::X3)
                .center_y()
                .radius(ui::RADIUS)
                .on_press(|s: &mut State| undo(s))
                .child(t("Undo", ui::label(), p.accent)),
        );
    }
    Some(
        bar.child(
            row()
                .key("toast-close")
                .role("button")
                .label("Dismiss")
                .focusable(true)
                .h(ui::hit(32.0))
                .px(ui::sp::X2)
                .center_y()
                .on_press(|s: &mut State| s.toast = None)
                .child(t("Dismiss", ui::small(), p.muted)),
        ),
    )
}

fn palette_view(s: &State, cx: &Cx<State>, p: &Pal) -> Option<El> {
    let pal_state = s.palette.as_ref()?;
    let phone = ui::phone();
    let rows = palette_rows_at(&pal_state.query.text, phone);
    let sel = pal_state.sel.min(rows.len().saturating_sub(1));
    let mut list = col().key("palette-rows").role("listbox").label("Commands").w_full().gap(0.0);
    for (n, r) in rows.iter().copied().enumerate() {
        let on = n == sel;
        let (label_text, where_, keys, cli) = match r {
            PaletteRow::Action(id) => {
                let a = ui::action(id);
                let keys = if cx.is_action_available(id) { cx.shortcut_label(id) } else { None }
                    .or_else(|| a.key.map(str::to_string))
                    .unwrap_or_default();
                let title = SURFACES.iter().find(|sf| sf.chunk == a.surface()).map_or("", |sf| ui::say(sf.title));
                (ui::say(a.label).to_string(), title, keys, a.cli())
            }
            PaletteRow::Go(i) => (format!("Go to {}", ui::say(SURFACES[i].title)), "", String::new(), {
                let (g, v) = SURFACES[i].reads;
                format!("mek {g} {v}")
            }),
            PaletteRow::Pane(i) => {
                let a = &PANE_ACTIONS[i];
                let keys = cx.shortcut_label(a.id).unwrap_or_else(|| a.key.to_string());
                (a.label.to_string(), "Panes", keys, String::new())
            }
            PaletteRow::TabsPlace => (s.tab_place.action_label().to_string(), "Tabs", String::new(), String::new()),
            PaletteRow::Nav => ("Customize navigation".to_string(), "Tabs", String::new(), String::new()),
            PaletteRow::Term => (welcome::switch_label(s.term()), "You", String::new(), String::new()),
            PaletteRow::Find(i) => {
                let f = &FINDS[i];
                (f.text.to_string(), ui::say(f.kind), String::new(), f.cli.to_string())
            }
            PaletteRow::Concept(i) => {
                let c = &CONCEPTS[i];
                let title = SURFACES.iter().find(|sf| sf.chunk == c.chunk).map_or("", |sf| ui::say(sf.title));
                (format!("{}: {}", c.name, c.line), title, String::new(), String::new())
            }
        };
        list = list.child(
            row()
                .key(palette_key(r))
                .role("option")
                .a11y_selected(on)
                .w_full()
                .h(if phone { 52.0 } else { 28.0 })
                .px(10.0)
                .gap(10.0)
                .center_y()
                .radius(ui::RADIUS)
                .fill(if on { p.sel } else { p.bg })
                .hover(p.ink.alpha(0.04))
                .on_press(move |s: &mut State, tx: &mut Tx| choose(s, r, tx))
                .child(if phone {
                    col().grow(1.0).shrink().gap(2.0).child(t(label_text, ui::body(), p.ink)).child(t(
                        format!("{cli}  ·  {where_}"),
                        ui::mono(),
                        p.fact,
                    ))
                } else {
                    t(label_text, ui::body(), p.ink).grow(1.0).shrink()
                })
                .child(if phone { el() } else { t(where_, ui::small(), p.faint).w(96.0) })
                .child(t(keys, ui::mono(), p.muted).w(if phone { 52.0 } else { 80.0 }))
                .child(if phone { el() } else { t(cli, ui::mono(), p.fact).w(170.0) }),
        );
    }
    if rows.is_empty() {
        list = list.child(t("No command matches", ui::body(), p.muted).padding(10.0));
    }
    let panel = col()
        .key("palette")
        .role("dialog")
        .label("Command palette")
        .w(if phone { ui::width() } else { 640.0_f32.min(ui::width() - 24.0) })
        .h(if phone { ui::height() } else { 36.0 + 1.0 + 360.0 + 26.0 + 2.0 })
        .fill(p.bg)
        .border(if phone { 0.0 } else { 1.0 }, p.line)
        .radius(if phone { 0.0 } else { ui::RADIUS })
        .modal(true, |s: &mut State| s.palette = None)
        .on_key(move |s: &mut State, ev: &KeyEvent, tx: &mut Tx| {
            // The text field keeps its own keys, so these are for the focus anywhere else in the panel.
            match ev.key {
                Key::Down | Key::Up => return move_selection(s, ev, phone, tx),
                Key::Escape => s.palette = None,
                Key::Enter => choose_selected(s, phone, tx),
                _ => return false,
            }
            true
        })
        .child(
            text_input(&pal_state.query, ui::body())
                .color(p.ink)
                .key("palette-input")
                .label("Search or run a command")
                .active_descendant(rows.get(sel).map(|r| palette_key(*r)).unwrap_or_default())
                .w_full()
                .h(if phone { 52.0 } else { 36.0 })
                .px(12.0)
                .align_y(Align::Center)
                .single_line()
                .placeholder("Type a command, an action id or `mek …`", p.faint)
                .autofocus()
                .on_edit(|s: &mut State| &mut s.palette.get_or_insert_with(|| Palette { query: TextEdit::new(""), sel: 0 }).query)
                .on_input_key(move |s: &mut State, ev: &KeyEvent, tx: &mut Tx| move_selection(s, ev, phone, tx))
                .on_submit(move |s: &mut State, tx: &mut Tx| choose_selected(s, phone, tx))
                // Other text, other rows: the best match is the first, at the top of the list.
                .on_input_change(|s: &mut State, tx: &mut Tx| {
                    if let Some(pal) = s.palette.as_mut() {
                        pal.sel = 0;
                        tx.scroll_to_y("palette-scroll", 0.0);
                    }
                }),
        )
        .child(el().w_full().h(1.0).fill(p.line))
        .child(col().key("palette-scroll").w_full().grow(1.0).shrink().min_h(0.0).scroll(ScrollSpec { stick_bottom: false }).child(list))
        .child(row().w_full().h(26.0).px(10.0).gap(14.0).center_y().border_sides([1.0, 0.0, 0.0, 0.0], p.line).child(t(
            format!("{} actions, each a `mek` command and an MCP tool", ACTIONS.len()),
            ui::small(),
            p.faint,
        )));
    Some(
        row()
            .key("scrim")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .pt(if phone { 0.0 } else { 72.0_f32.min(ui::height() * 0.1) })
            .justify_center()
            .items_start()
            .fill(p.ink.alpha(0.18))
            .child(panel),
    )
}

thread_local! {
    /// Set while `ahead` draws a surface that isn't open, to lay out its text.
    static AHEAD: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Draws surface `s.ahead`, unmounted, so its text is shaped before anyone opens it: a first
/// visit then costs what a second one does (`Tx::prepare_text`).
fn ahead(s: &State, cx: &mut Cx<State>) -> El {
    AHEAD.set(Some(s.ahead.min(SURFACES.len() - 1)));
    let el = view(s, cx);
    AHEAD.set(None);
    el
}

/// The height of a pane's header.
pub const PANE_HEAD_H: f32 = 28.0;

/// The space between panes, and around them when there are several.
const GUTTER: f32 = ui::sp::X1;

/// What a pane's header says: where its view is, and which tab.
pub fn pane_title(r: &Route) -> String {
    let tab = ui::say(
        TABS.iter().find(|t| t.chunk == SURFACES[r.surface].chunk && t.scope == r.level).map_or(SURFACES[r.surface].title, |t| t.title),
    );
    match r.level {
        Scope::You => format!("Yours · {tab}"),
        Scope::Org => format!("{} · {tab}", r.owner),
        Scope::Dir => format!("{}/ · {tab}", r.dir),
        Scope::Repo => format!("{} · {tab}", r.repo),
        Scope::Change => format!("{} #{} · {tab}", r.repo, r.number),
    }
}

/// A small icon drawn with boxes, so it needs no glyph: a frame, split by a line across or
/// down, filled when on.
fn pane_icon(split: Option<Dir>, filled: bool, p: &Pal) -> El {
    let frame = el().w(14.0).h(12.0).border(1.25, p.muted).fill(if filled { p.muted.alpha(0.35) } else { rune::Color::TRANSPARENT });
    match split {
        Some(Dir::Right) => frame.child(el().absolute(6.25, 0.0).w(1.25).h(12.0).fill(p.muted)),
        Some(Dir::Down) => frame.child(el().absolute(0.0, 5.25).w(14.0).h(1.25).fill(p.muted)),
        None => frame,
    }
}

/// One of a pane header's buttons: quiet, named, with its key in the help, as this platform
/// writes it.
fn pane_button(cx: &Cx<State>, key: &str, action: &'static str, icon: El, p: &Pal) -> El {
    let a = PANE_ACTIONS.iter().find(|a| a.id == action).expect("a pane action");
    let keys = cx.shortcut_label(a.id).unwrap_or_else(|| a.key.to_string());
    row()
        .key(key.to_string())
        .role("button")
        .label(a.label)
        .help(format!("{}  ·  {keys}", a.label))
        .focusable(true)
        .w(24.0)
        .h(24.0)
        .center_y()
        .justify_center()
        .radius(ui::RADIUS)
        .hover(p.ink.alpha(0.06))
        .on_press(move |s: &mut State, tx: &mut Tx| {
            pane_action(s, action, tx);
        })
        .child(icon)
}

/// A pane's slim header: its title, and on the focused or pointed-at pane, split right, split
/// down, maximize and close. One pane has nothing to maximize or close.
fn pane_head(s: &State, cx: &Cx<State>, id: PaneId, title: String, p: &Pal) -> El {
    let focused = id == s.panes.focus();
    let many = s.panes.len() > 1;
    let mut head = row()
        .key("pane-head")
        .w_full()
        .h(PANE_HEAD_H)
        .pl(ui::sp::X3)
        .pr(ui::sp::X1)
        .gap(2.0)
        .center_y()
        .child(t(title, ui::small(), if focused && many { p.ink } else { p.muted }).grow(1.0).shrink());
    if focused || s.pane_hover == Some(id) {
        head = head
            .child(pane_button(cx, "pane-split-right", "app.pane.split-right", pane_icon(Some(Dir::Right), false, p), p))
            .child(pane_button(cx, "pane-split-down", "app.pane.split-down", pane_icon(Some(Dir::Down), false, p), p));
        if many {
            let max = s.panes.maximized() == Some(id);
            head = head
                .child(pane_button(cx, "pane-maximize", "app.pane.maximize", pane_icon(None, max, p), p).a11y_selected(max))
                .child(pane_button(cx, "pane-close", "app.pane.close", t("×", ui::body(), p.muted), p));
        }
    }
    head
}

/// Pane `id`, drawn with its own view: its header (not on a phone), then its surface. `size`:
/// its size in points when it shares the window, so the surface lays out for the pane.
fn pane_el(s: &State, cx: &mut Cx<State>, id: PaneId, size: Option<(f32, f32)>, p: &Pal) -> El {
    let focused = id == s.panes.focus();
    let phone = ui::window_form() == Form::Phone;
    let many = size.is_some();
    ui::drawing_pane(ui::Drawing { id, focused, size }, || {
        let i = s.shown();
        let title = ui::say(SURFACES[i].title);
        let route = if focused { s.here() } else { s.panes.view(id).map_or_else(|| s.here(), |v| v.route.clone()) };
        let body = LazyView::new(&s.slots[i])
            .region("surface", title)
            .announce_failed(move |err| format!("{title} failed to load: {err}"))
            .placeholder(|| placeholder(title, p))
            .failed(|err| failed(title, err, p))
            .ready(|m| (m.render)(s, cx))
            .finish()
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0);
        let content = col()
            .key("content")
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .px(ui::pad())
            .pt(if phone || !many { ui::sp::X3 } else { ui::sp::X2 })
            .pb(if phone { ui::sp::X3 } else { ui::sp::X6 })
            .gap(ui::sp::X4)
            .child(body);
        let mut pane = col().key(format!("pane-{id}")).role("region").label(pane_title(&route)).w_full().h_full().min_w(0.0).min_h(0.0);
        if !phone {
            pane = pane.child(pane_head(s, cx, id, pane_title(&route), p));
        }
        pane = pane.child(content);
        if many {
            pane = pane.radius(ui::RADIUS).border(1.0, if focused { p.accent.alpha(0.55) } else { p.line }).fill(p.bg);
        }
        pane.on_any_press(move |s: &mut State, _b: rune::PointerButton, e: rune::PointerEvent, tx: &mut Tx| {
            if e.x >= 0.0 && e.y >= 0.0 && e.x <= e.w && e.y <= e.h {
                s.focus_pane(id, tx);
            }
        })
        .on_hover_change(move |s: &mut State, on: bool, _tx: &mut Tx| {
            if on {
                s.pane_hover = Some(id);
            } else if s.pane_hover == Some(id) {
                s.pane_hover = None;
            }
        })
        .chain_on_focus_within_change(move |s: &mut State, on: bool, tx: &mut Tx| {
            if on {
                s.focus_pane(id, tx);
            }
        })
    })
}

/// The gutter between a split's two sides: drag it, or focus it and press the arrows, to share
/// the space differently. `span`: the split's size along its axis, in points.
fn gutter(path: Vec<bool>, dir: Dir, ratio: f32, span: f32, p: &Pal) -> El {
    let key = format!("gutter-{}", path.iter().map(|b| if *b { '1' } else { '0' }).collect::<String>());
    let g = el()
        .key(key)
        .role("separator")
        .label("Resize the panes")
        .help("Drag to resize")
        .focusable(true)
        .radius(ui::RADIUS)
        .hover(p.accent.alpha(0.3));
    let g = match dir {
        Dir::Right => g.w(GUTTER).h_full().cursor(rune::Cursor::ResizeColumn),
        Dir::Down => g.h(GUTTER).w_full().cursor(rune::Cursor::ResizeRow),
    };
    let step_path = path.clone();
    g.on_drag(move |s: &mut State, d: &mut rune::Drag, _tx: &mut Tx| match d.phase {
        rune::Phase::Down => d.data = ratio,
        _ if d.cancelled() => {
            s.panes.set_ratio(&path, d.data);
        }
        _ => {
            let moved = if dir == Dir::Right { d.dx } else { d.dy };
            s.panes.set_ratio(&path, d.data + moved / span.max(1.0));
        }
    })
    .on_step(move |s: &mut State, delta: i32, _tx: &mut Tx| {
        s.panes.set_ratio(&step_path, ratio + delta as f32 * 0.05);
    })
    .role("separator")
}

/// The split tree, drawn: each split a row or a column of its two sides and a gutter, each
/// leaf a pane. `r`: this node's share of the panes' area; `area`: that area in points.
fn tree_el(s: &State, cx: &mut Cx<State>, node: &Node, path: &mut Vec<bool>, r: [f32; 4], area: (f32, f32), p: &Pal) -> El {
    match node {
        Node::Leaf(id) => {
            let size = ((area.0 * r[2] - GUTTER).max(0.0), (area.1 * r[3] - GUTTER - PANE_HEAD_H).max(0.0));
            pane_el(s, cx, *id, Some(size), p)
        }
        Node::Split { dir, ratio, a, b } => {
            let (ra, rb) = match dir {
                Dir::Right => ([r[0], r[1], r[2] * ratio, r[3]], [r[0] + r[2] * ratio, r[1], r[2] * (1.0 - ratio), r[3]]),
                Dir::Down => ([r[0], r[1], r[2], r[3] * ratio], [r[0], r[1] + r[3] * ratio, r[2], r[3] * (1.0 - ratio)]),
            };
            path.push(false);
            let ea = tree_el(s, cx, a, path, ra, area, p);
            path.pop();
            path.push(true);
            let eb = tree_el(s, cx, b, path, rb, area, p);
            path.pop();
            let span = match dir {
                Dir::Right => area.0 * r[2],
                Dir::Down => area.1 * r[3],
            };
            let side = |e: El, share: f32| match dir {
                Dir::Right => e.grow(share).h_full().min_w(0.0),
                Dir::Down => e.grow(share).w_full().min_h(0.0),
            };
            let key = format!("split-{}", path.iter().map(|b| if *b { '1' } else { '0' }).collect::<String>());
            match dir {
                Dir::Right => row(),
                Dir::Down => col(),
            }
            .key(key)
            .w_full()
            .h_full()
            .min_w(0.0)
            .min_h(0.0)
            .child(side(ea, *ratio))
            .child(gutter(path.clone(), *dir, *ratio, span, p))
            .child(side(eb, 1.0 - ratio))
        }
    }
}

/// The panes: the focused one alone on a phone, while laying out ahead, or when it is the only
/// one or maximized; otherwise the split tree, each pane sized for what it has.
fn panes_view(s: &State, cx: &mut Cx<State>, p: &Pal) -> El {
    let wf = ui::window_form();
    let alone = wf == Form::Phone || AHEAD.get().is_some() || s.panes.visible().len() == 1;
    // The top bar, and the tab row under it where the tabs are on top.
    let above = 48.0 + if ui::tabs_on_top(wf) { ui::TAB_ROW_H } else { 0.0 };
    if alone {
        let id = s.panes.maximized().unwrap_or(s.panes.focus());
        let framed = s.panes.maximized().is_some() && wf != Form::Phone;
        let pane = if framed {
            let size = (ui::window_width() - ui::nav_w(wf) - 2.0 * GUTTER, ui::height() - above - 2.0 * GUTTER - PANE_HEAD_H);
            pane_el(s, cx, id, Some(size), p)
        } else {
            pane_el(s, cx, id, None, p)
        };
        return col().key("panes").w_full().grow(1.0).shrink().min_h(0.0).padding(if framed { GUTTER } else { 0.0 }).child(pane);
    }
    let area = (ui::window_width() - ui::nav_w(wf) - 2.0 * GUTTER, ui::height() - above - 2.0 * GUTTER);
    let tree = tree_el(s, cx, s.panes.root(), &mut Vec::new(), [0.0, 0.0, 1.0, 1.0], area, p);
    col().key("panes").w_full().grow(1.0).shrink().min_h(0.0).padding(GUTTER).child(tree)
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let p = pal(s.dark(cx));
    let f = ui::form();
    ui::set_tabs_on_top(s.tab_place == TabPlace::Top);
    ui::set_term(s.term());
    if let Some(real) = &s.real {
        // Enter opens the focused link or presses the focused button, as on any web page.
        cx.press_on_return();
        return real::view(s, real, cx);
    }
    if s.welcome {
        return welcome::view(&p);
    }
    let on_top = ui::tabs_on_top(ui::window_form());
    let mut main = col().key("main").role("main").grow(1.0).shrink().min_w(0.0).h_full().child(top(s, cx, &p));
    if on_top {
        main = main.child(tab_list(s, &p));
    }
    let main = main.child(panes_view(s, cx, &p));
    let banner = s.sample_banner.then(|| real::sample_banner(&p));
    let shell = if on_top {
        col().w_full().grow(1.0).shrink().min_h(0.0).child(main)
    } else {
        row().w_full().grow(1.0).shrink().min_h(0.0).child(tab_list(s, &p)).child(main)
    };
    let [sa_top, sa_right, sa_bottom, sa_left] = cx.safe_area();
    let mut root = col()
        .key("root")
        .w_full()
        .h_full()
        .pt(sa_top)
        .pr(sa_right)
        .pb(sa_bottom)
        .pl(sa_left)
        .fill(p.bg)
        // Instant by default: every change lands in the next frame, with no tween or fade, hover
        // and selection fills included. Only `delight` animates.
        .motion(rune::Spring::NONE)
        .instant_changes()
        .instant_entrances()
        .hover_motion_within(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .key_context(s.chunk())
        .on_action_id(PALETTE, |s: &mut State, tx: &mut Tx| open_palette(s, tx));
    if let Some(banner) = banner {
        root = root.child(banner);
    }
    root = root.child(shell);
    // A phone shows one pane: nothing there splits, so neither the keys nor the palette offer it.
    if f != Form::Phone {
        for id in PANE_ACTIONS.iter().map(|a| a.id).chain([CLOSE_OR_WINDOW]) {
            root = root.on_action_id(id, move |s: &mut State, tx: &mut Tx| pane_action(s, id, tx));
        }
    }
    // The actions of every surface on screen: a press in a pane focuses it first, then its
    // button dispatches; keys stay with the focused pane's surface (`key_context`).
    let mut on_screen: Vec<&'static str> = vec![s.chunk()];
    for id in s.panes.visible().into_iter().filter(|id| *id != s.panes.focus()) {
        if let Some(v) = s.panes.view(id) {
            let c = SURFACES[v.route.surface].chunk;
            if !on_screen.contains(&c) {
                on_screen.push(c);
            }
        }
    }
    for a in ACTIONS.iter().filter(|a| on_screen.contains(&a.surface())) {
        let id = a.id;
        root = root.on_action_id(id, move |s: &mut State, tx: &mut Tx| perform(s, id, tx));
    }
    if let Some(toast) = toast(s, &p) {
        root = root.child(toast);
    }
    // A pane narrower than a tablet lays out as a phone does, so its sheets show at any width.
    if let Some(sheet) = sheet_view(s, &p) {
        root = root.child(sheet);
    }
    if let Some(palette) = palette_view(s, cx, &p) {
        root = root.child(palette);
    }
    if let Some(d) = delight::view(s, s.reduced || cx.is_reduced_motion(), &p) {
        root = root.child(d);
    }
    root
}

macro_rules! scenes {
    ($($chunk:literal),* $(,)?) => {
        /// One scene per surface, for `--snap` renders: `--scene review`, `--scene billing-dark`.
        const SCENES: &[(&str, fn(&mut State))] = &[
            // The first screen of the web app before anything has come: its static first frame.
            ("live", |s: &mut State| s.real = Some(real::Real::new(real::Page::Repositories))),
            ("welcome", |s: &mut State| s.welcome = true),
            ("welcome-dark", |s: &mut State| {
                s.welcome = true;
                s.theme = ThemeMode::Dark;
            }),
            ("changes-pull-requests", |s: &mut State| {
                s.surface = SURFACES.iter().position(|x| x.chunk == "changes").unwrap_or(0);
                s.term = Some(mek_ux::term::Term::PullRequest);
            }),
            $(
                ($chunk, |s: &mut State| s.surface = SURFACES.iter().position(|x| x.chunk == $chunk).unwrap_or(0)),
                (concat!($chunk, "-dark"), |s: &mut State| {
                    s.surface = SURFACES.iter().position(|x| x.chunk == $chunk).unwrap_or(0);
                    s.theme = ThemeMode::Dark;
                }),
            )*
        ];
    };
}

scenes!(
    "inbox",
    "changes",
    "repos",
    "agents",
    "search",
    "org",
    "people",
    "insights",
    "billing",
    "dir",
    "repo",
    "code",
    "issues",
    "milestones",
    "queue",
    "pipeline",
    "security",
    "settings",
    "change",
    "review",
    "ci",
    "files"
);

/// The app, for the desktop, the web and headless tests.
pub fn app() -> App<State> {
    let app = App::new(AppSpec {
        setup: Some(setup),
        poll: Some(poll),
        scenes: SCENES,
        min_size: Some((360.0, 560.0)),
        ..AppSpec::new("mek", (1280.0, 800.0), State::new, view)
    })
    .keymap(keymap())
    .on_visibility(|s: &mut State, visible: bool, tx: &mut Tx| {
        s.visible = visible;
        if s.real.is_some() {
            // Coming back reads nothing: the screen stays until a person asks again.
        } else if visible {
            tx.wake_after(LIVE_EVERY);
        } else {
            // A phone's browser may never send `pagehide`: a hidden page is the last sure moment.
            s.keep_window();
            if cfg!(target_arch = "wasm32") {
                first_frame::keep(s, tx);
            }
        }
    })
    .on_url_change(on_url);
    #[cfg(target_arch = "wasm32")]
    let app = app.on_quit(first_frame::keep);
    let handle = app.handle();
    app.same_tab_router(move |url| {
        if parse_route(url).is_none() {
            return false;
        }
        let url = url.to_string();
        handle.update(move |s, tx| {
            on_url(s, &url, tx);
            s.set_url(url, true, tx);
        });
        true
    })
}

/// Starts the app: the desktop's `main` and the web's entry point.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen::prelude::wasm_bindgen(start))]
pub fn start() {
    app().run();
}

#[cfg(test)]
mod tests;
