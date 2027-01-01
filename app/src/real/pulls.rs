//! A repository's pull requests on mek's server: the open or the closed ones, one of them and its checks, read
//! from GitHub as they are asked (`mek_ux::wire`). These read what `mek pr list`, `mek pr view` and
//! `mek pr checks` are for: of those `mek` serves only `pr checks`, the first two answer that they aren't
//! served yet, and `pr list` has no way to ask for the closed ones.
//!
//! Titles, names, descriptions and check output are strangers' text: all of it is drawn as plain text. The one
//! way out of the app is a check's own page, and only an `https://` one.

use mek_ux::wire;
use rune::{El, Tx, col, row};

use super::code::{entry, more};
use super::{Page, Real, act, ago, joined, link, note, open, short, took, written};
use crate::State;
use crate::activity::Status;
use crate::ui::{self, Btn, Pal, t};

pub(super) fn counted(count: u64, one: &str) -> String {
    format!("{count} {one}{}", if count == 1 { "" } else { "s" })
}

pub(super) fn by(author: &wire::Author) -> String {
    match (author.login.as_str(), author.bot) {
        ("", _) => "by a deleted account".to_owned(),
        (login, true) => format!("by {login} (bot)"),
        (login, false) => format!("by {login}"),
    }
}

/// One end of a pull request of `repo`: its branch, after its repository when that is another one.
fn end(repo: &str, branch: &wire::Branch) -> String {
    match branch.repository.as_deref() {
        Some(of) if of.eq_ignore_ascii_case(repo) => branch.branch.clone(),
        Some(of) => format!("{of}:{}", branch.branch),
        None => format!("{} (its repository is gone)", branch.branch),
    }
}

fn branches(repo: &str, pull: &wire::Pull) -> String {
    format!("{} into {}", end(repo, &pull.head), end(repo, &pull.base))
}

/// Why there is no answer while GitHub's budget is low, and when to ask again (`Retry-After`, in seconds).
pub(super) fn held(wait: Option<u64>) -> String {
    let when = match wait {
        None => "later".to_owned(),
        Some(seconds) if seconds < 60 => format!("in {}", counted(seconds.max(1), "second")),
        Some(seconds) => format!("in about {}", counted(seconds.div_ceil(60), "minute")),
    };
    format!("mek is keeping GitHub's hourly budget for checks, so it isn't reading GitHub for the app. Try again {when}.")
}

/// Puts the next page after the one shown. GitHub numbers its pages, so a pull request opened between two
/// reads moves the others down and the next page repeats a row: it is shown once.
pub(super) fn extend(shown: &mut wire::Pulls, next: wire::Pulls) {
    let seen: std::collections::HashSet<u64> = shown.pulls.iter().map(|p| p.number).collect();
    shown.pulls.extend(next.pulls.into_iter().filter(|p| !seen.contains(&p.number)));
    shown.next = next.next;
}

pub(super) fn go(key: &'static str, label: &str, to: Page, p: &Pal) -> El {
    row().child(ui::btn(key.to_owned(), label, Btn::Secondary, p).on_press(move |s: &mut State, tx: &mut Tx| open(s, to.clone(), tx)))
}

/// The ways on from a screen: to the closed or the open pull requests, and to one's checks.
pub(super) fn tools(page: &Page, p: &Pal) -> Option<El> {
    let children = match page {
        Page::Pulls { repo, closed } => {
            let label = if *closed { "Show open" } else { "Show closed" };
            vec![go("real-pull-state", label, Page::Pulls { repo: repo.clone(), closed: !closed }, p)]
        }
        Page::Pull { repo, number } => {
            let (repo, number) = (repo.clone(), *number);
            vec![
                go("real-changed", "Files", Page::Files { repo: repo.clone(), number }, p),
                go("real-conversation", "Conversation", Page::Conversation { repo: repo.clone(), number }, p),
                go("real-checks", "Checks", Page::Checks { repo: repo.clone(), number }, p),
                go("real-stack-of", "Stack", Page::Stack { repo, number }, p),
            ]
        }
        _ => return None,
    };
    Some(row().key("real-pull-tools").w_full().gap(ui::sp::X2).center_y().flex_wrap().children(children))
}

pub(super) fn list(real: &Real, repo: &str, closed: bool, page: &wire::Pulls, p: &Pal) -> El {
    let mut c = col().key("real-pulls").w_full().gap(ui::sp::X1);
    if page.pulls.is_empty() {
        let line = if closed { "No closed pull requests." } else { "No open pull requests." };
        c = c.child(note("real-empty", line, p));
    }
    for pull in &page.pulls {
        let line = joined([
            (pull.state == "merged").then(|| "merged".to_owned()),
            pull.draft.then(|| "draft".to_owned()),
            Some(by(&pull.author)),
            ago(real.now_ms, pull.updated_ms).map(|when| format!("updated {when}")),
            Some(branches(repo, pull)),
        ]);
        let to = Page::Pull { repo: repo.to_owned(), number: pull.number };
        c = c.child(entry(format!("pull-{}", pull.number), format!("gh-{} {}", pull.number, pull.title), line, Some(to), p));
    }
    more(real, c, page.next.is_some(), "More pull requests", p)
}

