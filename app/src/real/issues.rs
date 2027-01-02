//! A repository's issues and milestones on mek's server (`mek_ux::wire`): the open or the closed ones, one issue, and
//! one milestone with its issues. Issues come from mek's copy, which each read brings up to date with GitHub, and
//! milestones from GitHub. They read what `mek issue list`, `mek issue view` and `mek milestone list` are for, the last
//! of which isn't served yet. Nothing here changes anything.
//!
//! Titles, names, labels and descriptions are strangers' text: all of it is drawn as plain text. The one way out of the
//! app is the issue's own page on GitHub, whose address is made here and never read.

use std::collections::HashSet;

use mek_ux::wire;
use rune::{El, col, el, row};

use super::code::{entry, more};
use super::pulls::{by, counted, go, held};
use super::{Page, Real, ago, joined, note, written};
use crate::ui::{self, Pal, t};

const DAY_MS: i64 = 86_400_000;

/// Puts the next page of issues after the one shown, each issue once.
pub(super) fn extend(shown: &mut wire::Issues, next: wire::Issues) {
    add(&mut shown.issues, next.issues);
    shown.next = next.next;
    shown.sync = next.sync;
}

/// The same for a milestone's: GitHub numbers its pages, so one can repeat a row of the last.
pub(super) fn extend_milestone(shown: &mut wire::MilestoneDetail, next: wire::MilestoneDetail) {
    add(&mut shown.issues, next.issues);
    shown.milestone = next.milestone;
    shown.next = next.next;
}

pub(super) fn extend_milestones(shown: &mut wire::Milestones, next: wire::Milestones) {
    let seen: HashSet<u64> = shown.milestones.iter().map(|m| m.number).collect();
    shown.milestones.extend(next.milestones.into_iter().filter(|m| !seen.contains(&m.number)));
    shown.next = next.next;
}

fn add(shown: &mut Vec<wire::Issue>, next: Vec<wire::Issue>) {
    let seen: HashSet<u64> = shown.iter().map(|i| i.number).collect();
    shown.extend(next.into_iter().filter(|i| !seen.contains(&i.number)));
}

/// The ways on from a screen: between the open and the closed ones, and between issues and milestones.
pub(super) fn tools(page: &Page, p: &Pal) -> Option<El> {
    let label = |closed: bool| if closed { "Show open" } else { "Show closed" };
    let children = match page {
        Page::Issues { repo, closed } => vec![
            go("real-issue-state", label(*closed), Page::Issues { repo: repo.clone(), closed: !closed }, p),
            go("real-milestones", "Milestones", Page::Milestones { repo: repo.clone(), closed: false }, p),
        ],
        Page::Milestones { repo, closed } => vec![
            go("real-milestone-state", label(*closed), Page::Milestones { repo: repo.clone(), closed: !closed }, p),
            go("real-issues", "Issues", Page::Issues { repo: repo.clone(), closed: false }, p),
        ],
        Page::Milestone { repo, number, closed } => {
            let label = if *closed { "Show open issues" } else { "Show closed issues" };
            vec![go("real-issue-state", label, Page::Milestone { repo: repo.clone(), number: *number, closed: !closed }, p)]
        }
        _ => return None,
    };
    Some(row().key("real-issue-tools").w_full().gap(ui::sp::X2).center_y().flex_wrap().children(children))
}

/// What may be missing from mek's copy, and why.
fn behind(sync: &wire::IssueSync, p: &Pal) -> Option<El> {
    let why = match sync.problem.as_deref() {
        Some(wire::ISSUES_REFUSED) => "GitHub doesn't let mek's App read this repository's issues, so these may be out of date.".to_owned(),
        Some(wire::GITHUB_BUDGET_LOW) => format!("{} These may be out of date.", held(None)),
        Some(_) => "GitHub couldn't be read just now, so these may be out of date. Refresh to try again.".to_owned(),
        None if !sync.complete => "mek is still copying this repository's issues, and some are missing. Refresh to copy more.".to_owned(),
        None => return None,
    };
    Some(col().key("real-issue-sync").role("status").w_full().py(ui::sp::X1).child(ui::para(why, p.warn)))
}

/// A blocker, kept as `#12` or `owner/name#12`, as mek shows GitHub's issues: `gh-12` or `owner/name gh-12`.
fn blocker(kept: &str) -> String {
    match kept.split_once('#') {
        Some(("", number)) => format!("gh-{number}"),
        Some((repository, number)) => format!("{repository} gh-{number}"),
        None => kept.to_owned(),
    }
}

