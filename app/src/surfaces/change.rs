//! A change's Overview is its story (owner, 2026-12-18, from three explored directions): who asked
//! for what, each push, the checks run or reused, what review found, and what waits now. Each of
//! mek's words is said where it first happens (a grant, agent lines, reuse, a blocking note), in a
//! quiet line under that step. The latest steps show; the earlier ones wait behind one fold at the
//! top. Beside it, what mek computed and the stack.

use rune::{Cx, El, col, row};

use crate::State;
use crate::activity::Status;
use crate::surfaces::Surface;
use crate::ui::{self, Pal, t};

pub(crate) fn module() -> Surface {
    Surface { chunk: "change", render }
}

/// The stack, top first: number, title, where it stands, its dot, when it landed (minutes ago), and what holds it
/// back from landing, if anything (docs/stacks.md: every open layer lands at once, or none does).
type Layer = (u32, &'static str, &'static str, Status, Option<i64>, Option<&'static str>);

const STACK: &[Layer] = &[
    (415, "Rename Plan::tier to Plan::level", "green · 4 checks reused from #412", Status::Idle, None, None),
    (412, "Prorate invoices on plan change", "needs Ana on billing/, lint red", Status::Blocked, None, Some("needs Ana Lima on billing/")),
    (410, "Add Period::days with checked math", "landed", Status::Done, Some(90), None),
];

/// The top of the stack, which `mek pr land` names.
const TOP: u32 = 415;

/// Who a step is by, which colors its dot.
#[derive(Clone, Copy)]
enum By {
    Person,
    Agent,
    Checks,
    Finding,
}

/// One step of the story: when, who, what happened, the word for the concept it shows first (and
/// what it means), and the files it touched.
struct Step {
    /// Minutes before now.
    when: i64,
    by: By,
    title: &'static str,
    body: &'static str,
    concept: Option<(&'static str, &'static str)>,
    files: &'static [&'static str],
}

const STORY: &[Step] = &[
    Step {
        when: 64,
        by: By::Person,
        title: "Sam Rivera asked waaagh-impl",
        body: "Prorate invoices on a mid-period plan change, from issue #66.",
        concept: Some(("Grant g-17:", "what this agent may change here: billing and its tests, never main.")),
        files: &[],
    },
    Step {
        when: 62,
        by: By::Agent,
        title: "waaagh-impl opened #412",
        body: "Proration moved into one function; invoices and refunds call it.",
        concept: Some(("Agent lines:", "312 lines are proven the agent's, from its signed edit records.")),
        files: &["src/billing/proration.rs", "src/billing/invoice.rs", "src/billing/refund.rs"],
    },
    Step {
        when: 44,
        by: By::Agent,
        title: "Rebased on main",
        body: "Approvals on 41 unchanged hunks were kept.",
        concept: None,
        files: &[],
    },
    Step {
        when: 22,
        by: By::Finding,
        title: "review-bot and lintwise: refunds round the wrong way",
        body: "Up to one cent per line, in the customer's favor. Ana Lima agreed.",
        concept: Some(("Blocking:", "a note that keeps the change out of the queue until it is answered.")),
        files: &["src/billing/proration.rs:9"],
    },
    Step {
        when: 11,
        by: By::Checks,
        title: "Checks: lint red, 5 reused",
        body: "Run 8815. Five checks had passed with the same inputs at 7c1e9a4.",
        concept: Some(("Reused:", "mek answers from an earlier result when every input of a check is the same.")),
        files: &[],
    },
    Step {
        when: 6,
        by: By::Agent,
        title: "Patchset 3 rounds refunds per line",
        body: "The checks run again. lint stays red: main fails it the same since #409.",
        concept: None,
        files: &["src/billing/invoice.rs"],
    },
];

/// The steps shown before the fold: the latest ones.
const LATEST: usize = 3;
const EARLIER: &str = "change-earlier";

fn stack(s: &State, p: &Pal) -> El {
    let mut c = col().key("change-stack-rows").w_full().gap(ui::sp::X1);
    for (n, title, state, st, landed, _) in STACK {
        let me = *n == s.number() || (*n == 412 && !STACK.iter().any(|x| x.0 == s.number()));
        c = c.child(
            ui::cells(&[
                (24.0, ui::status(*st, p)),
                (0.0, t(format!("#{n} {title}"), if me { ui::strong() } else { ui::body() }, p.ink)),
                (
                    160.0,
                    match landed {
                        Some(m) => ui::with_when(*state, ui::ago_min(*m), ui::small(), p.muted, p),
                        None => t(*state, ui::small(), p.muted),
                    },
                ),
            ])
            .key(format!("stack-{n}")),
        );
    }
    let held: Vec<String> = STACK.iter().filter_map(|(n, _, _, _, _, hold)| hold.map(|h| format!("#{n} {h}"))).collect();
    let land = if held.is_empty() {
        row().key("stack-land").w_full().gap(ui::sp::X2).center_y().child(ui::button("change.land", p, ui::Btn::Secondary))
    } else {
        row()
            .key("stack-land")
            .w_full()
            .child(ui::para(format!("Lands all at once when every layer is green: {}.", held.join("; ")), p.muted))
    };
    c.child(land).child(t(format!("mek pr land {TOP}"), ui::mono(), p.muted).key("stack-land-command"))
}

