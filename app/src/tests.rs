//! Headless tests of the shell and every surface: no window, no GPU, the virtual clock only.

use super::*;
use rune::split::hook;
use rune::{Env, Mods, Runtime};
use std::cell::RefCell;
use std::rc::Rc;

const SIZE: (f32, f32) = (1280.0, 800.0);
const DT: f64 = 1.0 / 60.0;

fn runtime() -> Runtime<State> {
    let mut rt = app().headless_runtime(SIZE, Env::new(false, 1.0));
    settle(&mut rt);
    rt
}

fn settle(rt: &mut Runtime<State>) {
    for _ in 0..4 {
        rt.frame(DT);
    }
}

fn open(rt: &mut Runtime<State>, chunk: &str) {
    let chunk = chunk.to_string();
    rt.update(move |s, tx| s.go_chunk(&chunk, tx));
    settle(rt);
}

/// Goes one level in: taps the screen's question.
fn deeper(rt: &mut Runtime<State>) {
    let key = ui::deeper_key(rt.state.chunk());
    if ui::form_for(rect(rt, "root").map_or(1440.0, |r| r[2])) == ui::Form::Phone && !rt.state.is_open(key) {
        rt.click("answer");
        settle(rt);
    }
    assert!(rt.find(&format!("{key}-body")).is_some(), "what is behind the question is there");
}

/// Records which chunks the app asked for, through Rune's split hook.
fn record() -> (hook::SplitHookGuard, Rc<RefCell<Vec<&'static str>>>) {
    let calls = Rc::new(RefCell::new(Vec::new()));
    let seen = calls.clone();
    let guard = hook::install(move |name| {
        seen.borrow_mut().push(name);
        Ok(())
    });
    (guard, calls)
}

#[test]
fn every_surface_has_a_slot() {
    for s in SURFACES {
        assert!(slot_for(s.chunk).is_some(), "{} has no split slot", s.chunk);
    }
    assert!(slot_for("nothing").is_none());
    assert_eq!(State::new().slots.len(), SURFACES.len());
}

#[test]
fn startup_loads_the_inbox_chunk_first_and_the_rest_once_it_is_up() {
    let (_guard, calls) = record();
    let mut rt = app().headless_runtime(SIZE, Env::new(false, 1.0));
    rt.frame(DT);
    assert_eq!(*calls.borrow(), vec!["inbox"], "the first frame waits on the inbox alone");
    settle(&mut rt);
    assert!(rt.find("inbox").is_some(), "the inbox renders");
    // Then every other chunk, so no click waits on one.
    assert_eq!(calls.borrow().len(), SURFACES.len());
    assert_eq!(calls.borrow()[0], "inbox");
}

#[test]
fn every_surface_renders_from_its_own_chunk() {
    let (_guard, calls) = record();
    let mut rt = runtime();
    for s in SURFACES {
        open(&mut rt, s.chunk);
        assert_eq!(rt.state.chunk(), s.chunk);
        assert!(rt.state.slots[rt.state.surface].is_ready(), "{} loaded", s.chunk);
        assert!(rt.find(s.chunk).is_some(), "{} renders its root", s.chunk);
        assert!(rt.find("surface-head").is_some(), "{} has its head", s.chunk);
        assert!(rt.find("answer").is_some(), "{} answers in one line first", s.chunk);
        assert!(rt.find("placeholder").is_none() && rt.find("failed").is_none(), "{}", s.chunk);
    }
    let mut asked: Vec<_> = calls.borrow().clone();
    asked.sort_unstable();
    let mut chunks: Vec<_> = SURFACES.iter().map(|s| s.chunk).collect();
    chunks.sort_unstable();
    assert_eq!(asked, chunks, "each chunk loads once");
}

#[test]
fn every_surface_renders_in_both_themes() {
    for theme in [ThemeMode::Light, ThemeMode::Dark] {
        let mut rt = runtime();
        rt.update(move |s, _| s.theme = theme);
        for s in SURFACES {
            open(&mut rt, s.chunk);
            assert!(rt.find(s.chunk).is_some(), "{} in {theme:?}", s.chunk);
        }
    }
}

#[test]
fn every_action_is_bound_and_dispatchable() {
    let km = keymap();
    let mut rt = runtime();
    for a in ACTIONS {
        if a.key.is_some() {
            assert!(km.bindings_for_action(a.id).next().is_some(), "{} has its key bound", a.id);
        }
        open(&mut rt, a.surface());
        assert!(rt.is_action_available(a.id), "{} is available on {}", a.id, a.surface());
        assert!(rt.dispatch_action(a.id), "{} dispatches", a.id);
        rt.frame(DT);
        assert_eq!(rt.state.ran.last(), Some(&a.id));
        let toast = rt.state.toast.clone().unwrap_or_default();
        assert!(toast.ends_with("Done"), "{}: plain words: {toast}", a.id);
        assert_eq!(rt.state.last, Some(a.id), "its command is a step in, for Undo and the drill-down");
    }
}

#[test]
fn every_action_has_a_button_on_its_surface() {
    let mut rt = runtime();
    for a in ACTIONS.iter().filter(|a| !ui::navigates(a.id)) {
        if ui::asks(a.surface()) {
            // A surface that asks a question keeps one primary, in its answer; its other
            // actions are in the palette, with no "Actions" button.
            open(&mut rt, a.surface());
            assert!(rt.find("actions-more").is_none() && rt.find("actions-menu").is_none(), "{} has no Actions button", a.surface());
            assert!(palette_rows(&a.label.to_lowercase()).contains(&PaletteRow::Action(a.id)), "{} is in the palette", a.id);
            let id = a.id;
            rt.update(move |s, tx| choose(s, PaletteRow::Action(id), tx));
            settle(&mut rt);
            assert_eq!(rt.state.ran.last(), Some(&a.id), "the palette runs {id}");
            continue;
        }
        open(&mut rt, a.surface());
        let key = format!("act-{}", a.id);
        if rt.find(&key).is_none() && rt.find("actions-more").is_some() {
            rt.click("actions-more");
            settle(&mut rt);
        }
        assert!(rt.find(&key).is_some(), "{key} is on {}, at most one step in", a.surface());
        rt.click(&key);
        rt.frame(DT);
        assert_eq!(rt.state.ran.last(), Some(&a.id), "pressing {key}");
    }
}

/// An action that only takes you somewhere has no button: the palette and its key reach it.
#[test]
fn going_somewhere_is_a_row_key_or_palette_never_a_button() {
    let mut rt = runtime();
    for id in ui::NAVIGATES {
        let a = ui::action(id);
        assert!(palette_rows(&a.label.to_lowercase()).contains(&PaletteRow::Action(id)), "{id} is in the palette");
        open(&mut rt, a.surface());
        if rt.find("actions-more").is_some() {
            rt.click("actions-more");
            settle(&mut rt);
        }
        assert!(rt.find(&format!("act-{id}")).is_none(), "{id} is no button");
        rt.update(move |s, tx| choose(s, PaletteRow::Action(id), tx));
        settle(&mut rt);
        assert_eq!(rt.state.ran.last(), Some(&a.id), "the palette runs {id}");
    }
    // No button anywhere is named for going somewhere.
    const WORDS: &[&str] = &["open", "view", "show", "go", "see", "browse"];
    each_screen(|rt, chunk, size| {
        for e in rt.elements() {
            if e.role != "button" || !on_screen(&e) {
                continue;
            }
            let name = e.label.clone().or(e.text.clone()).unwrap_or_default().to_lowercase();
            let first = name.split_whitespace().next().unwrap_or("");
            assert!(!WORDS.contains(&first), "{chunk} at {size:?}: the button {:?} only goes somewhere: make the row open it", e.path);
        }
    });
}

/// A list row with a destination opens it on one click; pointing at it only previews.
#[test]
fn a_row_that_leads_somewhere_opens_on_click() {
    for (chunk, level) in [("changes", Scope::You), ("repos", Scope::You), ("dir", Scope::Dir), ("org", Scope::Org), ("search", Scope::You)]
    {
        let mut rt = runtime_at((1440.0, 900.0));
        rt.update(move |s, tx| {
            s.dir = "payments".into();
            s.repo_view = 2;
            s.go_at(level, chunk, tx);
        });
        settle(&mut rt);
        let link = rt
            .elements()
            .into_iter()
            .find(|e| on_screen(e) && e.role == "link" && e.test_id.as_deref() == Some(ui::ROW_ID))
            .and_then(|e| e.key)
            .unwrap_or_else(|| panic!("{chunk}: a row that opens"));
        let before = (rt.state.surface, rt.state.level, rt.state.repo.clone(), rt.state.number);
        rt.click(&link);
        settle(&mut rt);
        let after = (rt.state.surface, rt.state.level, rt.state.repo.clone(), rt.state.number);
        assert_ne!(before, after, "{chunk}: clicking {link} opens it");
    }
    let mut rt = runtime_at((1440.0, 900.0));
    deeper(&mut rt);
    rt.click("decision-0");
    settle(&mut rt);
    assert_ne!(rt.state.chunk(), "inbox", "a decision opens where it is decided");
}

#[test]
fn an_action_is_only_available_on_its_surface() {
    let mut rt = runtime();
    open(&mut rt, "review");
    assert!(rt.is_action_available("review.approve"));
    assert!(!rt.is_action_available("issues.claim"));
    assert!(!rt.is_action_available("billing.limit"));
}

#[test]
fn keys_dispatch_their_actions() {
    let mut rt = runtime();
    open(&mut rt, "review");
    rt.key(KeyEvent { key: Key::Text("a".into()), mods: Mods::default() });
    rt.frame(DT);
    assert_eq!(rt.state.ran.last(), Some(&"review.approve"));
    open(&mut rt, "issues");
    rt.key(KeyEvent { key: Key::Text("c".into()), mods: Mods::default() });
    rt.frame(DT);
    assert_eq!(rt.state.ran.last(), Some(&"issues.claim"), "the same key on another surface is that surface's action");
}

#[test]
fn the_palette_lists_every_action_with_its_key_and_command() {
    let rows = palette_rows("");
    for a in ACTIONS {
        assert!(rows.contains(&PaletteRow::Action(a.id)), "{} in the palette", a.id);
    }
    for i in 0..SURFACES.len() {
        assert!(rows.contains(&PaletteRow::Go(i)));
    }
    let mut rt = runtime();
    assert!(rt.dispatch_action(PALETTE));
    settle(&mut rt);
    assert!(rt.state.palette.is_some(), "the palette opens");
    assert!(rt.find("palette").is_some());
    assert!(rt.find("palette-row-inbox.delegate").is_some(), "the first row is drawn");
    assert_eq!(palette_rows("mek review approve"), vec![PaletteRow::Action("review.approve")]);
    assert_eq!(palette_rows("set limit"), vec![PaletteRow::Action("billing.limit")]);
}

#[test]
fn the_palette_runs_an_action_on_another_surface() {
    let (_guard, calls) = record();
    let mut rt = runtime();
    rt.dispatch_action(PALETTE);
    settle(&mut rt);
    rt.click("palette-row-inbox.done");
    settle(&mut rt);
    assert!(rt.state.palette.is_none(), "choosing closes the palette");
    assert_eq!(rt.state.ran.last(), Some(&"inbox.done"));
    rt.dispatch_action(PALETTE);
    settle(&mut rt);
    rt.update(|s, _| s.palette.as_mut().map(|p| p.query = TextEdit::new("raise limit")).unwrap_or(()));
    settle(&mut rt);
    let rows = palette_rows("raise limit");
    assert!(rows.is_empty() || rows.iter().all(|r| matches!(r, PaletteRow::Action(_))));
    rt.update(|s, tx| choose(s, PaletteRow::Action("billing.request"), tx));
    settle(&mut rt);
    assert_eq!(rt.state.chunk(), "billing", "the palette opened the action's surface");
    assert_eq!(rt.state.ran.last(), Some(&"billing.request"));
    assert!(calls.borrow().contains(&"billing"));
}

#[test]
fn routes_round_trip() {
    for i in 0..SURFACES.len() {
        let path = path_for(i, "northwind", "gateway", 88);
        assert!(path.starts_with("/app/"), "{path}");
        let r = parse_route(&path).unwrap_or_else(|| panic!("{path} parses"));
        assert_eq!(r.surface, i, "{path}");
        let abs = format!("https://mek.example{path}?tab=1#top");
        assert_eq!(parse_route(&abs).map(|r| r.surface), Some(i), "{abs}");
    }
    let r = parse_route("/app/northwind/site/changes/7/review").expect("review");
    assert_eq!((SURFACES[r.surface].chunk, r.repo.as_str(), r.number), ("review", "site", 7));
    // Every tab at every scope round-trips to its surface and scope.
    for tb in mek_ux::TABS {
        let path = fill(tb.route, "northwind", "payments", "gateway", 88);
        let r = parse_route(&path).unwrap_or_else(|| panic!("{path} parses"));
        assert_eq!((SURFACES[r.surface].chunk, r.level), (tb.chunk, tb.scope), "{path}");
    }
    assert_eq!(parse_route("/app/search").map(|r| SURFACES[r.surface].chunk), Some("search"), "a literal route beats /{{owner}}");
    let r = parse_route("/app/northwind/payments").expect("a directory");
    assert_eq!((SURFACES[r.surface].chunk, r.dir.as_str()), ("dir", "payments"));
    assert_eq!(parse_route("/app/northwind/ledger").map(|r| SURFACES[r.surface].chunk), Some("repo"), "a repository is no directory");
    assert_eq!(parse_route("/application"), None);
    assert_eq!(parse_route("/app/northwind/ledger/changes/x/review"), None);
}

#[test]
fn url_changes_move_the_app() {
    let mut rt = runtime();
    rt.update(|s, tx| on_url(s, "https://mek.example/app/northwind/gateway/security", tx));
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.repo.as_str()), ("security", "gateway"));
    assert!(rt.find("security").is_some());
}

#[test]
fn mek_ux_keys_become_rune_keys() {
    assert_eq!(rune_keys("cmd-shift-o"), "mod+shift+o");
    assert_eq!(rune_keys("g c"), "g c");
    assert_eq!(rune_keys("shift-d"), "shift+d");
    assert_eq!(rune_keys("cmd-enter"), "mod+enter");
    assert_eq!(rune_keys("f12"), "f12");
    for a in ACTIONS {
        if let Some(k) = a.key {
            assert!(rune::KeySequence::parse(&rune_keys(k)).is_ok(), "{}: {k}", a.id);
        }
    }
}

#[test]
fn a_stale_chunk_says_reload() {
    let _guard =
        hook::install(|name| if name == "billing" { Err(SplitError::stale("aaaabbbbccccdddd", "1111222233334444")) } else { Ok(()) });
    let mut rt = runtime();
    open(&mut rt, "billing");
    assert!(rt.find("failed").is_some(), "the failure shows");
    assert!(rt.find_by_role("button", "Reload").is_ok(), "a stale build asks for a reload, not a retry");
}

#[test]
fn nothing_changes_at_rest() {
    let mut rt = runtime();
    settle(&mut rt);
    // Loaded and idle: poll reports no visible change, so an idle window draws nothing.
    assert!(!rt.update_if(|s, tx| poll(s, 10.0, tx)));
}

#[test]
fn every_surface_has_a_scene() {
    for s in SURFACES {
        assert!(SCENES.iter().any(|(name, _)| *name == s.chunk), "{} has a scene", s.chunk);
    }
}

/// The sizes every surface must work at: phone, tablet, a small desktop window, a wide one.
const SIZES: &[(f32, f32)] = &[(360.0, 740.0), (768.0, 1024.0), (1024.0, 700.0), (1440.0, 900.0)];

fn rect(rt: &Runtime<State>, key: &str) -> Option<[f32; 4]> {
    rt.elements().iter().find(|e| !e.exiting && e.key.as_deref() == Some(key)).map(|e| e.rect)
}

fn runtime_at(size: (f32, f32)) -> Runtime<State> {
    let mut rt = app().headless_runtime(size, Env::new(false, 1.0));
    settle(&mut rt);
    rt
}

/// The tab list with every tab, nothing pinned or folded: the "Everything" preset.
fn every_tab(rt: &mut Runtime<State>) {
    rt.update(|s, _| s.pins = mek_ux::nav::Pins::preset("all").expect("the every-tab preset"));
    settle(rt);
}

/// Elements that reach past the window's width, outside any box that scrolls sideways.
fn overflow(rt: &Runtime<State>, w: f32) -> Vec<String> {
    let els = rt.elements();
    let in_x_scroll = |mut i: usize| loop {
        match els[i].parent {
            Some(p) if els[p].scroll_axes[0] => return true,
            Some(p) => i = p,
            None => return false,
        }
    };
    els.iter()
        .enumerate()
        .filter(|(_, e)| !e.exiting && !e.virtual_extent && e.rect[2] > 0.5 && e.rect[3] > 0.5)
        .filter(|(_, e)| e.rect[0] < -0.5 || e.rect[0] + e.rect[2] > w + 0.5)
        .filter(|(i, _)| !in_x_scroll(*i))
        .map(|(_, e)| format!("{} {:?} {:?}", e.path, e.key, e.rect))
        .collect()
}

#[test]
fn forms_follow_the_width() {
    use ui::{Form, form_for};
    assert_eq!(form_for(360.0), Form::Phone);
    assert_eq!(form_for(599.0), Form::Phone);
    assert_eq!(form_for(768.0), Form::Tablet);
    assert_eq!(form_for(1024.0), Form::Small);
    assert_eq!(form_for(1440.0), Form::Wide);
}

#[test]
fn every_surface_fits_every_size() {
    for &size in SIZES {
        let mut rt = runtime_at(size);
        for s in SURFACES {
            open(&mut rt, s.chunk);
            assert!(rt.find(s.chunk).is_some(), "{} renders at {size:?}", s.chunk);
            let over = overflow(&rt, size.0);
            assert!(over.is_empty(), "{} at {size:?} reaches past the window:\n{}", s.chunk, over.join("\n"));
            if choices::question(s.chunk).is_some_and(|q| !q.choices.is_empty()) {
                let r = rt
                    .elements()
                    .into_iter()
                    .find(|e| !e.exiting && e.test_id.as_deref() == Some(ui::PRIMARY_ID))
                    .map(|e| e.rect)
                    .unwrap_or_else(|| panic!("{} at {size:?}: no filled button", s.chunk));
                assert!(
                    r[0] >= 0.0 && r[0] + r[2] <= size.0 + 0.5 && r[1] >= 0.0 && r[1] + r[3] <= size.1 + 0.5,
                    "{} at {size:?}: the filled button is off screen at {r:?}",
                    s.chunk
                );
            }
        }
    }
}

#[test]
fn a_phone_has_one_tab_row_at_the_top_and_sheets() {
    let mut rt = runtime_at((360.0, 740.0));
    every_tab(&mut rt);
    // One row of tabs under the top bar, scrolling sideways: yours at your scope.
    let nav = rect(&rt, "nav").expect("the tab row");
    let top = rect(&rt, "top").expect("the top bar");
    assert!(nav[1] >= top[1] + top[3] - 0.5 && nav[1] < 120.0, "under the top bar, not at the bottom: {nav:?}");
    // The first few, then "More", which shows the rest in place.
    for tb in mek_ux::tabs(Scope::You).take(fold::BUDGET) {
        assert!(rt.find(&format!("tab-{}", tb.chunk)).is_some(), "{} in the tab row", tb.chunk);
    }
    assert!(rt.find("nav-search").is_some(), "Search is a tap away");
    rt.click("tabs-more");
    settle(&mut rt);
    for tb in mek_ux::tabs(Scope::You) {
        assert!(rt.find(&format!("tab-{}", tb.chunk)).is_some(), "{} in the tab row, past More", tb.chunk);
    }
    rt.click("tab-changes");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.level), ("changes", Scope::You));
    // A repository's tabs lead the same row, then yours.
    rt.update(|s, tx| s.go_at(Scope::Repo, "repo", tx));
    settle(&mut rt);
    assert!(mek_ux::tabs(Scope::Repo).all(|tb| rt.find(&format!("tab-{}", tb.chunk)).is_some()), "every tab of the scope");
    assert!(rt.find("nav-inbox").is_some(), "and yours after them");
    assert!(rt.find("pane-head").is_none(), "a phone draws one pane, with no header");
    // Past the row's edge it scrolls; a press on the tab opens it.
    rt.update(|s, tx| s.go_at(Scope::Repo, "issues", tx));
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.level), ("issues", Scope::Repo));
    assert!(rt.find("tab-issues").is_some(), "the open tab stays in the row");
    // Every action of a surface that asks nothing is reachable in its Actions sheet.
    let quiet = SURFACES
        .iter()
        .map(|s| s.chunk)
        .find(|c| !ui::asks(c) && ACTIONS.iter().filter(|a| a.surface() == *c).count() > 1)
        .expect("a surface that asks nothing");
    open(&mut rt, quiet);
    assert!(rt.find("actions-menu").is_some(), "{quiet} has an Actions menu");
    open(&mut rt, "review");
    assert!(rt.find("actions-menu").is_none(), "a surface that asks has its primary in the answer, and no Actions menu");
    open(&mut rt, quiet);
    rt.click("actions-menu");
    settle(&mut rt);
    for a in ACTIONS.iter().filter(|a| a.surface() == quiet && !ui::navigates(a.id)) {
        assert!(rt.find(&format!("act-{}", a.id)).is_some(), "{} reachable on a phone", a.id);
    }
    // Targets a thumb presses are at least 44 points tall.
    let acts: Vec<String> =
        ACTIONS.iter().filter(|a| a.surface() == quiet && !ui::navigates(a.id)).map(|a| format!("act-{}", a.id)).collect();
    let tab = rt.elements().into_iter().find(|e| on_screen(e) && e.role == "tab").and_then(|e| e.key).expect("a tab");
    for key in [tab.as_str(), "sheet-close"].into_iter().chain(acts.iter().map(String::as_str)) {
        let r = rect(&rt, key).unwrap_or_else(|| panic!("{key}"));
        assert!(r[3] >= 44.0, "{key} is {} tall", r[3]);
    }
}

/// A phone shows three decisions and folds the rest; a taller window shows what fits, and folds
/// only what doesn't.
#[test]
fn the_decisions_shown_are_what_fits() {
    for &size in SIZES {
        let mut rt = runtime_at(size);
        let phone = size.0 < 600.0;
        if phone {
            assert!(rt.find("decision-0").is_none(), "{size:?}: a phone's first view is the question");
        }
        deeper(&mut rt);
        let total = rt.state.feed.decisions().len() + 6 - rt.state.cleared;
        let want = fold::cut_for(total, ui::fit_rows(size.1, phone));
        let n = (0..total).filter(|i| rt.find(&format!("decision-{i}")).is_some()).count();
        assert_eq!(n, want, "{size:?}");
        assert_eq!(rt.find("fold-over").is_some(), want < total, "a fold only for what doesn't fit, at {size:?}");
        if phone {
            assert_eq!(n, 3);
        }
    }
}

/// Where everything fits there is nothing to toggle: no chevron, no "N more", no disclosure. On a
/// phone the fold comes back.
#[test]
fn what_fits_has_no_fold() {
    for size in [(1440.0, 900.0), (2000.0, 1200.0)] {
        let mut rt = runtime_at(size);
        open(&mut rt, "settings");
        let toggles: Vec<_> = rt
            .elements()
            .into_iter()
            // The tab list's More is what the person chose not to pin, not a fold for room.
            .filter(|e| on_screen(e) && e.expanded.is_some() && !matches!(e.key.as_deref(), Some("actions-more" | "nav-more")))
            .map(|e| e.path)
            .collect();
        assert!(toggles.is_empty(), "settings at {size:?} has toggles: {toggles:?}");
        assert!(rt.elements().iter().all(|e| !e.text.as_deref().is_some_and(|t| t.ends_with(" more"))), "no \"N more\" at {size:?}");
    }
    let mut rt = runtime_at((390.0, 844.0));
    open(&mut rt, "settings");
    deeper(&mut rt);
    assert!(rt.find("fold-settings").is_some(), "a phone folds after three");
}

#[test]
fn a_folded_line_opens_its_rows() {
    let mut rt = runtime_at((1440.0, 1800.0));
    deeper(&mut rt);
    assert!(rt.find("inbox-handled").is_none(), "with room, what was handled is plain content, not a toggle");
    assert!(rt.find("fold-0").is_some(), "each kind of handled work is one line");
    assert!(rt.find("fold-0-rows").is_none());
    rt.click("fold-0");
    settle(&mut rt);
    assert!(rt.find("fold-0-rows").is_some(), "raw activity is one step away");
    assert!(rt.state.is_open("fold-0"));
}

/// The text field has the focus, so Enter goes to it and not to the panel around it.
#[test]
fn enter_in_the_palette_opens_the_highlighted_row() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.click("open-palette");
    settle(&mut rt);
    rt.update(|s, _| s.palette.as_mut().map(|p| p.query = TextEdit::new("go to insights")).unwrap_or(()));
    settle(&mut rt);
    rt.key(KeyEvent { key: Key::Enter, mods: Mods::default() });
    settle(&mut rt);
    assert!(rt.state.palette.is_none(), "choosing closes the palette");
    assert_eq!(rt.state.chunk(), "insights");
}

#[test]
fn up_and_down_move_the_palettes_highlight_from_its_text_field() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.click("open-palette");
    settle(&mut rt);
    let press = |rt: &mut Runtime<State>, key: Key| {
        rt.key(KeyEvent { key, mods: Mods::default() });
        settle(rt);
    };
    let sel = |rt: &Runtime<State>| rt.state.palette.as_ref().map(|p| p.sel);
    press(&mut rt, Key::Up);
    assert_eq!(sel(&rt), Some(0), "no row above the first");
    for _ in 0..30 {
        press(&mut rt, Key::Down);
    }
    press(&mut rt, Key::Up);
    assert_eq!(sel(&rt), Some(29));
    let in_sight = |rt: &Runtime<State>, r: PaletteRow| {
        let (list, row) = (rect(rt, "palette-scroll").expect("list"), rect(rt, &palette_key(r)).expect("row"));
        assert!(row[1] >= list[1] - 1.0 && row[1] + row[3] <= list[1] + list[3] + 1.0, "in sight: {row:?} in {list:?}");
    };
    in_sight(&rt, palette_rows("")[29]);
    rt.key(KeyEvent { key: Key::Down, mods: Mods { shift: true, ..Mods::default() } });
    settle(&mut rt);
    assert_eq!(sel(&rt), Some(29), "with Shift the key is the text's");

    press(&mut rt, Key::Text("g".into()));
    assert_eq!(sel(&rt), Some(0), "other text starts at its best match");
    in_sight(&rt, palette_rows("g")[0]);
    rt.update(|s, _| s.palette.as_mut().map(|p| p.query = TextEdit::new("go to")).unwrap_or(()));
    settle(&mut rt);
    let PaletteRow::Go(second) = palette_rows("go to")[1] else { panic!("a surface to go to") };
    press(&mut rt, Key::Down);
    press(&mut rt, Key::Enter);
    assert_eq!(rt.state.chunk(), SURFACES[second].chunk);
    rt.click("open-palette");
    settle(&mut rt);
    rt.update(|s, _| s.palette.as_mut().map(|p| p.query = TextEdit::new("nothing is called this")).unwrap_or(()));
    settle(&mut rt);
    press(&mut rt, Key::Down);
    press(&mut rt, Key::Enter);
    assert!(rt.state.palette.is_some(), "nothing to choose");
}

#[test]
fn the_palette_fills_a_phone() {
    let mut rt = runtime_at((360.0, 740.0));
    rt.click("open-palette");
    settle(&mut rt);
    let r = rect(&rt, "palette").expect("palette");
    assert!(r[2] >= 359.0 && r[3] >= 739.0, "full screen: {r:?}");
}

/// Every corner is `ui::RADIUS` (owner, 2026-12-17). Only a circle (a dot) and a capsule (a bar thinner
/// than two radii) may round by half their height, and a full-screen phone sheet has square corners.
#[test]
fn every_corner_is_the_one_radius() {
    let sources = [
        ("activity.rs", include_str!("activity.rs")),
        ("fold.rs", include_str!("fold.rs")),
        ("lib.rs", include_str!("lib.rs")),
        ("ui.rs", include_str!("ui.rs")),
        ("surfaces/billing.rs", include_str!("surfaces/billing.rs")),
        ("surfaces/change.rs", include_str!("surfaces/change.rs")),
        ("surfaces/ci.rs", include_str!("surfaces/ci.rs")),
        ("surfaces/code.rs", include_str!("surfaces/code.rs")),
        ("surfaces/files.rs", include_str!("surfaces/files.rs")),
        ("surfaces/inbox.rs", include_str!("surfaces/inbox.rs")),
        ("surfaces/issues.rs", include_str!("surfaces/issues.rs")),
        ("surfaces/pipeline.rs", include_str!("surfaces/pipeline.rs")),
        ("surfaces/queue.rs", include_str!("surfaces/queue.rs")),
        ("surfaces/repo.rs", include_str!("surfaces/repo.rs")),
        ("surfaces/review.rs", include_str!("surfaces/review.rs")),
        ("surfaces/search.rs", include_str!("surfaces/search.rs")),
        ("surfaces/security.rs", include_str!("surfaces/security.rs")),
        ("surfaces/settings.rs", include_str!("surfaces/settings.rs")),
    ];
    let allowed = ["RADIUS)", "ui::RADIUS)", "if phone { 0.0 } else { ui::RADIUS })", "3.5)", "3.0)"];
    for (file, source) in sources {
        for (n, line) in source.lines().enumerate() {
            for (_, rest) in line.match_indices(".radius(").map(|(i, _)| ((), &line[i + ".radius(".len()..])) {
                assert!(allowed.iter().any(|a| rest.starts_with(a)), "{file}:{}: {}", n + 1, line.trim());
                if rest.starts_with("3.0)") || rest.starts_with("3.5)") {
                    assert!(
                        line.contains(".h(6.0)")
                            || line.contains("size(7.0, 7.0)")
                            || source.lines().nth(n.saturating_sub(1)).is_some_and(|l| l.contains(".h(6.0)")),
                        "{file}:{}: a half-height radius only on a dot or a 6 px bar",
                        n + 1
                    );
                }
            }
        }
    }
    assert!((ui::RADIUS - 8.0).abs() < f32::EPSILON);
}

/// Whether element `i` is drawn inside the window at all.
fn on_screen(e: &rune::ElementInfo) -> bool {
    !e.exiting && e.visible[2] > 0.5 && e.visible[3] > 0.5
}

