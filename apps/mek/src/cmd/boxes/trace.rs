//! `mek box run --trace` (#280): where every millisecond of a box run went, as a tree whose root is the run's wall
//! time. Each span with children says what its children don't cover, as `unattributed`, so the tree always sums to
//! the wall time and an unknown wait shows up by name instead of hiding in a total.
//!
//! The command line times its own steps (diff, scan, upload, the request); mek answers the rest with the run's end:
//! booking and starting the machine, the machine's own phases from its report, and settling. What lies between, such
//! as the machine's boot and the log's way back, is the unattributed time of the span that holds it.

use std::fmt::Write as _;
use std::time::Duration;

use serde_json::Value;

/// One span: its name, its milliseconds, a note, and the spans inside it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Span {
    pub(super) name: &'static str,
    pub(super) ms: u64,
    pub(super) note: String,
    pub(super) children: Vec<Span>,
}

impl Span {
    fn leaf(name: &'static str, ms: u64) -> Span {
        Span { name, ms, note: String::new(), children: Vec::new() }
    }

    fn with(mut self, children: Vec<Span>) -> Span {
        self.children = children.into_iter().filter(|c| c.ms > 0 || !c.children.is_empty()).collect();
        self
    }

    fn noted(mut self, note: impl Into<String>) -> Span {
        self.note = note.into();
        self
    }

    /// What the children don't cover. Children that overlap or overrun their parent leave none.
    pub(super) fn unattributed(&self) -> u64 {
        let covered = self.children.iter().map(|c| c.ms).fold(0_u64, u64::saturating_add);
        self.ms.saturating_sub(covered)
    }
}

