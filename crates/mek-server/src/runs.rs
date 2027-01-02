//! `GET /runs/`: mek's newest runs as a page a person reads, each with its jobs, what each concluded and
//! how long it took. Only for an admin signed in through Cloudflare Access: the route exists only when
//! Access is configured and there is a run store, so a run's names and summaries never reach a stranger.
//!
//! `?repo=owner/name` shows one repository's. The checks on GitHub carry the same verdicts
//! (`mek_github::run_verdict`, `job_title`); this page adds the times and the run's push-to-verdict.
#![deny(clippy::arithmetic_side_effects)]

use crate::state::AppState;
use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use mek_runs::{Disagreements, Job, Listed, Run, Scope, Times};
use std::fmt::Write as _;

/// The page. `runs` is the store the worker writes.
pub(crate) async fn page(State(state): State<AppState>, uri: Uri) -> Response {
    let Some(runs) = state.0.runs.as_ref() else {
        return (StatusCode::NOT_FOUND, "no run store").into_response();
    };
    let repo = repo_filter(uri.query()).filter(|r| valid_repo(r));
    let listed = match runs.recent(repo.as_deref()).await {
        Ok(listed) => listed,
        Err(error) => {
            tracing::warn!(%error, "could not list the newest runs");
            return (StatusCode::SERVICE_UNAVAILABLE, "the runs can't be read now").into_response();
        }
    };
    // The runs are shown all the same.
    let disagreements = runs.disagreements().await.unwrap_or_else(|error| {
        tracing::warn!(%error, "could not count the local answers that were taken back");
        Vec::new()
    });
    let headers = [
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
        (header::CACHE_CONTROL, "no-store"),
    ];
    (headers, Html(render(repo.as_deref(), &listed, &disagreements))).into_response()
}

/// `repo=owner/name` from the query, with its slash as written or as `%2F`. Nothing else is decoded:
/// a name GitHub allows needs no other escape.
fn repo_filter(query: Option<&str>) -> Option<String> {
    let value = query?.split('&').find_map(|pair| pair.strip_prefix("repo="))?;
    Some(value.replace("%2F", "/").replace("%2f", "/"))
}

/// `owner/name` as GitHub spells one: letters, digits, `-`, `_` and `.`.
pub(crate) fn valid_repo(text: &str) -> bool {
    let ok = |part: &str| !part.is_empty() && part.len() <= 100 && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    text.split_once('/').is_some_and(|(owner, name)| ok(owner) && ok(name))
}

/// The page for `listed`, newest first, with the signers whose local answers mek contradicted: an admin decides what to do
/// about a key, mek revokes none.
pub(crate) fn render(repo: Option<&str>, listed: &[Listed], disagreements: &[Disagreements]) -> String {
    let mut out = String::new();
    let title = repo.map_or_else(|| "mek: runs".to_owned(), |r| format!("mek: runs of {}", escape(r)));
    let _ = write!(
        out,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
         <title>{title}</title><style>{STYLE}</style></head><body><h1>{title}</h1>"
    );
    if repo.is_some() {
        out.push_str("<p><a href=\"/runs/\">Every repository</a></p>");
    }
    for d in disagreements {
        let key: String = d.signer.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
        let _ = write!(
            out,
            "<p>Local answers of <b>{}</b> (key <code>{key}</code>) taken back, for different inputs: <b class=\"failure\">{}</b></p>",
            escape(&d.name),
            d.inputs
        );
    }
    if listed.is_empty() {
        out.push_str("<p>No runs yet.</p>");
    }
    for l in listed {
        run(&mut out, l);
    }
    out.push_str("</body></html>");
    out
}

const STYLE: &str = "body{font:14px/1.4 system-ui,sans-serif;margin:1.5rem;max-width:72rem}\
    h1{font-size:1.3rem}section{border:1px solid #ccc;border-radius:6px;padding:.6rem .8rem;margin:.8rem 0}\
    table{border-collapse:collapse;width:100%}td,th{text-align:left;padding:.15rem .5rem;border-top:1px solid #eee;vertical-align:top}\
    code{font:12px ui-monospace,monospace}.success{color:#1a7f37}.failure{color:#cf222e}.neutral,.skipped,.running{color:#6e7781}\
    .num{text-align:right;font-variant-numeric:tabular-nums}.time{font-size:.85em;color:#6e7781}";

