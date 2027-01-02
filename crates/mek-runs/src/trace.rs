//! A run's trace: a tree of timed spans, and the time in each span that nothing accounts for.
//!
//! The owner's rule (#189): every millisecond of a run is attributed. A span's time is either covered by its
//! children or, when it has none, is its own named work. What its children leave uncovered, and what it doesn't
//! declare as its own ([`Trace::own`]), is [`Trace::unattributed`]: a gap nobody named, and a bug above a small budget.
//!
//! Times are milliseconds on mek's [`Clock`](mek_core::clock::Clock), read by the caller: this module reads no
//! clock, so the tests drive it with exact numbers.
//!
//! A store keeps a trace as JSON ([`Trace::to_json`]), each span with its unattributed time.

use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt;

/// The most spans a stored trace has.
pub const MAX_SPANS: usize = 2_000;

/// The longest stored trace, as JSON, in bytes.
pub const MAX_BYTES: usize = 1 << 20;

/// A span in one [`Trace`]. Only meaningful in the trace that made it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SpanId(usize);

impl SpanId {
    /// Its place among the trace's spans ([`Trace::at`]).
    pub fn index(self) -> usize {
        self.0
    }
}

/// One timed part of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    /// What the time was spent on: a stage (`plan`), a call (`github GET /repos/{owner}/{repo}/pulls/{n}`).
    pub name: String,
    /// `None` for the root.
    pub parent: Option<SpanId>,
    /// Milliseconds on mek's clock.
    pub start: i64,
    /// `None` while the span is open.
    pub end: Option<i64>,
    /// Milliseconds of the span that are its own work, beside its children's.
    pub own: i64,
    /// What varies between spans of one name: a GitHub path, a job's id, a status.
    pub attributes: BTreeMap<String, String>,
}

impl Span {
    fn new(name: &str, parent: Option<SpanId>, start: i64) -> Span {
        Span { name: name.to_owned(), parent, start, end: None, own: 0, attributes: BTreeMap::new() }
    }

    /// Its length, once closed. A span closed before it started is 0, never negative.
    pub fn millis(&self) -> Option<i64> {
        self.end.map(|end| end.saturating_sub(self.start).max(0))
    }
}

/// The spans of one run attempt, the first being the root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trace {
    spans: Vec<Span>,
}

impl Trace {
    /// A trace whose root, `name`, starts at `start`.
    pub fn new(name: &str, start: i64) -> Self {
        Trace { spans: vec![Span::new(name, None, start)] }
    }

    /// The root span.
    pub fn root(&self) -> SpanId {
        SpanId(0)
    }

    /// Opens a child of `parent`. A child that starts before its parent is clipped to it when time is counted.
    pub fn open(&mut self, parent: SpanId, name: &str, start: i64) -> SpanId {
        self.spans.push(Span::new(name, Some(parent), start));
        SpanId(self.spans.len() - 1)
    }

    /// Closes a span at `end`. Closing it again moves its end: the last close counts.
    pub fn close(&mut self, span: SpanId, end: i64) {
        if let Some(s) = self.spans.get_mut(span.0) {
            s.end = Some(end);
        }
    }

    /// A child that started and ended already, such as a part known from two marks.
    pub fn record(&mut self, parent: SpanId, name: &str, start: i64, end: i64) -> SpanId {
        let id = self.open(parent, name, start);
        self.close(id, end);
        id
    }

    /// Says more of a span. The last value of a name counts.
    pub fn note(&mut self, span: SpanId, name: &str, value: impl fmt::Display) {
        if let Some(s) = self.spans.get_mut(span.0) {
            s.attributes.insert(name.to_owned(), value.to_string());
        }
    }

    /// Declares `millis` more of a span as its own work, which no child covers.
    pub fn own(&mut self, span: SpanId, millis: i64) {
        if let Some(s) = self.spans.get_mut(span.0) {
            s.own = s.own.saturating_add(millis.max(0));
        }
    }

    /// Closes every span still open, the root included, at `end`.
    pub fn close_all(&mut self, end: i64) {
        for span in &mut self.spans {
            if span.end.is_none() {
                span.end = Some(end);
            }
        }
    }

    /// The span at a place, if there is one.
    pub fn at(&self, index: usize) -> Option<SpanId> {
        (index < self.spans.len()).then_some(SpanId(index))
    }

    /// The span, if it belongs to this trace.
    pub fn span(&self, span: SpanId) -> Option<&Span> {
        self.spans.get(span.0)
    }

    /// Every span with its id, the root first, then in the order they were opened.
    pub fn spans(&self) -> impl Iterator<Item = (SpanId, &Span)> {
        self.spans.iter().enumerate().map(|(i, s)| (SpanId(i), s))
    }