/// Each surface at each size, and the toolbar's "More" opened.
fn each_screen(mut f: impl FnMut(&Runtime<State>, &str, (f32, f32))) {
    for &size in SIZES {
        let mut rt = runtime_at(size);
        for s in SURFACES {
            open(&mut rt, s.chunk);
            f(&rt, s.chunk, size);
            deeper(&mut rt);
            f(&rt, s.chunk, size);
            if rt.find("actions-more").is_some() && !rt.state.is_open("actions-more") {
                rt.click("actions-more");
                settle(&mut rt);
                f(&rt, s.chunk, size);
                rt.click("actions-more");
                settle(&mut rt);
            }
        }
    }
}

/// Opened, "Actions" takes more lines, not more width than the window.
#[test]
fn opened_actions_stay_inside_the_window() {
    for &size in SIZES {
        let mut rt = runtime_at(size);
        for s in SURFACES {
            open(&mut rt, s.chunk);
            if rt.find("actions-more").is_none() {
                continue;
            }
            if !rt.state.is_open("actions-more") {
                rt.click("actions-more");
                settle(&mut rt);
            }
            assert_eq!(overflow(&rt, size.0), Vec::<String>::new(), "{} at {size:?}", s.chunk);
            rt.click("actions-more");
            settle(&mut rt);
        }
    }
}

/// One filled button per screen (owner, 2026-12-17); the rest are quiet.
#[test]
fn at_most_one_primary_button_per_screen() {
    each_screen(|rt, chunk, size| {
        let primaries: Vec<_> =
            rt.elements().into_iter().filter(|e| on_screen(e) && e.test_id.as_deref() == Some(ui::PRIMARY_ID)).map(|e| e.path).collect();
        assert!(primaries.len() <= 1, "{chunk} at {size:?} has {} primary buttons: {primaries:?}", primaries.len());
    });
    // The chosen ones.
    let key = |size| {
        let rt = runtime_at(size);
        rt.elements().into_iter().find(|e| e.test_id.as_deref() == Some(ui::PRIMARY_ID)).and_then(|e| e.key)
    };
    assert_eq!(key((360.0, 740.0)).as_deref(), Some("decide"), "a phone's opens the choices");
    assert_eq!(key((1440.0, 900.0)).as_deref(), Some("choose-0"), "a desktop's is the recommended card");
}

fn in_x_scroll(els: &[rune::ElementInfo], mut i: usize) -> bool {
    loop {
        match els[i].parent {
            Some(p) if els[p].scroll_axes[0] => return true,
            Some(p) => i = p,
            None => return false,
        }
    }
}

/// A phone shows words, not sentences: no visible line runs past about 60 characters. Code and
/// diffs, which scroll sideways in their own box, are exempt.
#[test]
fn a_phone_shows_short_lines() {
    let mut rt = runtime_at((360.0, 740.0));
    for s in SURFACES {
        open(&mut rt, s.chunk);
        let els = rt.elements();
        for (i, e) in els.iter().enumerate() {
            let Some(text) = e.text.as_deref() else { continue };
            let mono = e.text_style.as_ref().and_then(|t| t.family.as_deref()).is_some_and(|f| f.to_lowercase().contains("mono"));
            if !on_screen(e) || mono || in_x_scroll(&els, i) {
                continue;
            }
            assert!(text.chars().count() <= 60, "{}: {:?} is {} characters", s.chunk, text, text.chars().count());
        }
    }
}

/// No list shows more rows than fit: three on a phone, what fits elsewhere.
#[test]
fn every_list_folds_after_three() {
    each_screen(|rt, chunk, size| {
        let els = rt.elements();
        let is_row = |e: &rune::ElementInfo| e.test_id.as_deref() == Some(ui::ROW_ID);
        let mut by_parent: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        for (i, e) in els.iter().enumerate() {
            if !is_row(e) || !on_screen(e) {
                continue;
            }
            let mut a = e.parent;
            let mut nested = false;
            while let Some(p) = a {
                nested |= is_row(&els[p]);
                a = els[p].parent;
            }
            if !nested && let Some(p) = els[i].parent {
                *by_parent.entry(p).or_default() += 1;
            }
        }
        for (p, n) in by_parent {
            let cap = ui::fit_rows(size.1, size.0 < 600.0).max(fold::BUDGET);
            assert!(n <= cap, "{chunk} at {size:?}: {} shows {n} rows, more than fit ({cap})", els[p].path);
        }
    });
}

/// Every control without words of its own (an icon, a dot, a mark) has a name, which is also its
/// tooltip or its accessible label.
#[test]
fn every_control_and_mark_has_a_name() {
    each_screen(|rt, chunk, size| {
        for e in rt.elements() {
            let control = e.focusable || matches!(e.role, "button" | "img" | "link" | "switch" | "tab" | "option");
            if !control || !on_screen(&e) {
                continue;
            }
            let named =
                [e.accessible_name.as_deref(), e.label.as_deref(), e.help.as_deref()].into_iter().flatten().any(|s| !s.trim().is_empty());
            assert!(named, "{chunk} at {size:?}: {} ({}) has no name", e.path, e.role);
        }
    });
}

/// A fold opens in place: the surface stays, the line says it is open, and more shows under it.
#[test]
fn every_fold_opens_in_place() {
    let mut rt = runtime_at((1440.0, 900.0));
    for s in SURFACES {
        open(&mut rt, s.chunk);
        let keys: Vec<String> = rt
            .elements()
            .into_iter()
            .filter(|e| on_screen(e) && e.expanded == Some(false) && e.key.as_deref() != Some("actions-more"))
            .filter_map(|e| e.key)
            .collect();
        for key in keys {
            let before: std::collections::HashSet<String> = rt.elements().into_iter().filter_map(|e| e.key).collect();
            rt.click(&key);
            settle(&mut rt);
            assert_eq!(rt.state.chunk(), s.chunk, "{key} stays on {}", s.chunk);
            let e = rt.elements().into_iter().find(|e| e.key.as_deref() == Some(key.as_str()) && !e.exiting).expect("still there");
            assert_eq!(e.expanded, Some(true), "{}: {key} opens", s.chunk);
            let added = rt.elements().into_iter().filter_map(|e| e.key).filter(|k| !before.contains(k)).count();
            assert!(added > 0, "{}: {key} shows more in place", s.chunk);
            rt.click(&key);
            settle(&mut rt);
        }
    }
}

#[test]
fn a_dismissed_hint_stays_dismissed() {
    let mut rt = runtime_at((390.0, 844.0));
    deeper(&mut rt);
    assert!(rt.find("hint-folding").is_some(), "the first visit explains folding once");
    rt.click("hint-folding-ok");
    settle(&mut rt);
    assert!(rt.find("hint-folding").is_none());
    open(&mut rt, "review");
    open(&mut rt, "inbox");
    deeper(&mut rt);
    assert!(rt.find("hint-folding").is_none(), "and never again");
    assert!(rt.state.hints_seen.contains(&"folding"));
}

#[test]
fn an_empty_inbox_teaches_the_way_on() {
    let mut rt = runtime_at((1440.0, 900.0));
    for _ in 0..6 {
        assert!(rt.dispatch_action("inbox.done"));
        settle(&mut rt);
    }
    assert!(rt.find("decide").is_none(), "nothing to decide, so no filled button");
    deeper(&mut rt);
    assert!(rt.find("inbox-empty").is_some(), "no decisions: one line and an action");
    rt.click("inbox-empty-go");
    settle(&mut rt);
    assert!(rt.state.is_open("inbox-handled"), "it opens what agents handled");
}

#[test]
fn the_palette_explains_concepts_and_goes_there() {
    let rows = palette_rows("fold");
    let Some(PaletteRow::Concept(i)) = rows.iter().copied().find(|r| matches!(r, PaletteRow::Concept(_))) else {
        panic!("fold is a concept")
    };
    assert_eq!(CONCEPTS[i].name, "Folding");
    assert!(palette_rows("reuse").iter().any(|r| matches!(r, PaletteRow::Concept(_))));
    assert!(!palette_rows("").iter().any(|r| matches!(r, PaletteRow::Concept(_))), "only when asked");
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "billing");
    rt.update(move |s, tx| choose(s, PaletteRow::Concept(i), tx));
    settle(&mut rt);
    assert_eq!(rt.state.chunk(), "inbox");
    assert!(rt.find("fold-0-rows").is_some() || rt.state.is_open("fold-0"), "it opens a fold to show it");
}

#[test]
fn a_sparkline_draws_one_bar_per_value_and_says_each() {
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "queue");
    let els = rt.elements();
    let (i, line) = els.iter().enumerate().find(|(_, e)| e.test_id.as_deref() == Some("sparkline")).expect("a sparkline");
    assert!(line.accessible_name.as_deref().is_some_and(|n| n.contains("latest")), "{:?}", line.accessible_name);
    let bars: Vec<_> = els.iter().filter(|e| e.parent == Some(i)).collect();
    assert!(bars.len() >= 2);
    assert!(bars.iter().all(|b| b.help.is_some() && b.rect[3] <= ui::SPARK_H + 0.5), "each bar has its value");
    assert_eq!(ui::num(14.80), "14.8");
    assert_eq!(ui::num(3.0), "3");
}

/// New decisions wait while the pointer or focus is on the list: the order holds, and "N new"
/// says what is waiting.
#[test]
fn focus_holds_the_order() {
    use activity::{Kind, Record};
    let mut rt = runtime_at((1440.0, 900.0));
    let first = |rt: &Runtime<State>| {
        rt.elements()
            .into_iter()
            .filter(|e| on_screen(e) && e.key.as_deref().is_some_and(|k| k.starts_with("decision-")))
            .min_by(|a, b| a.rect[1].total_cmp(&b.rect[1]))
            .and_then(|e| e.key)
    };
    deeper(&mut rt);
    let before = first(&rt);
    rt.update(|s, _| s.hold(true));
    rt.update(|s, _| s.feed.apply(Record::blocked("site/500/review", "mek", Kind::Permission).title("#500 needs your review")));
    settle(&mut rt);
    assert_eq!(first(&rt), before, "held: nothing moves under the pointer");
    assert!(rt.find("inbox-new").is_some(), "\"1 new\" instead");
    rt.click("inbox-new");
    settle(&mut rt);
    assert_eq!(first(&rt).as_deref(), Some("decision-live-site/500/review"), "let go: the new one ranks in at the top");
}

#[test]
fn the_feed_flows_into_the_surfaces() {
    let mut rt = runtime_at((1440.0, 900.0));
    let mut g = live::Generator::new(9);
    let mut t = 0.0;
    while rt.state.feed.decisions().is_empty() {
        t += 1.0;
        let rs = live::Source::pull(&mut g, t);
        rt.update(move |s, _| {
            s.feed.apply_all(rs);
        });
        assert!(t < 500.0, "the generator makes decisions");
    }
    settle(&mut rt);
    deeper(&mut rt);
    assert!(rt.find("inbox-agents").is_some() || rt.state.feed.series.agents.is_empty());
    let id = rt.state.feed.decisions()[0].id.clone();
    assert!(rt.find(&format!("decision-live-{id}")).is_some(), "a new decision shows in place");
}

/// Coming back on a phone to mek-fake's seeded twin: the red main that waits on you is a decision
/// whose one detail is its first error; three decisions show and the rest fold into one line.
#[test]
fn the_twin_red_main_shows_its_first_error_and_the_rest_fold() {
    let mut rt = runtime_at((360.0, 740.0));
    let rs = live::Source::pull(&mut twin::Twin::new(twin::SEED), 0.0);
    rt.update(move |s, _| {
        s.feed.apply_all(rs);
    });
    settle(&mut rt);
    deeper(&mut rt);
    let main = rt.state.feed.decisions().into_iter().find(|r| r.id.ends_with("/main")).cloned().expect("a red main waits on you");
    let first = main.msg.clone().expect("with its first error");
    let key = format!("decision-live-detail-{}", main.id);
    let detail =
        rt.elements().into_iter().find(|e| e.key.as_deref() == Some(key.as_str())).expect("the red main is one of the first three");
    assert!(on_screen(&detail));
    assert_eq!(detail.text.as_deref(), Some(first.as_str()), "its one detail is the first error");
    let shown = rt
        .elements()
        .into_iter()
        .filter(|e| on_screen(e) && e.key.as_deref().is_some_and(|k| k.starts_with("decision-") && !k.starts_with("decision-live-detail-")))
        .count();
    assert_eq!(shown, 3, "a phone shows three decisions");
    assert!(rt.find("fold-over").is_some(), "the rest fold into one line");
    rt.click(&format!("decision-live-{}", main.id));
    settle(&mut rt);
    let repo = main.id.strip_suffix("/main").expect("a main's path");
    assert!(!REPOS.contains(&repo), "the twin's repository, not the mock's: {repo}");
    assert_eq!(rt.state.chunk(), "queue", "a red main opens on its repository's checks");
    assert_eq!(rt.state.repo, repo);
    assert_eq!(rt.state.urls.last(), Some(&(true, format!("{BASE}/{TENANT}/{repo}/checks"))), "the route carries the repository");
}

/// Where a live decision opens: its own repository, and its change when it has one.
#[test]
fn a_live_decision_opens_in_its_own_repository() {
    use surfaces::inbox::live_opens;
    assert_eq!(live_opens("quill/main"), (Some("quill".into()), None, "queue"));
    assert_eq!(live_opens("quill/cr/17"), (Some("quill".into()), Some(17), "review"));
    assert_eq!(live_opens("site/500/review"), (Some("site".into()), Some(500), "review"));
    assert_eq!(live_opens("agents/a1/s2"), (None, None, "agents"));
    assert_eq!(live_opens("billing/tenant"), (None, None, "billing"));
    assert_eq!(live_opens("billing/main"), (Some("billing".into()), None, "queue"), "a repository named like a surface");
    assert_eq!(live_opens("request/9"), (None, None, "review"));
}

/// main's moment follows main: on the twin, the app's main is red exactly while one of the
/// twin's mains is, and when the last red main turns green the main-green moment plays.
#[test]
fn the_twins_main_turning_green_plays_main_green() {
    let mut rt = runtime();
    rt.update(|s, _| s.awaiting_first_green = false);
    let mut played = false;
    // Every 30 seconds for six hours on screen: seed 3's mains are first all green after four and
    // a half.
    for n in 0..=720 {
        let n = n * 30;
        rt.update(move |s, _| {
            s.pull(f64::from(n));
        });
        let was_red = rt.state.main_red;
        rt.frame(DT);
        let any_red = rt.state.feed.records.iter().any(|r| r.id.ends_with("/main") && r.state != activity::Status::Done);
        if rt.state.feed.series.health.is_empty() {
            continue;
        }
        assert_eq!(rt.state.main_red, any_red, "at {n} s");
        if was_red && !any_red {
            assert!(matches!(rt.state.delight, Some((delight::Moment::MainGreen, _))), "at {n} s: {:?}", rt.state.delight);
            played = true;
            break;
        }
    }
    assert!(played, "the twin's mains all turn green within six hours on screen");
}

/// No main heard of, no first green: a first batch of change records leaves the moment waiting.
#[test]
fn a_first_batch_without_a_main_record_plays_no_first_green() {
    let mut rt = runtime();
    rt.update(|s, _| {
        s.awaiting_first_green = true;
        s.main_red = true;
        s.delight = None;
        s.feed.apply_all(vec![activity::Record::blocked("ledger/1/review", "mek", activity::Kind::Question).title("Decide 1")]);
    });
    rt.frame(DT);
    assert!(rt.state.delight.is_none(), "{:?}", rt.state.delight);
    assert!(rt.state.awaiting_first_green && rt.state.main_red);
}

/// The filled button opens two to four cards; a card's evidence highlights what it cites and
/// goes back; choosing runs its action and says "Done" with Undo.
#[test]
fn a_decision_is_a_modal_of_cards_with_evidence() {
    for &size in &[(360.0, 740.0)] {
        for chunk in ["inbox", "review", "billing", "issues"] {
            let mut rt = runtime_at(size);
            open(&mut rt, chunk);
            rt.click("decide");
            settle(&mut rt);
            assert_eq!(rt.state.sheet, Some(Sheet::Choices), "{chunk} at {size:?}");
            let n = (0..5).filter(|i| rt.find(&format!("choice-{i}")).is_some()).count();
            assert!((2..=4).contains(&n), "{chunk}: {n} cards");
            rt.click("evidence-0");
            settle(&mut rt);
            let cited = rt
                .elements()
                .into_iter()
                .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with("evidence-line-")) && e.help.as_deref() == Some("cited"))
                .count();
            assert!(cited >= 1, "{chunk}: the cited part is highlighted");
            rt.click("evidence-back");
            settle(&mut rt);
            assert!(rt.find("choice-0").is_some(), "back to the cards");
            rt.click("choose-0");
            settle(&mut rt);
            settle(&mut rt);
            assert_eq!(rt.state.sheet, None);
            let want = choices::question(chunk).and_then(|q| q.choices[0].action);
            assert_eq!(rt.state.ran.last().copied(), want, "{chunk}: the card's action ran");
            assert!(rt.find("toast-undo").is_some());
        }
    }
}

#[test]
fn undo_takes_back_done() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.dispatch_action("inbox.done");
    settle(&mut rt);
    assert_eq!(rt.state.cleared, 1);
    rt.click("toast-undo");
    settle(&mut rt);
    assert_eq!(rt.state.cleared, 0);
}

/// Desktop: the cards sit inline in a center column of readable width, and the right pane shows
/// the focused card's evidence and the selected item's detail. Nothing stretches.
#[test]
fn a_desktop_uses_its_width_without_stretching() {
    for size in [(1456.0, 839.0), (1440.0, 900.0), (2000.0, 1200.0)] {
        let mut rt = runtime_at(size);
        for s in SURFACES {
            open(&mut rt, s.chunk);
            for e in rt.elements() {
                let field = e.key.as_deref() == Some("search-query") || e.role == "textbox";
                let row = e.test_id.as_deref() == Some(ui::ROW_ID);
                if (field || row) && on_screen(&e) {
                    assert!(e.rect[2] <= 760.0, "{} at {size:?}: {} is {} wide", s.chunk, e.path, e.rect[2]);
                }
            }
            assert!(rt.find("detail-pane").is_some(), "{} at {size:?} has its detail pane", s.chunk);
        }
        open(&mut rt, "review");
        assert!(rt.find("choice-0").is_some() && rt.find("decide").is_none(), "cards inline, no modal");
        let pane = rect(&rt, "detail-pane").expect("pane");
        let right = size.0 - (pane[0] + pane[2]);
        assert!(right <= 0.2 * size.0, "at {size:?} the center and pane leave {right} empty on the right");
        let ev = rect(&rt, "evidence").expect("the first card's evidence is previewed");
        assert!(ev[0] >= pane[0], "in the pane");
        rt.update(|s, _| s.preview = Some(1));
        settle(&mut rt);
        let q = choices::question("review").expect("review asks");
        let shown = rt.elements().into_iter().any(|e| e.text.as_deref() == Some(q.choices[1].evidence.source));
        assert!(shown, "focusing a card previews its evidence");
        open(&mut rt, "search");
        let r = rect(&rt, "search-query").expect("query");
        assert!(r[2] <= 760.0, "the query is not stretched: {r:?}");
    }
}

/// Tablet: the cards are inline in two columns; selecting a row opens its detail as a side sheet.
#[test]
fn a_tablet_opens_detail_in_a_side_sheet() {
    let mut rt = runtime_at((768.0, 1024.0));
    open(&mut rt, "review");
    let a = rect(&rt, "choice-0").expect("card 0");
    let b = rect(&rt, "choice-1").expect("card 1");
    assert!((a[1] - b[1]).abs() < 1.0 && b[0] > a[0], "two columns: {a:?} {b:?}");
    open(&mut rt, "issues");
    assert!(rt.find("detail-sheet").is_none());
    let row = rt
        .elements()
        .into_iter()
        .find(|e| on_screen(e) && e.key.as_deref().is_some_and(|k| k.strip_prefix("issue-").is_some_and(|n| n.parse::<usize>().is_ok())))
        .and_then(|e| e.key)
        .expect("a row");
    rt.click(&row);
    settle(&mut rt);
    assert!(rt.find("detail-sheet").is_some(), "selection opens the side sheet");
    assert!(rt.find("issue-detail").is_some(), "with the selected item's detail");
    rt.click("detail-close");
    settle(&mut rt);
    assert!(rt.find("detail-sheet").is_none());
}

/// Desktop search: pointing at a result previews its file in the detail pane, the match highlighted.
#[test]
fn a_selected_search_result_previews_in_the_pane() {
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "search");
    let pane = rect(&rt, "detail-pane").expect("pane");
    let pv = rect(&rt, "search-preview").expect("the first result is previewed");
    assert!(pv[0] >= pane[0], "in the pane");
    // Pointing at a result (or focusing it) previews it; clicking opens it.
    rt.update(|s, _| s.peek(1));
    settle(&mut rt);
    let shown = rt.elements().into_iter().any(|e| e.text.as_deref() == Some("ledger · src/api/invoices.rs:88") && e.rect[0] >= pane[0]);
    assert!(shown, "the selected result is the one previewed");
}

/// The switcher shows the org's directories as a tree; "Search only" hides the tree and keeps the
/// field; an org without directories is a flat list.
#[test]
fn the_switcher_follows_the_org_and_the_person() {
    for size in [(390.0, 844.0), (1440.0, 900.0)] {
        let mut rt = runtime_at(size);
        rt.click("switch-repo");
        settle(&mut rt);
        assert!(rt.find("repo-tree").is_some(), "by directory: a tree at {size:?}");
        assert!(rt.find("repo-dir-payments").is_some() && rt.find("repo-pick-infra").is_some());
        assert!(rt.find("repo-find").is_some(), "with the field");
        rt.click("repo-nav-mode");
        settle(&mut rt);
        assert_eq!(rt.state.repo_nav, RepoNav::SearchOnly);
        assert!(rt.find("repo-tree").is_none() && rt.find("repo-dir-payments").is_none(), "search only: no tree");
        assert!(rt.find("repo-find").is_some(), "search stays");
        assert!(rt.find("repo-pick-gateway").is_some(), "recent repositories");
        rt.update(|s, _| s.repo_query = TextEdit::new("infra"));
        settle(&mut rt);
        assert!(rt.find("repo-pick-infra").is_some() && rt.find("repo-pick-ledger").is_none(), "type to find");
        rt.click("repo-pick-infra");
        settle(&mut rt);
        assert_eq!(rt.state.repo, "infra");
        assert_eq!(rt.state.recent.first().map(String::as_str), Some("infra"), "it leads the tabs");
        assert!(rt.state.recent.len() <= RECENT);
        assert_eq!((rt.state.chunk(), rt.state.level), ("repo", Scope::Repo), "it opens on its overview");
        assert!(rt.find("crumb-repo").is_some(), "and the breadcrumb names it");
        rt.update(|s, _| s.repo_nav = RepoNav::ByDirectory);
    }
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, _| {
        s.org = &org::FLAT;
        s.recent = vec!["alpha".into()];
        s.repo = "alpha".into();
    });
    rt.click("switch-repo");
    settle(&mut rt);
    assert!(rt.find("repo-tree").is_none() && rt.find("repo-nav-mode").is_none(), "no directories: flat, nothing to choose");
    assert!(["alpha", "beta", "gamma"].iter().all(|r| rt.find(&format!("repo-pick-{r}")).is_some()));
}

/// Settings say where each value comes from: the org, a directory, or the repository.
#[test]
fn settings_show_where_each_value_comes_from() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Repo, "settings", tx));
    settle(&mut rt);
    let label = |rt: &Runtime<State>, k: &str| {
        rt.elements().into_iter().find(|e| e.key.as_deref() == Some(k)).and_then(|e| e.label).unwrap_or_default()
    };
    assert!(label(&rt, "differ-review.required").contains("from payments/"), "{}", label(&rt, "differ-review.required"));
    // Every group is a section of the one page: no tabs to press.
    assert!(rt.find("settings-group-3").is_some());
    assert!(label(&rt, "differ-ci.machine").contains("set on ledger"));
    assert!(rt.find("setting-ci.machine").is_none(), "a difference shows once, above the groups");
    assert!(label(&rt, "setting-billing.limit").contains("from org"));
}

/// A repository's Settings open on what differs from the org's defaults: the question counts
/// them, each row says it in words and where it is set, and the side gives the exact key and what
/// it replaces.
#[test]
fn settings_of_a_repository_open_on_what_differs_from_the_org() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Repo, "settings", tx));
    settle(&mut rt);
    let label = |rt: &Runtime<State>, k: &str| {
        rt.elements().into_iter().find(|e| e.key.as_deref() == Some(k)).and_then(|e| e.label).unwrap_or_default()
    };
    assert_eq!(label(&rt, "answer"), "3 settings differ from northwind; 1 is set on ledger.");
    assert_eq!(label(&rt, "differ-ci.machine"), "checks run on shared-cpu-2x, set on ledger, replaces shared-cpu-1x from org");
    assert_eq!(label(&rt, "differ-review.required"), "2 people review, from payments/, replaces 1 person from org");
    assert!(rt.find("differ-billing.limit").is_none(), "the org's own default is not a difference");
    assert!(rt.find("settings-differ-detail").is_some(), "the side names the first");
    rt.click("differ-review.required");
    settle(&mut rt);
    let side = rt.elements().into_iter().filter(|e| e.path.contains("settings-differ-detail")).filter_map(|e| e.text).collect::<Vec<_>>();
    assert!(side.iter().any(|t| t == "review.required") && side.iter().any(|t| t.contains("Sam Rivera")), "{side:?}");
    // site gets its stale time from web/: the org's audit entry is not who set it.
    rt.update(|s, tx| s.go_repo("site", tx));
    settle(&mut rt);
    assert_eq!(label(&rt, "answer"), "1 setting differs from northwind, set above site.");
    let side = rt.elements().into_iter().filter(|e| e.path.contains("settings-differ-detail")).filter_map(|e| e.text).collect::<Vec<_>>();
    assert!(side.iter().any(|t| t == "5 days from org") && !side.iter().any(|t| t.contains("Sam Rivera")), "{side:?}");
}

/// A change's Checks say first whose failure it is: lint fails the same way on main, so the page
/// names main's fix and offers to wait for it, and the card under the question says so.
#[test]
fn a_changes_checks_say_whose_failure_it_is() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Change, "ci", tx));
    settle(&mut rt);
    let label = |rt: &Runtime<State>, k: &str| {
        rt.elements().into_iter().find(|e| e.key.as_deref() == Some(k)).and_then(|e| e.label).unwrap_or_default()
    };
    assert_eq!(label(&rt, "answer"), "lint fails as it does on main; #417 fixes it.");
    let why = rt.elements().into_iter().filter(|e| e.path.contains("ci-why")).filter_map(|e| e.text).collect::<Vec<_>>();
    assert!(why.iter().any(|t| t == "not this change") && why.iter().any(|t| t.contains("#409")), "{why:?}");
}

/// The pipeline is a graph: the whole of it fits at first, a job opens its quick inspect on the
/// side without leaving it, its steps and log unfold in place, a stage folds to one node, and the
/// controls zoom and mark the slowest path.
#[test]
fn the_pipeline_graph_inspects_folds_and_zooms_in_place() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Repo, "pipeline", tx));
    settle(&mut rt);
    let answer = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default();
    assert_eq!(answer, "#412: 2 red, 1 running, 5 reused.");
    let texts = |rt: &Runtime<State>, under: &str| {
        rt.elements().into_iter().filter(|e| e.path.contains(under)).filter_map(|e| e.text).collect::<Vec<_>>()
    };
    assert!(texts(&rt, "pipeline-inspect").iter().any(|t| t == "lint"), "the first red job is inspected");
    rt.click("node-test-postgres");
    settle(&mut rt);
    assert_eq!(rt.state.chunk(), "pipeline", "inspecting stays on the graph");
    assert!(texts(&rt, "pipeline-inspect").iter().any(|t| t == "test-postgres"));
    rt.click("pipeline-dive");
    settle(&mut rt);
    assert!(texts(&rt, "pipeline-log").iter().any(|t| t.contains("retries_backoff")), "the log unfolds in place");
    rt.click("stage-2");
    settle(&mut rt);
    assert!(rt.find("node-stage-2").is_some() && rt.find("node-lint").is_none(), "a folded stage is one node");
    rt.click("node-stage-2");
    settle(&mut rt);
    assert!(rt.find("node-lint").is_some());
    rt.click("zoom-in");
    settle(&mut rt);
    assert!(rt.state.pipe.is_some(), "zooming moves the camera");
    rt.click("zoom-fit");
    settle(&mut rt);
    assert!(rt.state.pipe.is_none(), "Fit shows the whole graph again");
    rt.click("slowest");
    settle(&mut rt);
    assert!(rt.state.pipe_slowest);
}

/// The arrow keys move the pipeline graph, from the graph or a node in it. A modified arrow and
/// the pane chord's arrow are not the graph's.
#[test]
fn the_arrow_keys_pan_the_pipeline_graph() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Repo, "pipeline", tx));
    settle(&mut rt);
    let press = |rt: &mut Runtime<State>, key: Key, mods: Mods| {
        rt.key(KeyEvent { key, mods });
        settle(rt);
    };
    let node = |rt: &Runtime<State>| {
        let r = rect(rt, "node-test-postgres").expect("the node");
        (r[0], r[1])
    };
    rt.click("node-test-postgres");
    settle(&mut rt);
    assert!(rt.state.pipe.is_none(), "pressing a node leaves the fitted view");
    let start = node(&rt);
    press(&mut rt, Key::Left, Mods::default());
    let left = node(&rt);
    assert!(left.0 > start.0 && left.1 == start.1, "the view goes left: {start:?} {left:?}");
    press(&mut rt, Key::Right, Mods::default());
    press(&mut rt, Key::Up, Mods::default());
    let up = node(&rt);
    assert!(up.0 == start.0 && up.1 > start.1, "the view goes up: {start:?} {up:?}");
    press(&mut rt, Key::Down, Mods::default());
    assert_eq!(node(&rt), start);
    let camera = rt.state.pipe;
    press(&mut rt, Key::Right, Mods { cmd: true, ..Mods::default() });
    assert_eq!(rt.state.pipe, camera, "a modified arrow is not the graph's");
    press(&mut rt, Key::Text("\\".into()), Mods { cmd: true, ..Mods::default() });
    press(&mut rt, Key::Right, Mods::default());
    assert_eq!(rt.state.pipe, camera, "the chord's arrow splits the pane");
    assert_eq!(rt.state.panes.len(), 2);
}

