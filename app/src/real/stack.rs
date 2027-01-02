//! The stack a pull request is in, from the server (`mek_ux::wire::PullStack`; docs/stacks.md): each layer with its
//! verdict and what its run reused, the top one first, then the button that lands them or what holds them back.
//! It is what `mek pr stack` reads, and the button does what `mek pr land` does.

use mek_ux::wire;
use rune::{El, Tx, col, row};

use super::{Page, Real, act, joined, note, open, short};
use crate::State;
use crate::activity::Status;
use crate::ui::{self, Pal, t};

/// The layers that land with pull request `number`: those up to it, bottom first.
pub(super) fn up_to(stack: &wire::PullStack, number: u64) -> &[wire::StackLayer] {
    let end = stack.layers.iter().position(|layer| layer.number == number).map_or(0, |at| at + 1);
    stack.layers.get(..end).unwrap_or_default()
}

/// Whether every layer up to `number` may land.
pub(super) fn may_land(stack: &wire::PullStack, number: u64) -> bool {
    let layers = up_to(stack, number);
    stack.hold.is_none() && !layers.is_empty() && layers.iter().all(|layer| layer.hold.is_none())
}

/// The layers by number, as in "gh-410, gh-412 and gh-415".
pub(super) fn named(numbers: impl IntoIterator<Item = u64>) -> String {
    let all: Vec<String> = numbers.into_iter().map(|n| format!("gh-{n}")).collect();
    match all.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [most @ .., last] => format!("{} and {last}", most.join(", ")),
    }
}

fn reused(layer: &wire::StackLayer) -> Option<String> {
    let jobs = if layer.jobs == 1 { "job" } else { "jobs" };
    (layer.reused > 0).then(|| format!("{} of {} {jobs} reused", layer.reused, layer.jobs))
}

/// One layer: a link to its pull request, unless it is the one the screen is of.
fn layer(repo: &str, one: &wire::StackLayer, me: bool, p: &Pal) -> El {
    let (status, said) = match one.verdict.as_str() {
        "green" => (Status::Done, "green"),
        "red" => (Status::Error, "red"),
        "pending" => (Status::Working, "pending"),
        _ => (Status::Idle, "no checks"),
    };
    let name = format!("gh-{} {}", one.number, one.title);
    let line = joined([Some(said.to_owned()), reused(one), Some(format!("head {}", short(&one.head))), Some(format!("on {}", one.base))]);
    let held = one.hold.as_ref().map(|why| format!("Held: {why}."));
    let mut r = row()
        .key(format!("stack-{}", one.number))
        .label(joined([Some(name.clone()), Some(line.clone()), held.clone()]))
        .w_full()
        .min_h(ui::hit(44.0))
        .py(ui::sp::X1)
        .px(ui::sp::X2)
        .gap(ui::sp::X3)
        .center_y()
        .radius(ui::RADIUS);
    if me {
        r = r.fill(p.sel);
    } else {
        let to = Page::Pull { repo: repo.to_owned(), number: one.number };
        r = r.role("link").focusable(true).hover(p.ink.alpha(0.05)).on_press(move |s: &mut State, tx: &mut Tx| open(s, to.clone(), tx));
    }
    let mut lines = col().grow(1.0).shrink().min_w(0.0).child(t(name, ui::strong(), p.ink)).child(t(line, ui::small(), p.muted));
    if let Some(held) = held {
        lines = lines.child(ui::para(held, p.ink));
    }
    r.child(row().w(16.0).justify_center().child(ui::status(status, p))).child(lines)
}

pub(super) fn one(real: &Real, repo: &str, number: u64, stack: &wire::PullStack, p: &Pal) -> El {
    let mut c = col().key("real-stack").w_full().gap(ui::sp::X1);
    if let Some(hold) = &stack.hold {
        c = c.child(note("real-stack-hold", format!("Nothing to land: {hold}."), p));
    }
    if stack.forks_above {
        c = c.child(note("real-stack-forks", "More than one pull request is on the top one's branch: mek stopped there.", p));
    }
    for one in stack.layers.iter().rev() {
        c = c.child(layer(repo, one, one.number == number, p));
    }
    if !stack.layers.is_empty() {
        c = c.child(note("real-stack-into", format!("They land on {}, the lowest first.", stack.into), p));
        for unknown in &stack.unknown {
            c = c.child(note("real-stack-unknown", format!("mek can't read {unknown}: what they say isn't shown here."), p));
        }
        if may_land(stack, number) {
            c = c.child(t(format!("mek pr land gh-{number}"), ui::mono(), p.muted).key("real-land-command"));
        } else {
            let held = named(up_to(stack, number).iter().filter(|l| l.hold.is_some()).map(|l| l.number));
            c = c.child(note("real-land-held", format!("Up to gh-{number} they land all at once or not at all. Held: {held}."), p));
        }
    }
    c.children(act::land(real, repo, number, stack, p))
}
