//! What the one tab list shows: a short list of pinned surfaces, then everything else behind one
//! "More" (owner, 2026-12-18: what belongs on top depends on the person; a solo developer wants
//! their open changes and their milestones, a team or an enterprise more tools at hand, and none
//! of it set in stone). A [`Preset`] is a starting list for a persona; a person pins, unpins and
//! reorders from there, and their list is kept in their session.
//!
//! A pin is a surface or a saved [`View`] of one: a filter of a list, such as the changes that
//! wait on you, which is the same filter as the surface's `mek` command takes.
//!
//! A pin names a surface, not a route: it opens at the scope the person is at when that scope has
//! the surface as a tab, else at the nearest broader scope that does. So "Changes" under one
//! repository is that repository's changes, and at your scope it is all of yours, and the list
//! never shows the same surface twice.

use crate::{Scope, TABS, Tab, tabs};

/// A starting list for a persona.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preset {
    /// Its name in a session: lowercase letters.
    pub id: &'static str,
    pub title: &'static str,
    /// Whom it suits, in a few words.
    pub who: &'static str,
    /// The surfaces pinned, in order, by chunk. `None`: every tab of the scope, then yours.
    pub pins: Option<&'static [&'static str]>,
}

/// The presets, in the order the app offers them. The first is a new person's.
pub static PRESETS: &[Preset] = &[
    Preset { id: "solo", title: "Solo", who: "One person and their agents", pins: Some(&["changes", "milestones", "inbox"]) },
    Preset {
        id: "team",
        title: "Team",
        who: "Reviewing others' work",
        pins: Some(&["inbox", "changes", "queue", "milestones", "issues", "security", "insights"]),
    },
    Preset {
        id: "admin",
        title: "Admin",
        who: "Access, money and policy",
        pins: Some(&["inbox", "people", "security", "billing", "insights", "settings"]),
    },
    Preset { id: "all", title: "Everything", who: "Every tab, nothing folded", pins: None },
];

/// A saved view: a surface's list, filtered. Its arguments are the surface's own operation's
/// parameters (`mek pr list --waits you`), so the app, the command line and an agent see the same
/// list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    /// Its name in a session: lowercase letters and `-`.
    pub id: &'static str,
    /// The surface it filters.
    pub chunk: &'static str,
    pub title: &'static str,
    /// The operation's parameters, name and value.
    pub args: &'static [(&'static str, &'static str)],
}

/// The saved views a person can pin.
pub static VIEWS: &[View] = &[
    View { id: "changes-waiting-on-me", chunk: "changes", title: "Waiting on me", args: &[("waits", "you")] },
    View { id: "changes-by-agents", chunk: "changes", title: "Agents' changes", args: &[("by", "agent")] },
    View { id: "issues-blocked", chunk: "issues", title: "Blocked issues", args: &[("state", "blocked")] },
    View { id: "issues-claimed", chunk: "issues", title: "Claimed issues", args: &[("state", "claimed")] },
];

/// The saved view `id`, if it is one.
pub fn view(id: &str) -> Option<&'static View> {
    VIEWS.iter().find(|v| v.id == id)
}

impl View {
    /// The value of parameter `name`, if the view sets it.
    pub fn arg(&self, name: &str) -> Option<&'static str> {
        self.args.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
    }

    /// What a person types for the same list.
    pub fn cli(&self, reads: (&str, &str)) -> String {
        let mut out = format!("mek {} {}", reads.0, reads.1);
        for (n, v) in self.args {
            out.push_str(&format!(" --{n} {v}"));
        }
        out
    }
}

/// The most surfaces a person pins.
pub const MAX_PINS: usize = 12;

/// A person's tab list: a preset as it ships, or their own pins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pins {
    Preset(&'static Preset),
    Own(Vec<&'static str>),
}

impl Default for Pins {
    fn default() -> Self {
        Pins::Preset(&PRESETS[0])
    }
}

impl Pins {
    /// The preset `id`, if it is one.
    pub fn preset(id: &str) -> Option<Pins> {
        PRESETS.iter().find(|p| p.id == id).map(Pins::Preset)
    }

    /// A person's own list: each a surface [`pinnable`] names, each once, at most [`MAX_PINS`].
    /// `None` when any isn't.
    pub fn own<'a>(chunks: impl IntoIterator<Item = &'a str>) -> Option<Pins> {
        let mut out: Vec<&'static str> = Vec::new();
        for c in chunks {
            let known = pinnable().find(|p| *p == c)?;
            if out.contains(&known) || out.len() >= MAX_PINS {
                return None;
            }
            out.push(known);
        }
        Some(Pins::Own(out))
    }

    /// The surfaces pinned, in order. `None`: every tab.
    pub fn list(&self) -> Option<&[&'static str]> {
        match self {
            Pins::Preset(p) => p.pins,
            Pins::Own(v) => Some(v),
        }
    }

    /// The preset it is, if the person hasn't changed it.
    pub fn preset_id(&self) -> Option<&'static str> {
        match self {
            Pins::Preset(p) => Some(p.id),
            Pins::Own(_) => None,
        }
    }

    /// The list as the person's own, to change: a preset's pins, or for "every tab", every
    /// surface that can be pinned.
    pub fn to_own(&self) -> Vec<&'static str> {
        match self.list() {
            Some(v) => v.to_vec(),
            None => pinnable().take(MAX_PINS).collect(),
        }
    }

    pub fn is_pinned(&self, chunk: &str) -> bool {
        self.list().is_none_or(|v| v.contains(&chunk))
    }

    /// Pins `chunk` last. Nothing when it is pinned already, can't be, or the list is full.
    pub fn pin(&mut self, chunk: &str) {
        let mut v = self.to_own();
        if let Some(c) = pinnable().find(|p| *p == chunk)
            && !v.contains(&c)
            && v.len() < MAX_PINS
        {
            v.push(c);
            *self = Pins::Own(v);
        }
    }

    pub fn unpin(&mut self, chunk: &str) {
        let mut v = self.to_own();
        v.retain(|c| *c != chunk);
        *self = Pins::Own(v);
    }

    /// Moves `chunk` one place up the list.
    pub fn raise(&mut self, chunk: &str) {
        let mut v = self.to_own();
        if let Some(i) = v.iter().position(|c| *c == chunk)
            && i > 0
        {
            v.swap(i, i - 1);
        }
        *self = Pins::Own(v);
    }
}