/// Two fingers on a touch screen zoom the pipeline graph about the point between them and move
/// it together. Ctrl with the wheel, which a host sends as a pinch, zooms too.
#[test]
fn a_pinch_zooms_the_pipeline_graph() {
    use rune::{MagnifyEvent, TouchPhase};
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Repo, "pipeline", tx));
    settle(&mut rt);
    let [gx, gy, gw, gh] = rect(&rt, "pipeline-graph").expect("the graph");
    let (x, y) = (gx + gw / 2.0, gy + gh / 2.0);
    let width = |rt: &Runtime<State>| rect(rt, "node-build").expect("the node")[2];
    let start = width(&rt);
    rt.touch(1, TouchPhase::Started, x - 40.0, y, 0.0);
    rt.touch(2, TouchPhase::Started, x + 40.0, y, 0.01);
    rt.touch(1, TouchPhase::Moved, x - 90.0, y, 0.02);
    rt.touch(2, TouchPhase::Moved, x + 90.0, y, 0.02);
    settle(&mut rt);
    let spread = width(&rt);
    assert!(spread > start * 1.5, "spreading zooms in: {start} {spread}");
    rt.touch(1, TouchPhase::Moved, x - 50.0, y, 0.04);
    rt.touch(2, TouchPhase::Moved, x + 50.0, y, 0.04);
    rt.touch(1, TouchPhase::Ended, x - 50.0, y, 0.05);
    rt.touch(2, TouchPhase::Ended, x + 50.0, y, 0.05);
    settle(&mut rt);
    let pinched = width(&rt);
    assert!(pinched < spread, "pinching zooms out: {spread} {pinched}");
    rt.click("zoom-fit");
    settle(&mut rt);
    let at = |rt: &Runtime<State>| rect(rt, "node-build").expect("the node");
    let before = at(&rt);
    rt.touch(1, TouchPhase::Started, x - 40.0, y, 1.0);
    rt.touch(2, TouchPhase::Started, x + 40.0, y, 1.01);
    rt.touch(1, TouchPhase::Moved, x - 10.0, y, 1.02);
    rt.touch(2, TouchPhase::Moved, x + 70.0, y, 1.02);
    rt.touch(1, TouchPhase::Ended, x - 10.0, y, 1.05);
    rt.touch(2, TouchPhase::Ended, x + 70.0, y, 1.05);
    settle(&mut rt);
    let after = at(&rt);
    assert!(after[0] > before[0] && after[2] == before[2], "two fingers move it: {before:?} {after:?}");
    rt.magnify_event(MagnifyEvent::new(0.2).wheel(true).at(x, y));
    settle(&mut rt);
    assert!(at(&rt)[2] > after[2], "Ctrl with the wheel zooms");
}

/// The breadcrumb names org, directory and repository, each a way to its scope; with
/// directories hidden it skips them and the switcher searches.
#[test]
fn the_breadcrumb_switches_with_directories_shown_and_hidden() {
    let mut rt = runtime_at((1440.0, 900.0));
    every_tab(&mut rt);
    rt.update(|s, tx| s.go_at(Scope::Repo, "repo", tx));
    settle(&mut rt);
    assert!(rt.find("crumb-org").is_some() && rt.find("crumb-dir-payments").is_some() && rt.find("crumb-repo").is_some());
    rt.click("crumb-dir-payments");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.level, rt.state.dir.as_str()), ("dir", Scope::Dir, "payments"));
    assert!(mek_ux::tabs(Scope::Dir).all(|tb| rt.find(&format!("tab-{}", tb.chunk)).is_some()), "the directory's tabs");
    rt.click("crumb-org");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.level), ("org", Scope::Org));
    rt.update(|s, tx| {
        s.repo_nav = RepoNav::SearchOnly;
        s.go_at(Scope::Repo, "code", tx);
    });
    settle(&mut rt);
    assert!(rt.find("crumb-dir-payments").is_none(), "hidden directories stay out of the breadcrumb");
    rt.click("switch-repo");
    settle(&mut rt);
    assert!(rt.find("repo-tree").is_none() && rt.find("repo-find").is_some(), "the switcher searches");
    rt.click("repo-pick-gateway");
    settle(&mut rt);
    assert_eq!((rt.state.repo.as_str(), rt.state.chunk()), ("gateway", "code"), "a repository's tab stays as the repository changes");
}

/// Every tab at every scope opens its surface, at that scope, at every size.
#[test]
fn every_tab_opens_its_surface() {
    for &size in &[(390.0, 844.0), (1440.0, 900.0)] {
        let mut rt = runtime_at(size);
        for tb in mek_ux::TABS {
            rt.update(move |s, tx| {
                s.dir = "payments".into();
                s.go_at(tb.scope, tb.chunk, tx);
            });
            settle(&mut rt);
            assert_eq!((rt.state.chunk(), rt.state.level), (tb.chunk, tb.scope));
            assert!(rt.find(tb.chunk).is_some(), "{:?} {} draws at {size:?}", tb.scope, tb.title);
            if size.0 >= 600.0 {
                assert!(rt.find(&format!("tab-{}", tb.chunk)).is_some(), "its tab shows");
            }
        }
    }
}

/// Instant by default: nothing in the app tweens, fades, springs or binds a `Live` value except
/// the `delight` moments (a source scan, as for the one radius).
#[test]
fn only_delight_moves() {
    const MOTION: &[&str] = &[
        "Live<",
        "Live::",
        ".transition(",
        "Transition::",
        "Tween",
        "animated_changes",
        "Spring::new",
        "live_w",
        "live_scale",
        "live_opacity",
        ".looping(",
        ".cycle(",
        "enter_delay",
    ];
    let mut files: Vec<std::path::PathBuf> = vec![
        "src/lib.rs".into(),
        "src/ui.rs".into(),
        "src/fold.rs".into(),
        "src/live.rs".into(),
        "src/choices.rs".into(),
        "src/org.rs".into(),
        "src/activity.rs".into(),
        "src/surfaces.rs".into(),
    ];
    for e in std::fs::read_dir("src/surfaces").expect("surfaces") {
        files.push(e.expect("entry").path());
    }
    for f in files {
        let text = std::fs::read_to_string(&f).expect("source");
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            for m in MOTION {
                assert!(!code.contains(m), "{}:{}: {m} outside delight.rs: `{}`", f.display(), n + 1, line.trim());
            }
        }
    }
    let lib = std::fs::read_to_string("src/lib.rs").expect("lib");
    assert!(lib.contains(".instant_changes()") && lib.contains(".instant_entrances()"), "the root lands every change at once");
}

/// A navigation is fully drawn on the first frame after it: nothing fades in or out.
#[test]
fn a_navigation_draws_its_final_state_on_the_first_frame() {
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "review");
    open(&mut rt, "inbox");
    for (level, chunk) in [(Scope::Change, "review"), (Scope::You, "inbox"), (Scope::Change, "review")] {
        rt.update(move |s, tx| s.go_at(level, chunk, tx));
        rt.frame(DT);
        let els = rt.elements();
        assert!(els.iter().any(|e| e.key.as_deref() == Some(chunk) && !e.exiting), "{chunk} on the first frame");
        let words = els
            .iter()
            .filter(|e| on_screen(e) && e.path.contains(&format!("/{chunk}/")) && e.text.as_deref().is_some_and(|t| !t.trim().is_empty()))
            .count();
        assert!(words >= 3, "{chunk}: the first frame has its text ({words} texts)");
        let leaving: Vec<_> = els.iter().filter(|e| e.exiting).map(|e| e.path.clone()).collect();
        assert!(leaving.is_empty(), "nothing fades out: {leaving:?}");
    }
    // Sheets and folds too.
    rt.update(|s, _| s.toggle_open("inbox-deeper"));
    rt.frame(DT);
    assert!(rt.elements().iter().all(|e| !e.exiting));
}

/// Each moment is marked, shows briefly, goes, and never shows under reduced motion.
#[test]
fn delight_is_brief_and_respects_reduced_motion() {
    for (id, chunk, m) in [("change.merge", "change", delight::Moment::Merged), ("billing.limit", "billing", delight::Moment::LimitRaised)]
    {
        let mut rt = runtime_at((1440.0, 900.0));
        open(&mut rt, chunk);
        assert!(rt.dispatch_action(id));
        rt.frame(DT);
        assert_eq!(rt.state.delight.map(|d| d.0), Some(m));
        assert!(rt.find("delight").is_some(), "{m:?} shows");
        rt.update(|s, _| {
            s.now += delight::SHOWS_FOR + 0.01;
            delight::expire(s);
        });
        rt.frame(DT);
        assert!(rt.find("delight").is_none(), "{m:?} goes after a moment");
        rt.update(|s, _| s.reduced = true);
        assert!(rt.dispatch_action(id));
        rt.frame(DT);
        assert!(rt.find("delight").is_none(), "{m:?}: reduced motion shows nothing");
    }
    // The inbox reaching zero is a moment too.
    let mut rt = runtime_at((1440.0, 900.0));
    for _ in 0..surfaces::INBOX_FIXED {
        assert!(rt.dispatch_action("inbox.done"));
        rt.frame(DT);
    }
    assert_eq!(rt.state.delight.map(|d| d.0), Some(delight::Moment::InboxZero));
}

/// A live update to one row rebuilds that row only.
#[test]
fn a_live_update_rebuilds_only_its_row() {
    let mut rt = runtime_at((1440.0, 2000.0));
    let recs: Vec<activity::Record> = (0..3)
        .map(|i| activity::Record::blocked(&format!("ledger/{i}/review"), "mek", activity::Kind::Question).title(&format!("Decide {i}")))
        .collect();
    rt.update(move |s, _| {
        s.feed.apply_all(recs);
    });
    settle(&mut rt);
    deeper(&mut rt);
    settle(&mut rt);
    let before = surfaces::inbox::live_builds();
    rt.update(|s, _| {
        s.feed.apply_all(vec![activity::Record::blocked("ledger/1/review", "mek", activity::Kind::Question).title("Decide 1, again")]);
    });
    rt.frame(DT);
    let built = surfaces::inbox::live_builds() - before;
    assert_eq!(built, 1, "one record changed, one row rebuilt");
}

/// How long a navigation's frame takes, per surface: `cargo test --release nav_cost -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, not a check"]
fn nav_cost() {
    let mut rt = runtime_at((1456.0, 839.0));
    for s in SURFACES {
        open(&mut rt, s.chunk);
    }
    let mut all = Vec::new();
    for _ in 0..5 {
        for s in SURFACES {
            let chunk = s.chunk;
            let t = std::time::Instant::now();
            rt.update(move |s, tx| s.go_chunk(chunk, tx));
            rt.frame(DT);
            all.push((chunk, t.elapsed().as_secs_f64() * 1000.0));
        }
    }
    let mut by: Vec<(&str, f64)> =
        SURFACES.iter().map(|s| (s.chunk, all.iter().filter(|a| a.0 == s.chunk).map(|a| a.1).fold(f64::MAX, f64::min))).collect();
    by.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (c, ms) in by {
        println!("{c:10} {ms:6.2} ms");
    }
    let t = std::time::Instant::now();
    for _ in 0..60 {
        rt.frame(DT);
    }
    println!("idle frame {:.3} ms", t.elapsed().as_secs_f64() * 1000.0 / 60.0);
}

/// Once every chunk is in, each surface's text is laid out ahead, one per idle turn, and the
/// open surface stays as it was.
#[test]
fn idle_turns_lay_out_every_surface_ahead() {
    let mut rt = runtime_at((1456.0, 839.0));
    for _ in 0..SURFACES.len() * 4 {
        rt.update(|_, tx| tx.wake_after(std::time::Duration::ZERO));
        rt.frame(0.06);
    }
    assert_eq!(rt.state.ahead, SURFACES.len(), "every surface was laid out ahead");
    assert_eq!(rt.state.chunk(), "inbox");
    assert!(rt.find("inbox").is_some());
}

/// The inbox at a desktop: the cards answer the focused decision; every other decision is a row
/// that opens on click, with no button of its own, and the routing facts are a step deeper.
#[test]
fn the_inbox_has_one_set_of_verbs() {
    let mut rt = runtime_at((1456.0, 839.0));
    open(&mut rt, "inbox");
    let els = rt.elements();
    assert!(els.iter().all(|e| !e.key.as_deref().is_some_and(|k| k.starts_with("verb-"))), "no verb button on a row");
    assert!(rt.find("actions-more").is_none(), "no Actions button beside the primary");
    assert!(rt.find("inbox-routing-body").is_none(), "routing is one level deeper");
}

/// Where everything fits, nothing is folded, so no hint explains folding.
#[test]
fn a_roomy_inbox_has_no_folding_hint() {
    let mut rt = runtime_at((1456.0, 839.0));
    open(&mut rt, "inbox");
    deeper(&mut rt);
    assert!(rt.find("hint-folding").is_none());
}

/// A navigation draws and rests: no frame after it is still moving anything.
#[test]
fn a_navigation_asks_for_one_frame() {
    let mut rt = runtime_at((1456.0, 839.0));
    for _ in 0..SURFACES.len() * 4 {
        rt.update(|_, tx| tx.wake_after(std::time::Duration::ZERO));
        rt.frame(0.06);
    }
    for chunk in ["changes", "issues", "repos", "agents", "inbox"] {
        rt.update(move |s, tx| s.go_chunk(chunk, tx));
        let mut busy = Vec::new();
        for _ in 0..30 {
            busy.push(rt.frame(DT));
        }
        let more = busy.iter().filter(|b| **b).count();
        assert_eq!(more, 0, "{chunk}: {more} frames still moving after it");
    }
}

/// Whether element `i` sits under the element keyed `key`.
fn under(els: &[rune::ElementInfo], mut i: usize, key: &str) -> bool {
    loop {
        match els[i].parent {
            Some(p) if els[p].key.as_deref() == Some(key) => return true,
            Some(p) => i = p,
            None => return false,
        }
    }
}

/// One tab list at every width (owner, 2026-12-17): a sidebar on the left from a tablet up, a
/// row under the top bar on a phone, never both, and no surface draws tabs of its own, with its
/// lens or saved views open too.
#[test]
fn one_tab_list_at_every_width() {
    for &size in SIZES {
        let mut rt = runtime_at(size);
        for (level, chunk) in [
            (Scope::You, "inbox"),
            (Scope::You, "repos"),
            (Scope::Org, "settings"),
            (Scope::Repo, "settings"),
            (Scope::Repo, "queue"),
            (Scope::Change, "review"),
        ] {
            rt.update(move |s, tx| s.go_at(level, chunk, tx));
            settle(&mut rt);
            for open in ["review-lens", "repo-views"] {
                if !rt.state.is_open(open) {
                    rt.update(move |s, _| s.toggle_open(open));
                    settle(&mut rt);
                }
            }
            let els = rt.elements();
            let lists: Vec<usize> = (0..els.len()).filter(|i| !els[*i].exiting && els[*i].role == "tablist").collect();
            assert_eq!(lists.len(), 1, "{chunk} at {size:?}: {} tab lists", lists.len());
            for (i, e) in els.iter().enumerate().filter(|(_, e)| !e.exiting && e.role == "tab") {
                assert!(under(&els, i, "tabs"), "{chunk} at {size:?}: tab {:?} outside the tab list", e.key);
            }
            let nav = rect(&rt, "nav").expect("the tab list");
            let panes = rect(&rt, "panes").expect("the panes");
            if ui::form_for(size.0) == ui::Form::Phone {
                assert!(nav[1] + nav[3] <= panes[1] + 0.5 && (nav[2] - size.0).abs() < 1.0, "a phone's is a row on top: {nav:?}");
            } else {
                assert!(nav[0] < 0.5 && nav[0] + nav[2] <= panes[0] + 0.5 && nav[3] > size.1 * 0.5, "a sidebar on the left: {nav:?}");
            }
            let tabs_on: Vec<_> = rt
                .elements()
                .into_iter()
                .filter(|e| !e.exiting && e.role == "tab" && e.fill == ui::pal(false).sel)
                .filter_map(|e| e.key)
                .collect();
            assert_eq!(tabs_on, vec![format!("tab-{}", rt.state.chunk())], "{chunk} at {size:?}: one tab highlighted, its own");
        }
    }
}

/// A person moves the tab list to the top from a tablet up (owner, 2026-12-18): it is then a
/// row over the panes, the only tab list, every tab in it, and the panes take the window's
/// width; moving it back makes it the sidebar again. A phone's is a row whatever is chosen.
#[test]
fn the_tab_list_sits_where_the_person_chose() {
    for &size in SIZES {
        let phone = ui::form_for(size.0) == ui::Form::Phone;
        let mut rt = runtime_at(size);
        every_tab(&mut rt);
        rt.update(|s, _| s.tab_place = TabPlace::Top);
        for (level, chunk) in [(Scope::You, "inbox"), (Scope::Repo, "queue"), (Scope::Change, "review"), (Scope::Org, "settings")] {
            rt.update(move |s, tx| s.go_at(level, chunk, tx));
            settle(&mut rt);
            let els = rt.elements();
            assert_eq!(els.iter().filter(|e| !e.exiting && e.role == "tablist").count(), 1, "{chunk} at {size:?}: one tab list");
            let nav = rect(&rt, "nav").expect("the tab list");
            let panes = rect(&rt, "panes").expect("the panes");
            assert!(nav[1] + nav[3] <= panes[1] + 0.5 && (nav[2] - size.0).abs() < 1.0, "{chunk} at {size:?}: a row on top: {nav:?}");
            assert!(panes[0] < 0.5 && (panes[2] - size.0).abs() < 1.0, "{chunk} at {size:?}: the panes take the width: {panes:?}");
            let tabs = els.iter().filter(|e| !e.exiting && e.role == "tab").count();
            if !phone {
                let groups = tab_groups(level);
                let all: usize = groups.iter().map(|(_, t)| t.len()).sum();
                assert!(rt.find("nav-search").is_none(), "the top bar keeps search");
                if ui::form_for(size.0) == ui::Form::Wide || groups.len() == 1 {
                    assert_eq!(tabs, all, "{chunk} at {size:?}: every tab, nothing folded");
                    assert!(rt.find("tabs-more").is_none());
                } else {
                    assert_eq!(tabs, groups[0].1.len(), "{chunk} at {size:?}: the scope's tabs, yours folded");
                    let more = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("tabs-more")).expect("Yours");
                    assert!(more.label.as_deref().is_some_and(|l| l.starts_with("Yours")), "its name is what it shows: {:?}", more.label);
                    rt.click("tabs-more");
                    settle(&mut rt);
                    let open = rt.elements().iter().filter(|e| !e.exiting && e.role == "tab").count();
                    assert_eq!(open, all, "{chunk} at {size:?}: Yours shows them in place");
                    assert!(!rt.state.tabs_more, "a phone's More is its own");
                    rt.click("tabs-more");
                    settle(&mut rt);
                }
            }
            let over = overflow(&rt, size.0);
            assert!(over.is_empty(), "{chunk} at {size:?} reaches past the window:\n{}", over.join("\n"));
        }
        // Split, the panes share what is under the row.
        if !phone {
            rt.update(|s, tx| s.split(Dir::Right, tx));
            settle(&mut rt);
            let nav = rect(&rt, "nav").expect("the tab list");
            for id in rt.state.panes.visible() {
                let r = pane_rect(&rt, id);
                assert!(r[1] >= nav[1] + nav[3] - 0.5 && r[1] + r[3] <= size.1 + 0.5, "pane {id} at {size:?} under the row: {r:?}");
            }
            rt.update(|s, tx| {
                pane_action(s, "app.pane.maximize", tx);
            });
            settle(&mut rt);
            let id = rt.state.panes.focus();
            let r = pane_rect(&rt, id);
            assert!(r[1] >= nav[1] + nav[3] - 0.5 && r[1] + r[3] <= size.1 + 0.5, "maximized at {size:?} under the row: {r:?}");
            rt.update(|s, tx| {
                pane_action(s, "app.pane.maximize", tx);
            });
            rt.update(|s, tx| {
                let id = s.panes.focus();
                s.close_pane(id, tx);
            });
        }
        rt.update(|s, _| s.tab_place = TabPlace::Side);
        settle(&mut rt);
        let nav = rect(&rt, "nav").expect("the tab list");
        if phone {
            assert!((nav[2] - size.0).abs() < 1.0, "a phone's stays a row: {nav:?}");
        } else {
            assert!(nav[0] < 0.5 && nav[3] > size.1 * 0.5 && nav[2] < size.0 * 0.5, "back on the left at {size:?}: {nav:?}");
        }
    }
}

/// The place is chosen from the You menu and the palette, from a tablet up; a phone offers
/// neither, since its tabs have one place.
#[test]
fn the_tabs_move_from_the_menu_and_the_palette() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.click("avatar");
    settle(&mut rt);
    rt.click("tabs-place");
    settle(&mut rt);
    assert_eq!(rt.state.tab_place, TabPlace::Top, "the menu moves them to the top");
    assert!(palette_rows_at("tabs", false).contains(&PaletteRow::TabsPlace));
    assert!(!palette_rows_at("tabs", true).contains(&PaletteRow::TabsPlace), "not on a phone");
    rt.update(|s, tx| {
        open_palette(s, tx);
    });
    settle(&mut rt);
    assert!(rt.find("palette-tabs-place").is_some());
    rt.update(|s, _| s.yours_open = true);
    rt.update(|s, tx| choose(s, PaletteRow::TabsPlace, tx));
    settle(&mut rt);
    assert_eq!(rt.state.tab_place, TabPlace::Side, "the palette moves them back");
    assert!(!rt.state.yours_open, "moving folds your tabs again");
    let mut phone = runtime_at((390.0, 844.0));
    phone.click("avatar");
    settle(&mut phone);
    assert!(phone.find("tabs-place").is_none(), "nothing to move on a phone");
}

fn pane_rect(rt: &Runtime<State>, id: PaneId) -> [f32; 4] {
    rect(rt, &format!("pane-{id}")).unwrap_or_else(|| panic!("pane {id} is drawn"))
}

fn primaries(rt: &Runtime<State>) -> usize {
    rt.elements().into_iter().filter(|e| on_screen(e) && e.test_id.as_deref() == Some(ui::PRIMARY_ID)).count()
}

/// Clicks `key` inside pane `id`: several panes may draw the same key.
fn click_in(rt: &mut Runtime<State>, id: PaneId, key: &str) {
    let els = rt.elements();
    let i = (0..els.len())
        .find(|i| !els[*i].exiting && els[*i].key.as_deref() == Some(key) && under(&els, *i, &format!("pane-{id}")))
        .unwrap_or_else(|| panic!("{key} in pane {id}"));
    let r = els[i].rect;
    let (x, y) = (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

/// Presses the pane prefix, Cmd-\ (Ctrl-\ off macOS), then `key`.
fn pane_key(rt: &mut Runtime<State>, key: Key) {
    rt.key(KeyEvent { key: Key::Text("\\".into()), mods: Mods { cmd: true, ..Mods::default() } });
    rt.key(KeyEvent { key, mods: Mods::default() });
    settle(rt);
}

/// Split right from the pane's header, then down from the palette: each pane shows its own
/// view, a tab opens in the focused pane, the screen keeps one filled button, and a press in a
/// pane focuses it.
#[test]
fn panes_split_and_each_shows_its_own_view() {
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "review");
    rt.click("pane-split-right");
    settle(&mut rt);
    assert_eq!(rt.state.panes.len(), 2);
    assert_eq!(rt.state.panes.focus(), 1, "the new pane has the focus");
    let (a, b) = (pane_rect(&rt, 0), pane_rect(&rt, 1));
    assert!((a[1] - b[1]).abs() < 1.0 && b[0] > a[0] + a[2] - 0.5, "side by side: {a:?} {b:?}");
    assert!((a[2] - b[2]).abs() < 2.0, "at equal shares: {a:?} {b:?}");
    // A tab opens in the focused pane; the other keeps its view.
    rt.update(|s, tx| s.go_at(Scope::Repo, "issues", tx));
    settle(&mut rt);
    let issues = rect(&rt, "issues").expect("the issues");
    assert!(issues[0] >= b[0] - 0.5, "in the focused pane: {issues:?}");
    let review = rect(&rt, "review").expect("the first pane still shows the review");
    assert!(review[0] < b[0], "in the first pane: {review:?}");
    assert!(primaries(&rt) <= 1, "one filled button on the screen");
    // Down, from the palette: the right column splits again.
    let down = PANE_ACTIONS.iter().position(|a| a.id == "app.pane.split-down").expect("split down");
    assert!(palette_rows("split down").contains(&PaletteRow::Pane(down)), "the palette finds it");
    rt.update(move |s, tx| choose(s, PaletteRow::Pane(down), tx));
    settle(&mut rt);
    assert_eq!(rt.state.panes.leaves(), vec![0, 1, 2]);
    let (b, c) = (pane_rect(&rt, 1), pane_rect(&rt, 2));
    assert!((b[0] - c[0]).abs() < 1.0 && c[1] > b[1] + b[3] - 0.5, "one over the other: {b:?} {c:?}");
    assert_eq!(rt.state.chunk(), "issues", "a split pane shows a copy of the view");
    // A press inside the first pane focuses it, and the tab list follows.
    let a = pane_rect(&rt, 0);
    rt.pointer_down(a[0] + 40.0, a[1] + 12.0);
    rt.pointer_up(a[0] + 40.0, a[1] + 12.0);
    settle(&mut rt);
    assert_eq!(rt.state.panes.focus(), 0);
    assert_eq!((rt.state.chunk(), rt.state.level), ("review", Scope::Change));
    let tab = rt.elements().into_iter().find(|e| !e.exiting && e.key.as_deref() == Some("tab-review")).expect("the review's tab");
    assert_eq!(tab.fill, ui::pal(false).sel, "the tab list highlights the focused pane's tab");
    assert!(rt.state.ran.is_empty(), "arranging panes runs no mek command");
}

/// Close gives the space back, maximize toggles, and the keys move the focus in reading order.
#[test]
fn panes_close_maximize_and_move_focus_by_key() {
    let mut rt = runtime_at((1440.0, 900.0));
    pane_key(&mut rt, Key::Right);
    pane_key(&mut rt, Key::Down);
    assert_eq!(rt.state.panes.leaves(), vec![0, 1, 2], "split right, then down, by key");
    assert_eq!(rt.state.panes.focus(), 2);
    pane_key(&mut rt, Key::Text("n".into()));
    assert_eq!(rt.state.panes.focus(), 0, "next wraps to the first");
    pane_key(&mut rt, Key::Text("p".into()));
    assert_eq!(rt.state.panes.focus(), 2, "previous goes back");
    // Maximize shows the focused pane alone, and toggles back.
    pane_key(&mut rt, Key::Text("f".into()));
    assert_eq!(rt.state.panes.maximized(), Some(2));
    assert!(rt.find("pane-0").is_none() && rt.find("pane-2").is_some());
    click_in(&mut rt, 2, "pane-maximize");
    assert_eq!(rt.state.panes.maximized(), None);
    assert!(rt.find("pane-0").is_some());
    // Close: the sibling takes the parent's place and the focus.
    click_in(&mut rt, 2, "pane-close");
    assert_eq!(rt.state.panes.leaves(), vec![0, 1]);
    assert_eq!(rt.state.panes.focus(), 1);
    let (a, b) = (pane_rect(&rt, 0), pane_rect(&rt, 1));
    assert!((a[3] - b[3]).abs() < 1.0, "the right column is whole again: {a:?} {b:?}");
    click_in(&mut rt, 1, "pane-close");
    assert_eq!(rt.state.panes.len(), 1);
    assert!(rt.find("pane-close").is_none() && rt.find("pane-maximize").is_none(), "one pane has nothing to close");
    assert!(rt.find("pane-split-right").is_some(), "and can always split");
}

/// Dragging the gutter shares the space differently, and draws in the next frame.
#[test]
fn dragging_the_gutter_resizes_the_panes() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.click("pane-split-right");
    settle(&mut rt);
    let g = rect(&rt, "gutter-").expect("the gutter");
    let before = pane_rect(&rt, 0)[2];
    let (x, y) = (g[0] + g[2] / 2.0, g[1] + g[3] / 2.0);
    rt.pointer_down(x, y);
    rt.pointer_move(x + 60.0, y);
    rt.pointer_move(x + 120.0, y);
    rt.pointer_up(x + 120.0, y);
    rt.frame(DT);
    let after = pane_rect(&rt, 0)[2];
    assert!((after - before - 120.0).abs() < 4.0, "the first pane grew by the drag: {before} → {after}");
}

/// A pane narrower than a tablet lays out as a phone does; the window's tab list stays a sidebar.
#[test]
fn a_narrow_pane_lays_out_for_its_own_width() {
    let mut rt = runtime_at((1024.0, 700.0));
    open(&mut rt, "review");
    rt.click("pane-split-right");
    settle(&mut rt);
    assert!(pane_rect(&rt, 1)[2] < 600.0);
    let els = rt.elements();
    let decide = els.iter().position(|e| !e.exiting && e.key.as_deref() == Some("decide")).expect("a phone's decide button in a pane");
    assert!(under(&els, decide, "pane-1") || under(&els, decide, "pane-0"));
    assert!(rect(&rt, "nav").is_some_and(|n| n[3] > 600.0), "the sidebar stays");
    assert!(primaries(&rt) <= 1);
}

/// The elements keyed `key` under pane `id`.
fn in_pane(rt: &Runtime<State>, id: PaneId, key: &str) -> Vec<rune::ElementInfo> {
    let els = rt.elements();
    (0..els.len())
        .filter(|i| !els[*i].exiting && els[*i].key.as_deref() == Some(key) && under(&els, *i, &format!("pane-{id}")))
        .map(|i| els[i].clone())
        .collect()
}

/// The rows of `list`'s opened fold `fold` in pane `id`: Rune builds them after the view.
fn fold_rows(rt: &Runtime<State>, id: PaneId, list: &str, fold: &str, prefix: &str) -> Vec<rune::ElementInfo> {
    let els = rt.elements();
    let rows = format!("{list}-{fold}-rows");
    (0..els.len())
        .filter(|i| {
            let e = &els[*i];
            !e.exiting
                && e.key.as_deref().is_some_and(|k| k.strip_prefix(prefix).is_some_and(|n| n.parse::<usize>().is_ok()))
                && under(&els, *i, &rows)
                && under(&els, *i, &format!("pane-{id}"))
        })
        .map(|i| els[i].clone())
        .collect()
}

