use super::*;
use crate::fake::script::{Script, context};
use crate::model::Layer;
use crate::table::{Limits, OPERATIONS};
use mek_core::clock::lock;
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};

fn head(n: u64) -> Text {
    Text::line(&format!("{n:x>40}").replace('x', "a"))
}

/// #1 on main, #2 on #1's branch, #3 on #2's: the stack of #344 and #346, one higher.
fn three(on_below: [bool; 3]) -> Stack {
    let layer = |n: u64, base: &str| Layer {
        number: n,
        title: Text::line(&format!("layer {n}")),
        head: head(n),
        base: Text::line(base),
        on_below: on_below[usize::try_from(n - 1).unwrap_or_default()],
        stuck: None,
    };
    Stack { into: Text::line("main"), layers: vec![layer(1, "main"), layer(2, "one"), layer(3, "two")], forks_above: false }
}

fn script(stack: Stack, red: &[u64]) -> (Script, Arc<Mutex<Vec<String>>>) {
    let script = Script { stack: Some(stack), red: red.to_vec(), ..Default::default() };
    let changes = script.changes.clone();
    (script, changes)
}

async fn call(tool: &str, number: u64, script: Script) -> (Answer, Vec<u64>) {
    let o = OPERATIONS.iter().find(|o| o.tool() == tool).expect(tool);
    let (ctx, sleeps) = context(script, Limits::TERMINAL);
    let params: Map<String, Value> = json!({ "number": number }).as_object().cloned().expect("an object");
    let answer = o.call(&ctx, params).await.expect(tool);
    let sleeps = lock(&sleeps).clone();
    (answer, sleeps)
}

fn stack_of(answer: &Answer) -> &StackView {
    match answer {
        Answer::Stack(view) => view,
        other => panic!("not a stack: {other:?}"),
    }
}

#[test]
fn a_green_stack_lands_bottom_first_and_moves_each_layer_above_the_first() {
    let steps = plan(&three([true; 3]), 3, &[Verdict::Green; 3]).expect("it may land");
    let moved: Vec<(u64, bool)> = steps.iter().map(|s| (s.number, s.retarget)).collect();
    assert_eq!(moved, [(1, false), (2, true), (3, true)]);
    assert_eq!(steps[1].head, head(2), "the head that was judged, so a later push lands nothing");
}

#[test]
fn landing_up_to_a_layer_leaves_those_above_it() {
    let steps = plan(&three([true; 3]), 2, &[Verdict::Green, Verdict::Green, Verdict::Red]).expect("#3 isn't asked for");
    assert_eq!(steps.iter().map(|s| s.number).collect::<Vec<_>>(), [1, 2]);
}

#[test]
fn one_layer_that_may_not_land_holds_back_all_of_them() {
    assert_eq!(plan(&three([true; 3]), 3, &[Verdict::Green, Verdict::Pending, Verdict::Red]), Err(vec![2, 3]));
    assert_eq!(plan(&three([true, true, false]), 3, &[Verdict::Green; 3]), Err(vec![3]), "#3 never saw #2's newest commit");
    assert_eq!(plan(&three([true; 3]), 9, &[Verdict::Green; 3]), Err(vec![9]), "not in the stack");
    assert_eq!(plan(&three([true; 3]), 3, &[Verdict::Green]), Err(vec![2, 3]), "a layer without a verdict has none");
    let mut draft = three([true; 3]);
    draft.layers[1].stuck = Some("it is a draft");
    assert_eq!(plan(&draft, 3, &[Verdict::Green; 3]), Err(vec![2]), "green, but GitHub wouldn't merge it");
}

#[tokio::test]
async fn pr_stack_judges_every_layer_against_the_branch_it_lands_on() {
    let (script, changes) = script(three([true, false, true]), &[]);
    let (answer, _) = call("pr_stack", 2, script).await;
    let view = stack_of(&answer);
    let holds: Vec<Option<&str>> = view.layers.iter().map(|l| l.hold).collect();
    assert!(holds[0].is_none() && holds[1].is_some() && holds[2].is_none(), "{holds:?}");
    assert_eq!((view.verdict, answer.exit()), (Verdict::Pending, 8));
    assert_eq!(*lock(&changes), ["checks 1 into main", "checks 2 into main", "checks 3 into main"]);
    assert!(answer.text(0).contains("push it on that one first"), "{}", answer.text(0));
}

#[tokio::test]
async fn pr_land_lands_the_whole_stack_with_no_push_and_no_rerun() {
    let (script, changes) = script(three([true; 3]), &[]);
    let (answer, sleeps) = call("pr_land", 3, script).await;
    let view = stack_of(&answer);
    assert!(view.landed && view.layers.iter().all(|l| l.merged.is_some()), "{view:?}");
    assert_eq!((answer.exit(), sleeps.len()), (0, 0));
    let asked: Vec<String> = lock(&changes).iter().filter(|c| !c.starts_with("checks")).cloned().collect();
    assert_eq!(asked, ["land 1 aaaaaaa then 2", "retarget 2 main", "land 2 aaaaaaa then 3", "retarget 3 main", "land 3 aaaaaaa"]);
}

/// `--json` offers exactly the fields that the answer has.
#[tokio::test]
async fn the_fields_are_those_of_the_answer() {
    for tool in ["pr_stack", "pr_land"] {
        let (answer, _) = call(tool, 1, script(three([true; 3]), &[]).0).await;
        let all = serde_json::to_value(&answer).expect("json");
        let names: Vec<&str> = all.as_object().expect("an object").keys().map(String::as_str).collect();
        assert_eq!(names, FIELDS, "{tool}");
    }
}

