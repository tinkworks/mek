//! Checks of a change: the verdict and why in one line, saying whose failure it is (main's when main
//! fails the same, with the change that fixes it); below it only failing and running jobs,
//! failures with their cause and whether main fails the same; flaky named with evidence, never
//! retried to green; reused jobs with their proof; and what each job cost.

use rune::{Cx, El, col, row};

use crate::State;
use crate::activity::Status;
use crate::surfaces::Surface;
use crate::ui::{self, Pal, t};

pub(crate) fn module() -> Surface {
    Surface { chunk: "ci", render }
}

/// The jobs that need a look: name, state, one line, and the facts at the bottom of the drill.
struct Job {
    name: &'static str,
    state: Status,
    line: &'static str,
    /// Duration of the last runs, in seconds: a sparkline.
    durations: &'static [f32],
    facts: &'static [(&'static str, &'static str)],
}

const JOBS: &[Job] = &[
    Job {
        name: "lint",
        state: Status::Error,
        line: "fails as it does on main",
        durations: &[36.0, 41.0, 35.0, 39.0, 38.0, 40.0, 38.0],
        facts: &[
            ("Command", "clippy -D warnings"),
            ("Points to", "src/billing/period.rs:41, changed in #409"),
            ("Same job on main", "fails the same since #409"),
            ("Time", "38s"),
            ("Cost", "$0.021"),
            ("Machine", "fly-shared-2x"),
        ],
    },
    Job {
        name: "test-postgres",
        state: Status::Error,
        line: "flaky, stays red",
        durations: &[108.0, 115.0, 110.0, 121.0, 104.0, 112.0],
        facts: &[
            ("Test", "ledger::sync::retries_backoff"),
            ("Same inputs", "hash 3a9f…e2 (src/sync/**, tests/sync, Postgres 17.2)"),
            ("Passed", "runs 8790, 8801 on 7c1e9a4"),
            ("Failed", "runs 8795, 8815 on the same inputs"),
            ("Retried to green", "never"),
            ("Owner", "Ana Lima"),
            ("Time", "1m 52s"),
            ("Cost", "$0.082"),
        ],
    },
    Job {
        name: "test-e2e",
        state: Status::Working,
        line: "running on patchset 3",
        durations: &[158.0, 162.0, 149.0, 171.0, 160.0, 72.0],
        facts: &[("Progress", "1m 12s of about 2m 40s (last 10 runs)"), ("Machine", "fly-shared-2x"), ("Cost so far", "$0.053")],
    },
];

/// Jobs that passed or were reused: name, how, from, inputs, machine time, price.
const PASSED: &[(&str, &str, &str, &str, &str, &str)] = &[
    ("build", "reused", "run 8790 · 7c1e9a4", "src/** 4be1…09, Cargo.lock 77a2…c1, toolchain 1.100.1", "0s", "$0.000"),
    ("test-unit", "reused", "run 8790 · 7c1e9a4", "src/** 4be1…09, tests/unit 1f0c…3e", "0s", "$0.000"),
    ("deny", "reused", "run 8790 · 7c1e9a4", "Cargo.lock 77a2…c1, deny.toml 0a9e…44", "0s", "$0.000"),
    ("index", "reused", "run 8790 · 7c1e9a4", "src/** 4be1…09", "0s", "$0.000"),
    ("docs", "reused", "run 8781 · 2d4410b", "docs/** c3d1…72", "0s", "$0.000"),
    ("test-e2e", "ran", "this run", "", "2m 41s", "$0.118"),
];

fn job_row(s: &State, i: usize, on: bool, p: &Pal) -> El {
    let j = &JOBS[i];
    let progress = if j.state == Status::Working { s.feed.get("ledger/412/ci/test-e2e").and_then(|r| r.progress) } else { None };
    let line = match progress {
        Some(pc) => format!("{} · {pc}%", j.line),
        None => j.line.to_string(),
    };
    ui::select_row(
        format!("job-{}", j.name),
        i,
        on,
        p,
        row()
            .w_full()
            .min_h(ui::hit(40.0))
            .gap(ui::sp::X3)
            .center_y()
            .child(ui::status(j.state, p))
            .child(col().grow(1.0).shrink().min_w(0.0).child(t(j.name, ui::strong(), p.ink)).child(t(line, ui::small(), p.muted))),
    )
}

