//! Pipeline: rendered from `mek/pull-request.js` as a graph of jobs in stages, each joined to the
//! jobs it waits on (`mek_ux::graph`). A drag, the arrow keys or Shift with the wheel pan it, Ctrl
//! or ⌘ with the wheel zooms about the pointer, a pinch zooms about the fingers, and a stage folds
//! to one node. A job opens a quick inspect
//! on the side, without leaving the graph; its steps, log and spans unfold in place from there.

use rune::{Cx, El, Key, KeyEvent, Mods, Shape, Tx, canvas_with, col, el, row};

use crate::State;
use crate::activity::Status;
use crate::surfaces::Surface;
use crate::ui::{self, Btn, Pal, t};
use mek_ux::graph::{self, Camera, Job, Node, Outcome};

pub(crate) fn module() -> Surface {
    Surface { chunk: "pipeline", render }
}

/// The change the graph shows.
const CHANGE: u32 = 412;

/// The stages' names, by column.
const STAGES: &[&str] = &["plan", "files and build", "after build"];

/// The jobs of #412's run, in stages: the page's question counts them too.
const JOBS: &[Job] = crate::choices::PIPELINE_JOBS;

/// What the quick inspect says of each job: its inputs and one line on what happened.
const ABOUT: &[(&str, &str, &str)] = &[
    ("plan", "mek/pull-request.js", "Ran without a machine: named 11 jobs."),
    ("lock-rules", "Cargo.lock, both versions", "Ran without a machine: no denied crate added."),
    ("repo-rules", "repo-rules.toml", "Ran without a machine: every rule holds."),
    ("build", "src/**, Cargo.lock, toolchain 1.100.1", "Reused from run 8790 at 7c1e9a4: the same inputs passed."),
    ("deny", "Cargo.lock, deny.toml", "Reused from run 8790 at 7c1e9a4."),
    ("docs", "docs/**", "Reused from run 8781 at 2d4410b."),
    ("lint", "src/**, clippy.toml", "Fails as it does on main since #409: needless borrow at src/billing/period.rs:41."),
    ("test-unit", "src/**, tests/unit", "Reused from run 8790 at 7c1e9a4."),
    ("test-postgres", "src/sync/**, tests/sync, Postgres 17.2", "Flaky: passed and failed on the same inputs. Stays red."),
    ("test-e2e", "src/**, tests/e2e.rs", "Running: 1m 12s of about 2m 40s."),
    ("index", "src/**", "Reused from run 8790 at 7c1e9a4."),
];

