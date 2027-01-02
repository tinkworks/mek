//! A stack of pull requests, and landing it in one go (docs/stacks.md).
//!
//! Landing is decided before anything changes, by [`plan`], a pure function of the stack and each layer's verdict:
//! every layer up to the one asked for, bottom first, or none. A layer may land when its checks are green against
//! the checks the branch the stack lands on requires, which covers mek's own verdict where mek posts one, when its
//! head has the layer below's head in it, so that its checks saw what lands under it, and when GitHub has nothing
//! against it (a draft, a conflict, a rule). The checks ran on each layer's own branch: if main moved since, what
//! lands is main's newest files with the stack's, as with any pull request whose branch needn't be up to date. Then each layer is squash-merged with the
//! head that was judged, and the next is moved onto the branch: nothing is pushed, so no check runs again. The
//! branch's rules count for a layer only once it is there, so GitHub is asked again just before each merge.

use super::{Context, Kind, Need, Operation, Param, Params, Safety, judge};
use crate::answer::Answer;
use crate::backend::BoxFut;
use crate::error::Error;
use crate::model::{Stack, Verdict};
use crate::text::Text;
use mek_ux::landing::Ready;
use serde::Serialize;
use std::time::Duration;

/// How often a layer is asked to merge while GitHub hasn't finished looking at it after a move, and how long apart.
const TRIES: usize = 5;
const PAUSE: Duration = Duration::from_secs(3);

const NUMBER: Param =
    Param { name: "number", kind: Kind::GitHub, need: Need::Always, help: "A pull request of the stack: `gh-12`, or `12`." };

const FIELDS: &[&str] = &["forksAbove", "into", "landed", "layers", "note", "verdict"];

pub(super) const PR_LAND: Operation = Operation {
    command: ("pr", "land"),
    help: "Land a stack, up to and with this pull request, bottom first and all at once: only if every layer is green and has the layer below in it. Nothing is pushed, so no check runs again.",
    // Asked again, what landed isn't asked again: a layer that landed is no longer open, and a head that moved
    // isn't merged (`sha`).
    safety: Safety::Limited { idempotent: true },
    params: &[NUMBER],
    fields: FIELDS,
    built: true,
    handler: pr_land,
};

pub(super) const PR_STACK: Operation = Operation {
    command: ("pr", "stack"),
    help: "The stack a pull request is in, bottom first: each layer's verdict against the branch it lands on, and whether it has the layer below in it.",
    safety: Safety::ReadOnly,
    params: &[NUMBER],
    fields: FIELDS,
    built: true,
    handler: pr_stack,
};

/// A stack as mek judged it, and what landed of it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StackView {
    pub into: Text,
    /// Bottom first.
    pub layers: Vec<LayerView>,
    /// More than one pull request is on the top layer's branch, so mek stopped there.
    pub forks_above: bool,
    /// Green when every layer may land, or for `pr land` when every one asked for did.
    pub verdict: Verdict,
    /// Whether `pr land` landed every layer it was asked for.
    pub landed: bool,
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LayerView {
    pub number: u64,
    pub title: Text,
    pub commit: Text,
    /// The branch it is on.
    pub base: Text,
    pub verdict: Verdict,
    pub on_below: bool,
    /// Why it may not land, if it may not.
    pub hold: Option<&'static str>,
    /// The commit its landing made.
    pub merged: Option<Text>,
}

/// One landing, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub number: u64,
    pub head: Text,
    /// Whether it has to be moved onto the branch first: it is on the layer below's.
    pub retarget: bool,
    /// The layer that lands right after it, named in its commit (`Mek-Lands-Next`, with `skip-checks: true`) so
    /// that main's CI runs once for the whole stack, on the top layer's commit (owner, 2026-12-19; docs/stacks.md).
    pub next: Option<u64>,
}

