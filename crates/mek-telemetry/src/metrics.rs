//! Prometheus/OpenMetrics metrics.
//!
//! One [`Metrics`] per process, shared by `Arc`. Label sets are bounded by design: HTTP routes are
//! the *matched* route templates, never raw paths.

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{Histogram, exponential_buckets};
use prometheus_client::metrics::info::Info;
use prometheus_client::registry::Registry;
use std::sync::Mutex;
use std::time::Duration;

/// `Content-Type` for [`Metrics::render`].
pub const CONTENT_TYPE: &str = "application/openmetrics-text; version=1.0.0; charset=utf-8";

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct HttpLabels {
    pub method: String,
    pub route: String,
    pub status: u16,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct RouteLabels {
    pub method: String,
    pub route: String,
}

/// A part of push-to-verdict. A closed set: these are the only label values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// Delivery accepted and queued → the worker takes the job up.
    Queue,
    /// Taken up → the pull request and its files read and the run opened.
    Plan,
    /// The pipeline's program running → its jobs answered.
    Jobs,
    /// Jobs answered → the checks and the `mek` verdict posted.
    Checks,
}

impl Part {
    pub const ALL: &[Part] = &[Part::Queue, Part::Plan, Part::Jobs, Part::Checks];

    pub fn as_str(self) -> &'static str {
        match self {
            Part::Queue => "queue",
            Part::Plan => "plan",
            Part::Jobs => "jobs",
            Part::Checks => "checks",
        }
    }
}

/// How a parse of a merge's files ended. A closed set: these are the only label values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parsed {
    /// It gave its answer.
    Judged,
    /// The files were refused.
    Refused,
    /// Over the limit on memory.
    Size,
    /// Over the limit on processor time.
    Work,
    /// Over the limit on the clock.
    Wait,
    /// It ended for another reason.
    Stopped,
    /// Its turn didn't come.
    Busy,
}

impl Parsed {
    pub fn as_str(self) -> &'static str {
        match self {
            Parsed::Judged => "judged",
            Parsed::Refused => "refused",
            Parsed::Size => "size",
            Parsed::Work => "work",
            Parsed::Wait => "wait",
            Parsed::Stopped => "stopped",
            Parsed::Busy => "busy",
        }
    }
}

/// How a parse ended, as [`Parsed`] says it.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct ParseLabels {
    pub outcome: String,
}

/// A span of a run's trace that has children. Bounded: span names are mek's own, never a path or an id.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct SpanLabels {
    pub span: String,
}

/// A span of a run's trace, by its name: bounded as [`SpanLabels`].
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct NameLabels {
    pub name: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct PartLabels {
    pub part: String,
}

/// What a look judged: `pull` or `group`. A closed set.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct LookLabels {
    pub kind: String,
}

/// Buckets for GitHub API requests per verdict: 4 … 512.
fn calls_histogram() -> Histogram {
    Histogram::new(exponential_buckets(4.0, 2.0, 8))
}

fn latency_histogram() -> Histogram {
    // 0.25 ms … ~8 s.
    Histogram::new(exponential_buckets(0.000_25, 2.0, 16))
}

/// Buckets for push-to-verdict and its parts: 0.25 s … 30 s, with 1.0 s so `le="1"` counts the
/// pushes under one second (docs/design.md, "One second").
fn verdict_histogram() -> Histogram {
    Histogram::new([0.25, 0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 5.0, 10.0, 30.0])
}

/// Buckets for a span of a run's trace, from one request to jobs that wait for a machine: 1 ms … ~9 min.
fn span_histogram() -> Histogram {
    Histogram::new(exponential_buckets(0.001, 2.0, 20))
}

/// A non-negative duration in seconds.
fn seconds(millis: i64) -> f64 {
    millis.max(0) as f64 / 1000.0
}

pub struct Metrics {
    registry: Mutex<Registry>,
    pub http_requests: Family<HttpLabels, Counter>,
    pub http_duration: Family<RouteLabels, Histogram>,
    pub http_in_flight: Gauge,
    pub push_to_verdict: Histogram,
    pub webhook_delivery: Histogram,
    pub run: Histogram,
    pub job_compute: Histogram,
    pub verdict_part: Family<PartLabels, Histogram>,
    pub span: Family<NameLabels, Histogram>,
    pub unattributed: Family<SpanLabels, Histogram>,
    pub queue_verdict: Histogram,
    pub queue_run: Histogram,
    pub queue_job_compute: Histogram,
    pub api_calls: Family<LookLabels, Histogram>,
    pub parses: Family<ParseLabels, Counter>,
    pub parse_work: Family<ParseLabels, Histogram>,
    pub mirrors_behind: Gauge,
    pub mirrors_failing: Gauge,
    pub mirror_fetches_failed: Counter,
}