/// The bottom of the drill: everything about one job.
fn job_detail(s: &State, i: usize, p: &Pal) -> El {
    let j = &JOBS[i];
    let mut c = col()
        .key("job-detail")
        .w_full()
        .gap(ui::sp::X3)
        .child(row().gap(ui::sp::X2).center_y().child(t(j.name, ui::strong(), p.ink)).child(ui::status_word(j.state, p)))
        .child(row().gap(ui::sp::X2).center_y().child(t("Duration", ui::small(), p.muted)).child(ui::sparkline(j.durations, p.accent)));
    if j.name == "lint" {
        c = c
            .child(ui::wide(
                "excerpt",
                620.0,
                col()
                    .key("excerpt")
                    .w_full()
                    .px(ui::sp::X3)
                    .py(ui::sp::X2)
                    .gap(1.0)
                    .radius(ui::RADIUS)
                    .fill(p.raised)
                    .child(ui::code("error: this expression creates a reference which is immediately dereferenced", p.bad))
                    .child(ui::code("  --> src/billing/period.rs:41:23", p.accent))
                    .child(ui::code("41 |     let days = used.days_in(&whole.start());", p.ink)),
            ))
            .child(ui::agent_text("waaagh-ops", "grant g-ops-3", "Fixing it on main in #417: 1 of 3 jobs done.", p));
    }
    let rows: Vec<(&str, String)> = j.facts.iter().map(|(k, v)| (*k, v.to_string())).collect();
    c.child(ui::more(s, "job-facts", "All facts", move || ui::facts(j.name, &rows, p), p))
}

fn passed(s: &State, p: &Pal) -> El {
    let open = s.is_open("ci-proof");
    let mut c = col().key("folded-jobs").w_full().gap(ui::sp::X1).child(ui::fold_line(
        "ci-proof",
        format!("Passed and reused · {}", PASSED.len()),
        "≡ reused: the same inputs passed before, so the job didn't run again. Hover a row for its proof.",
        open,
        p,
    ));
    if open {
        for (name, how, from, inputs, time, price) in PASSED {
            let reused = *how == "reused";
            c = c.child(
                ui::cells(&[
                    (
                        24.0,
                        if reused {
                            t("≡", ui::body(), p.fact).help("reused: same inputs passed before")
                        } else {
                            ui::status(Status::Done, p)
                        },
                    ),
                    (0.0, t(*name, ui::body(), p.ink)),
                    (80.0, t(*how, ui::small(), if reused { p.fact } else { p.muted })),
                ])
                .help(format!("{from} · {inputs} · {time} · {price}")),
            );
        }
    }
    c
}

#[inline(never)]
fn render(s: &State, cx: &mut Cx<State>) -> El {
    let p = ui::pal(s.dark(cx));
    let sel = s.selected().min(JOBS.len() - 1);
    let mut list = col().key("ci-jobs").role("listbox").w_full().gap(ui::sp::X1);
    for i in 0..ui::budget(JOBS.len()) {
        list = list.child(job_row(s, i, i == sel, &p));
    }
    let mut main = col().w_full().gap(ui::sp::X4);
    if let Some(h) = ui::hint(s, "reuse", "≡ means reused: the same inputs passed before.", &p) {
        main = main.child(h);
    }
    let cost = || {
        ui::facts_el(
            "cost of this change",
            vec![
                ("Total", "$0.221 machine time at cost × 1.3".into()),
                ("Reuse saved", "$0.58 (5 jobs)".into()),
                ("On GitHub's runners", "$1.12 for the same jobs".into()),
                ("Measured", ui::Fact::At(ui::SAMPLE_NOW, String::new())),
            ],
            &p,
        )
    };
    // Whose failure it is, under the question: the job and line, main's state, the cause.
    let why = crate::choices::CI_FAILING.first().map(|f| {
        let main = f.on_main.map_or("passes".to_string(), |(by, _)| format!("fails the same since #{by}"));
        ui::facts(
            &format!("why {} fails", f.job),
            &[("Failing", format!("{} · {}", f.job, f.at)), ("On main", main), ("Cause", mek_ux::verdict::cause(f).to_string())],
            &p,
        )
        .key("ci-why")
    });
    let side = col().w_full().gap(ui::sp::X4).child(job_detail(s, sel, &p)).child(ui::more(s, "ci-cost", "Cost of this change", cost, &p));
    col()
        .key("ci")
        .w_full()
        .h_full()
        .gap(ui::sp::X4)
        .child(ui::head(s, "Checks", &format!("#{} · run 8815", s.number()), "ci", &p))
        .child(ui::ask(s, "ci", why, || ui::split(s, "ci-body", main.child(list).child(passed(s, &p)), side, 380.0, 480.0, false, &p), &p))
}