fn run(out: &mut String, l: &Listed) {
    let r: &Run = &l.run;
    let name = escape(&r.about.repository.name);
    let what = match r.about.scope {
        Scope::Main if r.about.is_push() => "main, cache only".to_owned(),
        Scope::Main => "main".to_owned(),
        Scope::Pull(n) => {
            let what = if r.about.checks().is_some() { ", check of local answers" } else { "" };
            format!("<a href=\"https://github.com/{name}/pull/{n}\">gh-{n}</a>{what}")
        }
        Scope::Group(0) => "merge group".to_owned(),
        Scope::Unpushed(_) => "work not pushed".to_owned(),
        Scope::Group(n) => format!("merge group of <a href=\"https://github.com/{name}/pull/{n}\">gh-{n}</a>"),
    };
    let head = r.about.head.as_ref().map_or_else(|| r.about.files.as_str().to_owned(), |h| h.as_str().to_owned());
    let short: String = head.chars().take(7).collect();
    let (conclusion, title) = match r.outcome {
        Some(_) => {
            let v = mek_github::run_verdict(r);
            (v.conclusion.as_str(), escape(&v.title))
        }
        None => ("running", "running".to_owned()),
    };
    let _ = write!(
        out,
        "<section><div><a href=\"/runs/?repo={name}\">{name}</a> {what} <code><a href=\"https://github.com/{name}/commit/{head}\">{short}</a></code> \
         <b class=\"{conclusion}\">{conclusion}</b> {title}</div><div>started {} · took {}",
        l.times.started_ms.and_then(clock).unwrap_or_else(|| "?".to_owned()),
        took(l.times),
    );
    if let Some(t) = &r.timing {
        if let Some(ms) = t.push_to_verdict_ms {
            let _ = write!(out, " · push to verdict {}", millis(ms));
        }
        let _ = write!(out, " · {} computed, {} reused", t.computed_jobs, t.reused_jobs);
    }
    out.push_str("</div><table><tr><th>Job</th><th>Result</th><th class=\"num\">Took</th><th>Answer</th></tr>");
    for (job, times) in &l.jobs {
        row(out, job, *times);
    }
    out.push_str("</table></section>");
}

fn row(out: &mut String, job: &Job, times: Times) {
    let (conclusion, title) = match &job.answer {
        Some(_) => {
            let (conclusion, title) = mek_github::job_title(job);
            (conclusion.as_str(), escape(&title))
        }
        None => ("running", String::new()),
    };
    let source = match job.source() {
        mek_runs::Source::Mek => "run by mek",
        mek_runs::Source::Reused => "reused",
        mek_runs::Source::Local => "local",
    };
    // The time line is for a job a machine ran, passed or failed: a cached job's is how a cache hit shows.
    let time = mek_github::job_time_line(job).map_or_else(String::new, |line| format!("<div class=\"time\">{}</div>", escape(&line)));
    let _ = write!(
        out,
        "<tr><td><code>{}</code>{time}</td><td><span class=\"{conclusion}\">{conclusion}</span> {title}</td><td class=\"num\">{}</td><td>{source}</td></tr>",
        escape(&mek_github::check_name(job)),
        took(times),
    );
}

/// How long it took, or `running`.
fn took(times: Times) -> String {
    match (times.started_ms, times.ended_ms) {
        (Some(start), Some(end)) => millis(end.saturating_sub(start)),
        (Some(_), None) => "running".to_owned(),
        _ => "?".to_owned(),
    }
}

/// `850 ms`, `12.3 s`, `4 min 05 s`.
fn millis(ms: i64) -> String {
    match ms {
        ..1_000 => format!("{} ms", ms.max(0)),
        1_000..60_000 => format!("{}.{} s", ms / 1000, (ms % 1000) / 100),
        _ => format!("{} min {:02} s", ms / 60_000, (ms % 60_000) / 1000),
    }
}

/// `2026-12-18 20:18:43 UTC`.
fn clock(ms: i64) -> Option<String> {
    crate::checks::utc(ms).map(|t| format!("{} UTC", t.trim_end_matches('Z').replace('T', " ")))
}