impl Metrics {
    /// A registry under `prefix` (e.g. `mek`) with build info for `version`.
    pub fn new(prefix: &str, version: &str) -> Self {
        let mut root = Registry::with_prefix(prefix);
        root.register("build", "Build information", Info::new(vec![("version".to_string(), version.to_string())]));

        let http_requests = Family::<HttpLabels, Counter>::default();
        let http_duration = Family::<RouteLabels, Histogram>::new_with_constructor(latency_histogram as fn() -> Histogram);
        let http_in_flight = Gauge::default();
        root.register("http_requests", "HTTP requests by matched route and status", http_requests.clone());
        root.register("http_request_duration_seconds", "HTTP request latency by matched route", http_duration.clone());
        root.register("http_requests_in_flight", "HTTP requests being served", http_in_flight.clone());

        let push_to_verdict = verdict_histogram();
        let webhook_delivery = verdict_histogram();
        let run = verdict_histogram();
        let job_compute = verdict_histogram();
        root.register("push_to_verdict_seconds", "Push to the `mek` verdict", push_to_verdict.clone());
        root.register("webhook_delivery_seconds", "Webhook delivery: push to receipt", webhook_delivery.clone());
        root.register("run_seconds", "Run: receipt to the run's end", run.clone());
        root.register("job_compute_seconds", "Time computing jobs in a run", job_compute.clone());

        let verdict_part = Family::<PartLabels, Histogram>::new_with_constructor(verdict_histogram as fn() -> Histogram);
        root.register(
            "push_to_verdict_part_seconds",
            "A part of push to verdict, by part: queue, plan, jobs, checks",
            verdict_part.clone(),
        );
        let span = Family::<NameLabels, Histogram>::new_with_constructor(span_histogram as fn() -> Histogram);
        root.register("span_seconds", "A span of a run's trace, by name (#190)", span.clone());
        let unattributed = Family::<SpanLabels, Histogram>::new_with_constructor(latency_histogram as fn() -> Histogram);
        root.register(
            "unattributed_seconds",
            "Time in a span of a run's trace that none of its children covers, by span (#189)",
            unattributed.clone(),
        );

        let queue_verdict = verdict_histogram();
        let queue_run = verdict_histogram();
        let queue_job_compute = verdict_histogram();
        root.register("queue_verdict_seconds", "Merge-queue group made to the `mek` verdict", queue_verdict.clone());
        root.register("queue_run_seconds", "Merge-queue group run: receipt to the run's end", queue_run.clone());
        root.register("queue_job_compute_seconds", "Time computing jobs in a merge-queue group's run", queue_job_compute.clone());
        let api_calls = Family::<LookLabels, Histogram>::new_with_constructor(calls_histogram as fn() -> Histogram);
        root.register(
            "github_api_calls",
            "GitHub API requests made by the look that posted a verdict, by kind: pull, group",
            api_calls.clone(),
        );

        let parses = Family::<ParseLabels, Counter>::default();
        let parse_work = Family::<ParseLabels, Histogram>::new_with_constructor(span_histogram as fn() -> Histogram);
        root.register("parses", "Parses of a merge's files by nagz and a11yLint, by how they ended", parses.clone());
        root.register("parse_cpu_seconds", "Processor time of a parse, by how it ended", parse_work.clone());

        let mirrors_behind = Gauge::default();
        let mirror_fetches_failed = Counter::default();
        let mirrors_failing = Gauge::default();
        root.register("mirrors_failing", "Repositories whose git mirror failed 3 fetches in a row", mirrors_failing.clone());
        root.register("mirrors_behind", "Repositories whose git mirror isn't known to be current", mirrors_behind.clone());
        root.register("mirror_fetches_failed", "Tries at fetching a git mirror that failed", mirror_fetches_failed.clone());

        Metrics {
            registry: Mutex::new(root),
            http_requests,
            http_duration,
            http_in_flight,
            push_to_verdict,
            webhook_delivery,
            run,
            job_compute,
            verdict_part,
            span,
            unattributed,
            queue_verdict,
            queue_run,
            queue_job_compute,
            api_calls,
            parses,
            parse_work,
            mirrors_behind,
            mirrors_failing,
            mirror_fetches_failed,
        }
    }