/// Rows of a long list are built after the view, while Rune measures, when no pane is being
/// drawn: each pane's rows still read that pane's selection and width (review finding 1).
#[test]
fn virtual_rows_build_in_their_own_pane() {
    let mut rt = runtime_at((1024.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Repo, "issues", tx));
    settle(&mut rt);
    for key in ["fold-a", ui::deeper_key("issues")] {
        rt.update(move |s, _| s.toggle_open(key));
    }
    settle(&mut rt);
    let alone = fold_rows(&rt, 0, "issue-list", "fold-a", "fold-a-");
    assert!(!alone.is_empty(), "the fold's rows are drawn");
    assert!(alone[0].rect[3] < 44.0, "a lone pane at 1024 lays rows out as a desktop: {:?}", alone[0].rect);
    rt.click("pane-split-right");
    settle(&mut rt);
    assert!(pane_rect(&rt, 1)[2] < 600.0, "each pane is a phone's width");
    for id in [0, 1] {
        let rows = fold_rows(&rt, id, "issue-list", "fold-a", "fold-a-");
        assert!(!rows.is_empty(), "pane {id} draws the fold's rows");
        assert!(rows.iter().all(|r| r.rect[3] >= 44.0), "pane {id}'s rows are a phone's, title over meta: {:?}", rows[0].rect);
    }
    // Select a row of the fold in the focused pane: only that pane's row is selected.
    let key = fold_rows(&rt, 1, "issue-list", "fold-a", "fold-a-")[0].key.clone().expect("a key");
    click_in(&mut rt, 1, &key);
    let on = |rt: &Runtime<State>, id: PaneId| in_pane(rt, id, &key).iter().any(|e| e.fill == ui::pal(false).sel);
    assert!(on(&rt, 1), "the row is selected where it was clicked");
    assert!(!on(&rt, 0), "and not in the other pane");
    // Focus the other pane: its rows still show its own selection, the first one's theirs.
    let a = pane_rect(&rt, 0);
    rt.pointer_down(a[0] + 40.0, a[1] + 12.0);
    rt.pointer_up(a[0] + 40.0, a[1] + 12.0);
    settle(&mut rt);
    assert_eq!(rt.state.panes.focus(), 0);
    assert!(on(&rt, 1) && !on(&rt, 0), "each pane keeps its own selection when the focus moves");
}

/// Compare two issues: each pane has its own selection, lens, folds and detail, and a split
/// copies them; the window has at most one modal side sheet (review finding 2).
#[test]
fn each_pane_keeps_its_own_view_state() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Repo, "issues", tx));
    settle(&mut rt);
    rt.update(|s, _| s.peek(2));
    rt.click("pane-split-right");
    settle(&mut rt);
    let issues = SURFACES.iter().position(|s| s.chunk == "issues").expect("issues");
    assert_eq!(rt.state.sel[issues], 2, "the split copies the selection");
    assert!(pane_rect(&rt, 0)[2] < 1024.0 && pane_rect(&rt, 0)[2] >= 600.0, "each pane is a tablet's width");
    let rows = |rt: &Runtime<State>, id: PaneId| -> Vec<usize> {
        let els = rt.elements();
        (0..els.len())
            .filter(|i| !els[*i].exiting && under(&els, *i, &format!("pane-{id}")))
            .filter_map(|i| els[i].key.as_deref()?.strip_prefix("issue-")?.parse().ok())
            .collect()
    };
    let (a, b) = (rows(&rt, 0)[0], rows(&rt, 1)[1]);
    assert_ne!(a, b);
    click_in(&mut rt, 0, &format!("issue-{a}"));
    click_in(&mut rt, 1, &format!("issue-{b}"));
    assert_eq!(rt.state.panes.focus(), 1);
    assert_eq!(rt.state.sel[issues], b);
    assert_eq!(rt.state.panes.view(0).map(|v| v.view.sel[issues]), Some(a), "the first pane keeps its own row");
    // Both have their detail open, each in its own pane: neither is modal.
    for id in [0, 1] {
        assert_eq!(in_pane(&rt, id, "detail-sheet").len(), 1, "pane {id} shows its detail");
    }
    assert!(rt.find("detail-scrim").is_none(), "no window-wide scrim while panes share the window");
    assert!(rt.elements().iter().all(|e| !e.inert), "nothing is inert: no modal sheet traps the other pane");
    // Pointing at a row in the pane without the focus previews it there only.
    let other = rt.state.panes.leaves().into_iter().find(|id| *id != rt.state.panes.focus()).expect("two panes");
    rt.update(move |s, _| s.peek_at(Some(other), 3));
    assert_eq!(rt.state.sel[issues], b, "the focused pane's selection stays");
    assert_eq!(rt.state.panes.view(other).map(|v| v.view.sel[issues]), Some(3));
    // Lenses and folds diverge too: a review through two lenses.
    rt.update(|s, tx| s.go_at(Scope::Change, "review", tx));
    settle(&mut rt);
    rt.update(|s, _| {
        s.lens = 2;
        s.toggle_open("folded-mechanical");
    });
    settle(&mut rt);
    click_in(&mut rt, 0, "pane-head");
    rt.update(|s, tx| s.go_at(Scope::Change, "review", tx));
    settle(&mut rt);
    assert_eq!((rt.state.lens, rt.state.is_open("folded-mechanical")), (0, false), "the first pane has its own lens and folds");
    assert_eq!(rt.state.panes.view(1).map(|v| (v.view.lens, v.view.open.contains(&"folded-mechanical"))), Some((2, true)));
    // One pane alone on a tablet: its detail is the window's one modal sheet.
    let mut rt = runtime_at((768.0, 1024.0));
    open(&mut rt, "issues");
    rt.update(|s, _| s.select(0));
    settle(&mut rt);
    assert_eq!(rt.elements().iter().filter(|e| !e.exiting && e.key.as_deref() == Some("detail-scrim")).count(), 1);
}

/// Back walks navigation, never focus: a press in another pane replaces the address, and only
/// opening something in a pane pushes one (review finding 3).
#[test]
fn focusing_a_pane_replaces_the_address() {
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "review");
    rt.click("pane-split-right");
    settle(&mut rt);
    rt.update(|s, tx| s.go_at(Scope::Repo, "issues", tx));
    settle(&mut rt);
    let issues = rt.state.path(rt.state.surface);
    assert_eq!(rt.state.urls.last(), Some(&(true, issues.clone())), "opening a tab pushes");
    let pushes = |rt: &Runtime<State>| rt.state.urls.iter().filter(|u| u.0).count();
    let before = pushes(&rt);
    click_in(&mut rt, 0, "pane-head");
    let review = rt.state.path(rt.state.surface);
    assert_eq!(rt.state.urls.last(), Some(&(false, review.clone())), "focusing replaces the address with the pane's");
    click_in(&mut rt, 1, "pane-head");
    pane_key(&mut rt, Key::Text("n".into()));
    assert_eq!(pushes(&rt), before, "no focus change is a step for Back");
    // Back from here goes to what was before the issues, in the focused pane; the other keeps
    // its own view.
    let mut history: Vec<String> = Vec::new();
    for (push, url) in &rt.state.urls {
        if *push || history.is_empty() {
            history.push(url.clone());
        } else if let Some(top) = history.last_mut() {
            *top = url.clone();
        }
    }
    history.pop();
    let back = history.last().cloned().expect("somewhere to go back to");
    let focus = rt.state.panes.focus();
    rt.update(move |s, tx| on_url(s, &back, tx));
    settle(&mut rt);
    let other = rt.state.panes.leaves().into_iter().find(|id| *id != focus).expect("two panes");
    let kept = rt.state.panes.view(other).map(|v| SURFACES[v.route.surface].chunk);
    assert!(kept.is_some_and(|c| c == "review" || c == "issues"), "the other pane keeps its view: {kept:?}");
}

/// The pane keys are the owner's (2026-12-18): Cmd-D, Shift-Cmd-D and Cmd-W, each also a
/// chord under the prefix for a browser tab, which keeps Cmd-W; the rest are the prefix and one
/// plain key. None is taken by a surface's action, and the README lists them all.
#[test]
fn pane_keys_are_the_owners_and_collide_with_nothing() {
    let key = |id: &str| PANE_ACTIONS.iter().find(|a| a.id == id).expect(id);
    assert_eq!(key("app.pane.split-right").key, "mod+d");
    assert_eq!(key("app.pane.split-down").key, "mod+shift+d");
    assert_eq!(key("app.pane.close").key, "mod+w");
    let taken = ["mod+alt+right", "mod+alt+left", "ctrl+alt+up", "ctrl+alt+down", "mod+alt+w", "f6", "shift+f6", "mod+shift+backslash"];
    let mut all = Vec::new();
    for a in PANE_ACTIONS {
        for k in std::iter::once(a.key).chain(a.chord) {
            if let Some((prefix, second)) = k.split_once(' ') {
                assert_eq!(prefix, PANE_PREFIX, "{}", a.id);
                assert!(!second.contains('+'), "{}: the second key is plain", a.id);
                assert!(!["w", "q", "t", "enter", "r"].contains(&second), "{}: held with Cmd, {second} closes, quits or merges", a.id);
            } else {
                assert!(a.chord.is_some_and(|c| c.starts_with(PANE_PREFIX)), "{}: a one-stroke key has its chord too", a.id);
            }
            assert!(!taken.contains(&k), "{}", a.id);
            all.push(k);
        }
    }
    let unique: std::collections::BTreeSet<_> = all.iter().collect();
    assert_eq!(unique.len(), all.len(), "a pane key twice");
    for a in ACTIONS.iter().filter_map(|a| a.key) {
        let k = rune_keys(a);
        assert!(!k.starts_with(PANE_PREFIX), "{a} shares the pane prefix");
        assert!(!all.contains(&k.as_str()), "{a} is a pane key");
    }
    let readme = include_str!("../README.md");
    for a in PANE_ACTIONS {
        assert!(readme.contains(a.label), "app/README.md lists {}", a.label);
    }
    for k in ["Cmd-D", "Shift-Cmd-D", "Cmd-W"] {
        assert!(readme.contains(k), "app/README.md names {k}");
    }
}

fn cmd(rt: &mut Runtime<State>, c: &str, shift: bool) {
    rt.key(KeyEvent { key: Key::Text(c.into()), mods: Mods { cmd: true, shift, ..Mods::default() } });
    settle(rt);
}

/// Cmd-D splits right and Shift-Cmd-D down; Cmd-W closes the focused pane, and the last one
/// closes the window. The prefix chords do the same.
#[test]
fn cmd_d_splits_and_cmd_w_closes() {
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "review");
    cmd(&mut rt, "d", false);
    assert_eq!(rt.state.panes.len(), 2, "Cmd-D splits");
    let right = rt.state.panes.focus();
    let first = rt.state.panes.visible().into_iter().find(|id| *id != right).expect("the first pane");
    let (a, b) = (pane_rect(&rt, first), pane_rect(&rt, right));
    assert!(b[0] > a[0] + 1.0 && (b[1] - a[1]).abs() < 1.0, "beside it: {a:?} {b:?}");
    cmd(&mut rt, "d", true);
    assert_eq!(rt.state.panes.len(), 3, "Shift-Cmd-D splits");
    let down = rt.state.panes.focus();
    let (b, c) = (pane_rect(&rt, right), pane_rect(&rt, down));
    assert!(c[1] > b[1] + 1.0 && (c[0] - b[0]).abs() < 1.0, "under it: {b:?} {c:?}");
    cmd(&mut rt, "w", false);
    assert_eq!(rt.state.panes.len(), 2, "Cmd-W closes the focused pane");
    assert!(!rt.state.panes.visible().contains(&down));
    pane_key(&mut rt, Key::Text("x".into()));
    assert_eq!(rt.state.panes.len(), 1, "the chord closes one too");
    // The last pane: the chord and the palette close nothing; only Cmd-W closes the window.
    pane_key(&mut rt, Key::Text("x".into()));
    rt.update(|s, tx| {
        pane_action(s, "app.pane.close", tx);
    });
    assert!(!rt.state.window_closed, "only Cmd-W closes the window");
    cmd(&mut rt, "w", false);
    assert_eq!(rt.state.panes.len(), 1);
    assert!(rt.state.window_closed, "the last pane's Cmd-W closes the window");
    // A host may send the shifted letter.
    let mut rt = runtime_at((1440.0, 900.0));
    rt.key(KeyEvent { key: Key::Text("D".into()), mods: Mods { cmd: true, shift: true, ..Mods::default() } });
    settle(&mut rt);
    assert_eq!(rt.state.panes.len(), 2, "Shift-Cmd-D as D splits too");
}

/// A phone shows one pane: Cmd-D and Cmd-W change nothing there.
#[test]
fn a_phone_ignores_the_pane_keys() {
    let mut rt = runtime_at((390.0, 844.0));
    cmd(&mut rt, "d", false);
    cmd(&mut rt, "d", true);
    cmd(&mut rt, "w", false);
    assert_eq!(rt.state.panes.len(), 1);
    assert!(!rt.state.window_closed);
}

/// A phone shows one pane: no split in the palette or the keys; Search is one tap; the tab row
/// folds after a few tabs; settings fold past the first group (review findings 5 and 6).
#[test]
fn a_phone_shows_one_pane_and_folds_its_tabs() {
    let mut rt = runtime_at((390.0, 844.0));
    assert!(!palette_rows_at("split", true).iter().any(|r| matches!(r, PaletteRow::Pane(_))), "no pane rows on a phone");
    rt.update(|s, tx| {
        open_palette(s, tx);
    });
    settle(&mut rt);
    assert!(!rt.elements().iter().any(|e| e.key.as_deref().is_some_and(|k| k.starts_with("palette-pane-"))));
    rt.update(|s, _| s.palette = None);
    pane_key(&mut rt, Key::Right);
    assert_eq!(rt.state.panes.len(), 1, "the key splits nothing on a phone");
    // The tab row: a few tabs, Search, then More.
    rt.update(|s, tx| s.go_at(Scope::Repo, "settings", tx));
    settle(&mut rt);
    let tabs = |rt: &Runtime<State>| rt.elements().iter().filter(|e| !e.exiting && e.role == "tab").count();
    let folded = tabs(&rt);
    assert!(folded <= fold::BUDGET + 2, "a few tabs, the open one and Search: {folded}");
    assert!(rt.find("tab-settings").is_some(), "the open tab shows, wherever it is");
    rt.click("tabs-more");
    settle(&mut rt);
    assert!(tabs(&rt) > folded, "More shows the rest in place");
    // Settings: the first group open, the rest a tap away.
    deeper(&mut rt);
    assert!(rt.find("differ-review.required").is_some(), "what differs leads");
    assert!(rt.find("setting-billing.limit").is_none(), "Limits is folded");
    assert!(rt.find("settings-fold-3").is_some());
    // Search is one tap.
    rt.click("nav-search");
    settle(&mut rt);
    assert_eq!(rt.state.chunk(), "search");
}

/// Two inbox panes keep a memo each for a live row: an update rebuilds it once per pane, and
/// an idle build rebuilds none (review finding 7).
#[test]
fn two_inbox_panes_keep_their_own_live_rows() {
    let mut rt = runtime_at((1440.0, 2000.0));
    let recs: Vec<activity::Record> = (0..3)
        .map(|i| activity::Record::blocked(&format!("ledger/{i}/review"), "mek", activity::Kind::Question).title(&format!("Decide {i}")))
        .collect();
    rt.update(move |s, _| {
        s.feed.apply_all(recs);
    });
    settle(&mut rt);
    rt.click("pane-split-right");
    settle(&mut rt);
    for id in [0, 1] {
        let key = surfaces::inbox::live_memo_id(Some(id), "ledger/1/review");
        assert_eq!(in_pane(&rt, id, &key).len(), 1, "pane {id} shows the live row");
    }
    let before = surfaces::inbox::live_builds();
    rt.update(|s, _| s.toast = Some("idle".into()));
    rt.frame(DT);
    assert_eq!(surfaces::inbox::live_builds() - before, 0, "nothing changed, nothing rebuilt");
    let before = surfaces::inbox::live_builds();
    rt.update(|s, _| {
        s.feed.apply_all(vec![activity::Record::blocked("ledger/1/review", "mek", activity::Kind::Question).title("Decide 1, again")]);
    });
    rt.frame(DT);
    assert_eq!(surfaces::inbox::live_builds() - before, 2, "one record changed: its row, once per pane");
}

/// Model test of the shell's panes: random splits, closes, focus moves (by press, key and an
/// address), tab changes and view-state changes, against an oracle of what each pane shows.
#[test]
fn model_each_pane_keeps_what_it_shows() {
    let mut rt = runtime_at((1440.0, 900.0));
    let mut oracle: std::collections::BTreeMap<PaneId, (usize, Scope, usize)> = std::collections::BTreeMap::new();
    let snap = |s: &State| (s.surface, s.level, s.lens);
    oracle.insert(0, snap(&rt.state));
    let tabs: Vec<&mek_ux::Tab> = TABS.iter().collect();
    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for _ in 0..160 {
        let leaves = rt.state.panes.leaves();
        let pick = leaves[(next() % leaves.len() as u64) as usize];
        let op = next() % 8;
        match op {
            0 => {
                let dir = if next() % 2 == 0 { Dir::Right } else { Dir::Down };
                let from = oracle[&rt.state.panes.focus()];
                rt.update(move |s, tx| s.split(dir, tx));
                oracle.insert(rt.state.panes.focus(), from);
            }
            1 => {
                rt.update(move |s, tx| s.close_pane(pick, tx));
                if rt.state.panes.view(pick).is_none() {
                    oracle.remove(&pick);
                }
            }
            2 => rt.update(move |s, tx| s.focus_pane(pick, tx)),
            3 => {
                let fwd = next() % 2 == 0;
                rt.update(move |s, tx| s.cycle_pane(fwd, tx));
            }
            4 => {
                let tb = tabs[(next() % tabs.len() as u64) as usize];
                rt.update(move |s, tx| s.go_at(tb.scope, tb.chunk, tx));
            }
            5 => {
                let lens = (next() % 3) as usize;
                rt.update(move |s, _| s.lens = lens);
            }
            6 => rt.update(|s, tx| {
                pane_action(s, "app.pane.maximize", tx);
            }),
            _ => {
                // Ids that are no pane change nothing.
                let bad = 1000 + (next() % 10) as PaneId;
                rt.update(move |s, tx| {
                    s.focus_pane(bad, tx);
                    s.close_pane(bad, tx);
                });
            }
        }
        let focus = rt.state.panes.focus();
        if matches!(op, 4 | 5) {
            oracle.insert(focus, snap(&rt.state));
        } else {
            assert_eq!(snap(&rt.state), oracle[&focus], "op {op}: the focused pane shows its own view");
        }
        rt.frame(DT);
        let mut ids: Vec<PaneId> = oracle.keys().copied().collect();
        ids.sort_unstable();
        let mut leaves = rt.state.panes.leaves();
        leaves.sort_unstable();
        assert_eq!(ids, leaves, "the oracle and the layout have the same panes");
        if let Some(m) = rt.state.panes.maximized() {
            assert_eq!(m, focus, "a maximized pane has the focus");
        }
        for id in leaves.into_iter().filter(|id| *id != focus) {
            let v = rt.state.panes.view(id).expect("a view");
            assert_eq!((v.route.surface, v.route.level, v.view.lens), oracle[&id], "pane {id} shows what it showed");
        }
    }
}

/// A window kept as a session comes back as it was: its panes, each at its address and showing
/// what it showed, the focus, the maximized pane, the tab list's place and pins, and the theme.
#[test]
fn a_kept_window_comes_back_as_it_was() {
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "changes");
    rt.update(|s, tx| {
        s.sel[s.surface] = 2;
        s.split(Dir::Right, tx);
        s.go_change(77, tx);
        s.lens = 1;
        s.scope = 2;
        s.detail_open = true;
        s.split(Dir::Down, tx);
        s.go_chunk("queue", tx);
        s.theme = ThemeMode::Dark;
        s.tab_place = TabPlace::Top;
        s.pins.pin("issues");
    });
    settle(&mut rt);
    let kept = session::session_of(&rt.state);
    assert!(kept.encode().contains("nav pins changes,milestones,inbox,issues\n"), "the pins the person chose");
    assert_eq!(kept.panes().len(), 3);
    assert_eq!(kept.focus, 2, "the last pane split off has the focus");
    let text = kept.encode();
    let back = mek_ux::session::Session::decode(&text).expect("what the app keeps, the server takes");
    assert_eq!(back, kept);

    let mut fresh = runtime_at((1440.0, 900.0));
    fresh.update(move |s, tx| s.restore(&back, tx));
    settle(&mut fresh);
    let s = &fresh.state;
    assert_eq!(s.panes.len(), 3);
    assert_eq!(s.theme, ThemeMode::Dark);
    assert_eq!(s.tab_place, TabPlace::Top);
    assert_eq!(s.pins.list(), Some(&["changes", "milestones", "inbox", "issues"][..]));
    assert_eq!(s.chunk(), "queue", "the focused pane is the one that had the focus");
    assert_eq!(session::session_of(s), kept, "keeping it again gives the same session");
    let leaves = s.panes.leaves();
    let first = s.panes.view(leaves[0]).expect("first pane");
    assert_eq!(SURFACES[first.route.surface].chunk, "changes");
    assert_eq!(first.view.sel[first.route.surface], 2);
    let second = s.panes.view(leaves[1]).expect("second pane");
    assert_eq!((second.route.number, second.view.lens, second.view.scope, second.view.detail_open), (77, 1, 2, true));
    assert_eq!(s.urls.last(), Some(&(false, s.path(s.surface))), "the address is the focused pane's, in place of the one there");
}

/// A session the command line or another version wrote still opens: one pane at its address, and
/// a path the app doesn't know opens your inbox.
#[test]
fn any_kept_session_opens() {
    let mut rt = runtime();
    let one = mek_ux::session::Session::single("/northwind/ledger/changes/9");
    rt.update(move |s, tx| s.restore(&one, tx));
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.number), ("change", 9));

    let mut gone = mek_ux::session::Session::single("/no/such/place/here/at/all");
    gone.maximized = Some(0);
    rt.update(move |s, tx| s.restore(&gone, tx));
    settle(&mut rt);
    assert_eq!(rt.state.surface, 0, "the inbox");
    assert_eq!(rt.state.panes.maximized(), Some(rt.state.panes.focus()));
}

/// At most three choices before a fold, on every surface that asks: the rest open in place.
#[test]
fn three_choices_show_before_the_fold() {
    for chunk in ["review", "inbox"] {
        let mut rt = runtime_at((1440.0, 900.0));
        open(&mut rt, chunk);
        let n = choices::question(chunk).map_or(0, |q| q.choices.len());
        let shown = |rt: &Runtime<State>| (0..n).filter(|i| rt.find(&format!("choice-{i}")).is_some()).count();
        assert_eq!(shown(&rt), n.min(ui::FIRST_CHOICES), "{chunk}");
        if n > ui::FIRST_CHOICES {
            rt.click(ui::choices_more_key(chunk));
            settle(&mut rt);
            assert_eq!(shown(&rt), n, "{chunk}: the fold opens the rest");
        }
    }
    // Opening the fold on one surface leaves another's closed.
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "review");
    rt.click(ui::choices_more_key("review"));
    settle(&mut rt);
    open(&mut rt, "inbox");
    let n = choices::question("inbox").map_or(0, |q| q.choices.len());
    if n > ui::FIRST_CHOICES {
        assert!(rt.find(&format!("choice-{}", ui::FIRST_CHOICES)).is_none(), "the inbox's fold is its own");
    }
}

/// A change's files open on the question, the files that need you first; a file opens its diff in
/// place, with who wrote each line and whether a test ran it; the settled files wait behind a fold.
#[test]
fn a_file_opens_its_diff_in_place() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Change, "files", tx));
    settle(&mut rt);
    let answer = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default();
    assert!(answer.starts_with("Can #412 merge?"), "{answer}");
    assert!(rt.find("file-0-diff").is_some(), "the first file that needs you is open");
    assert!(rt.find("file-3").is_none(), "the settled files are folded");
    rt.click("file-1");
    settle(&mut rt);
    assert_eq!(rt.state.chunk(), "files", "a file opens in place, not on another surface");
    assert!(rt.find("file-1-diff").is_some() && rt.find("file-0-diff").is_none(), "one diff open: the chosen file's");
    assert!(!rt.state.detail_open, "no sheet over the diff");
    rt.click("files-settled");
    settle(&mut rt);
    rt.click("file-3");
    settle(&mut rt);
    assert!(rt.find("file-3-diff").is_some(), "a settled file opens the same way");
    rt.click("files-settled");
    settle(&mut rt);
    assert!(rt.find("file-0-diff").is_some(), "folding the open file's group opens the first that needs you");
    rt.click("fact-rule");
    settle(&mut rt);
    assert_eq!(rt.state.chunk(), "review", "the rule leads to where you approve");

    let mut phone = runtime_at((390.0, 844.0));
    phone.update(|s, tx| s.go_at(Scope::Change, "files", tx));
    settle(&mut phone);
    phone.click("answer");
    settle(&mut phone);
    assert!(phone.find("file-0-diff").is_some(), "a phone opens the same diff, a tap deeper");
}

/// A change's stack says what holds it from landing all at once, and the command that lands it (docs/stacks.md).
#[test]
fn a_stack_says_what_holds_it_and_how_it_lands() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Change, "change", tx));
    settle(&mut rt);
    if rt.find("change-stack-rows").is_none() {
        rt.click("change-stack");
        settle(&mut rt);
    }
    assert!(rt.find("stack-415").is_some() && rt.find("stack-land").is_some() && rt.find("stack-land-command").is_some());
    assert!(rt.find("act-change.land").is_none(), "#412 holds the stack, so there is nothing to press yet");
}

/// A change's Overview tells its story: the latest steps, each concept named where it first
/// happens, the earlier steps behind one fold, then what waits now.
#[test]
fn a_change_tells_its_story() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Change, "change", tx));
    settle(&mut rt);
    assert!(rt.find("change-story").is_some() && rt.find("story-now").is_some());
    let steps = |rt: &Runtime<State>| (0..10).filter(|i| rt.find(&format!("story-{i}")).is_some()).count();
    assert_eq!(steps(&rt), 3, "the latest three steps, the rest folded");
    assert!(rt.find("story-4-concept").is_some(), "reuse is named where it happens");
    rt.click("change-earlier");
    settle(&mut rt);
    assert_eq!(steps(&rt), 6, "the fold opens the earlier steps in place");
    assert!(rt.find("story-0-concept").is_some(), "the grant is named at the ask");
}

/// Repositories lead with what is wrong: a red main first, saying who is on it, then where
/// something waits on you or agents work; the side says its rules in words, not setting names.
#[test]
fn repositories_lead_with_what_is_wrong() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| {
        s.repo_view = 2;
        s.go_at(Scope::You, "repos", tx);
    });
    settle(&mut rt);
    let answer = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default();
    assert!(answer.contains("ledger") && answer.contains("on it"), "{answer}");
    deeper(&mut rt);
    let labels: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(labels.iter().any(|l| l.contains("Approvals a change needs")), "the rules in words");
    assert!(!labels.iter().any(|l| l == "review.required"), "no setting names on the list's side");
    assert!(org::KEYS.iter().all(|k| org::plain(k) != "Setting"), "every setting has its words");
    let opens = |i: usize| {
        let mut rt = runtime_at((1440.0, 900.0));
        rt.update(|s, tx| {
            s.repo_view = 2;
            s.go_at(Scope::You, "repos", tx);
        });
        settle(&mut rt);
        deeper(&mut rt);
        rt.click(&format!("repo-list-{i}"));
        settle(&mut rt);
        rt.state.repo().to_string()
    };
    assert_eq!(opens(0), "ledger", "the red one is first and opens");
    assert_eq!(opens(2), "infra", "an agent at work ranks above quiet ones listed before it");
}

/// Changes open on what waits on you, then checks, agents and what is ready; each group past its
/// first rows, and the landed ones, wait behind a fold; a row opens its change.
#[test]
fn changes_group_by_what_they_wait_on() {
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "changes");
    deeper(&mut rt);
    let top = |rt: &Runtime<State>, key: &str| rt.elements().into_iter().find(|e| e.key.as_deref() == Some(key)).map(|e| e.rect[1]);
    let you = top(&rt, "changes-you").expect("waiting on you");
    let checks = top(&rt, "changes-checks").expect("waiting on checks");
    assert!(you < checks, "you come before checks");
    assert!(rt.find("changes-list-0").is_some() && rt.find("changes-list-1").is_some(), "what waits on you shows whole");
    assert!(rt.find("changes-list-5").is_none(), "the landed ones are folded");
    rt.click("changes-landed");
    settle(&mut rt);
    assert!(rt.find("changes-list-5").is_some(), "the fold opens in place");
    rt.click("changes-list-0");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.number), ("change", 412), "a row opens its change");
}

/// Search answers first: where it is defined and what changed it, then where it is used, then the
/// changes that touch it, each opening. The palette finds the same things by name beside its
/// commands, each row naming its `mek` command.
#[test]
fn search_answers_first_and_the_palette_finds_things() {
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "search");
    deeper(&mut rt);
    let answer = rect(&rt, "search-answer").expect("the answer");
    let used = rect(&rt, "search-used").expect("where it is");
    assert!(answer[1] < used[1], "the answer comes first");
    rt.click("search-change-412");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.number), ("change", 412), "a change that touches it opens");

    assert!(!palette_rows("").iter().any(|r| matches!(r, PaletteRow::Find(_))), "only when asked");
    let rows = palette_rows("412");
    let i = rows.iter().find_map(|r| if let PaletteRow::Find(i) = r { Some(*i) } else { None }).expect("#412 is found");
    assert_eq!(FINDS[i].cli, "mek pr view 412");
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(move |s, tx| choose(s, PaletteRow::Find(i), tx));
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.repo(), rt.state.number), ("change", "ledger", 412));
    for f in FINDS {
        let mut words = f.cli.split_whitespace().skip(1);
        let (g, v) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
        let chunk = f.opens.chunk();
        let reads = SURFACES.iter().any(|s| s.chunk == chunk && s.reads == (g, v));
        let acts = ACTIONS.iter().any(|a| a.surface() == chunk && a.command == (g, v));
        assert!(reads || acts, "{}: the command of where it opens ({chunk})", f.cli);
        if let Opens::Change(_, n) = f.opens {
            assert!(f.text.starts_with(&format!("#{n} ")), "{}: its title is the change's", f.text);
        }
    }
}

/// Agents open on the ones that wait on you, each saying what it is doing and on what it waits;
/// the side says its grant in words, and no live bar sits under the question.
#[test]
fn agents_say_what_they_are_doing() {
    let mut rt = runtime_at((1440.0, 900.0));
    open(&mut rt, "agents");
    let answer = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default();
    assert!(answer.contains("waits on you"), "{answer}");
    deeper(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|t| t.starts_with("waits on you:")), "the first says on what it waits");
    assert!(texts.iter().any(|t| t.starts_with("May push")), "the grant in words");
    let q = rect(&rt, "answer").expect("the question");
    let list = rect(&rt, "agent-list").expect("the list");
    let between = rt.elements().into_iter().filter(|e| on_screen(e) && e.rect[1] > q[1] + q[3] && e.rect[1] + e.rect[3] < list[1]);
    assert!(between.into_iter().all(|e| e.help.as_deref() != Some("Agent updates, live")), "no bar under the question");
    assert!(rt.elements().iter().all(|e| !e.help.as_deref().is_some_and(|h| h.contains("updates, live"))), "nor beside");
}