/// Why a layer may not land.
pub(crate) fn hold(verdict: Verdict, on_below: bool, stuck: Option<&'static str>) -> Option<&'static str> {
    match verdict {
        _ if !on_below => Some("its head doesn't have the layer below's head in it: push it on that one first"),
        _ if stuck.is_some() => stuck,
        Verdict::Green => None,
        Verdict::Red => Some("a check is red"),
        Verdict::Pending => Some("a check goes on or a required one isn't there"),
        Verdict::None => Some("no check has run"),
    }
}

/// The landings for every layer up to `top`, bottom first, or the layers that hold the stack back. `verdicts` are
/// the layers', in the stack's order. Pure: the same stack and verdicts give the same answer.
pub(crate) fn plan(stack: &Stack, top: u64, verdicts: &[Verdict]) -> Result<Vec<Step>, Vec<u64>> {
    let Some(end) = stack.layers.iter().position(|layer| layer.number == top) else {
        return Err(vec![top]);
    };
    let layers = stack.layers.iter().zip(verdicts.iter().copied().chain(std::iter::repeat(Verdict::None))).take(end + 1);
    let mut held = Vec::new();
    let mut steps: Vec<Step> = Vec::new();
    for (layer, verdict) in layers {
        if hold(verdict, layer.on_below, layer.stuck).is_some() {
            held.push(layer.number);
        }
        if let Some(below) = steps.last_mut() {
            below.next = Some(layer.number);
        }
        steps.push(Step { number: layer.number, head: layer.head.clone(), retarget: layer.base != stack.into, next: None });
    }
    if held.is_empty() { Ok(steps) } else { Err(held) }
}

/// The stack, each layer judged against the branch it lands on.
async fn judged(ctx: &Context, p: &Params) -> Result<(Stack, Vec<LayerView>), Error> {
    let repo = p.repo(ctx)?;
    let stack = ctx.backend.stack(&repo, p.number("number").unwrap_or_default()).await?;
    let mut layers = Vec::new();
    for layer in &stack.layers {
        ctx.admit()?;
        let checks = ctx.backend.checks_into(&repo, layer.number, stack.into.as_str()).await?;
        // The head checked is the one the stack named: a push in between is judged on the next look.
        let verdict = if checks.commit == layer.head { judge(0, layer.number, checks).verdict } else { Verdict::Pending };
        layers.push(LayerView {
            number: layer.number,
            title: layer.title.clone(),
            commit: layer.head.clone(),
            base: layer.base.clone(),
            verdict,
            on_below: layer.on_below,
            hold: hold(verdict, layer.on_below, layer.stuck),
            merged: None,
        });
    }
    Ok((stack, layers))
}

/// Red if a layer is, green if every one may land, else pending.
fn overall(layers: &[LayerView]) -> Verdict {
    if layers.iter().any(|layer| layer.verdict == Verdict::Red) {
        Verdict::Red
    } else if !layers.is_empty() && layers.iter().all(|layer| layer.hold.is_none()) {
        Verdict::Green
    } else {
        Verdict::Pending
    }
}

fn pr_stack(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        ctx.admit()?;
        let (stack, layers) = judged(ctx, &p).await?;
        let verdict = overall(&layers);
        Ok(Answer::Stack(StackView { into: stack.into, forks_above: stack.forks_above, verdict, landed: false, note: None, layers }))
    })
}

