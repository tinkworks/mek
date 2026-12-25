//! Settings: kept on mek's server, every change audited, each value with where it came from.
//! Access: roles for people and grants for agents, checked by Cedar, with exactly what each can
//! do and which grant allows it. Removal is never instant: archived, exported, then purged.

use rune::{Cx, El, col};

use crate::State;
use crate::surfaces::Surface;
use crate::ui::{self, Pal, t};
use mek_ux::Scope;

pub(crate) fn module() -> Surface {
    Surface { chunk: "settings", render }
}

/// Who last set a value, from the audit log: the key, the level it was set on (as
/// `From::label` names it), and who. Shown only for the level a value comes from.
const SET_BY: &[(&str, &str, &str)] = &[
    ("billing.limit", "org", "Ana Lima · 2026-11-28 · audit #298"),
    ("changes.stale_after", "org", "Sam Rivera · 2026-12-02 · audit #312"),
    ("review.required", "payments/", "Sam Rivera · 2026-12-02 · audit #311"),
];

/// Who set `key` on the level `from`, if the audit log names it.
fn set_by(key: &str, from: &crate::org::From) -> Option<&'static str> {
    let level = from.label();
    SET_BY.iter().find(|(k, l, _)| *k == key && *l == level).map(|(_, _, b)| *b)
}

/// One setting as this repository gets it: the value, and where it comes from. A value set on
/// the org or a directory is inherited, and says so.
fn setting(s: &State, key: &'static str, p: &Pal) -> El {
    use crate::org::From;
    let got = match s.level() {
        Scope::Org => s.org.rules.iter().find(|(k, _)| *k == key).map(|(_, v)| (*v, From::Org)),
        Scope::Dir => s.org.resolve_dir(s.dir(), key),
        _ => s.org.resolve(s.repo(), key),
    };
    let (value, from) = got.unwrap_or(("unset", From::Org));
    let here = match (&from, s.level()) {
        (From::Org, Scope::Org) | (From::Repo, _) => true,
        (From::Dir(d), Scope::Dir) => d.rsplit('/').next() == Some(s.dir()),
        _ => false,
    };
    let source = if here { "set here".to_string() } else { format!("from {}", from.label()) };
    let by = set_by(key, &from).map_or(String::new(), |b| format!(" · {b}"));
    ui::cells(&[
        (0.0, t(key, ui::body(), p.ink)),
        (130.0, t(value, ui::small(), p.ink)),
        (110.0, t(source.clone(), ui::small(), if here { p.accent } else { p.muted })),
    ])
    .key(format!("setting-{key}"))
    .label(format!("{key}: {value}, {source}"))
    .help(format!("{}{by}", if here { "Set at this scope" } else { "Inherited" }))
}

/// A setting this repository gets otherwise than the org's default: the key, its value here,
/// where that is set, and the value it replaces one level up, with its level. A level that sets
/// the org's own value differs from nothing. Set on the repository first.
fn differs(s: &State) -> Vec<Differs> {
    use crate::org::From;
    let mut out: Vec<_> = crate::org::KEYS
        .iter()
        .filter_map(|k| {
            let layers = s.org.layers(s.repo(), k);
            let (value, from) = layers.last().cloned()?;
            let org = layers.first().filter(|l| l.1 == From::Org).map_or("unset", |l| l.0);
            if from == From::Org || value == org {
                return None;
            }
            let was = layers
                .len()
                .checked_sub(2)
                .and_then(|i| layers.get(i))
                .map_or("unset".to_string(), |l| format!("{} from {}", l.0, l.1.label()));
            Some((*k, value, from, was))
        })
        .collect();
    out.sort_by_key(|d| d.2 != From::Repo);
    out
}

/// Where a differing value is set, in the words of its row: "set on ledger", "from payments/".
fn set_on(s: &State, from: &crate::org::From) -> String {
    match from {
        crate::org::From::Repo => format!("set on {}", s.repo()),
        other => format!("from {}", other.label()),
    }
}