/// One step of a job: name, start and length in seconds.
type Step = (&'static str, f32, f32);

/// A job's steps for the deep dive, and its log lines.
const STEPS: &[(&str, &[Step], &[&str])] = &[
    (
        "lint",
        &[("checkout", 0.0, 2.0), ("restore cache", 2.0, 6.0), ("clippy -D warnings", 8.0, 29.0), ("report", 37.0, 1.0)],
        &[
            "    Checking ledger v0.4.0",
            "error: this expression creates a reference which is immediately dereferenced",
            "  --> src/billing/period.rs:41:23",
            "41 |     let days = used.days_in(&whole.start());",
            "error: could not compile `ledger` due to 1 previous error",
        ],
    ),
    (
        "test-postgres",
        &[("checkout", 0.0, 2.0), ("start Postgres 17.2", 2.0, 9.0), ("nextest sync", 11.0, 98.0), ("report", 109.0, 3.0)],
        &[
            "    FAIL [  4.112s] ledger::sync::retries_backoff",
            "thread 'retries_backoff' panicked: expected 3 attempts, saw 2",
            "passed on runs 8790 and 8801 with the same inputs",
        ],
    ),
    (
        "test-e2e",
        &[("checkout", 0.0, 2.0), ("restore cache", 2.0, 5.0), ("e2e", 7.0, 65.0)],
        &["    PASS [  2.004s] e2e::merge_queue_lands_in_order", "    PASS [  3.210s] e2e::refund_rounds_per_line", "  … running"],
    ),
];

/// How far one press of an arrow key moves the view, in points.
const KEY_PAN: f32 = 48.0;

/// The graph's height in its pane.
fn graph_h() -> f32 {
    if ui::phone() { 300.0 } else { 340.0 }
}

fn status(o: Outcome) -> Status {
    match o {
        Outcome::Failed | Outcome::Flaky => Status::Error,
        Outcome::Running => Status::Working,
        Outcome::Skipped => Status::Idle,
        Outcome::Passed | Outcome::Reused => Status::Done,
    }
}

/// The camera: the one the person moved, else the whole graph fit to its viewport (a phone's
/// width until the viewport is measured).
fn camera(s: &State) -> Camera {
    s.pipe.unwrap_or_else(|| {
        let view = if s.pipe_view[0] > 0.0 { s.pipe_view } else { [340.0, graph_h()] };
        Camera::fit(graph::layout(JOBS, &s.pipe_folded, &[]).size, view)
    })
}

/// The middle of the graph's viewport, where the zoom buttons zoom about.
fn center(s: &State) -> [f32; 2] {
    [s.pipe_view[0] / 2.0, s.pipe_view[1] / 2.0]
}

/// The job inspected: the one chosen, else the first red one.
pub(crate) fn inspected(s: &State) -> usize {
    s.pipe_job.filter(|i| *i < JOBS.len()).or_else(|| JOBS.iter().position(|j| j.outcome.red())).unwrap_or(0)
}

/// One node: a job, or a folded stage. Positions and sizes follow the camera; text keeps its size
/// and the outcome word shows only at full size (the icon still says it).
fn node(s: &State, n: &graph::Placed, cam: Camera, on_path: bool, p: &Pal) -> El {
    let [x, y, w, h] = n.rect;
    let z = cam.zoom;
    let (key, name, word, st, sel) = match n.node {
        Node::Job(i) => {
            let j = &JOBS[i];
            (format!("node-{}", j.name), j.name.to_string(), j.outcome.word().to_string(), status(j.outcome), inspected(s) == i)
        }
        Node::Stage { stage, jobs, worst } => (
            format!("node-stage-{stage}"),
            format!("{jobs} jobs"),
            format!("worst: {}", worst.word()),
            status(worst),
            JOBS[inspected(s)].stage == stage,
        ),
    };
    let border = if sel {
        p.accent
    } else if on_path && s.pipe_slowest {
        p.warn
    } else {
        p.line
    };
    let mut inner =
        row().gap(ui::sp::X2).center_y().child(ui::status(st, p)).child(col().shrink().min_w(0.0).child(ui::code(name.clone(), p.ink)));
    if z >= 0.9 {
        inner = inner.child(el().grow(1.0)).child(t(word.clone(), ui::meta(), p.muted));
    }
    let b = row()
        .key(key)
        .role("button")
        .label(format!("{name}, {word}"))
        .absolute(cam.pan[0] + x * z, cam.pan[1] + y * z)
        .w(w * z)
        .h(h * z)
        .px(ui::sp::X2)
        .center_y()
        .radius(ui::RADIUS)
        .fill(if sel { p.sel } else { p.bg })
        .border(if sel || (on_path && s.pipe_slowest) { 2.0 } else { 1.0 }, border)
        .hover(p.ink.alpha(0.04))
        .clip_rounded(ui::RADIUS)
        .child(inner);
    match n.node {
        Node::Job(i) => b.on_press(move |s: &mut State| {
            s.pipe_job = Some(i);
            s.detail_open = true;
        }),
        Node::Stage { stage, .. } => {
            b.help("Folded: press to show its jobs").on_press(move |s: &mut State| s.pipe_folded.retain(|f| *f != stage))
        }
    }
}

/// A stage's name above its column; pressing it folds or unfolds the stage.
fn stage_head(s: &State, stage: usize, cam: Camera, p: &Pal) -> El {
    let folded = s.pipe_folded.contains(&stage);
    let count = JOBS.iter().filter(|j| j.stage == stage).count();
    let x = cam.pan[0] + stage as f32 * graph::COL_W * cam.zoom;
    row()
        .key(format!("stage-{stage}"))
        .role("button")
        .expanded(!folded)
        .label(format!("{} · {count}", STAGES.get(stage).copied().unwrap_or("stage")))
        .help(if folded { "Show its jobs" } else { "Fold to one node" })
        .absolute(x, cam.pan[1])
        .h((graph::HEAD_H * cam.zoom - 4.0).max(12.0))
        .gap(ui::sp::X1)
        .center_y()
        .child(t(if folded { "▸" } else { "▾" }, ui::meta(), p.muted))
        .child(t(format!("{} · {count}", STAGES.get(stage).copied().unwrap_or("stage")), ui::meta(), p.muted))
        .on_press(move |s: &mut State| {
            if s.pipe_folded.contains(&stage) {
                s.pipe_folded.retain(|f| *f != stage);
            } else {
                s.pipe_folded.push(stage);
            }
        })
}

/// The graph: edges drawn as curves under the nodes, the stage names on top, all through the
/// camera.
fn graph_view(s: &State, p: &Pal) -> El {
    let path = graph::slowest(JOBS);
    let lay = graph::layout(JOBS, &s.pipe_folded, &path);
    let cam = camera(s);
    let (line, hot) = (p.muted.alpha(0.55), p.warn);
    let marked = s.pipe_slowest;
    let edges = lay.edges.clone();
    let curves = canvas_with(move |_, _| {
        let mut sh = Shape::new();
        for (a, b, on) in &edges {
            let (ax, ay) = (cam.pan[0] + a[0] * cam.zoom, cam.pan[1] + a[1] * cam.zoom);
            let (bx, by) = (cam.pan[0] + b[0] * cam.zoom, cam.pan[1] + b[1] * cam.zoom);
            let mid = (ax + bx) / 2.0;
            let d = format!("M {ax} {ay} C {mid} {ay} {mid} {by} {bx} {by}");
            let hot_edge = *on && marked;
            sh = sh.stroke_svg(&d, if hot_edge { 2.5 } else { 1.25 }, rune::LineCap::Round, if hot_edge { hot } else { line });
        }
        sh
    })
    .key("pipeline-edges")
    .absolute(0.0, 0.0)
    .w_full()
    .h_full();
    let mut g = el()
        .key("pipeline-graph")
        .role("group")
        .label("Pipeline graph: drag, arrow keys or Shift with the wheel to pan; pinch, or Ctrl or ⌘ with the wheel, to zoom")
        .focusable(true)
        // From the graph or a node in it. A modified arrow is someone else's.
        .on_key(|s: &mut State, ev: &KeyEvent, _tx: &mut Tx| {
            if ev.mods != Mods::default() {
                return false;
            }
            // The view moves the way the arrow points, so the graph moves the other way.
            let d = match ev.key {
                Key::Left => [KEY_PAN, 0.0],
                Key::Right => [-KEY_PAN, 0.0],
                Key::Up => [0.0, KEY_PAN],
                Key::Down => [0.0, -KEY_PAN],
                _ => return false,
            };
            s.pipe = Some(camera(s).pan_by(d));
            true
        })
        // A pinch on a touch screen or trackpad; Rune sends Ctrl with the wheel here too.
        .on_magnify(|s: &mut State, e: rune::MagnifyEvent, _tx: &mut Tx| {
            // A pinch's first and last events change nothing, and keep the fitted view.
            if e.delta != 0.0 {
                s.pipe = Some(camera(s).zoom_at((1.0 + e.delta).clamp(0.5, 2.0), [e.x, e.y]));
            }
            true
        })
        .w_full()
        .h(graph_h())
        .radius(ui::RADIUS)
        .fill(p.raised)
        .clip_rounded(ui::RADIUS)
        .on_wheel(|s: &mut State, e: rune::WheelEvent, _tx: &mut Tx| {
            // A plain scroll is the page's; with a modifier it is the graph's. Two fingers on a
            // touch screen move the graph, so what they pinch stays under them.
            let cam = camera(s);
            if e.mods.cmd || e.mods.ctrl {
                s.pipe = Some(cam.zoom_at((1.0 + e.dy * 0.01).clamp(0.5, 2.0), [e.x, e.y]));
            } else if e.mods.shift || (e.touch && (e.dx != 0.0 || e.dy != 0.0)) {
                s.pipe = Some(cam.pan_by([e.dx, e.dy]));
            } else {
                // A touch pan's first and last events move nothing, and are still the graph's.
                return e.touch;
            }
            true
        })
        .on_drag(|s: &mut State, d: &mut rune::Drag, _tx: &mut Tx| match d.phase {
            rune::Phase::Down => s.pipe_grab = camera(s).pan,
            // A press that doesn't move keeps the fitted view.
            _ if d.dx.abs() + d.dy.abs() > 2.0 => {
                s.pipe = Some(Camera { pan: [s.pipe_grab[0] + d.dx, s.pipe_grab[1] + d.dy], ..camera(s) })
            }
            _ => {}
        })
        .on_layout(|s: &mut State, r: [f32; 4]| s.pipe_view = [r[2], r[3]])
        .child(curves);
    for n in &lay.nodes {
        let on = matches!(n.node, Node::Job(i) if path.contains(&i));
        g = g.child(node(s, n, cam, on, p));
    }
    for stage in 0..graph::stages(JOBS) {
        g = g.child(stage_head(s, stage, cam, p));
    }
    g
}

/// The controls over the graph: zoom out and in, fit, and the slowest path.
fn controls(s: &State, p: &Pal) -> El {
    let path = graph::slowest(JOBS);
    let secs: u32 = path.iter().map(|i| JOBS[*i].spent()).sum();
    row()
        .key("pipeline-controls")
        .w_full()
        .gap(ui::sp::X2)
        .center_y()
        .child(
            ui::btn("zoom-out".into(), "−", Btn::Secondary, p)
                .label("Zoom out")
                .on_press(|s: &mut State| s.pipe = Some(camera(s).zoom_at(0.8, center(s)))),
        )
        .child(
            ui::btn("zoom-in".into(), "+", Btn::Secondary, p)
                .label("Zoom in")
                .on_press(|s: &mut State| s.pipe = Some(camera(s).zoom_at(1.25, center(s)))),
        )
        .child(ui::btn("zoom-fit".into(), "Fit", Btn::Secondary, p).on_press(|s: &mut State| s.pipe = None))
        .child(el().grow(1.0))
        .child(
            ui::btn("slowest".into(), "Slowest path", Btn::Secondary, p)
                .label(if s.pipe_slowest { "Slowest path, shown" } else { "Slowest path" })
                .help(format!("{}: {secs}s", path.iter().map(|i| JOBS[*i].name).collect::<Vec<_>>().join(" → ")))
                .on_press(|s: &mut State| s.pipe_slowest = !s.pipe_slowest),
        )
}

/// The quick inspect: what the job did, without leaving the graph; its steps, spans and log
/// unfold in place.
fn inspect(s: &State, p: &Pal) -> El {
    let i = inspected(s);
    let j = &JOBS[i];
    let (_, inputs, line) = ABOUT.iter().find(|a| a.0 == j.name).copied().unwrap_or((j.name, "", ""));
    let mut c = col()
        .key("pipeline-inspect")
        .w_full()
        .gap(ui::sp::X3)
        .child(row().gap(ui::sp::X2).center_y().child(t(j.name, ui::mono(), p.ink)).child(ui::status_word(status(j.outcome), p)))
        .child(ui::para(line, p.ink))
        .child(ui::kv("Inputs", inputs, p))
        .child(ui::kv(
            "Time",
            if j.spent() == 0 { format!("none on this run; about {}s when it runs", j.secs) } else { format!("{}s", j.secs) },
            p,
        ));
    if j.name == "lint" {
        c = c.child(ui::agent_text("waaagh-ops", "grant g-ops-3", "Fixing it on main in #417: 1 of 3 jobs done.", p));
    }
    let Some((_, steps, log)) = STEPS.iter().find(|x| x.0 == j.name) else { return c };
    let open = s.is_open("pipeline-dive");
    c = c.child(ui::fold_line(
        "pipeline-dive",
        format!("Steps, spans and log · {}", steps.len()),
        "Every step with its time, then the log.",
        open,
        p,
    ));
    if open {
        let total = steps.iter().map(|x| x.1 + x.2).fold(0.0_f32, f32::max).max(1.0);
        let mut spans = col().key("pipeline-spans").w_full().gap(ui::sp::X1);
        for (name, start, len) in steps.iter() {
            spans = spans.child(
                row()
                    .w_full()
                    .gap(ui::sp::X2)
                    .center_y()
                    .help(format!("{name}: starts at {start}s, takes {len}s"))
                    .child(t(*name, ui::small(), p.ink).w(130.0))
                    .child(
                        row()
                            .grow(1.0)
                            .h(10.0)
                            .child(el().w_frac(start / total).h(10.0))
                            .child(el().w_frac((len / total).max(0.01)).h(10.0).fill(p.accent.alpha(0.7))),
                    )
                    .child(t(format!("{len}s"), ui::meta(), p.muted).w(40.0)),
            );
        }
        let mut lines = col().key("pipeline-log").w_full().px(ui::sp::X3).py(ui::sp::X2).gap(1.0).radius(ui::RADIUS).fill(p.raised);
        for l in log.iter() {
            lines = lines
                .child(ui::code(*l, if l.starts_with("error") || l.contains("FAIL") || l.contains("panicked") { p.bad } else { p.ink }));
        }
        c = c.child(spans).child(ui::wide("pipeline-log-wide", 420.0, lines));
    }
    c
}

const SOURCE: &[&str] = &[
    "// mek/pull-request.js: runs on each pull request, on the files after the merge.",
    "export default function (change) {",
    "  const p = plan(config);",
    "  lockRules({ deny: ['aws-lc-sys'] });",
    "  repoRules();",
    "  const build = p.job('build', { inputs: ['src/**', 'Cargo.lock'] });",
    "  for (const t of ['lint', 'test-unit', 'test-postgres', 'test-e2e', 'index'])",
    "    p.job(t, { after: build });",
    "  if (change.touches('docs/**')) p.job('docs');",
    "  return p;",
    "}",
];

#[inline(never)]
fn render(s: &State, cx: &mut Cx<State>) -> El {
    let p = ui::pal(s.dark(cx));
    let source = || {
        let mut src = col().key("pipeline-source").w_full().px(ui::sp::X3).py(ui::sp::X2).gap(1.0).radius(ui::RADIUS).fill(p.raised);
        for l in SOURCE {
            src = src.child(ui::code(*l, p.ink));
        }
        ui::wide("pipeline-src", 520.0, src)
    };
    let main = col().key("pipeline-main").w_full().gap(ui::sp::X2).child(controls(s, &p)).child(graph_view(s, &p));
    let side = col().w_full().gap(ui::sp::X4).child(inspect(s, &p)).child(ui::more(s, "pipeline-src", "Source", source, &p));
    let line = graph::question(CHANGE, JOBS);
    col().key("pipeline").w_full().h_full().gap(ui::sp::X4).child(ui::head(s, "Pipeline", "mek/pull-request.js", "pipeline", &p)).child(
        ui::ask_q(
            s,
            "pipeline",
            Some(crate::choices::statement(&line, true)),
            None,
            || ui::split(s, "pipeline-body", main, side, 440.0, 520.0, false, &p),
            &p,
        ),
    )
}