fn waits(issue: &wire::Issue) -> Option<String> {
    let blockers: Vec<String> = issue.blocked_by.iter().map(|kept| blocker(kept)).collect();
    (!blockers.is_empty()).then(|| format!("blocked by {}", blockers.join(", ")))
}

fn decides(issue: &wire::Issue) -> Option<String> {
    (issue.undecided > 0).then(|| format!("{} to decide", counted(issue.undecided as u64, "question")))
}

/// Why a closed issue is closed, when that says more than that it is done.
fn reason(issue: &wire::Issue) -> Option<String> {
    issue.state_reason.as_deref().filter(|r| issue.state == "closed" && *r != "completed").map(|r| r.replace('_', " "))
}

/// An issue's row; its milestone is left out in a list of that milestone's.
fn issue_row(real: &Real, repo: &str, issue: &wire::Issue, in_milestone: bool, p: &Pal) -> El {
    let line = joined([
        issue.outside.then(|| "from outside".to_owned()),
        waits(issue),
        decides(issue),
        reason(issue),
        issue.kind.clone(),
        issue.milestone.clone().filter(|_| !in_milestone),
        Some(issue.labels.join(", ")),
        (!issue.assignees.is_empty()).then(|| format!("assigned to {}", issue.assignees.join(", "))),
        ago(real.now_ms, issue.updated_ms).map(|when| format!("updated {when}")),
    ]);
    let to = Page::Issue { repo: repo.to_owned(), number: issue.number };
    entry(format!("issue-{}", issue.number), format!("gh-{} {}", issue.number, issue.title), line, Some(to), p)
}

pub(super) fn list(real: &Real, repo: &str, closed: bool, page: &wire::Issues, p: &Pal) -> El {
    let behind = behind(&page.sync, p);
    let mut c = col().key("real-issues").w_full().gap(ui::sp::X1);
    // Nothing here while some may be missing isn't "no issues": the line above says what it is.
    if page.issues.is_empty() && behind.is_none() {
        c = c.child(note("real-empty", if closed { "No closed issues." } else { "No open issues." }, p));
    }
    c = c.children(behind);
    for issue in &page.issues {
        c = c.child(issue_row(real, repo, issue, false, p));
    }
    more(real, c, page.next.is_some(), "More issues", p)
}

fn heading(what: &str, p: &Pal) -> El {
    col().w_full().pt(ui::sp::X2).child(t(what.to_owned(), ui::strong(), p.ink))
}

fn named(what: &str, p: &Pal) -> El {
    col().w_full().child(rune::text(what.to_owned()).font(ui::strong()).color(p.ink).wrap().selectable(true).w_full())
}

pub(super) fn one(real: &Real, repo: &str, detail: &wire::IssueDetail, p: &Pal) -> El {
    let issue = &detail.issue;
    let state = if issue.state == "open" { "Open" } else { "Closed" };
    // Who wrote it matters to how far its words are to be trusted.
    let association = match detail.author_association.as_deref() {
        Some("OWNER") => Some("owner"),
        Some("MEMBER") => Some("member"),
        Some("COLLABORATOR") => Some("collaborator"),
        Some("CONTRIBUTOR") => Some("contributor"),
        Some(_) => Some("no role in this repository"),
        None => None,
    };
    let lines = [
        joined([
            Some(state.to_owned()),
            reason(issue),
            Some(by(&issue.author)),
            association.map(str::to_owned),
            detail.locked.then(|| "locked".to_owned()),
        ]),
        if issue.outside { "From outside: agents don't get this text until a maintainer accepts it.".to_owned() } else { String::new() },
        joined([waits(issue), issue.route.as_ref().map(|route| format!("next: {route}"))]),
        joined([
            issue.kind.clone(),
            issue.milestone.as_ref().map(|m| format!("milestone {m}")),
            (!issue.labels.is_empty()).then(|| issue.labels.join(", ")),
        ]),
        if issue.assignees.is_empty() { String::new() } else { format!("assigned to {}", issue.assignees.join(", ")) },
        joined([
            ago(real.now_ms, issue.created_ms).map(|when| format!("opened {when}")),
            ago(real.now_ms, issue.updated_ms).map(|when| format!("updated {when}")),
            ago(real.now_ms, issue.closed_ms).map(|when| format!("closed {when}")),
        ]),
    ];
    let mut c = col().key("real-issue").w_full().gap(ui::sp::X2).children(behind(&detail.sync, p)).child(named(&issue.title, p));
    for line in lines.into_iter().filter(|line| !line.is_empty()) {
        c = c.child(col().w_full().child(ui::para(line, p.ink)));
    }
    if !detail.decisions.is_empty() {
        c = c.child(heading("Decisions", p));
    }
    for decision in &detail.decisions {
        let answer = decision.answer.clone().unwrap_or_else(|| "Not decided yet.".to_owned());
        c = c.child(named(&decision.question, p)).child(col().w_full().child(ui::para(answer, p.ink)));
    }
    c = c.child(heading("Description", p));
    c = if detail.body.trim().is_empty() {
        c.child(note("real-empty", "No description.", p))
    } else {
        c.child(written("real-issue-body", &detail.body, p))
    };
    if detail.body_truncated {
        c = c.child(note("real-truncated", "The description goes on: only its beginning is shown.", p));
    }
    // mek keeps no comments: GitHub has them.
    let label = match issue.comments {
        0 => "Open on GitHub".to_owned(),
        n => format!("Read {} on GitHub", counted(n, "comment")),
    };
    c.child(
        row()
            .key("real-issue-github")
            .label(label.clone())
            .min_h(ui::hit(36.0))
            .center_y()
            .radius(ui::RADIUS)
            .focusable(true)
            .hover(p.ink.alpha(0.05))
            .href(format!("https://github.com/{repo}/issues/{}", issue.number))
            .child(t(label, ui::body(), p.accent)),
    )
}