/// What differs here: each setting in words, where it is set, and what it replaces.
fn differ_rows(s: &State, list: &[Differs], p: &Pal) -> El {
    let mut c = col().key("settings-differ").w_full().gap(ui::sp::X1).child(ui::section("settings-differ-head", "What differs here", p));
    let sel = picked(s, list);
    let shown = ui::budget(list.len());
    let open = s.is_open("fold-differ");
    for (i, (key, value, from, was)) in list.iter().enumerate() {
        if i == shown {
            c = c.child(ui::fold_line(
                "fold-differ",
                crate::fold::more_line(list.len() - shown),
                "Each replaces the org's default.",
                open,
                p,
            ));
            if !open {
                break;
            }
        }
        let words = mek_ux::rules::phrase(key, value);
        let on = set_on(s, from);
        let here = *from == crate::org::From::Repo;
        c = c.child(
            ui::select_row(
                format!("differ-{key}"),
                i,
                sel == i,
                p,
                ui::cells(&[
                    (0.0, t(words.clone(), ui::body(), p.ink)),
                    (120.0, t(on.clone(), ui::small(), if here { p.accent } else { p.muted })),
                ]),
            )
            .label(format!("{words}, {on}, replaces {was}")),
        );
    }
    c
}

/// The selected differing setting, exactly: its key, value, where it is set, what it replaces
/// and who set it.
fn differ_detail(s: &State, list: &[Differs], p: &Pal) -> Option<El> {
    let (key, value, from, was) = list.get(picked(s, list))?;
    let mut rows =
        vec![("Setting", (*key).to_string()), ("Value", (*value).to_string()), ("Set", set_on(s, from)), ("Replaces", was.clone())];
    if let Some(by) = set_by(key, from) {
        rows.push(("Set by", by.to_string()));
    }
    Some(ui::facts("this setting", &rows, p).key("settings-differ-detail"))
}

/// One difference: key, value here, where it is set, what it replaces ("1 person from org").
type Differs = (&'static str, &'static str, crate::org::From, String);

/// The selected difference, the first where the selection is past the list (it is kept per
/// surface, not per repository): the row and the side always agree.
fn picked(s: &State, list: &[Differs]) -> usize {
    if s.selected() < list.len() { s.selected() } else { 0 }
}

/// The settings' groups, the same at every scope; each names the keys it holds.
pub(crate) const GROUPS: &[(&str, &[&str])] = &[
    ("General", &[]),
    ("Access", &[]),
    ("Policies", &["review.required", "ci.required_checks", "review.self_approve_wait", "ci.flaky_retry", "changes.stale_after"]),
    ("Limits", &["billing.limit", "ci.machine"]),
    ("Integrations", &[]),
];

/// The fold of each group past the first, in `GROUPS` order.
const GROUP_FOLDS: &[&str] = &["settings-fold-0", "settings-fold-1", "settings-fold-2", "settings-fold-3", "settings-fold-4"];

/// Policies open first: what most often changes.
pub(crate) const FIRST_GROUP: usize = crate::surfaces::SETTINGS_FIRST_GROUP;

/// Who, role or grant, what it allows, through which rule.
const ACCESS: &[(&str, &str, &str, &str)] = &[
    ("Sam Rivera", "admin (tenant)", "everything on northwind", "role admin"),
    ("Ana Lima", "maintain + billing", "merge, settings, raise limits", "role maintain on ledger; role billing on tenant"),
    (
        "waaagh-impl",
        "grant g-17 for Sam Rivera",
        "push, open changes, claim issues on ledger",
        "grant g-17: repo ledger, actions pr.*, issue.claim",
    ),
    ("waaagh-fix", "grant g-21 for Ana Lima", "push, open changes on ledger and gateway", "grant g-21"),
    (
        "waaagh-ops",
        "grant g-ops-3 for Sam Rivera",
        "alerts, billing request (never raise)",
        "grant g-ops-3: alert.delegate, billing.request",
    ),
    ("review-bot", "grant g-22 for Sam Rivera", "comment, findings", "grant g-22: review.comment"),
];

