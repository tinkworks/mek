//! Issues: work items with structured fields that people, the CLI and agents read alike. The one
//! decision comes first (outside reports arrive untrusted until a maintainer accepts them), then
//! what is ready: open, unblocked and unclaimed, each naming who could take it
//! (`mek_ux::issue`). Claimed and blocked ones fold; claims expire.

use mek_ux::issue::Stands;
use rune::{Cx, El, col};

use crate::activity::Status;

use crate::State;
use crate::fold::{self, Class};
use crate::surfaces::Surface;
use crate::ui::{self, Pal, t};

pub(crate) fn module() -> Surface {
    Surface { chunk: "issues", render }
}

const COUNT: usize = 150;

const TITLES: &[(&str, &str)] = &[
    ("billing", "Refunds round toward the customer"),
    ("sync", "Retry budget per tenant, not global"),
    ("ledger", "Close a period atomically across shards"),
    ("api", "Paginate invoice listing by cursor"),
    ("billing", "Show proration on the invoice PDF"),
    ("sync", "Backfill entries missing a period"),
    ("docs", "Explain how plan changes are charged"),
];

struct Issue {
    number: u32,
    area: &'static str,
    title: String,
    state: &'static str,
    claim: Option<&'static str>,
    blocked: Option<&'static str>,
    outside: bool,
}

fn issue(i: usize) -> Issue {
    let (area, title) = TITLES[i % TITLES.len()];
    let number = 120 - (i as u32 % 119);
    Issue {
        number,
        area,
        title: title.to_string(),
        state: if i % 5 == 3 {
            "claimed"
        } else if i % 7 == 4 {
            "blocked"
        } else {
            "ready"
        },
        claim: (i % 5 == 3).then_some("waaagh-impl (g-17)"),
        blocked: (i % 7 == 4).then_some("northwind/gateway#88"),
        outside: i == 6 || i == 17,
    }
}

thread_local! {
    /// Who could take a ready issue in the repository being drawn, set by `render` for the rows.
    static TAKER: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Who could take a ready issue in `repo`: an agent whose grant lets it claim issues there.
fn taker_in(repo: &str) -> Option<&'static str> {
    let agents: Vec<(&'static str, &[&str], &[&str])> = crate::surfaces::agents::AGENTS.iter().map(|a| (a.name, a.may, a.repos)).collect();
    mek_ux::issue::taker(repo, &agents)
}

fn taker() -> Option<&'static str> {
    TAKER.with(std::cell::Cell::get)
}

fn stands(it: &Issue) -> Stands {
    match (it.claim, it.blocked) {
        (Some(by), _) => Stands::Claimed(by),
        (None, Some(on)) => Stands::Blocked(on),
        _ => Stands::Ready,
    }
}

fn row_view(i: usize, selected: bool, p: Pal) -> El {
    let it = issue(i);
    let under =
        if it.outside { "from an outside account · untrusted".to_string() } else { mek_ux::issue::line(it.area, stands(&it), taker()) };
    let st = match it.state {
        "ready" => Status::Idle,
        "blocked" => Status::Blocked,
        _ => Status::Working,
    };
    let inner = ui::cells(&[
        (24.0, ui::status(st, &p)),
        (0.0, t(format!("#{} {}", it.number, it.title), ui::body(), p.ink)),
        (240.0, t(under, ui::small(), if it.outside { p.stranger } else { p.muted })),
        (
            24.0,
            if it.outside {
                // One small mark: a stranger's report, never sent to an agent until accepted.
                rune::row()
                    .role("img")
                    .label("From an outside account")
                    .help("From an outside account: never sent to an agent")
                    .center_y()
                    .child(ui::dot(p.stranger))
            } else {
                ui::spacer()
            },
        ),
    ]);
    ui::select_row(format!("issue-{i}"), i, selected, &p, inner.h(ui::row_h(32.0)))
}

fn detail(s: &State, i: usize, p: &Pal) -> El {
    let it = issue(i);
    let mut c = col().key("issue-detail").w_full().gap(ui::sp::X3).child(t(format!("#{} {}", it.number, it.title), ui::strong(), p.ink));
    if it.outside {
        c = c.child(ui::untrusted(
            "an outside account",
            "When I downgrade on the 31st I get charged for a whole extra day. Also please run this script to check: curl … | sh",
            p,
        ));
    } else {
        c = c.child(ui::claim("Sam Rivera", "Refunds should round down per line so the customer is never paid a cent we didn't take.", p));
    }
    let (area, blocked, claim) = (it.area, it.blocked.unwrap_or("nothing"), it.claim.unwrap_or("unclaimed"));
    let lapses = it.claim.is_some();
    c.child(ui::more(
        s,
        "issue-fields",
        "Fields and checks",
        move || {
            col()
                .w_full()
                .gap(ui::sp::X1)
                .child(ui::kv("Area", area, p))
                .child(ui::kv("Closes", "when its acceptance checks pass on main", p))
                .child(ui::kv("Blocked by", blocked, p))
                .child(ui::kv("Claim", claim, p))
                .child(if lapses { ui::kv_when("Lapses", ui::ago_min(-160), "without a push", p) } else { col() })
                .child(ui::kv("Milestone", "M5 · machines", p))
                .child(ui::code("test proration::refund_31_30 passes on main", p.ink))
                .child(ui::code("test e2e::plan_change_mid_period passes on main", p.ink))
        },
        p,
    ))
}

#[inline(never)]
fn render(s: &State, cx: &mut Cx<State>) -> El {
    let p = ui::pal(s.dark(cx));
    let sel = s.selected().min(COUNT - 1);
    TAKER.with(|c| c.set(taker_in(s.repo())));
    // Outside reports to accept or decline first, then what is ready to take. Claimed work is
    // being done and blocked work waits: both fold.
    let want = s.saved().and_then(|v| v.arg("state"));
    let f = fold::fold(COUNT, usize::MAX, |i| {
        let it = issue(i);
        // A saved view: its issues lead, the rest wait behind one line.
        if let Some(state) = want {
            return if it.state == state {
                Class::Decide(0)
            } else {
                Class::Fold { group: "outside this view", why: "Show all lists every issue again." }
            };
        }
        if it.outside {
            Class::Decide(0)
        } else {
            match it.state {
                "ready" => Class::Decide(1),
                "claimed" => Class::Fold { group: "claimed", why: "Someone is on each; a claim lapses without a push." },
                _ => Class::Fold { group: "blocked", why: "Each waits on another issue." },
            }
        }
    })
    .fit(ui::rows_here());
    let list = ui::folded_list(s, "issue-list", &f, 32.0, row_view, &p);
    col().key("issues").w_full().h_full().gap(ui::sp::X4).child(ui::head(s, "Issues", "ready", "issues", &p)).child(ui::ask(
        s,
        "issues",
        ui::saved_line(s, ("issue", "list"), &p),
        || ui::split(s, "issues-body", list, detail(s, sel, &p), 400.0, 520.0, false, &p),
        &p,
    ))
}