/// Text in HTML.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_repository_comes_from_the_query() {
        assert_eq!(repo_filter(Some("repo=tinkworks/mek")).as_deref(), Some("tinkworks/mek"));
        assert_eq!(repo_filter(Some("x=1&repo=auto-mobile-oss%2Fsimee")).as_deref(), Some("auto-mobile-oss/simee"));
        assert_eq!(repo_filter(Some("x=1")), None);
        assert_eq!(repo_filter(None), None);
    }

    #[test]
    fn a_repository_is_owner_slash_name() {
        assert!(valid_repo("auto-mobile-oss/simee"));
        assert!(valid_repo("tinkworks/mek.js"));
        for bad in ["simee", "a/b/c", "a/<b>", "/b", "a/", "a b/c", "a/b\"onload"] {
            assert!(!valid_repo(bad), "{bad}");
        }
    }

    #[test]
    fn durations_read_as_people_say_them() {
        assert_eq!(millis(850), "850 ms");
        assert_eq!(millis(12_345), "12.3 s");
        assert_eq!(millis(245_000), "4 min 05 s");
        assert_eq!(millis(-5), "0 ms");
    }

    /// Main's own run (#475) says it ran the jobs that write the cache, never just "main": a merge group's run (`Scope::Group`) is that.
    #[test]
    fn a_run_of_mains_push_is_labeled_as_cache_only_and_a_merge_groups_is_not() {
        use mek_runs::{Commit, NewRun, Repository};
        let at = |round| Listed {
            run: Run {
                id: 1,
                about: NewRun {
                    repository: Repository { id: 1, name: "o/r".to_owned() },
                    scope: Scope::Main,
                    files: Commit::new(&"ab".repeat(20)).expect("a commit"),
                    head: None,
                    round,
                },
                outcome: Some(mek_runs::Outcome::Passed),
                summary: None,
                timing: None,
            },
            times: Times::default(),
            jobs: Vec::new(),
        };
        let page = render(None, &[at(mek_runs::PUSH_ROUND), at(1)], &[]);
        assert_eq!(page.matches("main, cache only").count(), 1, "{page}");
        assert_eq!(page.matches(" main ").count(), 1, "{page}");
    }

    #[test]
    fn no_runs_says_so_and_escapes_the_repository() {
        let page = render(Some("a/b"), &[], &[Disagreements { signer: [0xab; 32], name: "<laptop>".to_owned(), inputs: 2 }]);
        assert!(page.contains("No runs yet."), "{page}");
        assert!(page.contains("<b>&lt;laptop&gt;</b> (key <code>abababab</code>)") && page.contains(">2</b>"), "{page}");
        assert!(page.contains("Every repository"), "{page}");
        assert!(escape("<script>").contains("&lt;script&gt;"));
    }

    /// #420: the time breakdown is shown for a job a machine ran, passed as failed; a reused job has none of its own.
    #[test]
    fn a_machine_jobs_time_is_shown_passed_or_failed() {
        use mek_runs::{Answer, Commit, NewRun, Outcome, Repository};
        let run = Run {
            id: 1,
            about: NewRun {
                repository: Repository { id: 1, name: "o/r".to_owned() },
                scope: Scope::Main,
                files: Commit::new(&"9".repeat(40)).expect("a commit"),
                head: None,
                round: 1,
            },
            outcome: Some(Outcome::Failed),
            summary: None,
            timing: None,
        };
        let value = serde_json::json!({
            "timing": {"start_ms": 1_000, "report_ms": 10_000, "settle_ms": 500},
            "phases": {"spec_ms": 100, "fetch_ms": 2_000, "source_ms": 1_500, "ready_ms": 200, "run_ms": 6_000},
            "machine": "an-internal-machine-id", "cents": 7,
        });
        let job = |id, function: &str, outcome, answer_from| mek_runs::Job {
            id,
            function: function.to_owned(),
            arguments: serde_json::json!([]),
            machine: true,
            inputs: None,
            attempt: 1,
            answer: Some(
                Answer::new(
                    outcome,
                    value.clone(),
                    "Booked past the budget: $210.20 was spent or booked in 2026-12, past the limit of $200.00.",
                )
                .expect("an answer"),
            ),
            answer_from,
            local_from: None,
            taken_back: false,
        };
        // A job kept from an earlier round shows the earlier round's time: left out.
        let kept = |mut j: mek_runs::Job| {
            let answer = j.answer.take().expect("an answer");
            j.answer = Some(Answer::new(answer.outcome, answer.value, &format!("{}\n\nSaid.", mek_github::KEPT_NOTE)).expect("an answer"));
            j
        };
        let times = Times { started_ms: Some(0), ended_ms: Some(1_000) };
        let jobs = vec![
            (job(1, "lint", Outcome::Passed, None), times),
            (job(2, "test", Outcome::Failed, None), times),
            (job(3, "docs", Outcome::Passed, Some(1)), times),
            (kept(job(4, "kept", Outcome::Failed, None)), times),
        ];
        let page = render(None, &[Listed { run, times, jobs }], &[]);
        let line = "Time: 11.50 s in all: start 1.00 s, boot and report 1.90 s, spec 0.10 s, source 1.50 s, ready 0.20 s, fetch phase 0.30 s, command 6.00 s, settle 0.50 s.";
        assert_eq!(page.matches(line).count(), 2, "the passed and the failed job, not the reused or the kept: {page}");
        assert!(!page.contains("an-internal-machine-id") && !page.contains("cents"), "nothing from the answer but its time");
        assert!(!page.contains(['$', '¢']), "no amount of the budget (#560): {page}");
    }

    /// The page says a job's title, the same as its check's, and nothing of its summary, which it doesn't mask (#556).
    #[test]
    fn a_job_is_shown_with_its_title_and_without_its_summary() {
        use mek_runs::{Answer, Outcome};
        let job = |outcome, value| Job {
            id: 1,
            function: "test".to_owned(),
            arguments: serde_json::json!([]),
            machine: true,
            inputs: None,
            attempt: 1,
            answer: Some(Answer::new(outcome, value, "API_TOKEN=hunter2").expect("an answer")),
            answer_from: None,
            local_from: None,
            taken_back: false,
        };
        for job in [
            job(Outcome::Failed, serde_json::json!({"title": "Failed with <exit> code 1"})),
            job(Outcome::Passed, serde_json::json!({"conclusion": "neutral"})),
        ] {
            let mut out = String::new();
            row(&mut out, &job, Times::default());
            let check = mek_github::job_verdict(&job);
            let shown = format!("<span class=\"{0}\">{0}</span> {1}</td>", check.conclusion.as_str(), escape(&check.title));
            assert!(out.contains(&shown) && !out.contains("hunter2"), "{out}");
        }
    }
}