#[tokio::test]
async fn pr_land_lands_nothing_if_one_layer_is_red() {
    let (script, changes) = script(three([true; 3]), &[3]);
    let (answer, _) = call("pr_land", 3, script).await;
    let view = stack_of(&answer);
    assert!(!view.landed && view.layers.iter().all(|l| l.merged.is_none()));
    assert_eq!((view.verdict, answer.exit()), (Verdict::Red, 1));
    assert!(view.note.as_deref().is_some_and(|n| n.contains("nothing landed: gh-3")), "{:?}", view.note);
    assert!(lock(&changes).iter().all(|c| c.starts_with("checks")), "nothing changed");
}

#[tokio::test]
async fn pr_land_waits_while_github_looks_at_a_moved_layer() {
    let (script, _) = script(three([true; 3]), &[]);
    *lock(&script.not_yet) = 2;
    let (answer, sleeps) = call("pr_land", 2, script).await;
    assert!(stack_of(&answer).landed);
    assert_eq!(sleeps.len(), 2, "two pauses, on the fake clock");
}

#[tokio::test]
async fn a_landing_that_fails_above_the_first_says_what_landed_and_where_the_layer_is() {
    let script = Script { stack: Some(three([true; 3])), fails: vec![2], ..Default::default() };
    let changes = script.changes.clone();
    let (answer, _) = call("pr_land", 3, script).await;
    let view = stack_of(&answer);
    let merged: Vec<bool> = view.layers.iter().map(|l| l.merged.is_some()).collect();
    assert_eq!((merged, view.verdict), (vec![true, false, false], Verdict::Red));
    let note = view.note.as_deref().unwrap_or_default();
    assert!(note.starts_with("gh-1 landed; gh-2 didn't") && note.contains("It is on main now."), "{note}");
    assert!(note.contains("its next push to main checks it"), "#1 named #2 as next, so main's CI skipped it: {note}");
    let asked = lock(&changes).clone();
    assert!(!asked.iter().any(|c| c.starts_with("retarget 3") || c.starts_with("land 3")), "#3 is left alone: {asked:?}");
}

#[tokio::test]
async fn a_failed_landing_says_what_landed_and_is_red() {
    // 409: a commit came after the one whose checks were looked at.
    let refused = Error::Status { what: "merging the pull request", host: "github.com".into(), status: 409 };
    let script = Script { stack: Some(three([true; 3])), refuses: Some(refused), ..Default::default() };
    let (answer, sleeps) = call("pr_land", 3, script).await;
    let view = stack_of(&answer);
    assert_eq!((view.verdict, view.landed), (Verdict::Red, false));
    assert!(view.note.as_deref().is_some_and(|n| n.starts_with("nothing landed; gh-1 didn't")), "{:?}", view.note);
    assert_eq!(sleeps.len(), 0, "only a 405 is asked again");
}

#[tokio::test]
async fn a_rule_of_the_branch_stops_a_layer_once_it_is_there() {
    let script = Script { stack: Some(three([true; 3])), blocks: vec![2], ..Default::default() };
    let changes = script.changes.clone();
    let (answer, _) = call("pr_land", 3, script).await;
    let note = stack_of(&answer).note.clone().unwrap_or_default();
    assert!(note.starts_with("gh-1 landed; gh-2 didn't: a rule of the branch it lands on blocks it"), "{note}");
    assert!(!lock(&changes).iter().any(|c| c.starts_with("land 2") || c.ends_with("3 main")), "no merge is asked for");
}

#[tokio::test]
async fn a_layer_github_never_says_is_mergeable_doesnt_land() {
    for (unsure, landed, sleeps) in [(2, true, 2), (99, false, 4)] {
        let (script, changes) = script(three([true; 3]), &[]);
        *lock(&script.unsure) = unsure;
        let (answer, slept) = call("pr_land", 1, script).await;
        assert_eq!((stack_of(&answer).landed, slept.len()), (landed, sleeps));
        assert_eq!(lock(&changes).iter().any(|c| c.starts_with("land 1")), landed);
    }
}

mod props {
    use super::*;
    use tear_pbt::prelude::*;
    use tear_pbt::property;

    /// Whatever the verdicts, a plan lands either every layer up to the one asked for, bottom first, each green
    /// and on the one below, or nothing; and the same input plans the same.
    #[test]
    fn a_plan_is_all_or_nothing_and_deterministic() {
        let verdict = gens::constant_from(vec![Verdict::Green, Verdict::Green, Verdict::Red, Verdict::Pending, Verdict::None]);
        let input = (gens::vec(verdict, 0..=4), gens::vec(gens::bool(), 3..=3), gens::u64_range(1..=4));
        property(input, |_cx, (verdicts, on, top): (Vec<Verdict>, Vec<bool>, u64)| {
            let stack = three([on[0], on[1], on[2]]);
            let planned = plan(&stack, top, &verdicts);
            prop_assert_eq!(&planned, &plan(&stack, top, &verdicts));
            if let Ok(steps) = &planned {
                let numbers: Vec<u64> = steps.iter().map(|s| s.number).collect();
                prop_assert_eq!(numbers, (1..=top).collect::<Vec<_>>());
                for (n, step) in steps.iter().enumerate() {
                    prop_assert!(verdicts.get(n) == Some(&Verdict::Green) && stack.layers[n].on_below);
                    prop_assert_eq!(step.retarget, n > 0);
                    // Each layer but the top names the one that lands right after it, so main runs once.
                    prop_assert_eq!(step.next, steps.get(n + 1).map(|s| s.number));
                }
            }
        })
        .check();
    }
}