fn step(i: usize, st: &Step, p: &Pal) -> El {
    let dot = match st.by {
        By::Person => p.muted,
        By::Agent => p.agent,
        By::Checks => p.ok,
        By::Finding => p.warn,
    };
    let mut body = col()
        .w_full()
        .gap(ui::sp::X1)
        .pb(ui::sp::X4)
        .child(
            row()
                .w_full()
                .gap(ui::sp::X2)
                .center_y()
                .child(t(st.title, ui::strong(), p.ink).shrink())
                .child(ui::when(ui::ago_min(st.when), p)),
        )
        .child(ui::para(st.body, p.ink));
    if let Some((term, meaning)) = st.concept {
        body = body.child(ui::para(format!("{term} {meaning}"), p.muted).key(format!("story-{i}-concept")));
    }
    if !st.files.is_empty() {
        let mut chips = row().w_full().gap(ui::sp::X2).flex_wrap();
        for f in st.files {
            chips = chips.child(t(*f, ui::mono(), p.muted));
        }
        body = body.child(chips);
    }
    row()
        .key(format!("story-{i}"))
        .role("listitem")
        .w_full()
        .gap(ui::sp::X3)
        .items_start()
        .child(col().w(12.0).h_full().items_center().pt(ui::sp::X1).child(ui::dot(dot)).child(row().w(1.0).grow(1.0).fill(p.line)))
        .child(body.grow(1.0).shrink().min_w(0.0))
}

/// The story, the earlier steps folded, then what waits now.
fn story(s: &State, p: &Pal) -> El {
    let earlier = STORY.len().saturating_sub(LATEST);
    let open = s.is_open(EARLIER);
    let mut c = col().key("change-story").w_full();
    if earlier > 0 {
        c = c.child(ui::fold_line(EARLIER, format!("{earlier} earlier steps"), "The ask, the first push and the rebase.", open, p));
    }
    let mut steps = col().key("story-steps").role("list").label("What happened").w_full();
    for (i, st) in STORY.iter().enumerate().skip(if open { 0 } else { earlier }) {
        steps = steps.child(step(i, st, p));
    }
    c.child(steps).child(
        col()
            .key("story-now")
            .w_full()
            .gap(ui::sp::X1)
            .padding(ui::sp::X3)
            .radius(ui::RADIUS)
            .fill(p.raised)
            .border(1.0, p.line)
            .child(t("Now", ui::strong(), p.ink))
            .child(ui::para("Waits on Ana Lima to approve billing/, and on the refund rounding, still open. Lint is red as it is on main; #417 fixes it.", p.ink)),
    )
}

#[inline(never)]
fn render(s: &State, cx: &mut Cx<State>) -> El {
    let p = ui::pal(s.dark(cx));
    let description = ui::agent_text("waaagh-impl", "g-17", "Prorates invoices on a mid-period plan change. Closes #66.", &p);
    let computed = || {
        ui::facts(
            "from the commits, the policy and the provenance log",
            &[
                ("Components", "billing (14 files), ledger (3), tests (4)".into()),
                ("Policy matches", "billing-paths: 1 person (Ana Lima, claimed)".into()),
                ("Tests", "4 added, 0 removed · 6 changed lines no test ran".into()),
                ("Provenance", "312 lines proven agent (g-17) · 6 unaccounted".into()),
                ("Pushed by", "waaagh-impl under g-17 (verified credential)".into()),
                ("Reviewed by", "review-bot (g-22), lintwise (reported) · no person yet".into()),
                ("Cost", "$0.31 · reuse saved $0.58 · GitHub: $1.12".into()),
            ],
            &p,
        )
    };
    let mut main = col().w_full().gap(ui::sp::X4);
    if let Some(h) =
        ui::hint(s, "stacks", "Each layer of a stack is checked once, and the stack lands all at once: nothing runs again.", &p)
    {
        main = main.child(h);
    }
    let main = main.child(description).child(story(s, &p));
    let side = col()
        .w_full()
        .gap(ui::sp::X3)
        .child(ui::kv("Covered", "41 of 44 hunks", &p))
        .child(ui::kv("Findings", "1 blocking, open", &p))
        .child(ui::more(s, "change-facts", "What mek computed", computed, &p))
        .child(ui::more(s, "change-stack", "Stack · 3", || stack(s, &p), &p));
    col()
        .key("change")
        .w_full()
        .h_full()
        .gap(ui::sp::X4)
        .child(ui::head(s, ui::say("Change"), &format!("#{} Prorate invoices", s.number()), "change", &p))
        .child(ui::ask(s, "change", None, || ui::split(s, "change-body", main, side, 400.0, 520.0, false, &p), &p))
}