/// When a milestone is due, in whole days from now.
fn due(now: i64, at: Option<i64>) -> Option<String> {
    let days = at?.div_euclid(DAY_MS).checked_sub(now.div_euclid(DAY_MS))?;
    Some(match days {
        0 => "due today".to_owned(),
        1.. => format!("due in {}", counted(days.unsigned_abs(), "day")),
        _ => format!("{} past due", counted(days.unsigned_abs(), "day")),
    })
}

/// How far along it is, as GitHub counts: pull requests are among its issues.
fn progress(real: &Real, it: &wire::Milestone) -> String {
    let all = it.open.saturating_add(it.closed);
    let done = it.closed.saturating_mul(100).checked_div(all);
    joined([
        done.map(|done| format!("{done}% done")),
        Some(if all == 0 { "nothing in it".to_owned() } else { format!("{} of {all} closed", it.closed) }),
        due(real.now_ms, it.due_ms).filter(|_| it.state == "open"),
    ])
}

/// The closed share of a milestone's width. The line beside it says the same in words.
fn bar(key: String, it: &wire::Milestone, p: &Pal) -> El {
    let mut r = row().key(key).w_full().h(4.0).radius(2.0).fill(p.line);
    for (share, color) in [(it.closed, p.ok), (it.open, p.line)] {
        if share > 0 {
            r = r.child(el().h(4.0).radius(2.0).fill(color).grow(share as f32));
        }
    }
    r
}

pub(super) fn milestones(real: &Real, repo: &str, closed: bool, page: &wire::Milestones, p: &Pal) -> El {
    let mut c = col().key("real-milestone-list").w_full().gap(ui::sp::X2);
    if page.milestones.is_empty() {
        c = c.child(note("real-empty", if closed { "No closed milestones." } else { "No open milestones." }, p));
    }
    for it in &page.milestones {
        let to = Page::Milestone { repo: repo.to_owned(), number: it.number, closed };
        c = c.child(
            col()
                .w_full()
                .child(entry(format!("milestone-{}", it.number), it.title.clone(), progress(real, it), Some(to), p))
                .child(row().w_full().px(ui::sp::X2).child(bar(format!("milestone-bar-{}", it.number), it, p))),
        );
    }
    more(real, c, page.next.is_some(), "More milestones", p)
}

pub(super) fn milestone(real: &Real, repo: &str, closed: bool, detail: &wire::MilestoneDetail, p: &Pal) -> El {
    let it = &detail.milestone;
    let mut c = col()
        .key("real-milestone")
        .w_full()
        .gap(ui::sp::X2)
        .child(named(&it.title, p))
        .child(col().w_full().child(ui::para(format!("{}. GitHub counts pull requests too.", progress(real, it)), p.ink)))
        .child(bar("real-milestone-bar".to_owned(), it, p));
    if !it.description.trim().is_empty() {
        c = c.child(written("real-milestone-body", &it.description, p));
    }
    c = c.child(heading(if closed { "Closed issues" } else { "Open issues" }, p));
    if detail.issues.is_empty() {
        let line = match (detail.next.is_some(), closed) {
            (true, _) => "Only pull requests so far.",
            (false, true) => "No closed issues.",
            (false, false) => "No open issues.",
        };
        c = c.child(note("real-empty", line, p));
    }
    for issue in &detail.issues {
        c = c.child(issue_row(real, repo, issue, true, p));
    }
    more(real, c, detail.next.is_some(), "More issues", p)
}