pub(super) fn one(real: &Real, repo: &str, detail: &wire::PullDetail, p: &Pal) -> El {
    let pull = &detail.pull;
    let state = match pull.state.as_str() {
        "open" if pull.draft => "Open, a draft",
        "open" => "Open",
        "merged" => "Merged",
        _ => "Closed",
    };
    let mergeable = (pull.state == "open").then_some(match detail.mergeable {
        Some(true) => "No conflicts with the base branch.",
        Some(false) => "Has conflicts with the base branch.",
        None => "GitHub hasn't said yet whether it has conflicts. Refresh to ask again.",
    });
    let counts = joined([
        Some(counted(detail.commits, "commit")),
        Some(counted(detail.changed_files, "file")),
        Some(format!("+{} -{}", detail.additions, detail.deletions)),
        Some(counted(detail.comments, "comment")),
        Some(counted(detail.review_comments, "review comment")),
    ]);
    let times = joined([
        ago(real.now_ms, pull.created_ms).map(|when| format!("opened {when}")),
        ago(real.now_ms, pull.updated_ms).map(|when| format!("updated {when}")),
        ago(real.now_ms, detail.merged_ms).map(|when| format!("merged {when}")),
        ago(real.now_ms, detail.closed_ms.filter(|_| detail.merged_ms.is_none())).map(|when| format!("closed {when}")),
    ]);
    let line = |s: String| col().w_full().child(ui::para(s, p.ink));
    let mut c = col()
        .key("real-pull")
        .w_full()
        .gap(ui::sp::X2)
        .children(super::diff::moved(real, p))
        .child(col().w_full().child(rune::text(pull.title.clone()).font(ui::strong()).color(p.ink).wrap().selectable(true).w_full()))
        .child(line(joined([Some(state.to_owned()), Some(by(&pull.author))])))
        .child(line(joined([Some(branches(repo, pull)), Some(format!("head {}", short(&pull.head.commit)))])));
    if let Some(mergeable) = mergeable {
        c = c.child(col().key("real-mergeable").w_full().child(ui::para(mergeable, p.ink)));
    }
    c = c.child(line(counts));
    if !times.is_empty() {
        c = c.child(line(times));
    }
    c = c.child(col().w_full().pt(ui::sp::X2).child(t("Description", ui::strong(), p.ink)));
    c = if detail.body.trim().is_empty() {
        c.child(note("real-empty", "No description.", p))
    } else {
        c.child(written("real-pull-body", &detail.body, p))
    };
    if detail.body_truncated {
        c = c.child(note("real-truncated", "The description goes on: only its beginning is shown.", p));
    }
    c.children(act::pull(real, repo, detail, p))
}

fn check_status(conclusion: &str) -> Status {
    match conclusion {
        "success" => Status::Done,
        "failure" | "timed_out" | "startup_failure" | "action_required" => Status::Error,
        "running" => Status::Working,
        _ => Status::Idle,
    }
}

/// A check that GitHub has: a link to its page when that is an `https://` one, else a line.
fn check(index: usize, check: &wire::Check, p: &Pal) -> El {
    let status = check_status(&check.conclusion);
    let line = joined([
        Some(check.app.clone()),
        Some(check.conclusion.replace('_', " ")),
        Some(check.title.clone()),
        took(check.started_ms, check.ended_ms),
    ]);
    let url = check.url.as_deref().filter(|url| url.starts_with("https://"));
    let mut r = row()
        .key(format!("check-{index}"))
        .label(format!("{}, {line}", check.name))
        .w_full()
        .min_h(ui::hit(44.0))
        .py(ui::sp::X1)
        .px(ui::sp::X2)
        .gap(ui::sp::X3)
        .center_y()
        .radius(ui::RADIUS);
    if let Some(url) = url {
        r = r.href(url).focusable(true).hover(p.ink.alpha(0.05));
    }
    let name = if url.is_some() { p.accent } else { p.ink };
    let under = if status == Status::Error { p.bad } else { p.muted };
    r.child(row().w(16.0).justify_center().child(ui::status(status, p)))
        .child(col().grow(1.0).shrink().min_w(0.0).child(t(check.name.clone(), ui::strong(), name)).child(t(line, ui::small(), under)))
}

pub(super) fn checks(real: &Real, repo: &str, checks: &wire::PullChecks, p: &Pal) -> El {
    let heading = |s: &str| col().w_full().pt(ui::sp::X2).child(t(s.to_owned(), ui::strong(), p.ink));
    let mut c = col().key("real-pull-checks").w_full().gap(ui::sp::X1).child(t(
        format!("On the head commit {}", short(&checks.head)),
        ui::small(),
        p.muted,
    ));
    if checks.runs.is_empty() && checks.checks.is_empty() {
        c = c.child(note("real-empty", "No checks on this commit.", p));
    }
    if !checks.runs.is_empty() {
        c = c.child(heading("mek's runs"));
    }
    for detail in &checks.runs {
        let run = &detail.run;
        let failed = detail.jobs.iter().filter(|j| j.conclusion == "failure").count();
        let line = joined([
            Some(run.title.clone()),
            Some(counted(detail.jobs.len() as u64, "job")),
            (failed > 0).then(|| format!("{failed} failed")),
            ago(real.now_ms, run.started_ms),
            took(run.started_ms, run.ended_ms).map(|t| format!("took {t}")),
        ]);
        let to = Page::Run { repo: repo.to_owned(), run: run.id };
        c = c.child(link(format!("run-{}", run.id), &run.conclusion, format!("{} · run {}", run.what, run.id), line, to, p));
    }
    if !checks.checks.is_empty() {
        c = c.child(heading(if checks.runs.is_empty() { "Checks on GitHub" } else { "Other checks on GitHub" }));
    }
    for (index, one) in checks.checks.iter().enumerate() {
        c = c.child(check(index, one, p));
    }
    if checks.truncated {
        c = c.child(note("real-truncated", "GitHub has more checks than are shown.", p));
    }
    c
}