    /// Records one finished HTTP request.
    pub fn observe_http(&self, method: &str, route: &str, status: u16, elapsed: Duration) {
        self.http_requests.get_or_create(&HttpLabels { method: method.into(), route: route.into(), status }).inc();
        self.http_duration.get_or_create(&RouteLabels { method: method.into(), route: route.into() }).observe(elapsed.as_secs_f64());
    }

    /// Records one posted `mek` verdict and its parts. `webhook_ms` is `None` when the push time is
    /// unknown: then there is no push-to-verdict or webhook observation, but the run and its
    /// computed-job time are still recorded.
    pub fn observe_verdict(&self, push_to_verdict_ms: Option<i64>, webhook_ms: Option<i64>, run_ms: i64, computed_ms: i64) {
        if let Some(push_to_verdict) = push_to_verdict_ms {
            self.push_to_verdict.observe(seconds(push_to_verdict));
        }
        if let Some(webhook) = webhook_ms {
            self.webhook_delivery.observe(seconds(webhook));
        }
        self.run.observe(seconds(run_ms));
        self.job_compute.observe(seconds(computed_ms));
    }

    /// Records one posted `mek` verdict on a merge-queue group: from when the queue made the group's commit, when
    /// the event said, the run, and its computed-job time.
    pub fn observe_queue_verdict(&self, made_to_verdict_ms: Option<i64>, run_ms: i64, computed_ms: i64) {
        if let Some(made_to_verdict) = made_to_verdict_ms {
            self.queue_verdict.observe(seconds(made_to_verdict));
        }
        self.queue_run.observe(seconds(run_ms));
        self.queue_job_compute.observe(seconds(computed_ms));
    }

    /// Records the GitHub API requests of the look that posted a verdict. `kind` is `pull` or `group`.
    pub fn observe_api_calls(&self, kind: &str, calls: i64) {
        self.api_calls.get_or_create(&LookLabels { kind: kind.to_owned() }).observe(calls.max(0) as f64);
    }

    /// Records one parse of a merge's files, with the processor time it used when that is known.
    pub fn observe_parse(&self, outcome: Parsed, worked: Option<Duration>) {
        let labels = ParseLabels { outcome: outcome.as_str().to_owned() };
        self.parses.get_or_create(&labels).inc();
        if let Some(worked) = worked {
            self.parse_work.get_or_create(&labels).observe(worked.as_secs_f64());
        }
    }

    /// Records one span of a run's trace.
    pub fn observe_span(&self, name: &str, millis: i64) {
        self.span.get_or_create(&NameLabels { name: name.to_owned() }).observe(seconds(millis));
    }

    /// Records the time in one span of a run's trace that none of its children covers.
    pub fn observe_unattributed(&self, span: &str, millis: i64) {
        self.unattributed.get_or_create(&SpanLabels { span: span.to_owned() }).observe(seconds(millis));
    }

    /// Records one part of a push-to-verdict time.
    pub fn observe_part(&self, part: Part, millis: i64) {
        self.verdict_part.get_or_create(&PartLabels { part: part.as_str().to_owned() }).observe(seconds(millis));
    }

    /// Takes the git mirrors' counts as they are now: how many aren't known to be current, how many failed 3 fetches in
    /// a row, and every try at a fetch that failed since the start.
    pub fn set_mirrors(&self, behind: usize, failing: usize, failed: u64) {
        self.mirrors_failing.set(i64::try_from(failing).unwrap_or(i64::MAX));
        self.mirrors_behind.set(i64::try_from(behind).unwrap_or(i64::MAX));
        // The mirrors keep the count, which only grows.
        self.mirror_fetches_failed.inner().fetch_max(failed, std::sync::atomic::Ordering::Relaxed);
    }