/// People lists people and agents together, most able first, each saying what it can do in words;
/// an agent's detail names the grant and who gave it.
#[test]
fn people_say_who_can_do_what() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Org, "people", tx));
    settle(&mut rt);
    let answer = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default();
    assert_eq!(answer, "8 members: 4 people, 4 agents; 2 change rules.");
    deeper(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|l| l == "agent · can push and open changes · ledger"), "an agent reads as what its grant allows");
    assert!(texts.iter().any(|l| l == "can change rules and merge · northwind"), "a role reads as what it allows");
    assert!(texts.iter().any(|l| l == "agent · can send alerts and ask · 3 repositories"), "a grant that only alerts says so");
    let names = ["Sam Rivera", "Ana Lima", "Lee Park", "waaagh-impl", "waaagh-fix", "waaagh-ops", "Kim Oduya", "review-bot"];
    let order: Vec<&str> = texts.iter().map(String::as_str).filter(|l| names.contains(l)).take(names.len()).collect();
    assert_eq!(order, names, "rules, then push, then ask, then comment; people before agents within each");
    rt.click("people-list-3");
    settle(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|l| l.contains("g-17 for Sam Rivera")), "the detail names the grant and whose it is");
    rt.click("people-agent");
    settle(&mut rt);
    assert_eq!(rt.state.chunk(), "agents", "an agent's detail opens what it is doing");
}

/// The org's overview leads with a leaked secret, then the inbox's decisions in its order, then shows the org as a tree:
/// each level tagged with what it sets, in words, and each row opening one level in.
#[test]
fn the_org_overview_ranks_needs_and_shows_the_tree() {
    let start = || {
        let mut rt = runtime_at((1440.0, 900.0));
        rt.update(|s, tx| s.go_at(Scope::Org, "org", tx));
        settle(&mut rt);
        rt
    };
    let mut rt = start();
    let answer = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default();
    assert!(answer.contains("ledger's main is red") && answer.contains("waaagh-ops is on it"), "{answer}");
    deeper(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|l| l.contains("unblocks 1 agent and 2 merges")), "the top need says what it unblocks");
    assert!(texts.iter().any(|l| l.contains("2 people review")), "payments/ is tagged with what it sets, in words");
    assert!(!texts.iter().any(|l| l.contains("review.required")), "no setting names");
    assert!(rt.find("org-dir-payments").is_some() && rt.find("org-repo-ledger").is_some() && rt.find("org-repo-infra").is_some());
    rt.click("org-needs-0");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.repo()), ("security", "ledger"), "a leaked secret comes first");
    let mut rt = start();
    deeper(&mut rt);
    rt.click("org-needs-1");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.repo(), rt.state.number), ("review", "ledger", 412), "then the inbox's top decision");
    let mut rt = start();
    deeper(&mut rt);
    rt.click("org-root");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.level), ("settings", Scope::Org), "the org's own rules open its settings");
    let mut rt = start();
    deeper(&mut rt);
    rt.click("org-dir-payments");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.level), ("dir", Scope::Dir));
    let mut rt = start();
    deeper(&mut rt);
    rt.click("org-repo-ledger");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.repo()), ("repo", "ledger"));
}

/// A new person starts on the solo developer's preset (owner, 2026-12-18): the sidebar pins
/// Changes, Milestones and Inbox, each at the scope they are at, and the rest waits behind More.
/// The open tab shows wherever it is.
#[test]
fn the_solo_preset_pins_changes_milestones_and_inbox() {
    let mut rt = runtime_at((1440.0, 900.0));
    assert_eq!(rt.state.pins.preset_id(), Some("solo"));
    let tabs = |rt: &Runtime<State>| -> Vec<String> {
        rt.elements().into_iter().filter(|e| !e.exiting && e.role == "tab").filter_map(|e| e.key).collect::<Vec<_>>()
    };
    // At your scope, the inbox open.
    assert_eq!(tabs(&rt), ["tab-changes", "tab-milestones", "tab-inbox"]);
    // In a repository, Changes and Milestones are the repository's; the inbox stays yours.
    rt.update(|s, tx| s.go_at(Scope::Repo, "changes", tx));
    settle(&mut rt);
    assert_eq!(tabs(&rt), ["tab-changes", "tab-milestones", "nav-inbox"]);
    rt.click("tab-milestones");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.level), ("milestones", Scope::Repo));
    // More shows every other tab of the repository and yours, each once.
    let more = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("nav-more")).and_then(|e| e.label).unwrap_or_default();
    assert!(more.contains("more tabs"), "{more}");
    rt.click("nav-more");
    settle(&mut rt);
    let open = tabs(&rt);
    for tb in mek_ux::tabs(Scope::Repo) {
        assert!(open.iter().any(|k| k.ends_with(&format!("-{}", tb.chunk))), "{} behind More", tb.chunk);
    }
    let unique: std::collections::BTreeSet<_> = open.iter().map(|k| k.split_once('-').map_or(k.as_str(), |(_, c)| c)).collect();
    assert_eq!(unique.len(), open.len(), "no surface twice: {open:?}");
    rt.click("nav-more");
    settle(&mut rt);
    // A tab opened from elsewhere shows while it is open.
    rt.update(|s, tx| s.go_at(Scope::Repo, "security", tx));
    settle(&mut rt);
    assert!(rt.find("tab-security").is_some(), "the open tab shows");
    // A change keeps its own tabs first.
    rt.update(|s, tx| s.go_change(412, tx));
    settle(&mut rt);
    let at_change = tabs(&rt);
    assert_eq!(&at_change[..4], ["tab-change", "tab-review", "tab-ci", "tab-files"]);
    assert!(at_change.contains(&"nav-changes".to_string()), "the repository's changes, one press away: {at_change:?}");
}

/// "Customize navigation" opens from the sidebar, the You menu and the palette; a preset replaces
/// the pins, and pinning, moving up and unpinning make the list the person's own.
#[test]
fn a_person_customizes_their_navigation() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.click("nav-customize");
    settle(&mut rt);
    assert_eq!(rt.state.sheet, Some(Sheet::Nav));
    rt.click("nav-preset-team");
    settle(&mut rt);
    assert_eq!(rt.state.pins.preset_id(), Some("team"));
    assert!(rt.find("tab-queue").is_none() && rt.find("tab-insights").is_none(), "only an org or a repository has those");
    rt.click("nav-add-billing");
    settle(&mut rt);
    assert_eq!(rt.state.pins.preset_id(), None, "the list is the person's own now");
    assert_eq!(rt.state.pins.list().and_then(|l| l.last()).copied(), Some("billing"));
    rt.click("nav-raise-billing");
    rt.click("nav-unpin-inbox");
    settle(&mut rt);
    let list = rt.state.pins.list().expect("pins").to_vec();
    assert!(!list.contains(&"inbox"));
    assert_eq!(list.iter().position(|c| *c == "billing"), Some(list.len() - 2));
    rt.click("nav-preset-all");
    settle(&mut rt);
    assert!(rt.find("nav-more").is_none() && rt.find("tabs-group-0").is_some(), "every tab, as before pins");
    rt.click("sheet-close");
    settle(&mut rt);
    rt.click("avatar");
    settle(&mut rt);
    rt.click("nav-customize");
    settle(&mut rt);
    assert_eq!(rt.state.sheet, Some(Sheet::Nav), "from the You menu");
    rt.update(|s, _| s.sheet = None);
    assert!(palette_rows_at("customize", false).contains(&PaletteRow::Nav));
    assert!(palette_rows_at("pin", true).contains(&PaletteRow::Nav), "a phone too");
    rt.update(|s, tx| choose(s, PaletteRow::Nav, tx));
    assert_eq!(rt.state.sheet, Some(Sheet::Nav), "from the palette");
}

/// A phone's row shows Search, the pins, then More; More shows the rest in place.
#[test]
fn a_phone_row_shows_the_pins_then_more() {
    let mut rt = runtime_at((390.0, 844.0));
    assert!(rt.find("nav-search").is_some());
    for chunk in ["changes", "milestones", "inbox"] {
        assert!(rt.find(&format!("tab-{chunk}")).is_some(), "{chunk} pinned");
    }
    assert!(rt.find("tab-repos").is_none());
    rt.click("tabs-more");
    settle(&mut rt);
    assert!(rt.find("tab-repos").is_some() && rt.find("tab-agents").is_some(), "the rest in place");
    let over = overflow(&rt, 390.0);
    assert!(over.is_empty(), "{}", over.join("\n"));
}

/// A directory says what it sets, against what the org asks for, and what it inherits; each rule
/// opens the settings where it is set.
#[test]
fn a_directory_says_what_it_sets_and_inherits() {
    let start = || {
        let mut rt = runtime_at((1440.0, 900.0));
        rt.update(|s, tx| s.go_dir("payments", tx));
        settle(&mut rt);
        rt
    };
    let mut rt = start();
    let answer = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default();
    assert_eq!(answer, "ledger's main is red; here 2 people review.");
    deeper(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|l| l == "What payments/ sets"));
    assert!(texts.iter().any(|l| l == "northwind: 1 person reviews"), "a rule set here says what it replaces");
    assert!(texts.iter().any(|l| l == "What it inherits from northwind"));
    assert!(texts.iter().any(|l| l == "$25.00 a month"), "inherited rules read as words");
    assert!(!texts.iter().any(|l| l == "1 person reviews"), "a rule set here is not listed as inherited");
    assert!(!texts.iter().any(|l| l.contains("review.required")), "no setting names");
    rt.click("dir-inherits-0");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.level), ("settings", Scope::Org), "an inherited rule opens where it is set");
    let mut rt = start();
    deeper(&mut rt);
    rt.click("dir-sets-0");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.level), ("settings", Scope::Dir), "a rule set here opens this directory's settings");
    assert_eq!(rt.state.dir(), "payments");
    let label =
        rt.elements().into_iter().find(|e| e.key.as_deref() == Some("setting-review.required")).and_then(|e| e.label).unwrap_or_default();
    assert!(label.contains("2 people"), "the settings show the same value: {label}");
}

/// Insights say what changed since last week and why: worse first, then better, and the trends
/// that held last, each a sentence rather than a bare line.
#[test]
fn insights_say_what_changed_and_why() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Org, "insights", tx));
    settle(&mut rt);
    let answer = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default();
    assert_eq!(answer, "Main's pass rate fell from 98% to 84%.");
    deeper(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    let order: Vec<&str> = texts
        .iter()
        .map(String::as_str)
        .filter(|l| l.ends_with('.') && (l.contains(" rose from ") || l.contains(" fell from ") || l.contains(" held at ")))
        .skip(1)
        .take(6)
        .collect();
    assert_eq!(
        order,
        [
            "Main's pass rate fell from 98% to 84%.",
            "Time to merge rose from 2.4 h to 3.1 h.",
            "Flaky failures fell from 14 to 6.",
            "Jobs answered by reuse rose from 63% to 71%.",
            "Main's median run fell from 2m 31s to 1m 48s.",
            "Cost a day held at $0.51.",
        ],
        "worse, then better, then held"
    );
    assert!(texts.iter().any(|l| l.contains("wait for a second reviewer")), "a trend that moved says why");
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| {
        s.go_repo("site", tx);
        s.go_at(Scope::Repo, "insights", tx);
    });
    settle(&mut rt);
    deeper(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(
        !texts.iter().any(|l| l.contains("payments/") || l.contains("ledger's main")),
        "site's page names no cause about other repositories"
    );
}

/// Billing opens on whether the month fits its limit, then the agent's request to raise it as the one decision;
/// where the money went opens each repository.
#[test]
fn billing_says_whether_the_month_fits_its_limit() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Org, "billing", tx));
    settle(&mut rt);
    let answer = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default();
    assert_eq!(answer, "With about $21.40 of $25 forecast, raise the limit to $40?");
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|l| l == "Asks for a $40 limit: two release branches add about $9."), "the request is on the first view");
    assert!(texts.iter().any(|l| l == "With them, you'll spend about $30.40, over the $25 limit."), "and what it would mean");
    assert!(rt.find("choice-0").is_some(), "the request is the decision");
    deeper(&mut rt);
    rt.click("billing-repos-0");
    settle(&mut rt);
    assert_eq!(rt.state.repo(), "ledger", "a repository's spend opens the repository");
    // A phone asks the same question, and its sheet of choices is titled with it.
    let mut rt = runtime_at((360.0, 740.0));
    rt.update(|s, tx| s.go_at(Scope::Org, "billing", tx));
    settle(&mut rt);
    let els = rt.elements();
    let answer = els.iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label.clone()).unwrap_or_default();
    assert_eq!(answer, "With about $21.40 of $25 forecast, raise the limit to $40?");
    assert!(els.iter().any(|e| e.text.as_deref() == Some("Asks for a $40 limit: two release branches add about $9.")));
    rt.click("decide");
    settle(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|l| l == &answer), "the sheet's title is the question");
}

/// A path, a sha or a file name on its own.
/// The owner, 2026-12-18: paths, files, directories, commit messages and shas are always monospaced.
#[test]
fn every_path_and_sha_is_monospaced() {
    let mut bad = std::collections::BTreeSet::new();
    each_screen(|rt, chunk, _| {
        for e in rt.elements() {
            let Some(text) = e.text.as_deref() else { continue };
            let mono = e.text_style.as_ref().and_then(|t| t.family.as_deref()).is_some_and(|f| f.to_lowercase().contains("mono"));
            if text.trim() != "/" && mek_ux::text::is_code(text) && !mono {
                bad.insert(format!("{chunk}: {text}"));
            }
        }
    });
    assert!(bad.is_empty(), "shown in the body font: {bad:#?}");
}

/// The owner, 2026-12-18: a time delta is a small chip; hover or focus shows the whole moment on
/// the viewer's clock.
#[test]
fn every_moment_is_a_chip_with_the_whole_time() {
    let mut seen = 0;
    each_screen(|rt, chunk, _| {
        for e in rt.elements() {
            if e.test_id.as_deref() != Some(ui::WHEN_ID) {
                continue;
            }
            seen += 1;
            let help = e.help.as_deref().unwrap_or_default();
            assert!(help.contains("2026") && help.contains(':'), "{chunk}: the whole moment on hover, not {help:?}");
            let label = e.label.as_deref().unwrap_or_default();
            assert!(label.contains(help), "{chunk}: a screen reader hears it too: {label:?}");
        }
    });
    assert!(seen > 10, "moments show as chips across the app: {seen}");
}

#[test]
fn a_moment_says_how_long_ago_in_words() {
    assert_eq!(mek_ux::when::ago(ui::SAMPLE_NOW, ui::ago_min(12)), "12 min ago");
    assert_eq!(mek_ux::when::ago(ui::SAMPLE_NOW, ui::ago_min(-160)), "in 2 h 40 min");
}

/// Code opens on the tree with marks, asking about the folder first; opening a file asks about it
/// and shows it (owner, 2026-12-18: browsing files works).
#[test]
fn code_finds_in_the_tree_then_reads_the_file() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_in(Some("ledger"), None, "code", tx));
    settle(&mut rt);
    let answer = |rt: &Runtime<State>| {
        rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default()
    };
    assert_eq!(answer(&rt), "src/billing/ has 2 open changes; period.rs fails lint on main.");
    deeper(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|l| l == "64% · fails lint on main"), "each file carries its mark");
    rt.click("code-tree-2");
    settle(&mut rt);
    assert_eq!(answer(&rt), "period.rs is 64% covered; line 41 changed in #409, which broke lint.");
    let path = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("code-path")).and_then(|e| e.text).unwrap_or_default();
    assert_eq!(path, "src/billing/period.rs", "the opened file shows");
}

/// A repository's overview asks about main and who is on it, shows the fixer's finding, then what
/// needs you there: a leaked secret first, then by what each unblocks; each opens where it is decided.
#[test]
fn a_repository_says_who_fixes_main_then_what_needs_you() {
    let start = || {
        let mut rt = runtime_at((1440.0, 900.0));
        rt.update(|s, tx| s.go_repo("ledger", tx));
        settle(&mut rt);
        rt
    };
    let mut rt = start();
    let answer = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default();
    assert!(answer.starts_with("ledger's main is red and waaagh-ops is on it;"), "{answer}");
    deeper(&mut rt);
    assert!(rt.find("repo-fixing").is_some(), "the fixer's finding shows");
    rt.click("repo-needs-0");
    settle(&mut rt);
    assert_eq!(rt.state.chunk(), "security", "the leaked secret comes first");
    let mut rt = start();
    deeper(&mut rt);
    rt.click("repo-needs-1");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.number()), ("review", 412), "the next decision opens where it is decided");
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_repo("site", tx));
    settle(&mut rt);
    deeper(&mut rt);
    assert!(rt.find("repo-fixing").is_none(), "a green main has nobody to show");
}

/// Issues open on the decision (outside reports, untrusted), then what is ready, each naming who
/// could take it; claimed and blocked ones fold.
#[test]
fn issues_show_the_reports_then_what_is_ready_and_who_could_take_it() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_at(Scope::Repo, "issues", tx));
    settle(&mut rt);
    rt.update(|s, _| s.toggle_open(ui::deeper_key("issues")));
    settle(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter(on_screen).filter_map(|e| e.text).collect();
    let first = texts.iter().position(|l| l == "from an outside account · untrusted").expect("an outside report shows");
    let ready = texts.iter().position(|l| l.ends_with("waaagh-impl could take it")).expect("ready issues name who could take them");
    assert!(first < ready, "the reports come before what is ready");
    assert!(!texts.iter().any(|l| l.contains("claimed by")), "claimed issues fold");
    rt.update(|s, tx| s.go_in(Some("site"), None, "issues", tx));
    settle(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter(on_screen).filter_map(|e| e.text).collect();
    assert!(!texts.iter().any(|l| l.contains("could take it")), "no agent may claim issues in site");
    assert!(texts.iter().any(|l| l.ends_with("ready for a person")));
}

/// Security groups what waits by the fix, each saying what it clears and whether mek shows it
/// reachable; reachable fixes show, the rest fold.
#[test]
fn security_says_what_each_fix_clears_and_whether_it_is_reachable() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_in(Some("ledger"), None, "security", tx));
    settle(&mut rt);
    rt.update(|s, _| s.toggle_open(ui::deeper_key("security")));
    settle(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter(on_screen).filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|l| l == "clears 3 · reachable from src/ingest.rs:88"), "a reachable fix says so");
    assert!(!texts.iter().any(|l| l.ends_with("not reachable")), "unreachable fixes fold");
}

/// Checks asks whether main is green, names the merge, the failing check and who fixes it, then
/// shows the queue in landing order with why; a green main asks only about the queue.
#[test]
fn checks_say_who_fixes_main_then_the_queue_in_order() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.update(|s, tx| s.go_in(Some("ledger"), None, "queue", tx));
    settle(&mut rt);
    let answer = |rt: &Runtime<State>| {
        rt.elements().into_iter().find(|e| e.key.as_deref() == Some("answer")).and_then(|e| e.label).unwrap_or_default()
    };
    assert_eq!(answer(&rt), "Main is red since #409 (lint); waaagh-ops's #417 fixes it.");
    rt.update(|s, _| s.toggle_open(ui::deeper_key("queue")));
    settle(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter(on_screen).filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|l| l == "lands first: it fixes main"), "each entry says why it is where it is");
    assert!(texts.iter().any(|l| l.contains("src/billing/period.rs:41")), "what fails");
    rt.update(|s, tx| s.go_in(Some("site"), None, "queue", tx));
    settle(&mut rt);
    assert_eq!(answer(&rt), "Main is green; 1 change is in the queue.");
}

/// The question after sign-up (owner, 2026-12-19): one press picks the word and opens the inbox,
/// and from then every label that names a change says it.
#[test]
fn the_welcome_asks_once_and_the_app_says_the_word() {
    use mek_ux::term::Term;
    let mut rt = runtime_at((1440.0, 900.0));
    let label = |rt: &Runtime<State>, k: &str| rt.elements().into_iter().find(|e| e.key.as_deref() == Some(k)).and_then(|e| e.label);
    assert_eq!(label(&rt, "tab-changes").as_deref(), Some("Change requests"), "mek's own word until a person picks");
    rt.update(|s, _| s.welcome = true);
    settle(&mut rt);
    assert!(rt.find("welcome").is_some() && rt.find("tab-list").is_none(), "the question alone");
    rt.click("welcome-pull-request");
    settle(&mut rt);
    assert_eq!((rt.state.term, rt.state.welcome, rt.state.chunk()), (Some(Term::PullRequest), false, "inbox"));
    assert_eq!(label(&rt, "tab-changes").as_deref(), Some("Pull requests"));
    assert!(rt.find("welcome").is_none(), "asked once");
    rt.update(|s, tx| s.go_at(Scope::You, "changes", tx));
    settle(&mut rt);
    let texts: Vec<String> = rt.elements().into_iter().filter(|e| !e.path.contains("welcome")).filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|t| t == "Pull requests"), "the page's head");
    assert!(texts.iter().any(|t| t == "2 pull requests wait on you."), "its answer: {texts:?}");
    assert!(!texts.iter().any(|t| t == "Changes" || t == "Change requests"), "no label left saying change: {texts:?}");
    ui::set_term(Term::PullRequest);
    assert!(palette_rows("new pull request").contains(&PaletteRow::Action("change.create")), "the palette finds it in the word");
    assert!(palette_rows("new change").contains(&PaletteRow::Action("change.create")), "and by the tables' word");
    ui::set_term(Term::ChangeRequest);
}

/// The setting is in the You menu and the palette, on every form.
#[test]
fn the_word_switches_from_the_menu_and_the_palette() {
    use mek_ux::term::Term;
    for size in [(1440.0, 900.0), (390.0, 844.0)] {
        let mut rt = runtime_at(size);
        rt.click("avatar");
        settle(&mut rt);
        rt.click("term");
        settle(&mut rt);
        assert_eq!(rt.state.term(), Term::PullRequest, "the menu switches it at {size:?}");
        assert!(palette_rows("pull requests").contains(&PaletteRow::Term));
        rt.update(|s, tx| choose(s, PaletteRow::Term, tx));
        settle(&mut rt);
        assert_eq!(rt.state.term(), Term::ChangeRequest, "the palette switches it back");
    }
}

#[test]
fn the_view_left_is_kept_for_the_next_visits_first_frame() {
    // Off the web, Rune's storage is an in-memory stand-in, off until a test turns it on.
    rune::web::storage::enable_memory_store(true);
    let mut rt = runtime();
    rt.update(first_frame::keep);
    settle(&mut rt);
    let kept = rune::web::storage::get(first_frame::KEY).expect("storage").expect("a kept frame");
    let mut lines = kept.splitn(3, '\n');
    assert_eq!(lines.next(), Some("/app/"), "the address it opens at");
    assert_eq!(lines.next(), Some("inbox"), "the chunk the page preloads");
    let frame = lines.next().expect("the frame");
    assert!(frame.starts_with("<style data-rune-static>") && frame.contains("data-rune-static"), "{}", &frame[..frame.len().min(200)]);
    assert!(frame.len() <= first_frame::MAX_BYTES && !frame.contains("<script"), "{} bytes", frame.len());

    // A split isn't what the next visit opens to: the last frame is forgotten, not shown first.
    rt.update(|s, tx| s.split(Dir::Right, tx));
    settle(&mut rt);
    assert!(!first_frame::worth_keeping(&rt.state));
    rt.update(first_frame::keep);
    settle(&mut rt);
    assert_eq!(rune::web::storage::get(first_frame::KEY).expect("storage"), None);
}

/// The page draws the app's canvas color and its first frame before any wasm runs, from values it
/// can't read from the app: they are checked here instead.
#[test]
fn the_page_agrees_with_the_app() {
    let page = include_str!("../web/index.html");
    let finish = include_str!("../web/finish.py");
    let hex = |at: &str| {
        let i = page.find(at).unwrap_or_else(|| panic!("{at}")) + at.len();
        rune::Color::srgb(u32::from_str_radix(&page[i..i + 6], 16).expect("hex"))
    };
    assert_eq!(hex("touch-action:pinch-zoom;background:#"), ui::pal(false).bg, "light canvas");
    assert_eq!(hex("html,body{background:#"), ui::pal(true).bg, "dark canvas");
    assert!(finish.contains(&format!("KEY = \"{}\"", first_frame::KEY)));
    assert!(finish.contains("HOME = \"/app\"") && BASE == "/app");
    // The first frame is the server's screen while it loads, never the sample data.
    assert!(include_str!("../../ci/Dockerfile").contains("--scene live --html"));
    assert!(page.contains("query.has('sample')"), "the address the app takes for the sample screens");
    // No surface waits behind a "Loading" line (owner, 2026-12-19).
    for (name, code) in [("lib.rs", include_str!("lib.rs")), ("index.html", page)] {
        assert!(!code.contains("Loading"), "{name}");
    }
}

/// A member who hasn't chosen their own tab list gets the org's (its `nav` setting): a session
/// keeps no pins while they are the org's, and brings the org's back. Settings say what it is.
#[test]
fn a_new_member_starts_on_the_orgs_preset() {
    let mut rt = runtime_at((1440.0, 900.0));
    assert_eq!(rt.state.pins, org::NORTHWIND.pins());
    assert_eq!(session::session_of(&rt.state).pins, None, "the org's own preset is not kept");
    rt.update(|s, _| s.org = &org::FLAT);
    let kept = session::session_of(&rt.state);
    assert!(kept.pins.is_some(), "solo differs from tinker's team preset, so it is kept");
    let mut fresh = runtime_at((1440.0, 900.0));
    fresh.update(|s, tx| {
        s.org = &org::FLAT;
        s.restore(&mek_ux::session::Session::single("/"), tx);
    });
    assert_eq!(fresh.state.pins.preset_id(), Some("team"), "no pins kept: the org's");
    rt.update(|s, _| s.org = &org::NORTHWIND);
    rt.update(|s, tx| s.go_at(Scope::Org, "settings", tx));
    settle(&mut rt);
    let text: String = rt.elements().into_iter().filter_map(|e| e.text).collect::<Vec<_>>().join("\n");
    assert!(text.contains("Solo: Changes, Milestones, Inbox"), "settings name the org's preset");
}

/// A saved view pins like a surface: pressing it opens the surface with its filter, says which
/// command lists the same, and "Show all" drops the filter. The surface's own tab stays one press
/// away, and a plain tab press shows everything again.
#[test]
fn a_pinned_saved_view_opens_its_filtered_list() {
    let mut rt = runtime_at((1440.0, 900.0));
    rt.click("nav-customize");
    settle(&mut rt);
    rt.click("nav-add-changes-waiting-on-me");
    rt.click("nav-add-issues-blocked");
    rt.click("sheet-close");
    settle(&mut rt);
    rt.click("tab-changes-waiting-on-me");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.saved.map(|v| v.id)), ("changes", Some("changes-waiting-on-me")));
    let text: String = rt.elements().into_iter().filter_map(|e| e.text).collect::<Vec<_>>().join("\n");
    assert!(text.contains("mek pr list --waits you"), "the command for the same list");
    assert!(text.contains("Prorate invoices") && !text.contains("Upgrade fastparse-x"), "only what waits on you");
    let on: Vec<String> =
        rt.elements().into_iter().filter(|e| !e.exiting && e.role == "tab" && e.fill == ui::pal(false).sel).filter_map(|e| e.key).collect();
    assert_eq!(on, ["tab-changes-waiting-on-me"], "the view is the one highlighted, not Changes");
    rt.click("saved-clear");
    settle(&mut rt);
    assert_eq!(rt.state.saved, None);
    rt.click("tab-issues-blocked");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.saved.map(|v| v.id)), ("issues", Some("issues-blocked")));
    rt.click("tab-changes");
    settle(&mut rt);
    assert_eq!(rt.state.saved, None, "a plain tab shows everything");
}

mod server {
    use mek_ux::wire;

    use super::*;
    use crate::real::diff::What;
    use crate::real::{Code, Data, Load, Page, Real, Reply, Talk, is_sample};

    fn open_at(size: (f32, f32), page: Page) -> Runtime<State> {
        let mut rt = app().headless_runtime(size, Env::new(false, 1.0));
        rt.update(|s, _| {
            let mut real = Real::new(page);
            real.read();
            s.real = Some(real);
        });
        settle(&mut rt);
        rt
    }

    fn real(rt: &Runtime<State>) -> &Real {
        rt.state.real.as_ref().expect("the server's screens")
    }

    /// The server answers the newest request.
    fn answer(rt: &mut Runtime<State>, reply: Reply) {
        rt.update(|s, _| {
            let real = s.real.as_mut().expect("the server's screens");
            real.inbox.lock().expect("inbox").push((real.asked, reply));
            real.take();
        });
        settle(rt);
    }

    fn body(value: &impl serde::Serialize) -> Reply {
        Reply::Body(serde_json::to_string(value).expect("json"))
    }

    fn texts(rt: &Runtime<State>) -> String {
        rt.elements().into_iter().filter(|e| !e.exiting).filter_map(|e| e.text).collect::<Vec<_>>().join("\n")
    }

    fn press(rt: &mut Runtime<State>, key: &str) {
        rt.click(key);
        settle(rt);
    }

    fn run(id: i64) -> wire::Run {
        wire::Run {
            id,
            repository: "octo/repo".into(),
            what: format!("gh-{id}"),
            commit: "0123456789abcdef".into(),
            conclusion: "failure".into(),
            title: "1 of 2 jobs failed".into(),
            started_ms: Some(1_000),
            ended_ms: Some(95_000),
            push_to_verdict_ms: None,
        }
    }

    fn job(id: i64, name: &str, conclusion: &str) -> wire::Job {
        wire::Job {
            id,
            name: name.into(),
            conclusion: conclusion.into(),
            title: format!("{name} {conclusion}"),
            source: "mek".into(),
            ..Default::default()
        }
    }

    fn repositories() -> wire::Repositories {
        wire::Repositories { repositories: vec![wire::Repository { name: "octo/repo".into(), latest: run(7), mirror: None }] }
    }

