use super::*;
use mek_cli::{OPERATIONS, Operation};
use std::collections::BTreeSet;

/// The app's surfaces, as `app/` loads them: one `#[rune::split]` loader each. Read at run time, not
/// with `include_str!`: Bazel gives a test the file as data, and a compile-time path out of the crate
/// isn't an input of its clippy action (docs/development.md, "Baked paths").
fn app_surfaces() -> String {
    let dir = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    std::fs::read_to_string(std::path::Path::new(&dir).join("../../app/src/surfaces.rs")).expect("app/src/surfaces.rs")
}

fn operation(command: (&str, &str)) -> Option<&'static Operation> {
    OPERATIONS.iter().find(|o| o.command == command)
}

fn tools() -> BTreeSet<String> {
    mek_cli::mcp::listed(OPERATIONS).map(Operation::tool).collect()
}

/// What a person can do in the app, they can type, and an agent can call (owner, 2026-12-17).
#[test]
fn every_action_is_a_command_and_a_tool() {
    let tools = tools();
    for (what, command) in ACTIONS.iter().map(|a| (a.id, a.command)).chain(SURFACES.iter().map(|s| (s.chunk, s.reads))) {
        let operation = operation(command).unwrap_or_else(|| panic!("{what}: `mek {} {}` is no command", command.0, command.1));
        assert!(tools.contains(&operation.tool()), "{what}: `{}` is no MCP tool", operation.tool());
    }
}

/// And the other way: nothing is only a command.
#[test]
fn every_command_is_in_the_app() {
    let used: BTreeSet<_> = ACTIONS.iter().map(|a| a.command).chain(SURFACES.iter().map(|s| s.reads)).collect();
    let missing: Vec<String> = OPERATIONS.iter().filter(|o| !used.contains(&o.command)).map(Operation::tool).collect();
    assert!(missing.is_empty(), "no action in the app does {missing:?}");
}

/// Each surface is a chunk of its own from the start, so the first page loads only what it shows.
#[test]
fn every_surface_is_a_split_chunk() {
    let surfaces = app_surfaces();
    let split: Vec<&str> = surfaces.split("#[rune::split(\"").skip(1).filter_map(|rest| rest.split('"').next()).collect();
    let mut chunks: Vec<&str> = SURFACES.iter().map(|s| s.chunk).collect();
    let mut found = split.clone();
    chunks.sort_unstable();
    found.sort_unstable();
    assert_eq!(found, chunks, "app/src/surfaces.rs and SURFACES name different chunks");
    let unique: BTreeSet<_> = split.iter().collect();
    assert_eq!(unique.len(), split.len(), "a chunk is loaded twice");
}

#[test]
fn actions_are_well_formed() {
    let mut ids = BTreeSet::new();
    let mut keys = BTreeSet::new();
    let surfaces: BTreeSet<_> = SURFACES.iter().map(|s| s.chunk).collect();
    for a in ACTIONS {
        assert!(ids.insert(a.id), "{} twice", a.id);
        assert!(surfaces.contains(a.surface()), "{}: no surface {}", a.id, a.surface());
        assert!(!a.label.is_empty() && !a.label.ends_with('.'), "{}: a label is short, without a full stop", a.id);
        if let Some(key) = a.key {
            assert!(keys.insert((a.surface(), key)), "{}: `{key}` is taken on {}", a.id, a.surface());
        }
    }
    let mut routes = BTreeSet::new();
    for s in SURFACES {
        assert!(routes.insert(s.route), "{}: route {} twice", s.chunk, s.route);
        assert!(s.route.starts_with('/'));
        assert!(s.chunk.bytes().all(|b| b.is_ascii_lowercase()), "{}: a chunk is a file name", s.chunk);
    }
}

#[test]
fn an_action_names_its_command_and_tool() {
    let approve = ACTIONS.iter().find(|a| a.id == "review.approve").expect("approve");
    assert_eq!((approve.surface(), approve.cli().as_str(), approve.tool().as_str()), ("review", "mek review approve", "review_approve"));
}

