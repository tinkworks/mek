//! Changes: yours and your agents', everywhere (your scope) or in one repository, grouped by what
//! each waits on (`mek_ux::change::Waits`): you first, then checks, then agents, then the ones
//! ready to land. Each row says why in one line; landed ones fold. Opening a change goes to its tabs.

use mek_ux::Scope;
use mek_ux::change::Waits;
use rune::{Cx, El, Tx, col, row};

use crate::State;
use crate::activity::Status;
use crate::surfaces::Surface;
use crate::ui::{self, Pal, t};

pub(crate) fn module() -> Surface {
    Surface { chunk: "changes", render }
}

/// A change, as the list shows it: open, or landed or closed lately.
struct Change {
    number: u32,
    repo: &'static str,
    title: &'static str,
    by: &'static str,
    waits: Waits,
    /// Why it waits there, in one line.
    why: &'static str,
}

const fn c(number: u32, repo: &'static str, title: &'static str, by: &'static str, waits: Waits, why: &'static str) -> Change {
    Change { number, repo, title, by, waits, why }
}

/// In the list's order: by group, then as they came.
const CHANGES: &[Change] = &[
    c(412, "ledger", "Prorate invoices on plan change", "waaagh-impl", Waits::You, "Approve 3 billing hunks; one blocking finding open"),
    c(415, "ledger", "Drop rule billing-paths", "waaagh-impl", Waits::You, "Removes a review rule: a person must agree"),
    c(77, "gateway", "Revert one hunk of #409", "waaagh-fix", Waits::Checks, "4 of 9 checks running, 5 reused"),
    c(418, "ledger", "Upgrade fastparse-x", "waaagh-ops", Waits::Agent, "waaagh-ops is updating the lock file"),
    c(88, "gateway", "Retry budget per tenant", "Sam Rivera", Waits::Ready, "Green and approved; lands when main is green"),
    c(31, "site", "Pricing page copy", "Lee Park", Waits::Settled, "Merged"),
    c(414, "ledger", "Paginate invoice listing", "waaagh-impl", Waits::Settled, "Merged"),
];

/// When a landed change merged, in minutes before now.
fn merged(c: &Change) -> Option<i64> {
    match c.number {
        31 => Some(1_320),
        414 => Some(2_880),
        _ => None,
    }
}

fn mine(s: &State) -> Vec<&'static Change> {
    let view = s.saved();
    let waits = view.and_then(|v| v.arg("waits"));
    let by = view.and_then(|v| v.arg("by"));
    CHANGES
        .iter()
        .filter(|c| s.level() != Scope::Repo || c.repo == s.repo())
        .filter(|c| waits.is_none_or(|w| c.waits.word() == w))
        .filter(|c| by.is_none_or(|b| (b == "agent") == c.by.starts_with("waaagh")))
        .collect()
}

/// The status dot a group shows: the same colors as everywhere else.
fn dot(w: Waits) -> Status {
    match w {
        Waits::You => Status::Blocked,
        Waits::Checks | Waits::Agent => Status::Working,
        Waits::Ready => Status::Idle,
        Waits::Settled => Status::Done,
    }
}

fn detail(s: &State, c: &Change, p: &Pal) -> El {
    col()
        .key("change-detail")
        .w_full()
        .gap(ui::sp::X3)
        .child(t(format!("#{} {}", c.number, c.title), ui::strong(), p.ink))
        .child(ui::status_word(dot(c.waits), p))
        .child(match merged(c) {
            Some(m) => ui::kv_when(c.why, ui::ago_min(m), "", p),
            None => ui::para(c.why, p.ink),
        })
        .child(ui::kv("Where it stands", c.waits.title(), p))
        .child(ui::kv("Repository", s.org.path(c.repo), p))
        .child(ui::kv("By", c.by, p))
}

/// Opens change `i` of the list: its tabs, in its repository.
fn open(s: &mut State, i: usize, tx: &mut Tx) {
    let Some(&&Change { number, repo, .. }) = mine(s).get(i) else { return };
    s.repo = repo.into();
    s.go_change(number, tx);
}

/// The fold key of a group's rows past the first ones.
const fn fold_key(w: Waits) -> &'static str {
    match w {
        Waits::You => "changes-more-you",
        Waits::Checks => "changes-more-checks",
        Waits::Agent => "changes-more-agent",
        Waits::Ready => "changes-more-ready",
        Waits::Settled => "changes-landed",
    }
}