/// The command line's own marks, each from the command's start.
#[derive(Clone, Copy, Debug)]
pub(super) struct Local {
    pub(super) diffed: Duration,
    pub(super) scanned: Duration,
    pub(super) uploaded: Duration,
    /// mek's answer to the run request.
    pub(super) asked: Duration,
    pub(super) first_output: Option<Duration>,
    pub(super) wall: Duration,
    /// The bytes of the changed files, sent or already on mek.
    pub(super) bytes: usize,
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// The run's tree from the command line's marks and mek's `timing` (the log's last answer; `null` when mek had none).
pub(super) fn tree(local: &Local, timing: &Value) -> Span {
    let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or_default();
    let phases = timing.get("phases").unwrap_or(&Value::Null);
    let source = Span::leaf("source", n(phases, "source_ms")).with(vec![Span::leaf("overlay", n(phases, "overlay_ms"))]);
    let fetch = Span::leaf("fetch", n(phases, "fetch_ms")).with(vec![
        source,
        Span::leaf("ready", n(phases, "ready_ms")),
        Span::leaf("restore", n(phases, "restore_ms")),
        Span::leaf("download", n(phases, "download_ms")),
        Span::leaf("save", n(phases, "save_ms")),
    ]);
    let machine = Span::leaf("machine", n(timing, "report_ms"))
        .with(vec![Span::leaf("spec", n(phases, "spec_ms")), fetch, Span::leaf("command", n(phases, "run_ms"))])
        .noted(match timing.get("taken_over").and_then(Value::as_str) {
            None => "its boot and the report's way back are unattributed",
            Some("booked") => "an earlier attempt began it: its start is in here, unattributed, as its boot is",
            Some(_) => "an earlier attempt began it: how long its start and boot took isn't known",
        });
    let steps = timing.get("start_steps").and_then(Value::as_str).unwrap_or_default();
    let wait = local.wall.saturating_sub(local.asked);
    let first = local.first_output.map_or_else(|| "no output".to_owned(), |d| format!("first output at {} ms", ms(d)));
    let wait = Span::leaf("wait", ms(wait))
        .with(vec![Span::leaf("start", n(timing, "start_ms")).noted(steps), machine, Span::leaf("settle", n(timing, "settle_ms"))])
        .noted(format!("{first}; the log's way back is unattributed"));
    Span::leaf("box run", ms(local.wall)).with(vec![
        Span::leaf("diff", ms(local.diffed)),
        Span::leaf("scan", ms(local.scanned.saturating_sub(local.diffed))),
        Span::leaf("upload", ms(local.uploaded.saturating_sub(local.scanned))).noted(format!("{} KB changed", local.bytes / 1024)),
        Span::leaf("ask", ms(local.asked.saturating_sub(local.uploaded))).noted("mek records the manifest and books the box"),
        wait,
    ])
}

/// The tree, one span a line, indented by depth, with each parent's unattributed time after its children.
pub(super) fn render(root: &Span) -> String {
    fn line(out: &mut String, depth: usize, name: &str, ms: u64, note: &str) {
        let pad = "  ".repeat(depth);
        let note = if note.is_empty() { String::new() } else { format!("  ({note})") };
        let _ = writeln!(out, "mek box: trace: {pad}{name:<w$} {ms:>8} ms{note}", w = 14_usize.saturating_sub(pad.len()));
    }
    fn walk(out: &mut String, span: &Span, depth: usize) {
        line(out, depth, span.name, span.ms, &span.note);
        for child in &span.children {
            walk(out, child, depth.saturating_add(1));
        }
        if !span.children.is_empty() {
            line(out, depth.saturating_add(1), "unattributed", span.unattributed(), "");
        }
    }
    let mut out = String::new();
    walk(&mut out, root, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn local() -> Local {
        Local {
            diffed: Duration::from_millis(40),
            scanned: Duration::from_millis(70),
            uploaded: Duration::from_millis(400),
            asked: Duration::from_millis(650),
            first_output: Some(Duration::from_millis(9_000)),
            wall: Duration::from_millis(60_000),
            bytes: 10 << 10,
        }
    }

    fn timing() -> Value {
        json!({
            "start_ms": 1_200, "start_steps": "update 0.4 s, start 0.8 s", "report_ms": 57_000, "settle_ms": 600,
            "phases": {"spec_ms": 30, "fetch_ms": 5_000, "source_ms": 3_000, "overlay_ms": 200, "ready_ms": 500, "run_ms": 51_000},
        })
    }

    /// Every span with children: its children and its unattributed time sum to it.
    fn sums(span: &Span) {
        if !span.children.is_empty() {
            let covered: u64 = span.children.iter().map(|c| c.ms).sum();
            assert_eq!(covered + span.unattributed(), span.ms.max(covered), "{}", span.name);
        }
        span.children.iter().for_each(sums);
    }

    #[test]
    fn a_runs_spans_sum_to_its_wall_time() {
        let root = tree(&local(), &timing());
        assert_eq!(root.ms, 60_000);
        sums(&root);
        let names: Vec<&str> = root.children.iter().map(|c| c.name).collect();
        assert_eq!(names, ["diff", "scan", "upload", "ask", "wait"]);
        let wait = &root.children[4];
        assert_eq!(wait.ms, 59_350);
        assert_eq!(wait.unattributed(), 59_350 - 1_200 - 57_000 - 600, "the log's way back");
        let machine = &wait.children[1];
        assert_eq!(machine.unattributed(), 57_000 - 30 - 5_000 - 51_000, "boot and report");
        let text = render(&root);
        assert!(text.contains("overlay") && text.contains("update 0.4 s, start 0.8 s"), "{text}");
        assert_eq!(text.lines().filter(|l| l.contains("unattributed  ")).count(), 5, "{text}");
    }

    #[test]
    fn a_run_mek_restarted_under_says_what_its_start_is_in() {
        let mut timing = timing();
        (timing["start_ms"], timing["taken_over"]) = (json!(0), json!("booked"));
        assert!(render(&tree(&local(), &timing)).contains("its start is in here"));
        timing["taken_over"] = json!("unknown");
        assert!(render(&tree(&local(), &timing)).contains("isn't known"));
        timing["taken_over"] = Value::Null;
        assert!(!render(&tree(&local(), &timing)).contains("earlier attempt"));
    }

    #[test]
    fn a_run_mek_has_no_timing_for_is_all_its_own_steps_and_one_unknown_wait() {
        let root = tree(&local(), &Value::Null);
        sums(&root);
        let wait = root.children.last().expect("a wait");
        assert_eq!(wait.children, Vec::new());
        assert_eq!(wait.ms, 59_350);
    }
}