    #[test]
    fn addresses_name_screens() {
        for page in [
            Page::Repositories,
            Page::Runs { repo: "octo/re.po".into() },
            Page::Run { repo: "octo/repo".into(), run: 7 },
            Page::Log { repo: "octo/repo".into(), run: 7, job: 9 },
            Page::Pulls { repo: "octo/re.po".into(), closed: false },
            Page::Pulls { repo: "octo/repo".into(), closed: true },
            Page::Pull { repo: "octo/repo".into(), number: 7 },
            Page::Checks { repo: "octo/repo".into(), number: 7 },
            Page::Stack { repo: "octo/repo".into(), number: 7 },
            Page::Issues { repo: "octo/re.po".into(), closed: false },
            Page::Issues { repo: "octo/repo".into(), closed: true },
            Page::Issue { repo: "octo/repo".into(), number: 7 },
            Page::Milestones { repo: "octo/repo".into(), closed: false },
            Page::Milestones { repo: "octo/repo".into(), closed: true },
            Page::Milestone { repo: "octo/repo".into(), number: 7, closed: false },
            Page::Milestone { repo: "octo/repo".into(), number: 7, closed: true },
        ] {
            assert_eq!(Page::parse(&page.url()), page);
            // The server draws the app for it: no dot in the last segment.
            let url = page.url();
            assert!(!url.split('?').next().and_then(|path| path.rsplit('/').next()).is_some_and(|last| last.contains('.')), "{url}");
            let and = if url.contains('?') { '&' } else { '?' };
            assert_eq!(Page::parse(&format!("https://mek.example{url}{and}tab=1#x")), page);
        }
        // An address made before `gh-` leads to the same screen, and is written the new way.
        for (old, new) in [
            ("/app/octo/repo/pulls/7", "/app/octo/repo/pulls/gh-7"),
            ("/app/octo/repo/pulls/7/checks", "/app/octo/repo/pulls/gh-7/checks"),
            ("/app/octo/repo/pulls/7/diff?path=a&page=2", "/app/octo/repo/pulls/gh-7/diff?path=a&page=2"),
            ("/app/octo/repo/issues/7", "/app/octo/repo/issues/gh-7"),
            ("/app/octo/repo/milestones/3?state=closed", "/app/octo/repo/milestones/gh-3?state=closed"),
        ] {
            assert_eq!(Page::parse(old), Page::parse(new), "{old}");
            assert_eq!(Page::parse(old).url(), new);
        }
        for other in
            ["/app", "/app/search", "/app/octo/repo/runs/x", "/app/octo/a%20b", "/app/octo/repo/nothing", "/elsewhere"].into_iter().chain([
                "/app/octo/repo/pulls/x",
                "/app/octo/repo/pulls/0",
                "/app/octo/repo/pulls/+7",
                "/app/octo/repo/pulls/7/nothing",
                "/app/octo/repo/issues/0",
                "/app/octo/repo/milestones/x",
            ])
        {
            assert_eq!(Page::parse(other), Page::Repositories, "{other}");
        }
        assert!(is_sample("https://mek.example/app/?sample") && is_sample("/app/inbox?a=1&sample=1#x"));
        assert!(!is_sample("/app/") && !is_sample("/app/?samples") && !is_sample("/app/#?sample"));
    }

    #[test]
    fn a_status_says_what_happened() {
        assert_eq!(Reply::answered(200, "x".into()), Reply::Body("x".into()));
        assert_eq!(Reply::answered(403, String::new()), Reply::SignedOut);
        assert!(matches!(Reply::answered(404, String::new()), Reply::Failed(_)));
        // As `mek_server` answers where it serves nothing, such as the app's own routes without a database.
        let unrouted = r#"{"error":{"code":"not_found","message":"no route"}}"#;
        assert!(matches!(Reply::answered(404, unrouted.into()), Reply::Failed(why) if why.contains("doesn't have that")));
        assert!(matches!(Reply::answered(503, String::new()), Reply::Failed(why) if why.contains("503")));
    }

    #[test]
    fn the_list_says_how_mek_s_copy_of_a_repository_is() {
        for (state, failing, said) in [
            ("current", false, "mek's copy is current"),
            ("behind", false, "mek's copy is behind"),
            ("behind", true, "mek's copy failed to fetch 3 times in a row"),
        ] {
            let mut rt = open_at((1440.0, 900.0), Page::Repositories);
            let mut all = repositories();
            all.repositories[0].mirror = Some(wire::Mirror { state: state.into(), failing, failed_in_a_row: 3, ..Default::default() });
            answer(&mut rt, body(&all));
            assert!(texts(&rt).contains(said), "{said}: {}", texts(&rt));
        }
    }

    #[test]
    fn repositories_lead_to_runs_jobs_and_the_log() {
        let mut rt = open_at((1440.0, 900.0), Page::Repositories);
        assert!(rt.find("real-placeholder").is_some(), "loading");
        answer(&mut rt, body(&repositories()));
        assert!(texts(&rt).contains("octo/repo"));

        press(&mut rt, "repo-octo/repo");
        assert_eq!(real(&rt).page, Page::Runs { repo: "octo/repo".into() });
        assert_eq!(rt.state.urls.last(), Some(&(true, "/app/octo/repo/runs".to_owned())));
        answer(&mut rt, body(&wire::Runs { runs: vec![run(7)], next: Some(7) }));
        assert!(texts(&rt).contains("gh-7 · run 7") && texts(&rt).contains("0123456"));

        press(&mut rt, "real-older");
        answer(&mut rt, Reply::Failed("no".into()));
        assert!(rt.find("real-older-failed").is_some() && rt.find("run-7").is_some(), "the runs shown stay");
        press(&mut rt, "real-older");
        answer(&mut rt, body(&wire::Runs { runs: vec![run(6)], next: None }));
        assert!(rt.find("run-7").is_some() && rt.find("run-6").is_some() && rt.find("real-older").is_none());

        press(&mut rt, "run-7");
        let detail =
            wire::RunDetail { run: run(7), summary: "one failed".into(), jobs: vec![job(1, "fmt", "success"), job(2, "test", "failure")] };
        answer(&mut rt, body(&detail));
        let rows: Vec<_> = rt.elements().into_iter().filter_map(|e| e.key).filter(|k| k == "job-1" || k == "job-2").collect();
        assert_eq!(rows, ["job-2", "job-1"], "the failed job leads");

        press(&mut rt, "job-2");
        let said = (0..250).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        answer(&mut rt, body(&wire::Log { run: 7, job: job(2, "test", "failure"), text: Some(said) }));
        assert!(texts(&rt).contains("line 249"));
        press(&mut rt, "crumb-octo/repo");
        assert_eq!(real(&rt).page, Page::Runs { repo: "octo/repo".into() });
        let runs = |before| wire::runs(Some("octo/repo"), before);
        assert_eq!(
            real(&rt).requests,
            [wire::REPOSITORIES.to_owned(), runs(None), runs(Some(7)), runs(Some(7)), wire::run(7), wire::log(7, 2), runs(None)]
        );
    }

