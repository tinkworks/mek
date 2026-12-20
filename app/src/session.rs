//! The window as a session to keep, and the window a kept session brings back (owner,
//! 2026-12-18: mek remembers the sessions you had open and resumes where you left off, from the
//! web, the desktop or the command line).
//!
//! The format is mek-ux's (`mek_ux::session`), the one the server stores and `mek session view`
//! reads. The window keeps what the tab list pins when it isn't the org's default (its `nav` setting). Each pane keeps its address and how it shows it: the selected row, review's lens and
//! scope, and whether the detail is open. What is only on screen for a moment (a sheet, the
//! palette, a hover) isn't kept.

use mek_ux::session::{self as kept, Session};
use rune::Tx;

use crate::panes::{self, Dir, Tree};
use crate::{BASE, PaneView, REPOS, Route, State, TENANT, TabPlace, ThemeMode, ViewState, fill, parse_route, tab_route};
use mek_ux::{SURFACES, Scope};

/// The path of `r` under `/app`: what a kept pane holds.
fn path_of(r: &Route) -> String {
    let chunk = SURFACES[r.surface].chunk;
    let route = tab_route(chunk, r.level).unwrap_or(SURFACES[r.surface].route);
    let full = fill(route, &r.owner, &r.dir, &r.repo, r.number);
    match full.strip_prefix(BASE) {
        Some("") | None => "/".into(),
        Some(rest) => rest.into(),
    }
}

fn pane_of(v: &PaneView) -> kept::Pane {
    let sel = v.view.sel.get(v.route.surface).copied().unwrap_or(0);
    kept::Pane {
        path: path_of(&v.route),
        lens: u8::try_from(v.view.lens).unwrap_or(0),
        scope: u8::try_from(v.view.scope.min(3)).unwrap_or(3),
        sel: u16::try_from(sel).unwrap_or(0),
        detail: v.view.detail_open,
    }
}

/// The view a kept pane names. A path that is no route of the app (one from a later version, say)
/// opens the inbox, so a session always restores.
fn view_of(p: &kept::Pane) -> PaneView {
    let route = parse_route(&format!("{BASE}{}", p.path)).unwrap_or_else(inbox_route);
    let mut view = ViewState::default();
    if let Some(sel) = view.sel.get_mut(route.surface) {
        *sel = usize::from(p.sel);
    }
    view.lens = usize::from(p.lens);
    view.scope = usize::from(p.scope.min(3));
    view.detail_open = p.detail;
    PaneView { route, view }
}

/// Where a new window starts: your inbox.
fn inbox_route() -> Route {
    Route { surface: 0, level: Scope::You, owner: TENANT.into(), dir: String::new(), repo: REPOS[0].into(), number: 412 }
}

fn node_of(t: &Tree<PaneView>) -> kept::Node {
    match t {
        Tree::Pane(v) => kept::Node::Pane(pane_of(v)),
        Tree::Split { dir, ratio, a, b } => kept::Node::Split {
            right: *dir == Dir::Right,
            share: share_of(*ratio),
            first: Box::new(node_of(a)),
            second: Box::new(node_of(b)),
        },
    }
}

/// A split's share in thousandths, within what the format allows.
fn share_of(ratio: f32) -> u16 {
    let r = if ratio.is_finite() { ratio } else { 0.5 };
    // In range by the clamp; the cast only drops the fraction.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let thousandths = (r * 1000.0).round().clamp(f32::from(kept::MIN_SHARE), f32::from(kept::MAX_SHARE)) as u16;
    thousandths
}

fn tree_of(n: &kept::Node) -> Tree<PaneView> {
    match n {
        kept::Node::Pane(p) => Tree::Pane(view_of(p)),
        kept::Node::Split { right, share, first, second } => Tree::Split {
            dir: if *right { Dir::Right } else { Dir::Down },
            ratio: f32::from(*share) / 1000.0,
            a: Box::new(tree_of(first)),
            b: Box::new(tree_of(second)),
        },
    }
}

/// The window as it is now, to keep.
pub fn session_of(s: &State) -> Session {
    let mut layout = s.panes.clone();
    let here = PaneView { route: s.here(), view: s.view_state() };
    if let Some(v) = layout.view_mut(layout.focus()) {
        *v = here;
    }
    let order = layout.leaves();
    let index = |id| order.iter().position(|x| *x == id);
    Session {
        tabs: match s.tab_place {
            TabPlace::Side => kept::Tabs::Side,
            TabPlace::Top => kept::Tabs::Top,
        },
        theme: match s.theme {
            ThemeMode::System => kept::Theme::System,
            ThemeMode::Light => kept::Theme::Light,
            ThemeMode::Dark => kept::Theme::Dark,
        },
        pins: (s.pins != s.org.pins()).then(|| s.pins.clone()),
        focus: index(layout.focus()).unwrap_or(0),
        maximized: layout.maximized().and_then(index),
        root: node_of(&layout.tree()),
    }
}

impl State {
    /// Brings back a kept window: its panes, each where it was and showing what it showed, the
    /// focus, the tab list's place and the theme. The address becomes the focused pane's.
    pub fn restore(&mut self, k: &Session, tx: &mut Tx) {
        self.tab_place = match k.tabs {
            kept::Tabs::Side => TabPlace::Side,
            kept::Tabs::Top => TabPlace::Top,
        };
        self.theme = match k.theme {
            kept::Theme::System => ThemeMode::System,
            kept::Theme::Light => ThemeMode::Light,
            kept::Theme::Dark => ThemeMode::Dark,
        };
        self.pins = k.pins.clone().unwrap_or_else(|| self.org.pins());
        self.nav_more = false;
        self.panes = panes::Layout::from_tree(tree_of(&k.root), k.focus, k.maximized);
        self.pane_hover = None;
        for id in self.panes.leaves() {
            if let Some(i) = self.panes.view(id).map(|v| v.route.surface) {
                self.slots[i].load(tx);
            }
        }
        self.load_focused(tx);
        tx.instant();
    }
}