/// Every tab at every scope shows a surface; every surface but search (the top bar's) and the
/// pipeline (opened from Checks) is a tab somewhere; no two tabs share a route; and a surface's
/// own route is one of its tabs' where it has tabs.
#[test]
fn every_tab_is_a_surface_and_every_surface_is_reachable() {
    let chunks: BTreeSet<_> = SURFACES.iter().map(|s| s.chunk).collect();
    let mut routes = BTreeSet::new();
    for t in TABS {
        assert!(chunks.contains(t.chunk), "{:?} {}: no surface {}", t.scope, t.title, t.chunk);
        assert!(routes.insert(t.route), "{} twice", t.route);
        assert!(t.route.starts_with('/'));
    }
    for s in SURFACES {
        let tabs: Vec<_> = TABS.iter().filter(|t| t.chunk == s.chunk).collect();
        if matches!(s.chunk, "search" | "pipeline") {
            assert!(tabs.is_empty(), "{} is no tab", s.chunk);
            continue;
        }
        assert!(!tabs.is_empty(), "{}: no tab reaches it", s.chunk);
        assert!(tabs.iter().any(|t| t.route == s.route), "{}: {} is none of its tabs' routes", s.chunk, s.route);
    }
    for scope in [Scope::You, Scope::Org, Scope::Dir, Scope::Repo, Scope::Change] {
        assert!(tabs(scope).count() >= 3, "{scope:?} has its tabs");
    }
}

/// Every preset pins surfaces that can be pinned, each once, within the limit; ids are unique and
/// the first, a new person's, is the solo developer's: changes, milestones, inbox (owner,
/// 2026-12-18).
#[test]
fn presets_pin_known_surfaces_once() {
    use nav::{MAX_PINS, PRESETS, Pins, pinnable};
    let can: BTreeSet<_> = pinnable().collect();
    let mut ids = BTreeSet::new();
    for p in PRESETS {
        assert!(ids.insert(p.id), "{} twice", p.id);
        assert!(p.id.bytes().all(|b| b.is_ascii_lowercase()), "{}: a preset's id is a word", p.id);
        let Some(pins) = p.pins else { continue };
        assert!(!pins.is_empty() && pins.len() <= MAX_PINS, "{}", p.id);
        let unique: BTreeSet<_> = pins.iter().collect();
        assert_eq!(unique.len(), pins.len(), "{} pins a surface twice", p.id);
        for c in pins {
            assert!(can.contains(c), "{}: {c} can't be pinned", p.id);
        }
        assert_eq!(Pins::own(pins.iter().copied()).and_then(|o| o.list().map(<[_]>::to_vec)), Some(pins.to_vec()));
    }
    assert_eq!(Pins::default().list(), Some(&["changes", "milestones", "inbox"][..]));
    assert!(PRESETS.iter().any(|p| p.pins.is_none()), "one preset keeps every tab");
}

/// A pin opens at the scope the person is at, else the nearest broader one; at every scope the
/// list shows each surface once, and what isn't shown is behind More, so every tab of the scope
/// and of yours stays one press away.
#[test]
fn pins_arrange_once_per_scope_and_fold_the_rest() {
    use nav::{PRESETS, Pins, arrange, resolve};
    assert_eq!(resolve("changes", Scope::Repo).map(|t| t.route), Some("/{owner}/{repo}/changes"));
    assert_eq!(resolve("changes", Scope::Change).map(|t| t.route), Some("/{owner}/{repo}/changes"));
    assert_eq!(resolve("changes", Scope::You).map(|t| t.route), Some("/changes"));
    assert_eq!(resolve("inbox", Scope::Repo).map(|t| t.route), Some("/"));
    assert_eq!(resolve("billing", Scope::You).map(|t| t.route), Some("/{owner}/-/billing"), "only an org has billing");
    for preset in PRESETS {
        let pins = Pins::Preset(preset);
        for level in [Scope::You, Scope::Org, Scope::Dir, Scope::Repo, Scope::Change] {
            let a = arrange(level, &pins);
            let all: Vec<_> = a.shown.iter().chain(&a.more).collect();
            if preset.pins.is_some() {
                let chunks: BTreeSet<_> = all.iter().map(|t| t.id()).collect();
                assert_eq!(chunks.len(), all.len(), "{} at {level:?}: a surface twice", preset.id);
            }
            for t in tabs(level).chain(tabs(Scope::You)) {
                assert!(all.iter().any(|s| s.tab.chunk == t.chunk), "{} at {level:?}: {} out of reach", preset.id, t.chunk);
            }
            if level == Scope::Change {
                assert!(tabs(Scope::Change).all(|t| a.shown.iter().any(|s| s.tab == t)), "a change's own tabs lead");
            }
        }
    }
    let solo = arrange(Scope::Repo, &Pins::default());
    let shown: Vec<_> = solo.shown.iter().map(|t| (t.tab.scope, t.tab.chunk)).collect();
    assert_eq!(shown, [(Scope::Repo, "changes"), (Scope::Repo, "milestones"), (Scope::You, "inbox")]);
}