    /// Registers extra application metrics.
    pub fn with_registry<R>(&self, f: impl FnOnce(&mut Registry) -> R) -> R {
        f(&mut self.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// `OpenMetrics` text exposition.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let registry = self.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Writing into a String never fails.
        let _ = encode(&mut out, &registry);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_http_and_build_info() {
        let m = Metrics::new("mek", "1.2.3");
        m.observe_http("GET", "/healthz", 200, Duration::from_millis(3));
        m.observe_http("GET", "/healthz", 200, Duration::from_millis(5));
        m.http_in_flight.inc();
        let text = m.render();
        assert!(text.contains(r#"mek_build_info{version="1.2.3"} 1"#), "{text}");
        assert!(text.contains(r#"mek_http_requests_total{method="GET",route="/healthz",status="200"} 2"#), "{text}");
        assert!(text.contains(r#"mek_http_request_duration_seconds_count{method="GET",route="/healthz"} 2"#), "{text}");
        assert!(text.contains("mek_http_requests_in_flight 1"), "{text}");
        assert!(text.trim_end().ends_with("# EOF"));
    }

    #[test]
    fn parses_are_counted_by_how_they_ended() {
        let m = Metrics::new("mek", "1.2.3");
        m.observe_parse(Parsed::Judged, Some(Duration::from_secs(2)));
        m.observe_parse(Parsed::Busy, None);
        let text = m.render();
        assert!(text.contains(r#"mek_parses_total{outcome="judged"} 1"#), "{text}");
        assert!(text.contains(r#"mek_parses_total{outcome="busy"} 1"#), "{text}");
        assert!(text.contains(r#"mek_parse_cpu_seconds_sum{outcome="judged"} 2.0"#), "{text}");
        assert!(!text.contains(r#"mek_parse_cpu_seconds_count{outcome="busy"}"#), "{text}");
    }

    #[test]
    fn a_queue_verdict_and_its_api_calls_are_apart_from_the_pull_requests() {
        let m = Metrics::new("mek", "1.2.3");
        m.observe_queue_verdict(Some(1_200), 300, 0);
        m.observe_queue_verdict(None, 200, 0);
        m.observe_api_calls("group", 9);
        m.observe_api_calls("pull", 600);
        let text = m.render();
        assert!(text.contains(r#"mek_queue_verdict_seconds_bucket{le="1.5"} 1"#), "{text}");
        assert!(text.contains("mek_queue_verdict_seconds_count 1"), "an unknown start is no observation: {text}");
        assert!(text.contains("mek_queue_run_seconds_count 2"), "{text}");
        assert!(text.contains("mek_push_to_verdict_seconds_count 0"), "{text}");
        assert!(text.contains(r#"mek_github_api_calls_bucket{le="16.0",kind="group"} 1"#), "{text}");
        assert!(text.contains(r#"mek_github_api_calls_bucket{le="512.0",kind="pull"} 0"#), "past the last bucket: {text}");
        assert!(text.contains(r#"mek_github_api_calls_count{kind="pull"} 1"#), "{text}");
    }

    #[test]
    fn a_sub_second_verdict_lands_in_the_one_second_bucket() {
        let m = Metrics::new("mek", "1.2.3");
        m.observe_verdict(Some(700), Some(300), 400, 40);
        let text = m.render();
        assert!(text.contains(r#"mek_push_to_verdict_seconds_bucket{le="1.0"} 1"#), "{text}");
        assert!(text.contains("mek_push_to_verdict_seconds_count 1"), "{text}");
        assert!(text.contains("mek_webhook_delivery_seconds_count 1"), "{text}");
        assert!(text.contains("mek_run_seconds_count 1"), "{text}");
        assert!(text.contains("mek_job_compute_seconds_count 1"), "{text}");
    }

    #[test]
    fn the_mirrors_are_counted_without_a_label() {
        let m = Metrics::new("mek", "1.2.3");
        m.set_mirrors(2, 1, 5);
        m.set_mirrors(1, 0, 5);
        let text = m.render();
        assert!(text.contains("mek_mirrors_behind 1\n"), "{text}");
        assert!(text.contains("mek_mirrors_failing 0\n"), "{text}");
        assert!(text.contains("mek_mirror_fetches_failed_total 5\n"), "{text}");
    }

    #[test]
    fn a_part_is_labeled_by_its_name() {
        let m = Metrics::new("mek", "1.2.3");
        m.observe_part(Part::Plan, 300);
        let text = m.render();
        assert!(text.contains(r#"mek_push_to_verdict_part_seconds_count{part="plan"} 1"#), "{text}");
        assert!(text.contains(r#"mek_push_to_verdict_part_seconds_bucket{le="0.5",part="plan"} 1"#), "{text}");
    }

    #[test]
    fn a_verdict_without_a_push_time_has_no_push_observation() {
        let m = Metrics::new("mek", "1.2.3");
        m.observe_verdict(None, None, 400, 0);
        let text = m.render();
        assert!(text.contains("mek_push_to_verdict_seconds_count 0"), "{text}");
        assert!(text.contains("mek_webhook_delivery_seconds_count 0"), "{text}");
        assert!(text.contains("mek_run_seconds_count 1"), "{text}");
    }
}