fn pr_land(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        ctx.admit_change()?;
        let repo = p.repo(ctx)?;
        let top = p.number("number").unwrap_or_default();
        let (stack, mut layers) = judged(ctx, &p).await?;
        let verdicts: Vec<Verdict> = layers.iter().map(|layer| layer.verdict).collect();
        let view = |layers: Vec<LayerView>, verdict, landed, note| {
            Answer::Stack(StackView { into: stack.into.clone(), forks_above: stack.forks_above, verdict, landed, note, layers })
        };
        let steps = match plan(&stack, top, &verdicts) {
            Ok(steps) => steps,
            Err(held) => {
                let numbers: Vec<String> = held.iter().map(|n| format!("gh-{n}")).collect();
                let note = format!("nothing landed: {} may not land yet", numbers.join(", "));
                let verdict = if overall(&layers) == Verdict::Red { Verdict::Red } else { Verdict::Pending };
                return Ok(view(layers, verdict, false, Some(note)));
            }
        };
        for (n, step) in steps.iter().enumerate() {
            ctx.any_left()?;
            let moved = if step.retarget { ctx.backend.retarget(&repo, step.number, stack.into.as_str()).await } else { Ok(()) };
            let mut tries = 0;
            let merged = if let Err(e) = moved {
                Err(e.to_string())
            } else {
                loop {
                    tries += 1;
                    match ctx.backend.ready(&repo, step.number, step.head.as_str(), stack.into.as_str()).await {
                        Ok(Ready::Yes) => {}
                        Ok(Ready::Wait) if tries < TRIES => {
                            ctx.sleeper.sleep_for(PAUSE).await;
                            continue;
                        }
                        Ok(Ready::Wait) => break Err("GitHub hasn't said whether it may be merged".to_owned()),
                        Ok(Ready::No(why)) => break Err(why.to_owned()),
                        Err(e) => break Err(e.to_string()),
                    }
                    match ctx.backend.land(&repo, step.number, step.head.as_str(), step.next).await {
                        // GitHub answers 405 while it hasn't looked at a pull request that was just moved.
                        Err(Error::Status { status: 405, .. }) if tries < TRIES => ctx.sleeper.sleep_for(PAUSE).await,
                        other => break other.map_err(|e| e.to_string()),
                    }
                }
            };
            match merged {
                Ok(commit) => {
                    if let Some(layer) = layers.iter_mut().find(|layer| layer.number == step.number) {
                        layer.merged = Some(commit);
                    }
                }
                Err(e) => {
                    let moved = if step.retarget { format!(" It is on {} now.", stack.into.as_str()) } else { String::new() };
                    // The commits that landed skipped main's CI for a next layer that didn't come: say who checks them.
                    let unchecked =
                        if n > 0 { ". Main's CI skipped what landed (skip-checks): its next push to main checks it" } else { "" };
                    let note = format!("{}.{moved} The layers above it are as they were{unchecked}", stopped(&steps[..n], step, &e));
                    return Ok(view(layers, Verdict::Red, false, Some(note)));
                }
            }
        }
        Ok(view(layers, Verdict::Green, true, None))
    })
}

/// What a failure at `step` means, after `done` landed.
fn stopped(done: &[Step], step: &Step, error: &str) -> String {
    let landed: Vec<String> = done.iter().map(|s| format!("gh-{}", s.number)).collect();
    let landed = if landed.is_empty() { "nothing landed".to_owned() } else { format!("{} landed", landed.join(", ")) };
    format!("{landed}; gh-{} didn't: {error}", step.number)
}

impl StackView {
    pub(crate) fn text(&self) -> String {
        let mut out = format!("{}: a stack of {} on {}\n", self.verdict.word(), self.layers.len(), self.into.as_str());
        for layer in &self.layers {
            let commit = layer.commit.as_str().get(..7).unwrap_or(layer.commit.as_str());
            let state = match &layer.merged {
                Some(merged) => format!("landed as {}", merged.as_str().get(..7).unwrap_or(merged.as_str())),
                None => layer.verdict.word().to_owned(),
            };
            out.push_str(&format!("  gh-{} {state}, at {commit}: {}\n", layer.number, layer.title.as_str()));
            if let (Some(hold), None) = (layer.hold, &layer.merged) {
                out.push_str(&format!("    {hold}\n"));
            }
        }
        if self.forks_above {
            out.push_str("  More than one pull request is on the top one's branch; mek stopped there.\n");
        }
        if let Some(note) = &self.note {
            out.push_str(&format!("  {note}\n"));
        }
        out
    }
}

#[cfg(test)]
mod tests;