/// Every surface a person can pin, in [`TABS`] order, once each: a tab at your scope, an
/// organization's, a directory's or a repository's. Not a change's own tabs, which belong to one
/// change, nor an overview, which is the breadcrumb's. Then every saved view.
pub fn pinnable() -> impl Iterator<Item = &'static str> {
    TABS.iter()
        .enumerate()
        .filter(|(_, t)| t.scope != Scope::Change && t.title != "Overview")
        .filter(|(i, t)| !TABS[..*i].iter().any(|u| u.chunk == t.chunk))
        .map(|(_, t)| t.chunk)
        .chain(VIEWS.iter().map(|v| v.id))
}

/// What a pin is called in the list: its tab's title, or its view's.
pub fn title(pin: &str) -> &'static str {
    view(pin).map_or_else(|| TABS.iter().find(|t| t.chunk == pin).map_or("", |t| t.title), |v| v.title)
}

/// The tab a pin opens at `level`: the scope's own, else the nearest broader scope's, else (for
/// a surface only an organization or a repository has, such as billing at your scope) its first
/// tab outside a change.
pub fn resolve(chunk: &str, level: Scope) -> Option<&'static Tab> {
    let chunk = view(chunk).map_or(chunk, |v| v.chunk);
    [Scope::Change, Scope::Repo, Scope::Dir, Scope::Org, Scope::You]
        .into_iter()
        .filter(|s| *s <= level)
        .find_map(|s| TABS.iter().find(|t| t.scope == s && t.chunk == chunk))
        .or_else(|| TABS.iter().find(|t| t.scope != Scope::Change && t.chunk == chunk))
}

/// One item of the tab list: a tab, or a saved view of its surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Item {
    pub tab: &'static Tab,
    pub view: Option<&'static View>,
}

impl Item {
    const fn tab(tab: &'static Tab) -> Item {
        Item { tab, view: None }
    }

    pub fn title(&self) -> &'static str {
        self.view.map_or(self.tab.title, |v| v.title)
    }

    /// Its key in the list: the surface, or the view.
    pub fn id(&self) -> &'static str {
        self.view.map_or(self.tab.chunk, |v| v.id)
    }
}

/// The tab list at `level`: what shows, and what waits behind "More".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arranged {
    pub shown: Vec<Item>,
    pub more: Vec<Item>,
}

/// Arranges the tab list at `level` for `pins`. With every tab, the scope's tabs then yours, as
/// before pins. Otherwise a change's own tabs (its overview, review, checks and files) lead, as
/// they are one change's views; then the pins, each once; then the scope's other tabs and yours
/// that no pin shows, behind More.
pub fn arrange(level: Scope, pins: &Pins) -> Arranged {
    let Some(list) = pins.list() else {
        let mut shown: Vec<Item> = Vec::new();
        if level != Scope::You {
            shown.extend(tabs(level).map(Item::tab));
        }
        shown.extend(tabs(Scope::You).map(Item::tab));
        return Arranged { shown, more: Vec::new() };
    };
    let mut shown: Vec<Item> = Vec::new();
    if level == Scope::Change {
        shown.extend(tabs(Scope::Change).map(Item::tab));
    }
    for c in list {
        if let Some(tab) = resolve(c, level) {
            let item = Item { tab, view: view(c) };
            if !shown.iter().any(|s| s.id() == item.id()) {
                shown.push(item);
            }
        }
    }
    // A surface pinned only as a view still has its whole list one press away.
    let mut more: Vec<Item> = Vec::new();
    let rest = if level == Scope::You { tabs(Scope::You).collect::<Vec<_>>() } else { tabs(level).chain(tabs(Scope::You)).collect() };
    for t in rest {
        if !shown.iter().chain(&more).any(|s| s.view.is_none() && s.tab.chunk == t.chunk) {
            more.push(Item::tab(t));
        }
    }
    Arranged { shown, more }
}