    /// A server leaves out the routes that would have nothing to answer with: each screen names what its own need.
    #[test]
    fn a_screen_that_isnt_served_says_what_the_server_needs() {
        let repo = || "octo/repo".to_owned();
        for (page, needs) in [
            (Page::Repositories, "doesn't answer the app. For that it needs a database and Cloudflare Access"),
            (Page::Run { repo: repo(), run: 7 }, "needs a database and Cloudflare Access"),
            (Page::Code { repo: repo(), at: None, view: Code::Refs }, "doesn't show code. For that it needs its own copies"),
            (Page::Pulls { repo: repo(), closed: false }, "doesn't show pull requests. For that it needs its GitHub App"),
            (Page::Issues { repo: repo(), closed: false }, "doesn't show issues. For that it needs its GitHub App"),
        ] {
            let mut rt = open_at((1440.0, 900.0), page.clone());
            answer(&mut rt, Reply::answered(404, r#"{"error":{"code":"not_found","message":"no route"}}"#.into()));
            let said = rt.elements().into_iter().filter_map(|e| e.text).collect::<String>();
            assert!(said.contains(needs), "{page:?}: {said}");
        }
    }

    /// Each job's row has when it ran within the run, and the summary doesn't list the jobs again.
    #[test]
    fn a_run_shows_where_its_time_went() {
        let at = |id, name: &str, conclusion: &str, started, ended| wire::Job {
            started_ms: Some(started),
            ended_ms: ended,
            ..job(id, name, conclusion)
        };
        // The run is from 1 s to 95 s.
        let jobs = vec![
            at(1, "fmt", "success", 1_000, Some(1_100)),
            at(2, "test", "failure", 48_000, Some(95_000)),
            at(3, "docs", "success", 95_000, Some(95_000)),
        ];
        let list = |first: &str| format!("mek refused a call.\n\n**Jobs**\n\n```\n{first}: passed\ntest: failed\ndocs: passed\n```\n\n");
        let detail = |summary| body(&wire::RunDetail { run: run(7), summary, jobs: jobs.clone() });
        let mut rt = open_at((1440.0, 900.0), Page::Run { repo: "octo/repo".into(), run: 7 });
        answer(&mut rt, detail(list("fmt")));
        let els = rt.elements();
        let rect = |key: &str| els.iter().find(|e| e.key.as_deref() == Some(key)).expect("it is drawn").rect;
        for id in 1..=3 {
            let (row, time) = (rect(&format!("job-{id}")), rect(&format!("time-{id}")));
            assert!(time[0] >= row[0] && time[0] + time[2] <= row[0] + row[2], "{id}: {time:?} in {row:?}");
        }
        // From the start, over the second half, and at the very end, wide enough to see.
        for (id, start, width) in [(1, 0.0, 3.0), (2, 80.0, 80.0), (3, 157.0, 3.0)] {
            let (time, ran) = (rect(&format!("time-{id}")), rect(&format!("ran-{id}")));
            assert!((ran[0] - time[0] - start).abs() < 0.5 && (ran[2] - width).abs() < 0.5, "{id}: {ran:?} in {time:?}");
        }
        assert!(texts(&rt).contains("mek refused a call.") && !texts(&rt).contains("test: failed"), "{}", texts(&rt));
        // As `findings` in mek-github ends a list that is too long.
        press(&mut rt, "real-refresh");
        answer(&mut rt, detail(list("fmt") + "And 12 more.\n\n"));
        assert!(texts(&rt).contains("test: failed") && texts(&rt).contains("And 12 more."), "{}", texts(&rt));

        let mut phone = open_at((390.0, 844.0), Page::Run { repo: "octo/repo".into(), run: 7 });
        answer(&mut phone, detail(String::new()));
        assert!(phone.find("job-2").is_some() && phone.find("time-2").is_none());
    }

    #[test]
    fn enter_opens_the_focused_row() {
        let mut rt = open_at((1440.0, 900.0), Page::Repositories);
        answer(&mut rt, body(&repositories()));
        rt.update(|_, tx| tx.focus("repo-octo/repo", true));
        settle(&mut rt);
        rt.key(KeyEvent { key: Key::Enter, mods: Mods::default() });
        settle(&mut rt);
        assert_eq!(real(&rt).page, Page::Runs { repo: "octo/repo".into() });
    }

    /// Nothing is asked for until a person asks: not with time passing, nor on coming back.
    #[test]
    fn nothing_is_read_unattended() {
        let mut rt = open_at((1440.0, 900.0), Page::Repositories);
        answer(&mut rt, body(&repositories()));
        for i in 0..100 {
            assert!(!rt.update_if(|s, tx| poll(s, f64::from(i) * 60.0, tx)));
        }
        rt.update(|s, tx| on_url(s, "https://mek.example/app/", tx));
        settle(&mut rt);
        assert_eq!(real(&rt).requests.len(), 1);
        press(&mut rt, "real-refresh");
        assert_eq!(real(&rt).requests.len(), 2);
        // Back and Forward are a person asking.
        rt.update(|s, tx| on_url(s, "/app/octo/repo", tx));
        settle(&mut rt);
        assert_eq!(real(&rt).requests.len(), 3);
    }

    #[test]
    fn an_earlier_screens_reply_is_dropped() {
        let mut rt = open_at((1440.0, 900.0), Page::Repositories);
        let first = real(&rt).asked;
        rt.update(|s, tx| on_url(s, "/app/octo/repo/runs/7", tx));
        rt.update(|s, _| {
            let real = s.real.as_mut().expect("real");
            real.inbox.lock().expect("inbox").push((first, body(&repositories())));
            assert!(!real.take());
        });
        assert_eq!(real(&rt).load, Load::Loading);
    }

    #[test]
    fn empty_signed_out_and_failed_say_so() {
        let mut rt = open_at((390.0, 844.0), Page::Repositories);
        answer(&mut rt, body(&wire::Repositories::default()));
        assert!(rt.find("real-empty").is_some());
        press(&mut rt, "real-refresh");
        answer(&mut rt, Reply::SignedOut);
        assert!(rt.find("real-signed-out").is_some() && rt.find("real-empty").is_none());
        press(&mut rt, "real-refresh");
        answer(&mut rt, Reply::Failed("mek didn't answer.".into()));
        assert!(rt.find("real-failed").is_some() && texts(&rt).contains("mek didn't answer."));
        press(&mut rt, "real-retry");
        answer(&mut rt, Reply::Body("<html>".into()));
        assert!(rt.find("real-failed").is_some(), "an answer that isn't one");
        press(&mut rt, "real-retry");
        answer(&mut rt, body(&repositories()));
        assert!(matches!(real(&rt).load, Load::Ready(Data::Repositories(_))));
    }

    #[test]
    fn every_screen_fits_every_size() {
        let long = "a-very-long-name-that-goes-on/".repeat(3);
        let mut named = run(7);
        named.what = long.clone();
        named.title = long.repeat(3);
        let mut heavy = job(2, &long, "failure");
        heavy.title = long.repeat(3);
        let repo = "octo/a-very-long-repository-name-that-goes-on-and-on-and-on".to_owned();
        let screens = [
            (
                Page::Repositories,
                body(&wire::Repositories {
                    repositories: vec![wire::Repository { name: repo.clone(), latest: named.clone(), mirror: None }],
                }),
            ),
            (Page::Runs { repo: repo.clone() }, body(&wire::Runs { runs: vec![named.clone()], next: Some(1) })),
            (
                Page::Run { repo: repo.clone(), run: 7 },
                body(&wire::RunDetail { run: named, summary: long.clone(), jobs: vec![heavy.clone()] }),
            ),
            (Page::Log { repo, run: 7, job: 2 }, body(&wire::Log { run: 7, job: heavy, text: Some(long.repeat(20)) })),
        ];
        for &size in SIZES {
            for (page, reply) in &screens {
                let mut rt = open_at(size, page.clone());
                for reply in [None, Some(reply.clone()), Some(Reply::SignedOut)] {
                    if let Some(reply) = reply {
                        answer(&mut rt, reply);
                    }
                    let over = overflow(&rt, size.0);
                    assert!(over.is_empty(), "{page:?} at {size:?} reaches past the window:\n{}", over.join("\n"));
                }
            }
        }
    }

    const MAIN: &str = "refs/heads/main";

    fn code(at: Option<&str>, view: Code) -> Page {
        Page::Code { repo: "octo/repo".into(), at: at.map(str::to_owned), view }
    }

    fn tree(path: &str, entries: &[(&str, &str)], next: Option<&str>) -> wire::Tree {
        let entries = entries
            .iter()
            .map(|&(name, kind)| wire::TreeEntry { name: name.into(), kind: kind.into(), size: (kind == "file").then_some(2048) })
            .collect();
        wire::Tree { reference: MAIN.into(), commit: "0123456789abcdef".into(), path: path.into(), entries, next: next.map(str::to_owned) }
    }

    fn file(path: &str, text: Option<&str>, omitted: Option<&str>) -> wire::File {
        wire::File {
            reference: MAIN.into(),
            commit: "0123456789abcdef".into(),
            path: path.into(),
            kind: "file".into(),
            size: 2048,
            text: text.map(str::to_owned),
            omitted: omitted.map(str::to_owned),
        }
    }

    fn commit(id: &str, subject: &str) -> wire::Commit {
        wire::Commit { id: id.into(), subject: subject.into(), author: "Octo".into(), ..Default::default() }
    }

    #[test]
    fn code_addresses_keep_every_name() {
        let odd = "a b/.hidden/c.d/100% #1?&=+é.rs";
        for view in [Code::Tree(String::new()), Code::Tree(odd.into()), Code::File(odd.into()), Code::Commits, Code::Refs] {
            for at in [None, Some("refs/heads/fix/a&b#2.0")] {
                let page = code(at, view.clone());
                let url = page.url();
                assert_eq!(Page::parse(&format!("https://mek.example{url}#x")), page, "{url}");
                // The server draws the app for it: no dot in the last segment.
                let last = url.split('?').next().and_then(|path| path.rsplit('/').next());
                assert!(!last.is_some_and(|last| last.contains('.')), "{url}");
                assert!(!url.contains(' ') && !url.contains('#'), "{url}");
            }
        }
        for bad in ["/app/octo/repo/file?path=%zz", "/app/octo/repo/tree?ref=%", "/app/octo/repo/tree?path=%ff", "/app/octo/repo/blob"] {
            assert_eq!(Page::parse(bad), Page::Repositories, "{bad}");
        }
        assert_eq!(Page::parse("/app/octo/repo/file"), code(None, Code::Tree(String::new())));
        assert_eq!(code(None, Code::File("x.rs".into())).reads(), wire::file("octo/repo", None, "x.rs"));
    }

    #[test]
    fn a_repository_leads_to_its_code() {
        let mut rt = open_at((1440.0, 900.0), Page::Runs { repo: "octo/repo".into() });
        answer(&mut rt, body(&wire::Runs::default()));
        press(&mut rt, "real-code");
        assert_eq!(real(&rt).page, code(None, Code::Tree(String::new())));
        answer(&mut rt, body(&tree("", &[("src", "directory"), ("vendor", "submodule")], Some("vendor"))));
        assert!(texts(&rt).contains("src/") && texts(&rt).contains("Branch main"));
        press(&mut rt, "entry-vendor");
        assert_eq!(real(&rt).page, code(None, Code::Tree(String::new())), "a submodule leads nowhere");

        press(&mut rt, "real-older");
        answer(&mut rt, body(&tree("", &[("z.rs", "file")], None)));
        assert!(rt.find("entry-src").is_some() && rt.find("entry-z.rs").is_some() && rt.find("real-older").is_none());

        press(&mut rt, "entry-src");
        assert_eq!(real(&rt).page, code(Some(MAIN), Code::Tree("src".into())), "at the branch that was read");
        assert_eq!(rt.state.urls.last(), Some(&(true, "/app/octo/repo/tree?ref=refs/heads/main&path=src".to_owned())));
        answer(&mut rt, body(&tree("src", &[("lib.rs", "file")], None)));
        press(&mut rt, "entry-lib.rs");
        assert_eq!(real(&rt).page, code(Some(MAIN), Code::File("src/lib.rs".into())));
        answer(&mut rt, body(&file("src/lib.rs", Some("fn main() {}\n\t// [a](http://x) <b>"), None)));
        let drawn = texts(&rt);
        assert!(drawn.contains("fn main() {}") && drawn.contains("    // [a](http://x) <b>"), "as it is written: {drawn}");

        press(&mut rt, "crumb-path-1");
        assert_eq!(real(&rt).page, code(Some(MAIN), Code::Tree("src".into())));
        answer(&mut rt, body(&tree("src", &[], None)));
        assert!(rt.find("real-empty").is_some());

        press(&mut rt, "real-ref");
        let refs = wire::Refs {
            default: Some(MAIN.into()),
            refs: vec![wire::Ref { name: "refs/tags/v1.0".into(), kind: "tag".into(), object: "a".into() }],
            next: Some("refs/tags/v1.0".into()),
        };
        answer(&mut rt, body(&refs));
        press(&mut rt, "real-older");
        assert_eq!(real(&rt).requests.last(), Some(&wire::refs("octo/repo", Some("refs/tags/v1.0"))));
        answer(&mut rt, body(&wire::Refs::default()));
        press(&mut rt, "ref-refs/tags/v1.0");
        assert_eq!(real(&rt).page, code(Some("refs/tags/v1.0"), Code::Tree(String::new())));
        answer(&mut rt, body(&tree("", &[], None)));

        press(&mut rt, "real-commits");
        let commits = |commits, next: Option<&str>| wire::Commits { reference: MAIN.into(), commits, next: next.map(str::to_owned) };
        answer(&mut rt, body(&commits(vec![commit("aaaaaaaaaa", "first")], Some("aaaaaaaaaa"))));
        press(&mut rt, "real-older");
        answer(&mut rt, Reply::Unready);
        assert!(rt.find("real-older-failed").is_some() && texts(&rt).contains("first"), "what is shown stays");
        press(&mut rt, "real-older");
        answer(&mut rt, body(&commits(vec![commit("bbbbbbbbbb", "second")], None)));
        assert!(texts(&rt).contains("first") && texts(&rt).contains("second") && texts(&rt).contains("bbbbbbb"));
        assert!(rt.find("real-older").is_none());
    }

    #[test]
    fn a_long_file_builds_only_the_lines_in_view() {
        let mut rt = open_at((1024.0, 700.0), code(None, Code::File("big.txt".into())));
        let long = (0..50_000).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        answer(&mut rt, body(&file("big.txt", Some(&format!("{}\n{long}", "x".repeat(5000))), None)));
        let built = rt.elements().into_iter().filter(|e| e.text.as_deref().is_some_and(|t| t.starts_with("line "))).count();
        assert!((1..1000).contains(&built), "{built} lines built");
        assert!(texts(&rt).contains("lines over 2000 characters are cut"));
    }

    #[test]
    fn a_file_that_isnt_sent_says_why() {
        let mut rt = open_at((390.0, 844.0), code(None, Code::File("a.bin".into())));
        for (text, omitted, says) in
            [(None, Some("binary"), "isn't text"), (None, Some("too_large"), "too large"), (Some(""), None, "empty")]
        {
            answer(&mut rt, body(&file("a.bin", text, omitted)));
            assert!(rt.find("real-omitted").is_some() && texts(&rt).contains(says), "{says}");
            press(&mut rt, "real-refresh");
        }
    }

    #[test]
    fn a_mirror_not_ready_says_so() {
        let envelope = |code: &str, message: &str| format!(r#"{{"error":{{"code":"{code}","message":"{message}"}}}}"#);
        assert_eq!(Reply::answered(503, envelope(wire::MIRROR_UNREADY, "filling")), Reply::Unready);
        let said = Reply::answered(404, envelope("not_found", "no such file"));
        assert!(matches!(said, Reply::Failed(why) if why.contains("no such file")));
        let mut rt = open_at((390.0, 844.0), code(None, Code::Tree(String::new())));
        answer(&mut rt, Reply::Unready);
        assert!(rt.find("real-unready").is_some());
        press(&mut rt, "real-retry");
        assert_eq!(real(&rt).load, Load::Loading);
    }

    #[test]
    fn every_code_screen_fits_every_size() {
        let long = "a-very-long-name-that-goes-on-".repeat(6);
        let deep = [long.as_str(); 4].join("/");
        let reference = format!("refs/heads/{long}");
        let screens = [
            (code(Some(&reference), Code::Tree(deep.clone())), body(&tree(&deep, &[(&long, "file")], Some(&long)))),
            (code(Some(&reference), Code::File(deep.clone())), body(&file(&deep, Some(&long.repeat(10)), None))),
            (
                code(None, Code::Commits),
                body(&wire::Commits { reference: reference.clone(), commits: vec![commit("a", &long)], next: Some("a".into()) }),
            ),
            (
                code(None, Code::Refs),
                body(&wire::Refs {
                    default: None,
                    refs: vec![wire::Ref { name: reference.clone(), kind: "branch".into(), object: "a".into() }],
                    next: None,
                }),
            ),
        ];
        for &size in SIZES {
            for (page, reply) in &screens {
                let mut rt = open_at(size, page.clone());
                for reply in [None, Some(reply.clone()), Some(Reply::Unready)] {
                    if let Some(reply) = reply {
                        answer(&mut rt, reply);
                        if real(&rt).load == Load::Loading {
                            continue;
                        }
                    }
                    let over = overflow(&rt, size.0);
                    assert!(over.is_empty(), "{page:?} at {size:?} reaches past the window:\n{}", over.join("\n"));
                }
            }
        }
    }

    #[test]
    fn sample_screens_say_they_are_sample() {
        for &size in SIZES {
            let mut rt = app().headless_runtime(size, Env::new(false, 1.0));
            rt.update(|s, _| s.sample_banner = true);
            settle(&mut rt);
            assert!(texts(&rt).contains("Sample data"), "{size:?}");
            assert!(overflow(&rt, size.0).is_empty(), "{size:?}");
        }
    }

    fn pull(number: u64, title: &str) -> wire::Pull {
        let end = |branch: &str, repository: &str| wire::Branch {
            branch: branch.into(),
            commit: "0123456789abcdef".into(),
            repository: Some(repository.into()),
        };
        wire::Pull {
            number,
            title: title.into(),
            author: wire::Author { login: "octo".into(), bot: false },
            state: "open".into(),
            base: end("main", "octo/repo"),
            head: end("fix", "fork/repo"),
            ..Default::default()
        }
    }

    fn pulls(numbers: &[u64], next: Option<&str>) -> wire::Pulls {
        wire::Pulls { pulls: numbers.iter().map(|&n| pull(n, "a change")).collect(), next: next.map(str::to_owned) }
    }

    fn detail(body: &str) -> wire::PullDetail {
        let mut dependency = pull(7, "Bump <b>it</b>");
        dependency.author = wire::Author { login: "dependabot[bot]".into(), bot: true };
        dependency.draft = true;
        wire::PullDetail {
            pull: dependency,
            body: body.into(),
            mergeable: Some(false),
            commits: 1,
            changed_files: 2,
            additions: 10,
            deletions: 3,
            ..Default::default()
        }
    }

    fn check(name: &str, url: Option<&str>) -> wire::Check {
        wire::Check {
            name: name.into(),
            app: "Actions".into(),
            conclusion: "timed_out".into(),
            title: "took too long".into(),
            url: url.map(str::to_owned),
            ..Default::default()
        }
    }

    fn checks(checks: Vec<wire::Check>) -> wire::PullChecks {
        let run = wire::RunDetail { run: run(7), summary: String::new(), jobs: vec![job(1, "test", "failure")] };
        wire::PullChecks { head: "0123456789abcdef".into(), runs: vec![run], checks, truncated: true }
    }

    #[test]
    fn a_repository_leads_to_its_pull_requests_and_their_checks() {
        let mut rt = open_at((1440.0, 900.0), Page::Runs { repo: "octo/repo".into() });
        answer(&mut rt, body(&wire::Runs::default()));
        press(&mut rt, "real-pull-requests");
        assert_eq!(rt.state.urls.last(), Some(&(true, "/app/octo/repo/pulls".to_owned())));
        answer(&mut rt, body(&pulls(&[9, 7], Some("2"))));
        assert!(texts(&rt).contains("gh-7 a change") && texts(&rt).contains("fork/repo:fix into main"));
        press(&mut rt, "real-older");
        answer(&mut rt, Reply::Held(Some(90)));
        assert!(rt.find("real-older-failed").is_some() && texts(&rt).contains("about 2 minutes") && rt.find("pull-9").is_some());
        press(&mut rt, "real-older");
        answer(&mut rt, body(&pulls(&[7, 5], None)));
        let rows: Vec<_> = rt.elements().into_iter().filter_map(|e| e.key).filter(|k| k.starts_with("pull-")).collect();
        assert_eq!(rows, ["pull-9", "pull-7", "pull-5"], "a repeated row is shown once");
        assert!(rt.find("real-older").is_none());

        press(&mut rt, "pull-7");
        assert_eq!(rt.state.urls.last(), Some(&(true, "/app/octo/repo/pulls/gh-7".to_owned())));
        answer(&mut rt, body(&detail("## Why\n\n[a](http://x) <img src=x>")));
        let drawn = texts(&rt);
        for said in ["Bump <b>it</b>", "Open, a draft · by dependabot[bot] (bot)", "Has conflicts", "1 commit · 2 files · +10 -3"] {
            assert!(drawn.contains(said), "{said}: {drawn}");
        }
        assert!(drawn.contains("Why") && drawn.contains("[a](http://x) <img src=x>"), "as text: {drawn}");

        press(&mut rt, "real-checks");
        assert_eq!(rt.state.urls.last(), Some(&(true, "/app/octo/repo/pulls/gh-7/checks".to_owned())));
        let others = vec![check("safe", Some("https://ci.example/1")), check("unsafe", Some("javascript:alert(1)")), check("bare", None)];
        answer(&mut rt, body(&checks(others)));
        assert!(texts(&rt).contains("timed out") && rt.find("real-truncated").is_some());
        press(&mut rt, "check-1");
        press(&mut rt, "check-2");
        assert!(rt.take_url_requests().is_empty());
        press(&mut rt, "check-0");
        assert_eq!(rt.take_url_requests(), ["https://ci.example/1"]);
        press(&mut rt, "run-7");
        assert_eq!(real(&rt).page, Page::Run { repo: "octo/repo".into(), run: 7 });

        assert_eq!(
            real(&rt).requests,
            [
                wire::runs(Some("octo/repo"), None),
                wire::pulls("octo/repo", None, None),
                wire::pulls("octo/repo", None, Some("2")),
                wire::pulls("octo/repo", None, Some("2")),
                wire::pull("octo/repo", 7),
                wire::GITHUB_SESSION.to_owned(),
                wire::pull_checks("octo/repo", 7),
                wire::run(7),
            ]
        );
    }

    #[test]
    fn closed_pull_requests_are_their_own_address() {
        let mut rt = open_at((1440.0, 900.0), Page::Pulls { repo: "octo/repo".into(), closed: false });
        answer(&mut rt, body(&wire::Pulls::default()));
        assert!(texts(&rt).contains("No open pull requests."));
        press(&mut rt, "real-pull-state");
        assert_eq!(rt.state.urls.last(), Some(&(true, "/app/octo/repo/pulls?state=closed".to_owned())));
        assert_eq!(real(&rt).requests.last(), Some(&wire::pulls("octo/repo", Some("closed"), None)));
        let mut merged = pull(3, "done");
        merged.state = "merged".into();
        answer(&mut rt, body(&wire::Pulls { pulls: vec![merged], next: Some("2".into()) }));
        assert!(texts(&rt).contains("merged · by octo"));
        press(&mut rt, "real-older");
        assert_eq!(real(&rt).requests.last(), Some(&wire::pulls("octo/repo", Some("closed"), Some("2"))));
    }

    #[test]
    fn a_low_budget_says_when_to_try_again() {
        let envelope = format!(r#"{{"error":{{"code":"{}","message":"later"}}}}"#, wire::GITHUB_BUDGET_LOW);
        assert_eq!(Reply::answered(503, envelope), Reply::Held(None));
        let mut rt = open_at((390.0, 844.0), Page::Pull { repo: "octo/repo".into(), number: 7 });
        for (wait, says) in
            [(Some(1), "in 1 second."), (Some(45), "in 45 seconds."), (Some(3600), "in about 60 minutes."), (None, "later.")]
        {
            answer(&mut rt, Reply::Held(wait));
            assert!(rt.find("real-held").is_some() && texts(&rt).contains(says), "{says}: {}", texts(&rt));
            press(&mut rt, "real-retry");
        }
        answer(&mut rt, Reply::SignedOut);
        assert!(rt.find("real-signed-out").is_some());
    }

    #[test]
    fn every_pull_request_screen_fits_every_size() {
        let long = "a-very-long-name-that-goes-on-".repeat(6);
        let repo = "octo/a-very-long-repository-name-that-goes-on-and-on-and-on".to_owned();
        let mut heavy = pull(1_234_567, &long);
        heavy.author.login = long.clone();
        heavy.head.branch = long.clone();
        let mut full = detail(&long.repeat(5));
        full.pull = heavy.clone();
        full.body_truncated = true;
        let mut wide = check(&long, Some("https://ci.example/1"));
        wide.title = long.repeat(2);
        wide.app = long.clone();
        let layer = wire::StackLayer {
            number: 1_234_567,
            title: long.repeat(2),
            head: long.clone(),
            base: long.clone(),
            hold: Some("a check goes on or a required one isn't there".into()),
            ..Default::default()
        };
        let tall = wire::PullStack { into: long.clone(), layers: vec![layer], forks_above: true, ..Default::default() };
        let screens = [
            (Page::Pulls { repo: repo.clone(), closed: true }, body(&wire::Pulls { pulls: vec![heavy], next: Some("2".into()) })),
            (Page::Pull { repo: repo.clone(), number: 1_234_567 }, body(&full)),
            (Page::Checks { repo: repo.clone(), number: 1_234_567 }, body(&checks(vec![wide]))),
            (Page::Stack { repo, number: 1_234_567 }, body(&tall)),
        ];
        for &size in SIZES {
            for (page, reply) in &screens {
                let mut rt = open_at(size, page.clone());
                for reply in [reply.clone(), Reply::Held(Some(600))] {
                    answer(&mut rt, reply);
                    let over = overflow(&rt, size.0);
                    assert!(over.is_empty(), "{page:?} at {size:?} reaches past the window:\n{}", over.join("\n"));
                    press(&mut rt, "real-refresh");
                }
            }
        }
    }

    fn issue(number: u64, title: &str) -> wire::Issue {
        wire::Issue {
            number,
            title: title.into(),
            author: wire::Author { login: "octo".into(), bot: false },
            state: "open".into(),
            labels: vec!["bug".into(), "area:app".into()],
            ..Default::default()
        }
    }

    fn issues(numbers: &[u64], next: Option<u64>, complete: bool, problem: Option<&str>) -> wire::Issues {
        let sync = wire::IssueSync { complete, problem: problem.map(str::to_owned) };
        wire::Issues { issues: numbers.iter().map(|&n| issue(n, "a bug")).collect(), next, sync }
    }

    fn milestone(number: u64, open: u64, closed: u64) -> wire::Milestone {
        wire::Milestone { number, title: format!("M{number}"), state: "open".into(), open, closed, ..Default::default() }
    }

    #[test]
    fn a_repository_leads_to_its_issues_and_one_of_them() {
        let mut rt = open_at((1440.0, 900.0), Page::Runs { repo: "octo/repo".into() });
        answer(&mut rt, body(&wire::Runs::default()));
        press(&mut rt, "real-issues");
        assert_eq!(rt.state.urls.last(), Some(&(true, "/app/octo/repo/issues".to_owned())));
        let mut first = issues(&[9, 7], Some(7), true, None);
        first.issues[0].outside = true;
        answer(&mut rt, body(&first));
        assert_eq!(texts(&rt).matches("from outside").count(), 1, "{}", texts(&rt));
        assert!(texts(&rt).contains("gh-7 a bug") && texts(&rt).contains("bug, area:app"), "{}", texts(&rt));
        assert!(rt.find("real-issue-sync").is_none());
        press(&mut rt, "real-older");
        assert_eq!(real(&rt).requests.last(), Some(&wire::issues("octo/repo", None, Some(7))));
        answer(&mut rt, body(&issues(&[7, 5], None, true, None)));
        let rows: Vec<_> = rt.elements().into_iter().filter_map(|e| e.key).filter(|k| k.starts_with("issue-")).collect();
        assert_eq!(rows, ["issue-9", "issue-7", "issue-5"]);

        press(&mut rt, "issue-7");
        assert_eq!(rt.state.urls.last(), Some(&(true, "/app/octo/repo/issues/gh-7".to_owned())));
        let mut full = issue(7, "a <b>bug</b>");
        full.blocked_by = vec!["#3".into(), "octo/other#4".into()];
        full.comments = 2;
        full.outside = true;
        let detail = wire::IssueDetail {
            issue: full,
            body: "## Why\n\n<img src=x>".into(),
            author_association: Some("NONE".into()),
            decisions: vec![wire::Decision { question: "Which?".into(), answer: None }],
            sync: wire::IssueSync { complete: true, problem: None },
            ..Default::default()
        };
        answer(&mut rt, body(&detail));
        let drawn = texts(&rt);
        for said in [
            "a <b>bug</b>",
            "by octo · no role in this repository",
            "agents don't get this text until a maintainer accepts it",
            "blocked by gh-3, octo/other gh-4",
            "Which?",
            "Not decided yet.",
            "<img src=x>",
        ] {
            assert!(drawn.contains(said), "{said}: {drawn}");
        }
        assert!(drawn.contains("Read 2 comments on GitHub"));
        press(&mut rt, "real-issue-github");
        assert_eq!(rt.take_url_requests(), ["https://github.com/octo/repo/issues/7"]);
        press(&mut rt, "crumb-Issues");
        assert_eq!(real(&rt).page, Page::Issues { repo: "octo/repo".into(), closed: false });
    }

    #[test]
    fn issues_that_may_be_missing_are_never_no_issues() {
        let mut rt = open_at((390.0, 844.0), Page::Issues { repo: "octo/repo".into(), closed: false });
        for (complete, problem, says) in [
            (false, None, "still copying"),
            (false, Some(wire::ISSUES_REFUSED), "doesn't let mek's App read"),
            (true, Some(wire::GITHUB_BUDGET_LOW), "hourly budget"),
            (true, Some(wire::GITHUB_UNREAD), "couldn't be read"),
        ] {
            answer(&mut rt, body(&issues(&[], None, complete, problem)));
            assert!(texts(&rt).contains(says) && rt.find("real-empty").is_none(), "{says}: {}", texts(&rt));
            press(&mut rt, "real-refresh");
        }
        answer(&mut rt, body(&issues(&[], None, true, None)));
        assert!(texts(&rt).contains("No open issues."));
        press(&mut rt, "real-issue-state");
        assert_eq!(real(&rt).requests.last(), Some(&wire::issues("octo/repo", Some("closed"), None)));
    }

    #[test]
    fn a_milestone_says_how_far_it_is_and_lists_its_issues() {
        let mut rt = open_at((1440.0, 900.0), Page::Milestones { repo: "octo/repo".into(), closed: false });
        let mut late = milestone(2, 3, 1);
        late.due_ms = Some(0);
        answer(&mut rt, body(&wire::Milestones { milestones: vec![late, milestone(1, 0, 0)], next: None }));
        let drawn = texts(&rt);
        assert!(drawn.contains("25% done · 1 of 4 closed") && drawn.contains("past due") && drawn.contains("nothing in it"), "{drawn}");
        press(&mut rt, "milestone-2");
        assert_eq!(real(&rt).requests.last(), Some(&wire::milestone("octo/repo", 2, None, None)));
        let page = |numbers: &[u64], next: Option<&str>| wire::MilestoneDetail {
            milestone: milestone(2, 3, 1),
            issues: numbers.iter().map(|&n| issue(n, "a bug")).collect(),
            next: next.map(str::to_owned),
        };
        answer(&mut rt, body(&page(&[], Some("2"))));
        assert!(texts(&rt).contains("Only pull requests so far."));
        press(&mut rt, "real-older");
        assert_eq!(real(&rt).requests.last(), Some(&wire::milestone("octo/repo", 2, None, Some("2"))));
        answer(&mut rt, body(&page(&[7], None)));
        assert!(rt.find("issue-7").is_some() && rt.find("real-older").is_none());
        press(&mut rt, "real-issue-state");
        assert_eq!(rt.state.urls.last(), Some(&(true, "/app/octo/repo/milestones/gh-2?state=closed".to_owned())));
    }

    #[test]
    fn every_issue_screen_fits_every_size() {
        let long = "a-very-long-name-that-goes-on-".repeat(6);
        let repo = "octo/a-very-long-repository-name-that-goes-on-and-on-and-on".to_owned();
        let mut heavy = issue(1_234_567, &long);
        heavy.labels = vec![long.clone(), long.clone()];
        heavy.assignees = vec![long.clone()];
        heavy.milestone = Some(long.clone());
        heavy.author.login = long.clone();
        let mut wide = milestone(1_234_567, 1, 1_000_000);
        wide.title = long.clone();
        let sync = wire::IssueSync { complete: false, problem: Some(wire::GITHUB_BUDGET_LOW.into()) };
        let detail = wire::IssueDetail { issue: heavy.clone(), body: long.repeat(5), body_truncated: true, ..Default::default() };
        let inside = wire::MilestoneDetail { milestone: wide.clone(), issues: vec![heavy.clone()], next: Some("2".into()) };
        let screens = [
            (Page::Issues { repo: repo.clone(), closed: true }, body(&wire::Issues { issues: vec![heavy], next: Some(1), sync })),
            (Page::Issue { repo: repo.clone(), number: 1_234_567 }, body(&detail)),
            (Page::Milestones { repo: repo.clone(), closed: false }, body(&wire::Milestones { milestones: vec![wide], next: None })),
            (Page::Milestone { repo, number: 1_234_567, closed: false }, body(&inside)),
        ];
        for &size in SIZES {
            for (page, reply) in &screens {
                let mut rt = open_at(size, page.clone());
                answer(&mut rt, reply.clone());
                let over = overflow(&rt, size.0);
                assert!(over.is_empty(), "{page:?} at {size:?} reaches past the window:\n{}", over.join("\n"));
            }
        }
    }

    const HEAD: &str = "0123456789abcdef";

    fn changed(path: &str) -> wire::PullFile {
        wire::PullFile { path: path.into(), status: "modified".into(), additions: 2, deletions: 1, ..Default::default() }
    }

    fn files(head: &str, page: u32, paths: &[&str], next: Option<&str>) -> wire::PullFiles {
        wire::PullFiles {
            head: head.into(),
            total: 3,
            page,
            files: paths.iter().map(|p| changed(p)).collect(),
            next: next.map(str::to_owned),
            ..Default::default()
        }
    }

    fn patch(path: &str, text: Option<&str>, omitted: Option<&str>) -> wire::PullPatch {
        wire::PullPatch { head: HEAD.into(), file: changed(path), patch: text.map(str::to_owned), omitted: omitted.map(str::to_owned) }
    }

    fn said(id: u64, login: &str, body: &str, at: i64) -> wire::Comment {
        let author = wire::Author { login: login.into(), bot: login.ends_with("[bot]") };
        wire::Comment { id, author, body: body.into(), created_ms: Some(at), ..Default::default() }
    }

    fn thread(line: Option<u64>, side: &str, comment: wire::Comment) -> wire::Thread {
        wire::Thread {
            path: "src/a b.rs".into(),
            line,
            original_line: Some(40),
            side: side.into(),
            outdated: line.is_none(),
            comments: vec![comment],
            ..Default::default()
        }
    }

    const PATCH: &str = "@@ -3,3 +3,4 @@ fn main() {\n context\n-old <b>\n+new [a](http://x)\n+\tmore\n tail\n\\ No newline at end of file";

    fn diff_page() -> Page {
        Page::Diff { repo: "octo/repo".into(), number: 7, path: "src/a b.rs".into(), page: 2 }
    }

    /// Answers the diff screen's second request.
    fn answer_talk(rt: &mut Runtime<State>, reply: Reply) {
        rt.update(|s, _| {
            let real = s.real.as_mut().expect("the server's screens");
            let Talk::Asked(number) = real.talk else { panic!("no conversation asked: {:?}", real.talk) };
            real.inbox.lock().expect("inbox").push((number, reply));
            assert!(real.take());
        });
        settle(rt);
    }

    #[test]
    fn a_pull_request_leads_to_its_files_and_a_diff() {
        let mut rt = open_at((1440.0, 900.0), Page::Pull { repo: "octo/repo".into(), number: 7 });
        answer(&mut rt, body(&detail("")));
        press(&mut rt, "real-changed");
        assert_eq!(rt.state.urls.last(), Some(&(true, "/app/octo/repo/pulls/gh-7/files".to_owned())));
        answer(&mut rt, body(&files(HEAD, 1, &["README.md"], Some("2"))));
        assert!(rt.find("real-moved").is_none() && texts(&rt).contains("1 of 3 changed"));
        press(&mut rt, "real-older");
        answer(&mut rt, body(&files(HEAD, 2, &["src/a b.rs"], None)));
        assert!(rt.find("changed-README.md").is_some() && rt.find("real-older").is_none());

        press(&mut rt, "changed-src/a b.rs");
        assert_eq!(real(&rt).page, diff_page(), "with the page that listed it");
        let url = "/app/octo/repo/pulls/gh-7/diff?path=src/a%20b.rs&page=2";
        assert_eq!(rt.state.urls.last(), Some(&(true, url.to_owned())));
        assert_eq!(Page::parse(url), diff_page(), "a reload opens it again");
        answer(&mut rt, body(&patch("src/a b.rs", Some(PATCH), None)));
        let drawn = texts(&rt);
        for said in ["old <b>", "new [a](http://x)", "    more", "No newline at end of file", "on their way"] {
            assert!(drawn.contains(said), "{said}: {drawn}");
        }

        let mut outdated = thread(None, "right", said(3, "octo", "gone", 3));
        outdated.start_line = None;
        let mut elsewhere = thread(Some(3), "right", said(4, "octo", "another file", 4));
        elsewhere.path = "README.md".into();
        let conversation = wire::Conversation {
            threads: vec![
                thread(Some(4), "left", said(1, "octo", "on the removed line", 1)),
                thread(Some(5), "right", said(2, "lint[bot]", "on the **second** added line", 2)),
                outdated,
                elsewhere,
                thread(Some(90), "right", said(5, "octo", "far away", 5)),
            ],
            truncated: true,
            ..Default::default()
        };
        answer_talk(&mut rt, body(&conversation));
        let rows: Vec<_> = real(&rt).rows.rows.iter().map(|r| r.key.clone()).collect();
        assert_eq!(
            rows,
            [
                "talk-cut", "t2", "t2-3", "t2-3-0", "t4", "t4-5", "t4-5-0", "p0", "p1", "p2", "t0-1", "t0-1-0", "p3", "p4", "t1-2",
                "t1-2-0", "p5", "p6"
            ],
            "each thread under its line"
        );
        let numbers: Vec<_> = real(&rt)
            .rows
            .rows
            .iter()
            .filter_map(|r| match r.what {
                What::Line { old, new, mark, .. } => Some((old, new, mark)),
                _ => None,
            })
            .collect();
        assert_eq!(
            numbers,
            [(Some(3), Some(3), ' '), (Some(4), None, '-'), (None, Some(4), '+'), (None, Some(5), '+'), (Some(5), Some(6), ' ')]
        );
        let drawn = texts(&rt);
        for said in ["lint[bot] (bot)", "on the second added line", "Outdated: was on line 40", "On line 90", "more comments"] {
            assert!(drawn.contains(said), "{said}: {drawn}");
        }
        assert!(!drawn.contains("another file"));

        press(&mut rt, "crumb-Files");
        assert_eq!(real(&rt).page, Page::Files { repo: "octo/repo".into(), number: 7 });
        let asked = wire::pull_files("octo/repo", 7, None);
        assert_eq!(
            real(&rt).requests[1..],
            [
                wire::GITHUB_SESSION.to_owned(),
                asked.clone(),
                wire::pull_files("octo/repo", 7, Some("2")),
                wire::pull_patch("octo/repo", 7, "src/a b.rs", 2),
                wire::pull_conversation("octo/repo", 7),
                asked,
            ]
        );
    }

    #[test]
    fn a_long_diff_builds_only_the_rows_in_view() {
        let mut rt = open_at((1024.0, 700.0), diff_page());
        let long: String = (0..10_000).map(|i| format!("\n+added {i}")).collect();
        answer(&mut rt, body(&patch("src/a b.rs", Some(&format!("@@ -0,0 +1,10000 @@{long}")), None)));
        answer_talk(&mut rt, Reply::Failed("No.".into()));
        let built = rt.elements().into_iter().filter(|e| e.text.as_deref().is_some_and(|t| t.starts_with("added "))).count();
        assert!((1..1000).contains(&built), "{built} rows built");
        assert!(texts(&rt).contains("couldn't be read. No."), "the diff stays");
    }

    #[test]
    fn a_diff_that_isnt_sent_says_why() {
        let mut rt = open_at((390.0, 844.0), diff_page());
        for (text, omitted, says) in
            [(None, Some("binary"), "binary file"), (None, Some("too_large"), "too large"), (Some(""), None, "No line")]
        {
            answer(&mut rt, body(&patch("src/a b.rs", text, omitted)));
            assert!(rt.find("real-omitted").is_some() && texts(&rt).contains(says), "{says}");
            press(&mut rt, "real-refresh");
        }
        answer(&mut rt, Reply::Held(Some(45)));
        assert!(rt.find("real-held").is_some());
        press(&mut rt, "real-retry");
        answer_talk(&mut rt, Reply::SignedOut);
        assert!(rt.find("real-signed-out").is_some());
    }

    #[test]
    fn another_head_says_the_pull_request_moved() {
        let mut rt = open_at((1440.0, 900.0), Page::Pull { repo: "octo/repo".into(), number: 7 });
        answer(&mut rt, body(&detail("")));
        press(&mut rt, "real-changed");
        answer(&mut rt, body(&files("fedcba9876543210", 1, &["a"], Some("2"))));
        assert!(rt.find("real-moved").is_some() && rt.find("real-older").is_none(), "no mixing two heads");
        press(&mut rt, "real-moved-refresh");
        answer(&mut rt, body(&files("fedcba9876543210", 1, &["a"], Some("2"))));
        assert!(rt.find("real-moved").is_none());
        press(&mut rt, "real-older");
        answer(&mut rt, body(&files(HEAD, 2, &["b"], None)));
        assert!(rt.find("real-moved").is_some() && rt.find("changed-b").is_none());
        press(&mut rt, "real-refresh");
        answer(&mut rt, body(&files(HEAD, 1, &["a"], None)));
        press(&mut rt, "changed-a");
        let mut newer = patch("a", Some("@@ -1 +1 @@\n-a\n+b"), None);
        newer.head = "fedcba9876543210".into();
        answer(&mut rt, body(&newer));
        assert!(rt.find("real-moved").is_some());
        press(&mut rt, "real-moved-refresh");
        answer(&mut rt, body(&newer));
        assert!(rt.find("real-moved").is_none());
    }

    #[test]
    fn a_conversation_reads_in_time_order() {
        let mut rt = open_at((1440.0, 900.0), Page::Pull { repo: "octo/repo".into(), number: 7 });
        answer(&mut rt, body(&detail("")));
        press(&mut rt, "real-conversation");
        assert_eq!(rt.state.urls.last(), Some(&(true, "/app/octo/repo/pulls/gh-7/conversation".to_owned())));
        let review = wire::Review {
            id: 9,
            author: wire::Author { login: "lint[bot]".into(), bot: true },
            state: "changes_requested".into(),
            body: "## Findings\n\n<img src=x>".into(),
            body_truncated: true,
            submitted_ms: Some(2),
            ..Default::default()
        };
        let conversation = wire::Conversation {
            comments: vec![said(1, "octo", "first", 1), said(2, "octo", "last [a](http://x)", 3)],
            reviews: vec![review],
            threads: vec![thread(Some(1), "right", said(3, "octo", "inline", 1))],
            truncated: true,
        };
        answer(&mut rt, body(&conversation));
        let rows: Vec<_> = real(&rt).rows.rows.iter().map(|r| r.key.clone()).collect();
        assert_eq!(rows, ["talk-cut", "c1", "c1-0", "r9", "r9-0", "r9-1", "r9-cut", "c2", "c2-0", "threads"]);
        let drawn = texts(&rt);
        for said in [
            "lint[bot] (bot) · requested changes",
            "Findings",
            "<img src=x>",
            "last [a](http://x)",
            "1 thread on the diff",
            "only its beginning",
        ] {
            assert!(drawn.contains(said), "{said}: {drawn}");
        }
        press(&mut rt, "real-refresh");
        answer(&mut rt, body(&wire::Conversation::default()));
        assert!(texts(&rt).contains("No comments or reviews."));
    }

    #[test]
    fn every_diff_screen_fits_every_size() {
        let long = "a-very-long-name-that-goes-on-".repeat(6);
        let repo = "octo/a-very-long-repository-name-that-goes-on-and-on-and-on".to_owned();
        let path = format!("{long}/{long}");
        let mut listed = files(HEAD, 1, &[&path], Some("2"));
        listed.files[0].previous_path = Some(path.clone());
        let mut omitted = patch(&path, None, Some("too_large"));
        omitted.file.previous_path = Some(path.clone());
        let talk = wire::Conversation {
            comments: vec![said(1, &long, &long.repeat(5), 1)],
            threads: vec![wire::Thread { path: path.clone(), ..thread(None, "right", said(2, &long, &long.repeat(3), 2)) }],
            ..Default::default()
        };
        let screens = [
            (Page::Files { repo: repo.clone(), number: 1 }, body(&listed)),
            (Page::Diff { repo: repo.clone(), number: 1, path: path.clone(), page: 1 }, body(&omitted)),
            (Page::Conversation { repo, number: 1 }, body(&talk)),
        ];
        for &size in SIZES {
            for (page, reply) in &screens {
                let mut rt = open_at(size, page.clone());
                answer(&mut rt, reply.clone());
                if matches!(page, Page::Diff { .. }) {
                    answer_talk(&mut rt, body(&talk));
                }
                let over = overflow(&rt, size.0);
                assert!(over.is_empty(), "{page:?} at {size:?} reaches past the window:\n{}", over.join("\n"));
            }
        }
    }

    const SIGNED_IN: &str = r#"{"signed_in":true,"login":"octocat","expires_ms":null}"#;
    const SIGNED_OUT: &str = r#"{"signed_in":false,"login":null,"expires_ms":null}"#;

    /// The server answers the question of who is signed in to GitHub.
    fn answer_session(rt: &mut Runtime<State>, reply: Reply) {
        rt.update(|s, _| {
            let real = s.real.as_mut().expect("the server's screens");
            let number = real.act.asked_session.expect("the sign-in was asked for");
            real.inbox.lock().expect("inbox").push((number, reply));
            assert!(real.take());
        });
        settle(rt);
    }

    /// The server answers the `POST` that is out.
    fn answer_post(rt: &mut Runtime<State>, status: u16, body: &str) {
        let reply = Reply::Posted { status, body: body.to_owned(), wait: None };
        answer_write(rt, reply);
    }

    fn answer_write(rt: &mut Runtime<State>, reply: Reply) {
        rt.update(|s, _| {
            let real = s.real.as_mut().expect("the server's screens");
            let number = real.act.out.as_ref().map(|o| o.asked).or(real.act.signing_out).expect("a write is out");
            real.inbox.lock().expect("inbox").push((number, reply));
            assert!(real.take());
        });
        settle(rt);
    }

    fn refusal(code: &str, message: &str) -> String {
        format!(r#"{{"error":{{"code":"{code}","message":"{message}"}}}}"#)
    }

    fn open_detail() -> wire::PullDetail {
        let mut open = detail("words");
        open.pull.draft = false;
        open.pull.head.commit = HEAD.into();
        open
    }

    fn signed_in_pull(size: (f32, f32)) -> Runtime<State> {
        let mut rt = open_at(size, Page::Pull { repo: "octo/repo".into(), number: 7 });
        answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
        answer(&mut rt, body(&open_detail()));
        rt
    }

    /// Turns the wheel until `key`, which may be under the fold, is in view.
    fn reveal(rt: &mut Runtime<State>, key: &str) {
        let [x, _, _, h] = rect(rt, "real").expect("the screen");
        let scroll = rt.elements().into_iter().filter_map(|e| e.key).find(|k| k.starts_with("real-scroll-"));
        for _ in 0..200 {
            let Some([_, top, _, tall]) = rect(rt, key) else { return };
            let over = scroll.as_deref().and_then(|k| rect(rt, k)).map_or(0.0, |r| r[1]);
            let by = if top < over {
                -40.0
            } else if top + tall > h {
                40.0
            } else {
                return;
            };
            let before = top;
            rt.wheel(x + 4.0, (over + h) / 2.0, by);
            settle(rt);
            if rect(rt, key).is_some_and(|r| (r[1] - before).abs() < 0.5) {
                // The wheel's sense is the other way round.
                rt.wheel(x + 4.0, (over + h) / 2.0, -by);
                settle(rt);
            }
        }
    }

    /// Presses a button that may be under the fold.
    fn hit(rt: &mut Runtime<State>, key: &str) {
        reveal(rt, key);
        assert!(rt.find(key).is_some(), "no {key}");
        press(rt, key);
    }

    fn type_in(rt: &mut Runtime<State>, what: &str) {
        let field = rt.elements().into_iter().filter_map(|e| e.key).find(|k| k.starts_with("real-draft-")).expect("a box to type in");
        hit(rt, &field);
        rt.key(KeyEvent { key: Key::Text(what.into()), mods: Mods::default() });
        settle(rt);
    }

    fn typed(rt: &Runtime<State>) -> Vec<&str> {
        real(rt).act.drafts.values().map(|e| e.text.as_str()).filter(|t| !t.is_empty()).collect()
    }

    fn posts(rt: &Runtime<State>) -> &[(String, String)] {
        &real(rt).act.posts
    }

    fn sent(path: String, body: &impl serde::Serialize) -> (String, String) {
        (path, serde_json::to_string(body).expect("json"))
    }

    const WRITES: &[&str] = &["real-comment", "real-approve", "real-request-changes", "real-review", "real-merge", "real-close"];

    #[test]
    fn an_answer_to_a_write_says_whether_anything_was_done() {
        use crate::real::act::{Came, came};
        assert_eq!(came(200, "{}", None), Came::Done("{}".into()));
        assert_eq!(came(401, &refusal(wire::GITHUB_SIGNED_OUT, "x"), None), Came::SignedOutOfGithub);
        for (status, body) in [
            (502, refusal(wire::OUTCOME_UNKNOWN, "look")),
            (408, String::new()),
            (502, "<html>bad gateway</html>".to_owned()),
            (524, String::new()),
            (500, refusal("internal", "oops")),
        ] {
            assert_eq!(came(status, &body, None), Came::Unknown, "{status} {body}");
        }
        for (status, code) in [
            (422, wire::GITHUB_REFUSED),
            (409, wire::HEAD_MOVED),
            (409, wire::BASE_MOVED),
            (503, "unavailable"),
            (503, "timeout"),
            (503, wire::GITHUB_RATE_LIMITED),
            (503, wire::GITHUB_BUDGET_LOW),
            (409, wire::STACK_HELD),
            (409, wire::STACK_LANDING),
            (403, "cross_site"),
        ] {
            assert!(matches!(came(status, &refusal(code, "why"), Some(9)), Came::Refused(_)), "{code}");
        }
        assert_eq!(
            came(422, &refusal(wire::GITHUB_REFUSED, "Review <b>required</b>"), None),
            Came::Refused("GitHub refused: Review <b>required</b>".into())
        );
    }

    #[test]
    fn with_signing_in_off_nothing_can_be_written() {
        let off = || Reply::answered(404, refusal("not_found", "signing in to GitHub is off"));
        let mut rt = open_at((1440.0, 900.0), Page::Pull { repo: "octo/repo".into(), number: 7 });
        answer_session(&mut rt, off());
        answer(&mut rt, body(&open_detail()));
        for key in WRITES.iter().chain(&["real-github", "real-github-sign-in", "real-act", "real-dock"]) {
            assert!(rt.find(key).is_none(), "{key}");
        }
        press(&mut rt, "real-conversation");
        answer(&mut rt, body(&wire::Conversation::default()));
        assert!(rt.find("real-dock").is_none());
        assert_eq!(real(&rt).requests.iter().filter(|r| *r == wire::GITHUB_SESSION).count(), 1, "asked once");

        let mut rt = open_at((1440.0, 900.0), diff_page());
        answer_session(&mut rt, off());
        answer(&mut rt, body(&patch("src/a b.rs", Some(PATCH), None)));
        answer_talk(
            &mut rt,
            body(&wire::Conversation { threads: vec![thread(Some(4), "right", said(1, "a", "b", 1))], ..Default::default() }),
        );
        assert!(rt.find("pick-p3").is_none() && rt.find("reply-1").is_none() && rt.find("real-dock").is_none());
        assert!(posts(&rt).is_empty());
    }

    #[test]
    fn signed_out_offers_only_the_sign_in_and_signing_out_ends_it() {
        let mut rt = open_at((390.0, 844.0), Page::Pull { repo: "octo/repo".into(), number: 7 });
        answer_session(&mut rt, Reply::Body(SIGNED_OUT.into()));
        answer(&mut rt, body(&open_detail()));
        assert!(texts(&rt).contains("Not signed in to GitHub."));
        for key in WRITES {
            assert!(rt.find(key).is_none(), "{key}");
        }
        press(&mut rt, "real-github-sign-in");
        assert_eq!(real(&rt).act.sign_ins, 1);

        let mut rt = signed_in_pull((1440.0, 900.0));
        assert!(texts(&rt).contains("Signed in to GitHub as octocat."));
        press(&mut rt, "real-github-sign-out");
        press(&mut rt, "real-github-sign-out");
        assert_eq!(posts(&rt), [(wire::GITHUB_SIGN_OUT.to_owned(), "{}".to_owned())]);
        answer_post(&mut rt, 200, r#"{"ended_at_github":false}"#);
        assert!(texts(&rt).contains("Not signed in") && texts(&rt).contains("works until it expires"));
        assert!(rt.find("real-merge").is_none());
    }

    #[test]
    fn a_double_press_sends_one_comment_and_only_a_taken_one_is_forgotten() {
        let mut rt = signed_in_pull((1440.0, 900.0));
        hit(&mut rt, "real-comment");
        assert!(posts(&rt).is_empty() && texts(&rt).contains("Write something first."));
        type_in(&mut rt, "ship it");
        assert_eq!(typed(&rt), ["ship it"]);
        hit(&mut rt, "real-comment");
        for key in WRITES {
            reveal(&mut rt, key);
            press(&mut rt, key);
        }
        let comment = sent(wire::pull_comments("octo/repo", 7), &wire::NewComment { body: "ship it".into() });
        assert_eq!(posts(&rt), std::slice::from_ref(&comment));
        assert!(rt.find("real-sending").is_some() && real(&rt).act.confirm.is_none());

        answer_post(&mut rt, 422, &refusal(wire::GITHUB_REFUSED, "Body is <not> welcome"));
        assert!(texts(&rt).contains("GitHub refused: Body is <not> welcome"));
        assert_eq!(typed(&rt), ["ship it"]);
        hit(&mut rt, "real-comment");
        assert_eq!(posts(&rt).len(), 2, "a person may press again after a refusal");
        answer_post(&mut rt, 200, r#"{"id":1}"#);
        assert!(texts(&rt).contains("Posted.") && typed(&rt).is_empty());
        assert_eq!(posts(&rt).len(), 2);
    }

    #[test]
    fn a_review_names_the_head_on_screen() {
        let mut rt = signed_in_pull((1440.0, 900.0));
        hit(&mut rt, "real-approve");
        let approve = wire::NewReview { head: HEAD.into(), event: wire::ReviewEvent::Approve, body: String::new() };
        assert_eq!(posts(&rt), [sent(wire::pull_reviews("octo/repo", 7), &approve)]);
        answer_post(&mut rt, 409, &refusal(wire::HEAD_MOVED, "the pull request has new commits: look at them first"));
        assert!(texts(&rt).contains("new commits"));

        // Read again: the new head is on screen, and said to be new.
        hit(&mut rt, "real-changed");
        let newer = "fedcba9876543210";
        answer(&mut rt, body(&files(newer, 1, &["a"], None)));
        assert!(rt.find("real-moved").is_some());
        press(&mut rt, "crumb-gh-7");
        let mut moved = open_detail();
        moved.pull.head.commit = newer.into();
        answer(&mut rt, body(&moved));
        assert!(rt.find("real-moved").is_some() && texts(&rt).contains("fedcba9"));
        assert!(!texts(&rt).contains("new commits: look"), "a refusal is left behind with its screen");
        type_in(&mut rt, "no");
        hit(&mut rt, "real-request-changes");
        let changes = wire::NewReview { head: newer.into(), event: wire::ReviewEvent::RequestChanges, body: "no".into() };
        assert_eq!(posts(&rt)[1], sent(wire::pull_reviews("octo/repo", 7), &changes));
    }

    #[test]
    fn a_merge_is_asked_twice_and_sends_what_was_seen() {
        let mut rt = signed_in_pull((1440.0, 900.0));
        hit(&mut rt, "real-method-rebase");
        hit(&mut rt, "real-merge");
        press(&mut rt, "real-merge");
        assert!(posts(&rt).is_empty(), "a second press there merges nothing");
        let under = |rt: &Runtime<State>, key: &str| rect(rt, key).expect("drawn");
        assert!(under(&rt, "real-confirm")[1] >= under(&rt, "real-close")[1] + under(&rt, "real-close")[3], "under what asked");
        let asked = texts(&rt);
        for said in ["Merge pull request gh-7 of octo/repo into main, by rebase and merge?", "head 0123456", "The base is main."] {
            assert!(asked.contains(said), "{said}: {asked}");
        }
        hit(&mut rt, "real-cancel");
        assert!(rt.find("real-confirm").is_none() && posts(&rt).is_empty());

        // Reading again drops a half-made merge.
        hit(&mut rt, "real-merge");
        press(&mut rt, "real-refresh");
        answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
        let mut retargeted = open_detail();
        retargeted.pull.base.branch = "release".into();
        answer(&mut rt, body(&retargeted));
        assert!(rt.find("real-confirm").is_none());

        hit(&mut rt, "real-merge");
        assert!(!texts(&rt).contains("The base is main."));
        hit(&mut rt, "real-confirm");
        press(&mut rt, "real-merge");
        let merge = wire::MergePull { head: HEAD.into(), base: "release".into(), method: wire::MergeMethod::Rebase };
        assert_eq!(posts(&rt), [sent(wire::pull_merge("octo/repo", 7), &merge)]);
        answer_post(&mut rt, 409, &refusal(wire::BASE_MOVED, "the pull request is now into another branch: look at it again"));
        assert!(texts(&rt).contains("another branch") && posts(&rt).len() == 1);

        hit(&mut rt, "real-merge");
        hit(&mut rt, "real-confirm");
        let reads = real(&rt).requests.len();
        answer_post(&mut rt, 200, r#"{"commit":"abcdef0123456789"}"#);
        assert_eq!(real(&rt).requests[reads..], [wire::pull("octo/repo", 7)], "the screen is read, nothing is sent");
        let mut merged = open_detail();
        merged.pull.state = "merged".into();
        answer(&mut rt, body(&merged));
        assert!(texts(&rt).contains("Merged as abcdef0.") && rt.find("real-merge").is_none() && rt.find("real-reopen").is_none());
    }

    fn stack_page() -> Page {
        Page::Stack { repo: "octo/repo".into(), number: 7 }
    }

    /// gh-5, gh-7 on it and gh-9 on that one, all green.
    fn green_stack() -> wire::PullStack {
        let layer = |number: u64, base: &str| wire::StackLayer {
            number,
            title: format!("layer {number}"),
            head: format!("{number}{HEAD}"),
            base: base.into(),
            verdict: "green".into(),
            hold: None,
            jobs: 4,
            reused: number - 5,
        };
        wire::PullStack { into: "main".into(), layers: vec![layer(5, "main"), layer(7, "five"), layer(9, "seven")], ..Default::default() }
    }

    fn signed_in_stack(stack: &wire::PullStack) -> Runtime<State> {
        let mut rt = open_at((1440.0, 900.0), stack_page());
        answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
        answer(&mut rt, body(stack));
        rt
    }

    #[test]
    fn a_stack_is_asked_twice_and_lands_up_to_the_pull_request_shown() {
        let mut rt = signed_in_pull((1440.0, 900.0));
        press(&mut rt, "real-stack-of");
        assert_eq!(real(&rt).page, stack_page());
        assert_eq!(real(&rt).requests.last(), Some(&wire::pull_stack("octo/repo", 7)));
        answer(&mut rt, body(&green_stack()));
        let said = texts(&rt);
        for line in ["gh-9 layer 9", "green · 2 of 4 jobs reused · head 7012345 · on five", "They land on main", "mek pr land gh-7"] {
            assert!(said.contains(line), "{line}: {said}");
        }
        let top = |rt: &Runtime<State>, key: &str| rect(rt, key).expect("drawn")[1];
        assert!(top(&rt, "stack-9") < top(&rt, "stack-7") && top(&rt, "stack-7") < top(&rt, "stack-5"), "the top one first");

        hit(&mut rt, "real-land");
        assert!(posts(&rt).is_empty());
        let asked = texts(&rt);
        assert!(asked.contains("Land gh-5 at 5012345, gh-7 at 7012345 of octo/repo on main, squashed"), "{asked}");
        space(&mut rt);
        assert!(posts(&rt).is_empty() && real(&rt).act.confirm.is_none(), "Space on Cancel takes it back");
        assert_eq!(focused(&rt), "real-land");

        hit(&mut rt, "real-land");
        hit(&mut rt, "real-confirm");
        let layers = [5, 7].map(|n| wire::SeenLayer { number: n, head: format!("{n}{HEAD}") });
        let land = wire::LandStack { into: "main".into(), layers: layers.to_vec() };
        assert_eq!(posts(&rt), [sent(wire::pull_land("octo/repo", 7), &land)]);
        let reads = real(&rt).requests.len();
        let came = wire::Landed {
            layers: vec![wire::LandedLayer { number: 5, commit: HEAD.into() }],
            stopped: Some("gh-7 didn't land: GitHub refused.".into()),
            going: false,
        };
        answer_post(&mut rt, 200, &serde_json::to_string(&came).expect("json"));
        assert_eq!(real(&rt).requests[reads..], [wire::pull_stack("octo/repo", 7)], "the stack is read, nothing is sent");
        answer(&mut rt, body(&green_stack()));
        assert!(texts(&rt).contains("Landed gh-5. gh-7 didn't land: GitHub refused."));
    }

    #[test]
    fn a_held_stack_has_no_button_and_says_why() {
        let mut held = green_stack();
        held.layers[0].verdict = "red".into();
        held.layers[0].hold = Some("a check is red".into());
        held.unknown = vec!["the commit statuses".into()];
        let rt = signed_in_stack(&held);
        assert!(rt.find("real-land").is_none());
        for line in ["Held: a check is red.", "Held: gh-5.", "mek can't read the commit statuses"] {
            assert!(texts(&rt).contains(line), "{line}: {}", texts(&rt));
        }
        // What is above the pull request shown doesn't hold it.
        let mut above = green_stack();
        above.layers[2].hold = Some("it is a draft".into());
        assert!(signed_in_stack(&above).find("real-land").is_some());
        let none = wire::PullStack { into: "main".into(), hold: Some("gh-7 isn't an open pull request".into()), ..Default::default() };
        let rt = signed_in_stack(&none);
        assert!(rt.find("real-land").is_none() && texts(&rt).contains("Nothing to land: gh-7 isn't an open pull request."));
        // Signed out of GitHub, it is only read.
        let mut rt = open_at((1440.0, 900.0), stack_page());
        answer_session(&mut rt, Reply::Body(SIGNED_OUT.into()));
        answer(&mut rt, body(&green_stack()));
        assert!(rt.find("real-land").is_none() && rt.find("real-github-sign-in").is_some());
    }

    #[test]
    fn an_unknown_landing_is_settled_by_the_stack_alone() {
        let mut rt = signed_in_stack(&green_stack());
        hit(&mut rt, "real-land");
        hit(&mut rt, "real-confirm");
        answer_write(&mut rt, Reply::Failed("mek didn't answer.".into()));
        assert!(texts(&rt).contains("Look at the stack again"));
        rt.update(|s, _| s.real.as_mut().expect("the server's screens").ask_land());
        assert!(real(&rt).act.confirm.is_none(), "nothing more is asked");
        press(&mut rt, "crumb-gh-7");
        answer(&mut rt, body(&open_detail()));
        assert!(texts(&rt).contains("may or may not"), "no landing shows here");
        press(&mut rt, "real-stack-of");
        answer(&mut rt, body(&green_stack()));
        assert!(!texts(&rt).contains("may or may not") && rt.find("real-land").is_some() && posts(&rt).len() == 1);
    }

    fn focused(rt: &Runtime<State>) -> String {
        rt.elements().into_iter().find(|e| e.focused && !e.exiting).and_then(|e| e.key).unwrap_or_default()
    }

    /// A Space, pressed and let go, on whatever has the focus.
    fn space(rt: &mut Runtime<State>) {
        let key = KeyEvent { key: Key::Text(" ".into()), mods: Mods::default() };
        rt.key(key.clone());
        rt.key_up(key);
        settle(rt);
    }

    #[test]
    fn a_space_after_asking_or_cancelling_sends_nothing() {
        for (asker, asked) in [("real-merge", "Merge pull request gh-7"), ("real-close", "Close pull request gh-7")] {
            // With a draft typed, a focus on the wrong button would post it.
            let mut rt = signed_in_pull((1440.0, 900.0));
            type_in(&mut rt, "a draft");

            hit(&mut rt, asker);
            assert_eq!(focused(&rt), "real-cancel", "{asker}");
            space(&mut rt);
            assert!(posts(&rt).is_empty() && real(&rt).act.confirm.is_none(), "{asker}: Space on Cancel takes it back");
            assert_eq!(focused(&rt), asker, "back on what asked");
            space(&mut rt);
            assert!(texts(&rt).contains(asked) && focused(&rt) == "real-cancel", "it asks again, no more");
            space(&mut rt);
            assert!(posts(&rt).is_empty() && focused(&rt) == asker);

            hit(&mut rt, asker);
            hit(&mut rt, "real-cancel");
            for _ in 0..3 {
                space(&mut rt);
                assert!(posts(&rt).is_empty(), "{asker}: Cancel, then Space");
            }
        }
    }

    #[test]
    fn a_space_after_a_write_sends_nothing_more() {
        let mut rt = signed_in_pull((1440.0, 900.0));
        type_in(&mut rt, "a draft");
        hit(&mut rt, "real-merge");
        hit(&mut rt, "real-confirm");
        assert_eq!(focused(&rt), "real-refresh");
        answer_post(&mut rt, 422, &refusal(wire::GITHUB_REFUSED, "no"));
        assert_eq!(focused(&rt), "real-refresh", "the answer moves it nowhere");
        space(&mut rt);
        answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
        answer(&mut rt, body(&open_detail()));
        space(&mut rt);
        assert_eq!(posts(&rt).len(), 1);

        answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
        answer(&mut rt, body(&open_detail()));
        hit(&mut rt, "real-comment");
        space(&mut rt);
        answer_post(&mut rt, 200, r#"{"id":1}"#);
        space(&mut rt);
        assert_eq!(posts(&rt).len(), 2);
    }

    #[test]
    fn a_space_after_going_somewhere_signs_nobody_out() {
        let check = |rt: &mut Runtime<State>, after: &str| {
            assert!(rt.find("real-github-sign-out").is_some(), "{after}: nothing to hit by mistake");
            assert_eq!(focused(rt), "real-refresh", "{after}");
            space(rt);
            assert!(posts(rt).is_empty() && real(rt).act.signing_out.is_none(), "{after}");
        };
        let failed = || Reply::Failed("mek didn't answer.".into());

        let mut rt = signed_in_pull((1440.0, 900.0));
        hit(&mut rt, "real-conversation");
        check(&mut rt, "Conversation");
        // The Space read the screen again, and who is signed in with it.
        answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
        hit(&mut rt, "crumb-gh-7");
        check(&mut rt, "the breadcrumb");

        let mut rt = signed_in_pull((1440.0, 900.0));
        hit(&mut rt, "real-conversation");
        answer(&mut rt, failed());
        hit(&mut rt, "real-retry");
        check(&mut rt, "Try again on a conversation");

        for (reply, what) in [(failed(), "failed"), (Reply::Unready, "unready"), (Reply::Held(None), "held")] {
            let mut rt = open_at((1440.0, 900.0), Page::Diff { repo: "octo/repo".into(), number: 7, path: "a.rs".into(), page: 1 });
            answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
            answer(&mut rt, reply);
            hit(&mut rt, "real-retry");
            check(&mut rt, what);
        }

        let mut rt = signed_in_pull((1440.0, 900.0));
        hit(&mut rt, "real-conversation");
        rt.update(|s, tx| on_url(s, "/app/octo/repo/pulls/gh-7", tx));
        settle(&mut rt);
        check(&mut rt, "Back");
    }

    #[test]
    fn closing_is_asked_twice_and_a_closed_one_reopens() {
        let mut rt = signed_in_pull((1024.0, 700.0));
        hit(&mut rt, "real-close");
        assert!(posts(&rt).is_empty() && texts(&rt).contains("Close pull request gh-7 of octo/repo, which is into main"));
        hit(&mut rt, "real-confirm");
        assert_eq!(posts(&rt), [sent(wire::pull_state("octo/repo", 7), &wire::SetPullState { open: false })]);
        answer_post(&mut rt, 200, r#"{"open":false}"#);
        let mut closed = open_detail();
        closed.pull.state = "closed".into();
        answer(&mut rt, body(&closed));
        assert!(rt.find("real-approve").is_none() && rt.find("real-merge").is_none());
        hit(&mut rt, "real-reopen");
        hit(&mut rt, "real-reopen");
        assert_eq!(posts(&rt)[1..], [sent(wire::pull_state("octo/repo", 7), &wire::SetPullState { open: true })]);
    }

    #[test]
    fn an_unknown_outcome_is_never_sent_again() {
        let unknown = [
            Reply::Posted { status: 502, body: refusal(wire::OUTCOME_UNKNOWN, "look"), wait: None },
            Reply::Posted { status: 408, body: String::new(), wait: None },
            Reply::Failed("mek didn't answer.".into()),
        ];
        for reply in unknown {
            let mut rt = signed_in_pull((1440.0, 900.0));
            type_in(&mut rt, "once");
            hit(&mut rt, "real-comment");
            answer_write(&mut rt, reply);
            assert!(texts(&rt).contains("may or may not have happened"));
            for key in WRITES {
                reveal(&mut rt, key);
                if rt.find(key).is_some() {
                    press(&mut rt, key);
                }
            }
            assert!(posts(&rt).len() == 1 && real(&rt).act.confirm.is_none(), "nothing more is sent");
            assert_eq!(typed(&rt), ["once"]);

            // The pull request's screen shows no comment, so reading it says nothing of this one.
            hit(&mut rt, "real-reload");
            answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
            answer(&mut rt, body(&open_detail()));
            assert!(texts(&rt).contains("may or may not") && texts(&rt).contains("Read the conversation"));
            hit(&mut rt, "real-comment");
            assert_eq!(posts(&rt).len(), 1);

            // Another screen of it, not yet read, is no freer.
            hit(&mut rt, "real-conversation");
            press(&mut rt, "real-comment");
            assert_eq!(posts(&rt).len(), 1);
            hit(&mut rt, "real-reload");
            assert!(texts(&rt).contains("may or may not"), "said until the read comes back");
            answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
            answer(&mut rt, Reply::Failed("down".into()));
            press(&mut rt, "real-comment");
            assert_eq!(posts(&rt).len(), 1, "a read that failed shows nothing");
            press(&mut rt, "real-retry");
            answer(&mut rt, body(&wire::Conversation::default()));
            assert!(!texts(&rt).contains("may or may not"));
            press(&mut rt, "real-comment");
            assert_eq!(posts(&rt).len(), 2, "a person, having looked");
        }
    }

    #[test]
    fn an_unknown_approval_or_merge_is_settled_by_the_screen_that_shows_it() {
        let lost = || Reply::Failed("mek didn't answer.".into());
        let mut rt = signed_in_pull((1440.0, 900.0));
        hit(&mut rt, "real-approve");
        answer_write(&mut rt, lost());
        hit(&mut rt, "real-reload");
        answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
        answer(&mut rt, body(&open_detail()));
        assert!(texts(&rt).contains("may or may not"), "no review shows here");
        hit(&mut rt, "real-conversation");
        answer(&mut rt, body(&wire::Conversation::default()));
        assert!(!texts(&rt).contains("may or may not"));

        let mut rt = signed_in_pull((1440.0, 900.0));
        hit(&mut rt, "real-merge");
        hit(&mut rt, "real-confirm");
        answer_write(&mut rt, lost());
        hit(&mut rt, "real-conversation");
        answer(&mut rt, body(&wire::Conversation::default()));
        assert!(texts(&rt).contains("Look at the pull request again"), "no merge shows here");
        press(&mut rt, "crumb-gh-7");
        answer(&mut rt, body(&open_detail()));
        assert!(!texts(&rt).contains("may or may not") && posts(&rt).len() == 1);
    }

    #[test]
    fn a_sign_in_that_is_over_keeps_the_text() {
        let mut rt = signed_in_pull((1440.0, 900.0));
        type_in(&mut rt, "keep me");
        hit(&mut rt, "real-comment");
        answer_post(&mut rt, 401, &refusal(wire::GITHUB_SIGNED_OUT, "sign in to GitHub"));
        assert!(rt.find("real-github-sign-in").is_some() && rt.find("real-comment").is_none() && rt.find("real-merge").is_none());
        assert_eq!(typed(&rt), ["keep me"]);
        assert!(texts(&rt).contains("keep me") && texts(&rt).contains("Sign in again"));

        // Access's own sign-in: the screen and the text stay, and nothing is taken for done.
        let mut rt = signed_in_pull((1440.0, 900.0));
        type_in(&mut rt, "keep me");
        hit(&mut rt, "real-comment");
        answer_write(&mut rt, Reply::SignedOut);
        assert!(texts(&rt).contains("nothing was sent") && texts(&rt).contains("keep me"));
    }

    #[test]
    fn a_diff_takes_a_reply_and_a_comment_on_a_line() {
        let talk =
            || body(&wire::Conversation { threads: vec![thread(Some(4), "right", said(31, "octo", "why?", 1))], ..Default::default() });
        let mut rt = open_at((1440.0, 900.0), diff_page());
        answer(&mut rt, body(&patch("src/a b.rs", Some(PATCH), None)));
        answer_talk(&mut rt, talk());
        answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
        assert!(rt.find("real-draft").is_none() && rt.find("real-send").is_none());

        press(&mut rt, "reply-31");
        assert!(texts(&rt).contains("Reply to octo's thread on line 4: “why?”"));
        type_in(&mut rt, "because");
        press(&mut rt, "real-send");
        press(&mut rt, "real-send");
        let reply = sent(wire::thread_replies("octo/repo", 7, 31), &wire::NewReply { body: "because".into() });
        assert_eq!(posts(&rt), std::slice::from_ref(&reply));
        answer_post(&mut rt, 200, r#"{"id":2}"#);
        assert!(texts(&rt).contains("Posted.") && rt.find("real-send").is_none() && typed(&rt).is_empty());

        // The line taken out is the old file's, the added one the new.
        press(&mut rt, "pick-p2");
        assert!(texts(&rt).contains("Comment on line 4 before the change, at head 0123456: “old <b>”"));
        press(&mut rt, "pick-p3");
        assert!(texts(&rt).contains("Comment on line 4, at head 0123456: “new [a](http://x)”"));
        type_in(&mut rt, "here");
        // Each line has its own box: what was typed doesn't follow to another.
        press(&mut rt, "pick-p2");
        assert!(!texts(&rt).contains("here"));
        press(&mut rt, "real-send");
        assert!(posts(&rt).len() == 1 && texts(&rt).contains("Write something first."));
        press(&mut rt, "pick-p3");
        assert!(texts(&rt).contains("here"));
        // Read again with another head: the line picked is dropped, the text is not.
        press(&mut rt, "real-refresh");
        assert!(rt.find("real-send").is_none());
        let newer = "fedcba9876543210";
        let mut moved = patch("src/a b.rs", Some(PATCH), None);
        moved.head = newer.into();
        answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
        answer(&mut rt, body(&moved));
        answer_talk(&mut rt, talk());
        press(&mut rt, "pick-p3");
        press(&mut rt, "real-send");
        let line = wire::NewLineComment {
            head: newer.into(),
            path: "src/a b.rs".into(),
            line: 4,
            start_line: None,
            side: wire::Side::Right,
            body: "here".into(),
        };
        assert_eq!(posts(&rt)[1], sent(wire::pull_line_comments("octo/repo", 7), &line));
        answer_post(&mut rt, 502, &refusal(wire::OUTCOME_UNKNOWN, "look"));
        press(&mut rt, "real-send");
        hit(&mut rt, "real-reload");
        answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
        answer(&mut rt, body(&moved));
        assert!(texts(&rt).contains("may or may not"), "its comments aren't read yet");
        answer_talk(&mut rt, talk());
        assert!(!texts(&rt).contains("may or may not") && posts(&rt).len() == 2 && typed(&rt) == ["here"]);
    }

    #[test]
    fn every_way_to_write_fits_every_size() {
        let long = "a-very-long-name-that-goes-on-".repeat(6);
        // Done to the state, not by presses: what is under the fold on a phone is measured all the same.
        let act = |rt: &mut Runtime<State>, what: &dyn Fn(&mut Real)| {
            rt.update(|s, _| what(s.real.as_mut().expect("the server's screens")));
            settle(rt);
        };
        let fill = |real: &mut Real| {
            for edit in real.act.drafts.values_mut() {
                edit.text = "a long line of words ".repeat(40) + &"x".repeat(200);
            }
        };
        for &size in SIZES {
            let fits = |rt: &Runtime<State>, what: &str| {
                let over = overflow(rt, size.0);
                assert!(over.is_empty(), "{what} at {size:?} reaches past the window:\n{}", over.join("\n"));
            };
            let mut rt = open_at(size, Page::Pull { repo: "octo/repo".into(), number: 7 });
            answer_session(&mut rt, Reply::Body(SIGNED_IN.replace("octocat", &long)));
            let mut heavy = open_detail();
            heavy.pull.base.branch = long.clone();
            answer(&mut rt, body(&heavy));
            fits(&rt, "a pull request");
            act(&mut rt, &fill);
            fits(&rt, "a comment being written");
            act(&mut rt, &|real| real.ask(true));
            assert!(rt.find("real-confirm").is_some());
            fits(&rt, "a merge being asked");
            act(&mut rt, &Real::confirmed);
            answer_post(&mut rt, 422, &refusal(wire::GITHUB_REFUSED, &long));
            fits(&rt, "a refusal");

            let mut rt = open_at(size, diff_page());
            answer_session(&mut rt, Reply::Body(SIGNED_IN.into()));
            answer(&mut rt, body(&patch("src/a b.rs", Some(PATCH), None)));
            answer_talk(&mut rt, body(&wire::Conversation::default()));
            act(&mut rt, &|real| real.comment_on(4, wire::Side::Right));
            act(&mut rt, &fill);
            assert!(rt.find("real-send").is_some());
            fits(&rt, "a line comment");
        }
    }
}

/// An app whose account answered `body`, as `GET /api/account` does.
fn signed_in(body: &str) -> Runtime<State> {
    let mut rt = runtime();
    rt.update(|s, _| {
        s.account = account::Account::default();
        s.open_account(None);
    });
    account_says(&mut rt, real::Reply::Body(body.to_owned()));
    rt
}

/// The answer to the last request sent for the account.
fn account_says(rt: &mut Runtime<State>, reply: real::Reply) {
    rt.update(move |s, tx| {
        let number = s.account.requests.len() as u64;
        s.account.inbox.lock().expect("inbox").push((number, reply));
        s.take_account(tx);
    });
    settle(rt);
}

fn posted(status: u16) -> real::Reply {
    real::Reply::Posted { status, body: String::new(), wait: None }
}

/// The word is the account's: read as the app opens, and sent when it is switched, the last one last.
#[test]
fn the_word_is_kept_on_the_account() {
    use mek_ux::term::Term;
    let mut rt = signed_in(r#"{"term": "pull-request"}"#);
    assert_eq!((rt.state.term, rt.state.welcome), (Some(Term::PullRequest), false));
    assert_eq!(rt.state.account.requests, [("/api/account".to_owned(), None)], "reading it sends nothing back");
    rt.update(|s, _| {
        s.switch_term();
        s.switch_term();
        s.switch_term();
    });
    let sent = |rt: &Runtime<State>| rt.state.account.requests.last().cloned().expect("a request");
    let change = ("/api/account/term".to_owned(), Some(r#"{"term":"change-request"}"#.to_owned()));
    assert_eq!((rt.state.account.requests.len(), sent(&rt)), (2, change), "one at a time");
    rt.update(|s, _| s.switch_term());
    account_says(&mut rt, posted(204));
    assert_eq!(sent(&rt).1.as_deref(), Some(r#"{"term":"pull-request"}"#), "the last one picked follows");
    account_says(&mut rt, posted(503));
    assert_eq!(rt.state.account.requests.len(), 3, "not sent again by itself");
    assert!(rt.state.toast.as_deref().is_some_and(|t| t.contains("only this window")), "{:?}", rt.state.toast);
}

/// An account with no word yet is asked, over the screen its person opened, and the answer is kept.
#[test]
fn an_account_without_a_word_is_asked_once() {
    use mek_ux::term::Term;
    let mut rt = runtime();
    open(&mut rt, "queue");
    rt.update(|s, _| {
        s.account = account::Account::default();
        s.open_account(None);
    });
    account_says(&mut rt, real::Reply::Body(r#"{"term": null}"#.to_owned()));
    assert!(rt.find("welcome").is_some());
    rt.click("welcome-pull-request");
    settle(&mut rt);
    assert_eq!((rt.state.term, rt.state.welcome, rt.state.chunk()), (Some(Term::PullRequest), false, "queue"));
    assert_eq!(rt.state.account.requests.last().and_then(|r| r.1.as_deref()), Some(r#"{"term":"pull-request"}"#));
}

/// Signed out, or with accounts off, nothing is sent: the word and the window stay here.
#[test]
fn signed_out_nothing_is_sent() {
    for reply in [real::Reply::SignedOut, real::Reply::answered(404, String::new())] {
        let mut rt = runtime();
        rt.update(|s, _| {
            s.account = account::Account::default();
            s.open_account(None);
        });
        account_says(&mut rt, reply);
        rt.update(|s, tx| {
            s.switch_term();
            s.go_chunk("queue", tx);
            s.keep_window();
            perform(s, "inbox.resume", tx);
        });
        assert_eq!(rt.state.account.requests.len(), 1);
        assert!(!rt.state.welcome);
    }
}

/// The window is kept when it changed since it opened or was last kept, and only then.
#[test]
fn a_hidden_window_is_kept_when_it_changed() {
    let mut rt = signed_in(r#"{"term": "pull-request"}"#);
    rt.update(|s, _| s.keep_window());
    assert_eq!(rt.state.account.requests.len(), 1, "as it was opened");
    open(&mut rt, "queue");
    rt.update(|s, _| {
        s.keep_window();
        s.keep_window();
    });
    let (path, body) = rt.state.account.requests.last().cloned().expect("a request");
    assert_eq!((rt.state.account.requests.len(), path.as_str()), (2, "/api/account/app-sessions/w-1"), "once");
    let body: mek_ux::wire::Window = serde_json::from_str(&body.expect("a body")).expect("a window");
    assert_eq!((body.client.as_str(), body.session), ("web", session::session_of(&rt.state).encode()));
    account_says(&mut rt, posted(503));
    rt.update(|s, _| s.keep_window());
    assert_eq!(rt.state.account.requests.len(), 3, "not kept: sent when the page is next hidden");
    account_says(&mut rt, posted(200));
    rt.update(|s, _| s.keep_window());
    assert_eq!(rt.state.account.requests.len(), 3, "kept as it is");
}

/// Another device's window opens here: the last one by "Resume", any by "Your sessions".
#[test]
fn a_kept_window_opens_on_another_device() {
    let mut rt = signed_in(r#"{"term": "pull-request"}"#);
    let kept = |id: &str, session: String| mek_ux::wire::KeptWindow { id: id.into(), client: "web".into(), updated_at: 0, session };
    let list = mek_ux::wire::Windows {
        sessions: vec![
            kept("w-9", "mek-session 99\n".to_owned()),
            kept("w-3", session::session_of(&rt.state).encode()),
            kept("w-2", mek_ux::session::Session::single("/northwind/ledger/changes/9").encode()),
        ],
    };
    let list = real::Reply::Body(serde_json::to_string(&list).expect("json"));
    rt.update(|s, tx| {
        perform(s, "inbox.resume", tx);
    });
    assert_eq!(rt.state.account.requests.last().map(|r| r.0.as_str()), Some("/api/account/app-sessions"));
    account_says(&mut rt, list.clone());
    assert_eq!((rt.state.chunk(), rt.state.number), ("change", 9), "the newest that isn't this window as it is");

    open(&mut rt, "queue");
    rt.update(|s, tx| {
        perform(s, "inbox.sessions", tx);
    });
    account_says(&mut rt, list);
    assert_eq!(rt.state.sheet, Some(Sheet::Sessions));
    assert!(rt.find("session-1").is_some() && rt.find("session-2").is_none(), "one a later version kept isn't offered");
    rt.click("session-1");
    settle(&mut rt);
    assert_eq!((rt.state.chunk(), rt.state.sheet), ("change", None));
}