/// A saved view is a filter its surface's own operation takes, so the app, the command line and an
/// agent see the same list. Pinned, it shows at the scope like its surface, beside the surface's
/// whole list, which stays one press away.
#[test]
fn saved_views_pin_beside_their_surface() {
    use nav::{Pins, VIEWS, arrange, pinnable, title, view};
    let mut ids = BTreeSet::new();
    for v in VIEWS {
        assert!(ids.insert(v.id), "{} twice", v.id);
        assert!(v.id.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'), "{}", v.id);
        let surface = SURFACES.iter().find(|s| s.chunk == v.chunk).unwrap_or_else(|| panic!("{}: no surface {}", v.id, v.chunk));
        let op = operation(surface.reads).expect("the surface's operation");
        for (name, _) in v.args {
            assert!(op.params.iter().any(|p| p.name == *name), "{}: `{}` takes no --{name}", v.id, v.cli(surface.reads));
        }
        assert!(pinnable().any(|p| p == v.id) && title(v.id) == v.title);
    }
    assert_eq!(view("issues-blocked").map(|v| v.cli(("issue", "list"))), Some("mek issue list --state blocked".into()));
    let pins = Pins::own(["changes-waiting-on-me", "inbox"]).expect("a view pins");
    let a = arrange(Scope::Repo, &pins);
    let shown: Vec<_> = a.shown.iter().map(|i| (i.tab.scope, i.id(), i.title())).collect();
    assert_eq!(shown, [(Scope::Repo, "changes-waiting-on-me", "Waiting on me"), (Scope::You, "inbox", "Inbox")]);
    assert!(a.more.iter().any(|i| i.view.is_none() && i.tab.chunk == "changes"), "every change, behind More");
}

/// Pinning, unpinning and moving a pin up make the list the person's own; a surface that can't be
/// pinned, or one already pinned, changes nothing.
#[test]
fn a_person_changes_their_pins() {
    use nav::{Pins, pinnable};
    let mut p = Pins::default();
    p.pin("issues");
    assert_eq!(p.list(), Some(&["changes", "milestones", "inbox", "issues"][..]));
    assert_eq!(p.preset_id(), None);
    p.pin("issues");
    p.pin("review");
    p.pin("nonsense");
    assert_eq!(p.list().map(<[_]>::len), Some(4));
    p.raise("issues");
    p.raise("changes");
    assert_eq!(p.list(), Some(&["changes", "milestones", "issues", "inbox"][..]));
    p.unpin("milestones");
    assert_eq!(p.list(), Some(&["changes", "issues", "inbox"][..]));
    assert!(Pins::own(["changes", "changes"]).is_none() && Pins::own(["review"]).is_none());
    let mut every = Pins::preset("all").expect("all");
    assert!(every.is_pinned("billing"));
    every.unpin("billing");
    assert!(!every.is_pinned("billing") && every.is_pinned("changes"));
    assert!(!pinnable().any(|c| matches!(c, "org" | "repo" | "dir" | "change" | "review" | "ci" | "files")));
}

/// The tenant's `nav` setting names a preset, and its default is a new person's: the presets and
/// the setting's choices agree, in the same order.
#[test]
fn the_nav_setting_names_the_presets() {
    let ids: Vec<&str> = nav::PRESETS.iter().map(|p| p.id).collect();
    assert_eq!(mek_settings::Key::Nav.choices(), ids.as_slice());
    assert_eq!(nav::Pins::default().preset_id(), Some(ids[0]));
}