/// The audit log: when (minutes before now), who, what.
const AUDIT: &[(i64, &str, &str)] = &[
    (18, "Ana Lima", "claimed billing/ in #412"),
    (21_522, "Sam Rivera", "changes.stale_after 7 days → 5 days"),
    (21_522, "Sam Rivera", "review.partial_approval counts toward the whole → lands the part"),
    (27_282, "Ana Lima", "billing.limit $15.00 → $25.00"),
];

fn access(p: &Pal) -> El {
    let mut c = col().key("access").w_full().gap(ui::sp::X1);
    for (who, role, can, rule) in ACCESS {
        let agent = !who.contains(' ');
        c = c.child(
            ui::cells(&[(0.0, t(*who, ui::body(), if agent { p.agent } else { p.ink })), (160.0, t(*role, ui::small(), p.muted))])
                .help(format!("{can} · {rule}")),
        );
    }
    c
}

/// One group's values; `fold` keys its "N more" line, one per group.
fn values(s: &State, keys: &[&'static str], fold: &'static str, p: &Pal) -> El {
    // A repository's differences lead the page on their own; its groups hold the rest.
    let differ: Vec<&str> = if s.level() == Scope::Repo { differs(s).iter().map(|d| d.0).collect() } else { Vec::new() };
    let mut keys: Vec<&'static str> = keys.iter().copied().filter(|k| !differ.contains(k)).collect();
    // Values set closest lead; inherited ones follow.
    keys.sort_by_key(|k| match s.org.resolve(s.repo(), k).map(|x| x.1) {
        Some(crate::org::From::Repo) => 0,
        Some(crate::org::From::Dir(_)) => 1,
        _ => 2,
    });
    let mut list = col().key(format!("{fold}-list")).w_full().gap(ui::sp::X1);
    let open = s.is_open(fold);
    let shown = ui::budget(keys.len());
    for k in keys.iter().take(shown) {
        list = list.child(setting(s, k, p));
    }
    if keys.len() > shown {
        list = list.child(ui::fold_line(fold, crate::fold::more_line(keys.len() - shown), "Hover one for where it comes from.", open, p));
        if open {
            for k in keys.iter().skip(shown) {
                list = list.child(setting(s, k, p));
            }
        }
    }
    list
}

fn general(s: &State, p: &Pal) -> El {
    match s.level() {
        Scope::Repo => ui::facts(
            "installed and kept",
            &[
                ("Installed", "2026-11-03 through the GitHub App".into()),
                ("Pipeline", "suggested from ci.yml, then edited".into()),
                ("If removed", "archived read-only for 30 days, with a full export".into()),
                ("After 30 days", "mek purges its data and says so".into()),
            ],
            p,
        ),
        Scope::Dir => ui::facts(
            "this directory",
            &[("Path", format!("{} / {}", s.org.name, s.dir())), ("Repositories", s.org.repos_in(s.dir()).join(", "))],
            p,
        ),
        _ => ui::facts(
            "this organization",
            &[
                ("Name", s.org.name.into()),
                ("Directories", if s.org.has_dirs() { s.org.dirs().collect::<Vec<_>>().join(", ") } else { "none".into() }),
                ("New members start on", nav_line(s.org)),
            ],
            p,
        ),
    }
}

/// The org's `nav` setting, as a line: the preset, and what it pins.
fn nav_line(org: &crate::org::Org) -> String {
    let pins = org.pins();
    let title = mek_ux::nav::PRESETS.iter().find(|p| Some(p.id) == pins.preset_id()).map_or("", |p| p.title);
    match pins.list() {
        Some(list) => format!("{title}: {}", list.iter().map(|c| mek_ux::nav::title(c)).collect::<Vec<_>>().join(", ")),
        None => format!("{title}: every tab"),
    }
}

fn integrations(p: &Pal) -> El {
    ui::facts(
        "connected",
        &[("GitHub App", "installed on every repository".into()), ("Fly Machines", "runs jobs; limits $635 a month in all, set in MEK_MACHINE_BUDGETS".into())],
        p,
    )
}

#[inline(never)]
fn render(s: &State, cx: &mut Cx<State>) -> El {
    let p = ui::pal(s.dark(cx));
    // Every group is a section of the one page, Policies first: no second row of tabs (owner,
    // 2026-12-17: the app has one tab list).
    // The first is open; the others fold to their name where the window is short of room
    // (`ui::more`), so a phone shows one group before a fold.
    let order = std::iter::once(FIRST_GROUP).chain((0..GROUPS.len()).filter(|g| *g != FIRST_GROUP));
    let differ = if s.level() == Scope::Repo { differs(s) } else { Vec::new() };
    let mut main = col().key("settings-groups").w_full().gap(ui::sp::X4);
    if !differ.is_empty() {
        main = main.child(differ_rows(s, &differ, &p));
    }
    for (n, g) in order.enumerate() {
        let (name, keys) = GROUPS[g];
        let content = || match name {
            "General" => general(s, &p),
            "Access" => access(&p),
            "Integrations" => integrations(&p),
            "Policies" => values(s, keys, "fold-settings", &p),
            _ => values(s, keys, "fold-limits", &p),
        };
        let group = col().key(format!("settings-group-{g}")).w_full();
        main = main.child(if n == 0 {
            group.child(ui::section(&format!("settings-head-{g}"), name, &p).child(content()))
        } else {
            group.child(ui::more(s, GROUP_FOLDS[g], name, content, &p))
        });
    }
    let mut audit = col().key("audit").w_full().gap(ui::sp::X1);
    if let Some(d) = differ_detail(s, &differ, &p) {
        audit = audit.child(d);
    }
    audit = audit.child(ui::section("audit-head", "Recent changes", &p));
    let open = s.is_open("fold-audit");
    for (n, (when, who, what)) in AUDIT.iter().enumerate() {
        if n == ui::budget(AUDIT.len()) {
            audit = audit.child(ui::fold_line(
                "fold-audit",
                crate::fold::more_line(AUDIT.len() - n),
                "Older. The log keeps every change.",
                open,
                &p,
            ));
            if !open {
                break;
            }
        }
        audit = audit.child(ui::cells(&[
            (0.0, t(*what, ui::body(), p.ink)),
            (90.0, t(*who, ui::small(), p.muted)),
            (80.0, ui::when(ui::ago_min(*when), &p)),
        ]));
    }
    let at = match s.level() {
        Scope::Org => s.org.name.to_string(),
        Scope::Dir => format!("{}/", s.dir()),
        _ => s.repo().to_string(),
    };
    let inherited =
        GROUPS[FIRST_GROUP].1.iter().filter(|k| !matches!(s.org.resolve(s.repo(), k).map(|x| x.1), Some(crate::org::From::Repo))).count();
    let line = match s.level() {
        Scope::Org => format!("{} sets {} defaults.", s.org.name, s.org.rules.len()),
        Scope::Repo => {
            let here = differ.iter().filter(|d| d.2 == crate::org::From::Repo).count();
            mek_ux::rules::differ_line(s.org.name, s.repo(), differ.len(), here)
        }
        _ => format!("{inherited} policies are inherited here."),
    };
    col().key("settings").w_full().h_full().gap(ui::sp::X4).child(ui::head(s, "Settings", &at, "settings", &p)).child(ui::ask_q(
        s,
        "settings",
        Some(crate::choices::statement(&line, false)),
        None,
        || ui::split(s, "settings-body", main, audit, 420.0, 520.0, false, &p),
        &p,
    ))
}