    /// The direct children of `span`, in the order they were opened.
    pub fn children(&self, span: SpanId) -> impl Iterator<Item = (SpanId, &Span)> {
        self.spans().filter(move |(_, s)| s.parent == Some(span))
    }

    /// The time in `span` that none of its closed children covers, less what it declares as its own work. A span with no
    /// children is its own work: 0. `None` while `span` is open.
    pub fn unattributed(&self, span: SpanId) -> Option<i64> {
        let uncovered = self.uncovered(span)?;
        Some(uncovered.saturating_sub(self.span(span)?.own).max(0))
    }

    fn uncovered(&self, span: SpanId) -> Option<i64> {
        let me = self.span(span)?;
        let end = me.end?;
        let start = me.start;
        let length = end.saturating_sub(start).max(0);
        let mut covered: Vec<(i64, i64)> = self
            .children(span)
            .filter_map(|(_, child)| Some((child.start.max(start), child.end?.min(end))))
            .filter(|(from, to)| from < to)
            .collect();
        if covered.is_empty() {
            return if self.children(span).next().is_some() { Some(length) } else { Some(0) };
        }
        covered.sort_unstable();
        let mut sum = 0i64;
        let (mut from, mut to) = covered[0];
        for &(f, t) in &covered[1..] {
            if f > to {
                sum = sum.saturating_add(to - from);
                (from, to) = (f, t);
            } else {
                to = to.max(t);
            }
        }
        sum = sum.saturating_add(to - from);
        Some(length.saturating_sub(sum).max(0))
    }

    /// The closed span with the most unattributed time, and that time; `None` if every closed span has none.
    pub fn worst_gap(&self) -> Option<(SpanId, i64)> {
        self.spans()
            .filter_map(|(id, _)| Some((id, self.unattributed(id)?)))
            .filter(|&(_, gap)| gap > 0)
            .max_by_key(|&(id, gap)| (gap, std::cmp::Reverse(id.0)))
    }

    /// The trace as a store keeps it: `{"spans": [...]}`, the root first and each parent by its place in the list.
    pub fn to_json(&self) -> Value {
        let span = |(id, s): (SpanId, &Span)| {
            let mut fields = Map::new();
            fields.insert("name".to_owned(), json!(s.name));
            fields.insert("start".to_owned(), json!(s.start));
            let more = [("parent", s.parent.map(|p| json!(p.0))), ("end", s.end.map(Value::from))];
            let own = (s.own > 0).then(|| json!(s.own));
            let attributes = (!s.attributes.is_empty()).then(|| json!(s.attributes));
            let rest = [("own", own), ("attributes", attributes), ("unattributed", self.unattributed(id).map(Value::from))];
            fields.extend(more.into_iter().chain(rest).filter_map(|(name, value)| Some((name.to_owned(), value?))));
            Value::Object(fields)
        };
        json!({ "spans": self.spans().map(span).collect::<Vec<_>>() })
    }

    /// The trace that [`Trace::to_json`] wrote; `None` for anything else. The unattributed time is counted again.
    pub fn from_json(value: &Value) -> Option<Trace> {
        let mut spans = Vec::new();
        for (at, span) in value.get("spans")?.as_array()?.iter().enumerate() {
            let parent = match span.get("parent") {
                Some(parent) => Some(SpanId(usize::try_from(parent.as_u64()?).ok().filter(|parent| *parent < at)?)),
                None => None,
            };
            if parent.is_none() != (at == 0) {
                return None;
            }
            let number = |name: &str| match span.get(name) {
                Some(value) => value.as_i64().map(Some),
                None => Some(None),
            };
            let attributes = match span.get("attributes") {
                Some(all) => all.as_object()?.iter().map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect::<Option<_>>()?,
                None => BTreeMap::new(),
            };
            spans.push(Span {
                name: span.get("name")?.as_str()?.to_owned(),
                parent,
                start: number("start")??,
                end: number("end")?,
                own: number("own")?.unwrap_or(0),
                attributes,
            });
        }
        (!spans.is_empty()).then_some(Trace { spans })
    }

    /// The JSON, if a store may keep it: every span is closed, there aren't too many, and Postgres can store the text.
    pub(crate) fn stored(&self) -> Result<Value, &'static str> {
        if self.spans.iter().any(|s| s.end.is_none()) {
            return Err("has an open span");
        }
        if self.spans.len() > MAX_SPANS {
            return Err("has too many spans");
        }
        let texts = |s: &Span| s.attributes.iter().any(|(name, value)| name.contains('\0') || value.contains('\0'));
        if self.spans.iter().any(|s| s.name.contains('\0') || texts(s)) {
            return Err("has a NUL character");
        }
        let value = self.to_json();
        if value.to_string().len() > MAX_BYTES { Err("is too long") } else { Ok(value) }
    }

    fn depth(&self, mut span: SpanId) -> usize {
        let mut depth = 0;
        while let Some(parent) = self.span(span).and_then(|s| s.parent) {
            depth += 1;
            span = parent;
            if depth > self.spans.len() {
                break;
            }
        }
        depth
    }
}