/// Rows a group shows before its fold. With room for every open change, each group shows whole;
/// where they don't fit, what waits on you shows whole and the rest show one each. The landed ones
/// are always one fold line: they need nothing from you.
fn first_rows(w: Waits, roomy: bool, len: usize) -> usize {
    match w {
        Waits::Settled => 0,
        _ if roomy => len,
        Waits::You => ui::FIRST_CHOICES,
        _ => 1,
    }
}

/// Why a group's rows wait behind its fold.
const fn fold_why(w: Waits) -> &'static str {
    match w {
        Waits::Settled => "Landed or closed lately; nothing waits on you.",
        _ => "The window is short: the first one shows, the rest wait here.",
    }
}

fn change_row(i: usize, c: &Change, sel: usize, p: &Pal) -> El {
    let line = row()
        .w_full()
        .min_h(ui::hit(44.0))
        .py(ui::sp::X1)
        .gap(ui::sp::X3)
        .center_y()
        .child(row().w(16.0).justify_center().child(ui::status(dot(c.waits), p)))
        .child(col().grow(1.0).shrink().min_w(0.0).child(t(format!("#{} {}", c.number, c.title), ui::body(), p.ink)).child(
            match merged(c) {
                Some(m) => ui::with_when(format!("{} · {}", c.repo, c.why), ui::ago_min(m), ui::small(), p.muted, p),
                None => t(format!("{} · {}", c.repo, c.why), ui::small(), p.muted),
            },
        ));
    ui::link_row(format!("changes-list-{i}"), i, i == sel, p, line)
        .label(format!("#{} {}", c.number, c.title))
        .help(format!("by {}", c.by))
        .on_press(move |s: &mut State, tx: &mut Tx| open(s, i, tx))
}

#[inline(never)]
fn render(s: &State, cx: &mut Cx<State>) -> El {
    let p = ui::pal(s.dark(cx));
    let list = mine(s);
    let needs = list.iter().filter(|c| c.waits == Waits::You).count();
    let term = s.term();
    let line = match needs {
        0 => format!("No {} waits on you.", term.one()),
        1 => format!("1 {} waits on you.", term.one()),
        n => format!("{n} {} wait on you.", term.many()),
    };
    let sel = s.selected().min(list.len().saturating_sub(1));
    let open_n = list.iter().filter(|c| c.waits != Waits::Settled).count();
    let roomy = open_n <= ui::budget(open_n);
    let mut rows = col().key("changes-list").role("list").w_full().gap(ui::sp::X3);
    for &w in Waits::ALL {
        let group: Vec<(usize, &Change)> = list.iter().enumerate().filter(|(_, c)| c.waits == w).map(|(i, c)| (i, *c)).collect();
        if group.is_empty() {
            continue;
        }
        let first = first_rows(w, roomy, group.len()).min(group.len());
        let open = s.is_open(fold_key(w));
        // The landed ones are one fold line, with no heading over it.
        let mut sec = if first == 0 {
            col().key(format!("changes-{}", w.word())).w_full()
        } else {
            ui::section(&format!("changes-{}", w.word()), &format!("{} · {}", w.title(), group.len()), &p)
        };
        for &(i, c) in group.iter().take(if open { group.len() } else { first }) {
            sec = sec.child(change_row(i, c, sel, &p));
        }
        if group.len() > first {
            let text = if first == 0 { format!("{} · {}", w.title(), group.len()) } else { crate::fold::more_line(group.len() - first) };
            sec = sec.child(ui::fold_line(fold_key(w), text, fold_why(w), open, &p));
        }
        rows = rows.child(sec);
    }
    let side = list.get(sel).map_or(col(), |c| detail(s, c, &p));
    col().key("changes").w_full().h_full().gap(ui::sp::X4).child(ui::head(s, ui::say("Changes"), "", "changes", &p)).child(ui::ask_q(
        s,
        "changes",
        Some(if needs > 0 { crate::choices::waiting(&line) } else { crate::choices::statement(&line, false) }),
        ui::saved_line(s, ("pr", "list"), &p),
        || ui::split(s, "changes-body", rows, side, 380.0, 480.0, false, &p),
        &p,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_listed_in_their_groups_order() {
        assert!(CHANGES.windows(2).all(|w| w[0].waits <= w[1].waits), "the list's order is the groups'");
        assert!(CHANGES.iter().all(|c| !c.why.is_empty()), "every change says why it waits");
    }
}