/// A trace's root and its direct children as text ([`Trace::stages`]).
pub struct TopOf<'a>(&'a Trace);

impl fmt::Display for TopOf<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.write(f, 1)
    }
}

/// The tree as text, one span a line, indented by depth: `plan  312 ms  (unattributed 4 ms)`.
impl fmt::Display for Trace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(f, usize::MAX)
    }
}

impl Trace {
    /// The tree without the calls in each stage, for a log line: a run makes hundreds.
    pub fn stages(&self) -> TopOf<'_> {
        TopOf(self)
    }

    /// The spans at most `deepest` under the root.
    fn write(&self, f: &mut fmt::Formatter<'_>, deepest: usize) -> fmt::Result {
        let mut order = Vec::with_capacity(self.spans.len());
        let mut stack = vec![self.root()];
        while let Some(span) = stack.pop() {
            order.push(span);
            let mut kids: Vec<SpanId> = self.children(span).map(|(id, _)| id).collect();
            kids.reverse();
            stack.extend(kids);
        }
        for span in order {
            let Some(s) = self.span(span) else { continue };
            let depth = self.depth(span);
            if depth > deepest {
                continue;
            }
            let indent = "  ".repeat(depth);
            match (s.millis(), self.unattributed(span)) {
                (Some(ms), Some(gap)) if gap > 0 => writeln!(f, "{indent}{}  {ms} ms  (unattributed {gap} ms)", s.name)?,
                (Some(ms), _) => writeln!(f, "{indent}{}  {ms} ms", s.name)?,
                (None, _) => writeln!(f, "{indent}{}  open", s.name)?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_children_leave_nothing_unattributed() {
        let mut t = Trace::new("run", 0);
        let root = t.root();
        t.record(root, "queue", 0, 10);
        t.record(root, "plan", 10, 40);
        t.record(root, "jobs", 40, 90);
        t.record(root, "checks", 90, 100);
        t.close(root, 100);
        assert_eq!(t.unattributed(root), Some(0));
        assert_eq!(t.worst_gap(), None);
    }

    #[test]
    fn a_gap_between_children_is_unattributed() {
        let mut t = Trace::new("run", 0);
        let root = t.root();
        t.record(root, "plan", 0, 30);
        t.record(root, "jobs", 45, 100);
        t.close(root, 100);
        assert_eq!(t.unattributed(root), Some(15));
        assert_eq!(t.worst_gap(), Some((root, 15)));
    }

    #[test]
    fn overlapping_children_count_once() {
        let mut t = Trace::new("jobs", 0);
        let root = t.root();
        t.record(root, "lockRules", 0, 60);
        t.record(root, "repoRules", 10, 50);
        t.record(root, "plan", 55, 80);
        t.close(root, 100);
        assert_eq!(t.unattributed(root), Some(20));
    }

    #[test]
    fn children_outside_their_parent_are_clipped() {
        let mut t = Trace::new("run", 10);
        let root = t.root();
        t.record(root, "early", 0, 20);
        t.record(root, "late", 90, 200);
        t.close(root, 100);
        assert_eq!(t.unattributed(root), Some(80 - 10));
    }

    #[test]
    fn a_leaf_is_its_own_work_and_an_open_span_has_no_answer() {
        let mut t = Trace::new("run", 0);
        let root = t.root();
        let plan = t.open(root, "plan", 0);
        assert_eq!(t.unattributed(root), None, "open");
        t.close(plan, 30);
        t.close(root, 30);
        assert_eq!(t.unattributed(plan), Some(0));
        assert_eq!(t.unattributed(root), Some(0));
    }

    #[test]
    fn only_open_children_leave_the_whole_span_unattributed() {
        let mut t = Trace::new("run", 0);
        let root = t.root();
        t.open(root, "plan", 0);
        t.close(root, 50);
        assert_eq!(t.unattributed(root), Some(50));
    }

    #[test]
    fn work_declared_as_its_own_is_attributed() {
        let mut t = Trace::new("run", 0);
        let root = t.root();
        t.record(root, "jobs", 0, 60);
        t.close(root, 100);
        t.own(root, 30);
        assert_eq!(t.unattributed(root), Some(10));
        t.own(root, 30);
        assert_eq!(t.unattributed(root), Some(0), "never negative");
    }

    #[test]
    fn a_store_gets_each_spans_unattributed_time_and_reads_the_trace_back() {
        let mut t = Trace::new("run", 5);
        let root = t.root();
        let plan = t.record(root, "plan", 5, 30);
        t.note(plan, "path", "/repos/{owner}/{repo}");
        t.close(root, 50);
        t.own(root, 1);
        let json = json!({ "spans": [
            { "name": "run", "start": 5, "end": 50, "own": 1, "unattributed": 19 },
            { "name": "plan", "parent": 0, "start": 5, "end": 30, "unattributed": 0,
              "attributes": { "path": "/repos/{owner}/{repo}" } },
        ] });
        assert_eq!(t.stored(), Ok(json.clone()));
        assert_eq!(Trace::from_json(&json), Some(t));
    }

    #[test]
    fn what_isnt_a_trace_is_none() {
        let span = |more: Value| {
            let mut span = json!({ "name": "a", "start": 0 });
            span.as_object_mut().expect("an object").extend(more.as_object().expect("an object").clone());
            span
        };
        let root = || span(json!({}));
        for bad in [
            json!(null),
            json!({ "spans": [] }),
            json!({ "spans": [span(json!({ "parent": 0 }))] }),
            json!({ "spans": [root(), root()] }),
            json!({ "spans": [root(), span(json!({ "parent": 1 }))] }),
            json!({ "spans": [span(json!({ "end": "1" }))] }),
            json!({ "spans": [span(json!({ "attributes": { "a": 1 } }))] }),
            json!({ "spans": [{ "name": "a" }] }),
        ] {
            assert_eq!(Trace::from_json(&bad), None, "{bad}");
        }
        assert!(Trace::from_json(&json!({ "spans": [root(), span(json!({ "parent": 0 }))] })).is_some());
    }

    #[test]
    fn a_store_refuses_what_it_cant_keep() {
        let closed = |name: &str| {
            let mut t = Trace::new(name, 0);
            t.close_all(1);
            t
        };
        assert!(closed("run").stored().is_ok());
        assert_eq!(Trace::new("run", 0).stored(), Err("has an open span"));
        assert_eq!(closed("a\0").stored(), Err("has a NUL character"));
        let (mut noted, mut long, mut many) = (closed("run"), closed("run"), closed("run"));
        noted.note(noted.root(), "path", "\0");
        assert_eq!(noted.stored(), Err("has a NUL character"));
        long.note(long.root(), "path", "x".repeat(MAX_BYTES));
        assert_eq!(long.stored(), Err("is too long"));
        for _ in 0..MAX_SPANS {
            many.record(many.root(), "kid", 0, 1);
        }
        assert_eq!(many.stored(), Err("has too many spans"));
    }

    #[test]
    fn close_all_ends_what_is_open() {
        let mut t = Trace::new("run", 0);
        let root = t.root();
        let checks = t.open(root, "checks", 5);
        t.close_all(9);
        assert_eq!(t.span(checks).and_then(Span::millis), Some(4));
        assert_eq!(t.span(root).and_then(Span::millis), Some(9));
    }

    #[test]
    fn the_tree_prints_with_its_gaps() {
        let mut t = Trace::new("run", 0);
        let root = t.root();
        let plan = t.record(root, "plan", 0, 30);
        t.record(plan, "github GET /repos/{owner}/{repo}/pulls/{n}", 2, 20);
        t.record(root, "jobs", 30, 50);
        t.close(root, 50);
        assert_eq!(
            t.to_string(),
            "run  50 ms\n  plan  30 ms  (unattributed 12 ms)\n    github GET /repos/{owner}/{repo}/pulls/{n}  18 ms\n  jobs  20 ms\n"
        );
        assert_eq!(t.stages().to_string(), "run  50 ms\n  plan  30 ms  (unattributed 12 ms)\n  jobs  20 ms\n");
    }

    mod props {
        use super::super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        /// Unattributed time is never negative, never more than the span, and is exactly the span minus the
        /// union of its children, checked against a millisecond-by-millisecond count.
        #[test]
        fn unattributed_is_the_span_minus_the_union_of_its_children() {
            let child = gens::tuple((gens::i64_range(-20..=120), gens::i64_range(0..=60)));
            property(gens::vec(child, 0..=8), |_cx, kids: Vec<(i64, i64)>| {
                let mut t = Trace::new("run", 0);
                let root = t.root();
                for &(start, len) in &kids {
                    t.record(root, "kid", start, start + len);
                }
                t.close(root, 100);
                let gap = t.unattributed(root).expect("closed");
                let counted = if kids.is_empty() {
                    0
                } else {
                    (0..100i64).filter(|&ms| !kids.iter().any(|&(s, l)| s <= ms && ms < s + l)).fold(0i64, |n, _| n + 1)
                };
                prop_assert!((0..=100).contains(&gap), "{gap}");
                prop_assert_eq!(gap, counted);
            })
            .check();
        }
    }
}
