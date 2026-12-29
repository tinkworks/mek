//! The pipeline in docs/design.md, run by the real interpreter with stand-ins for mek's functions: a
//! job is a row in a table, and the test says how it ends. Nothing in mek runs pipelines yet.

use psychoscript::{Data, DurableFunction, HostError, HostFunction, HostValue, Limits, Outcome, ProgramOptions, Runtime};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::watch;

const PIPELINE: &str = "apps/mek/tests/pipelines/rust-build.js";
/// auto-mobile-oss/simee's Linux jobs, as mek calls (#163).
const SIMEE: &str = "apps/mek/tests/pipelines/simee.js";

/// What a pipeline may call, and the options each call takes. `plan` takes one more argument.
const ACTIONS: &[(&str, &[&str])] = &[
    ("check", &["when", "features", "incremental", "target", "noDefaultFeatures", "cfg", "env", "packages", "profile", "workspace"]),
    ("checkUnsafe", &["when"]),
    ("clippy", &["when", "sets", "packages"]),
    ("dependencyPolicy", &["when"]),
    ("docs", &["when", "features", "incremental", "target", "noDefaultFeatures", "cfg", "env", "packages", "profile", "workspace"]),
    ("format", &["when", "files", "workspace"]),
    ("lint", &["when", "features", "incremental", "target", "noDefaultFeatures", "cfg", "env", "packages", "profile", "workspace"]),
    ("lockRules", &["when", "warn", "allowDuplicate", "second"]),
    ("publicApi", &["when"]),
    ("repoRules", &["when"]),
    ("rustdoc", &["when", "features", "target", "noDefaultFeatures", "cfg", "env", "packages", "profile", "workspace", "runs"]),
    ("shellLint", &["when"]),
    ("shellTest", &["when", "paths"]),
    (
        "test",
        &[
            "when",
            "features",
            "incremental",
            "noDefaultFeatures",
            "packages",
            "env",
            "profile",
            "threads",
            "ignored",
            "filter",
            "workspace",
        ],
    ),
    ("textLint", &["when"]),
    ("unusedDependencies", &["when"]),
    ("verify", &["when", "check"]),
];

/// The targets a Linux machine can lint, document and check: Windows' through cargo-xwin and its SDK.
const TARGETS: &[&str] = &["aarch64-apple-darwin", "wasm32-unknown-unknown", "x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"];

/// Whether `text` is a name of the shape `first` then `rest`: no spaces, quotes, slashes or `=`, so no option
/// value can be read as a command, a path out of the repository or a URL.
fn named(text: &str, first: fn(char) -> bool, rest: fn(char) -> bool) -> bool {
    let mut chars = text.chars();
    text.len() <= 64 && chars.next().is_some_and(first) && chars.all(rest)
}

/// A path in the repository, relative, with no `..`, a glob's `*` allowed only where `glob` says.
fn in_repository(path: &str, glob: bool) -> bool {
    let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/') || (glob && c == '*');
    !path.is_empty()
        && path.len() <= 200
        && path.chars().all(ok)
        && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Checks an option's value, beyond its name: what a machine is given is data, never a command, a URL or a version.
fn value_of(name: &str, key: &str, value: &Value) -> Result<(), String> {
    let strings = |each: &dyn Fn(&str) -> bool| match value.as_array() {
        Some(items) if !items.is_empty() && items.len() <= 64 => items.iter().all(|item| item.as_str().is_some_and(each)),
        _ => false,
    };
    let crate_name = |c: &str| named(c, |c| c.is_ascii_alphabetic(), |c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    let ok = match key {
        "features" => {
            value == "all"
                || strings(&|f: &str| match f.split_once('/') {
                    Some((package, feature)) => crate_name(package) && crate_name(feature),
                    None => crate_name(f),
                })
        }
        "incremental" | "noDefaultFeatures" => value.is_boolean(),
        // Up to the 512 mek takes, as `packages: p.reach.crates` can name every crate. For the functions that run one
        // cargo command, an empty list is the workspace, as in mek.
        "packages" => value.as_array().is_some_and(|crates| {
            (!crates.is_empty() || matches!(name, "check" | "clippy" | "docs" | "lint" | "rustdoc" | "test"))
                && crates.len() <= 512
                && crates.iter().all(|c| c.as_str().is_some_and(crate_name))
        }),
        // `rustdoc`: up to 8 runs, each with a target's options and no more, checked as the call's own are.
        "runs" if name == "rustdoc" => value.as_array().is_some_and(|runs| {
            let known = ["features", "target", "noDefaultFeatures", "cfg", "env", "packages", "profile"];
            (1..=8).contains(&runs.len())
                && runs.iter().all(|run| {
                    run.as_object()
                        .is_some_and(|fields| fields.iter().all(|(k, v)| known.contains(&k.as_str()) && value_of(name, k, v).is_ok()))
                })
        }),
        // `clippy`: each set is a `lint`'s options with a name of its own, checked as `lint`'s are.
        "sets" => value.as_array().is_some_and(|sets| {
            let known = ["name", "exhaustive", "features", "target", "noDefaultFeatures", "cfg", "env", "profile", "workspace"];
            // Each set has a name of its own, and `exhaustive` is a boolean, as mek has them.
            let names: std::collections::BTreeSet<&str> = sets.iter().filter_map(|set| set.get("name").and_then(Value::as_str)).collect();
            (1..=8).contains(&sets.len())
                && names.len() == sets.len()
                && sets.iter().all(|set| {
                    let Some(fields) = set.as_object() else { return false };
                    fields.get("name").and_then(Value::as_str).is_some_and(crate_name)
                        && fields.get("exhaustive").is_none_or(Value::is_boolean)
                        && fields.keys().all(|k| known.contains(&k.as_str()))
                        && fields
                            .iter()
                            .filter(|(k, _)| !matches!(k.as_str(), "name" | "exhaustive"))
                            .all(|(k, v)| value_of(name, k, v).is_ok())
                })
        }),
        "profile" => value
            .as_str()
            .is_some_and(|p| named(p, |c| c.is_ascii_lowercase(), |c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')),
        "target" => value.as_str().is_some_and(|t| TARGETS.contains(&t)),
        "cfg" => strings(&|c: &str| {
            named(c, |c| c.is_ascii_lowercase() || c == '_', |c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        }),
        "env" => value.as_object().is_some_and(|vars| {
            vars.iter().all(|(key, value)| {
                named(key, |c| c.is_ascii_uppercase(), |c| c.is_ascii_alphanumeric() || c == '_')
                    && !["CARGO", "MEK", "RUSTC", "RUSTDOC"].iter().any(|prefix| key.starts_with(prefix))
                    && !matches!(
                        key.as_str(),
                        "PATH" | "RUSTFLAGS" | "HOME" | "LD_PRELOAD" | "LD_LIBRARY_PATH" | "RUSTUP_TOOLCHAIN" | "SHELL"
                    )
                    && value.as_str().is_some_and(|v| v.len() <= 200 && !v.contains("://") && !v.contains(char::is_control))
            })
        }),
        "threads" => value.as_u64().is_some_and(|n| (1..=64).contains(&n)),
        "ignored" => value == "only" || value == "include",
        "filter" => value.as_str().is_some_and(|f| !f.is_empty() && f.len() <= 200 && !f.contains(char::is_control)),
        "workspace" => value.as_str().is_some_and(|w| in_repository(w, false)),
        "files" => strings(&|f: &str| in_repository(f, false)),
        "paths" => strings(&|f: &str| in_repository(f, true) && std::path::Path::new(f).extension().is_some_and(|e| e == "sh")),
        // `when`, and the options whose values are checked as before (`verify`'s `check`, `lockRules`').
        _ => true,
    };
    if ok { Ok(()) } else { Err(format!("{name}: `{key}` can't be {value:.100}")) }
}

/// The options that name one of a fixed set of things, and the set: `verify` has no default check.
const CHOICES: &[(&str, &str, &[&str])] = &[("verify", "check", &["loom", "tla"])];

/// docs/design.md, "Limits".
const MAX_JOBS: usize = 40;
fn limits() -> Limits {
    Limits {
        timeout_ms: Some(60 * 60 * 1000),
        slice_ms: Some(1000),
        max_steps: Some(1_000_000),
        max_heap_bytes: Some(16 << 20),
        max_source_bytes: Some(64 << 10),
        max_output_bytes: Some(64 << 10),
        ..Limits::default()
    }
}

#[derive(Clone, Debug, Default)]
struct Job {
    /// How often the work was begun. A job that isn't needed is never begun.
    starts: u32,
    ok: Option<bool>,
    cancelled: bool,
}

/// The part of mek that outlives a run: the jobs, by what they do, as its database would hold them.
#[derive(Clone)]
struct Mek {
    jobs: Arc<watch::Sender<BTreeMap<String, Job>>>,
    /// Which of the plan's checks the change needs.
    needed: Arc<Vec<&'static str>>,
    /// What `plan({ reach: true })` answers as the crates the change reaches.
    reached: Arc<Vec<&'static str>>,
    stopping: Arc<AtomicBool>,
    refused: Arc<AtomicBool>,
}

fn refuse(message: String) -> HostValue {
    HostError::located("TypeError", message)
}

/// Checks a call the way mek must: an option it doesn't know, or one that is `undefined`, is an error.
fn check(name: &str, options: &[&str], args: &[HostValue]) -> Result<(), HostValue> {
    let fields = match args {
        [] => &[][..],
        [HostValue::Object(fields)] => fields,
        _ => return Err(refuse(format!("{name}: takes one object of options"))),
    };
    for (_, option, choices) in CHOICES.iter().filter(|(function, ..)| *function == name) {
        let chosen = fields.iter().find(|(key, _)| key == option).and_then(|(_, value)| value.as_str());
        if !chosen.is_some_and(|c| choices.contains(&c)) {
            return Err(refuse(format!("{name}: `{option}` is one of {choices:?}")));
        }
    }
    // `clippy`'s `packages: []` is a change that reaches no crate: refused, unless `when` skips the call, as mek does.
    let skipped = fields.iter().any(|(key, value)| {
        *key == "when" && (matches!(value, HostValue::Bool(false)) || matches!(value.get("run"), Some(HostValue::Bool(false))))
    });
    let empty = fields.iter().any(|(key, value)| *key == "packages" && value.to_json() == Some(json!([])));
    if name == "clippy" && empty && !skipped {
        return Err(refuse("clippy: `packages` is empty: leave it out for the workspace, or skip the call with `when: false`".to_owned()));
    }
    for (key, value) in fields {
        if !options.iter().any(|o| *key == **o) {
            return Err(refuse(format!("{name}: there is no option `{key}`")));
        }
        if matches!(value, HostValue::Undefined)
            || (*key == "when" && !matches!(value, HostValue::Bool(_)) && !matches!(value.get("run"), Some(HostValue::Bool(_))))
        {
            return Err(refuse(format!("{name}: `{key}` has no value")));
        }
        value_of(name, &key.to_string(), &value.to_json().unwrap_or_default()).map_err(refuse)?;
    }
    Ok(())
}

impl Mek {
    fn new(needed: &[&'static str]) -> Self {
        Mek {
            jobs: Arc::new(watch::Sender::new(BTreeMap::new())),
            needed: Arc::new(needed.to_vec()),
            reached: Arc::default(),
            stopping: Arc::default(),
            refused: Arc::default(),
        }
    }

    /// Starts the job unless the table has it: the same call in the same run is the same job.
    fn begin(&self, name: &str, args: &[HostValue]) -> Result<String, HostValue> {
        let data = HostValue::array(args.iter().cloned()).to_json().unwrap_or_default();
        // `when` is a check of the plan, or a boolean the program worked out, as mek's server takes it.
        let needed = data.as_array().into_iter().flatten().all(|a| a["when"]["run"] != json!(false) && a["when"] != json!(false));
        let key = format!("{name} {data}");
        let mut full = false;
        self.jobs.send_modify(|jobs| {
            full = jobs.len() >= MAX_JOBS && !jobs.contains_key(&key);
            if !full {
                jobs.entry(key.clone()).or_insert(Job { starts: needed.into(), ok: (!needed).then_some(true), cancelled: false });
            }
        });
        if full { Err(refuse(format!("a pipeline starts at most {MAX_JOBS} jobs"))) } else { Ok(key) }
    }

    fn action(&self, name: &'static str, options: &'static [&'static str]) -> DurableFunction {
        let (start, wait, cancel) = (self.clone(), self.clone(), self.clone());
        DurableFunction::new(
            move |args, _| {
                let started = check(name, options, &args).and_then(|()| start.begin(name, &args));
                if started.is_err() {
                    start.refused.store(true, Ordering::SeqCst);
                }
                async move { started.map(Data::from) }
            },
            move |key, _| {
                let (mut jobs, key) = (wait.jobs.subscribe(), text(&key));
                async move {
                    let jobs = jobs.wait_for(|jobs| jobs[&key].ok.is_some()).await.map_err(|e| refuse(e.to_string()))?;
                    Ok(HostValue::from_json(&json!({ "ok": jobs[&key].ok })))
                }
            },
            move |key, _| {
                // A run that ends without waiting for a job stops it. A mek that shuts down doesn't.
                if !cancel.stopping.load(Ordering::SeqCst) {
                    cancel.jobs.send_modify(|jobs| jobs.entry(text(&key)).or_default().cancelled = true);
                }
                async {}
            },
        )
    }

    /// The globals are all a program can reach.
    fn runtime(&self) -> Runtime {
        let mek = self.clone();
        Runtime::make().limits(limits()).globals(move |_| {
            let (needed, reached) = (mek.needed.clone(), mek.reached.clone());
            let plan = HostFunction::new_async(move |args, _| {
                let config = args.first().and_then(HostValue::to_json).unwrap_or_default();
                let checks = config["check"].as_object().cloned().unwrap_or_default();
                let decide = |name: &String| (name.clone(), json!({ "run": needed.contains(&name.as_str()), "why": "the test says so" }));
                let mut plan: serde_json::Map<String, Value> = checks.keys().map(decide).collect();
                if config["reach"] == json!(true) {
                    plan.insert("reach".to_owned(), json!({ "everything": false, "crates": *reached }));
                }
                async move { Ok(HostValue::from_json(&Value::Object(plan))) }
            });
            let actions = ACTIONS.iter().map(|(name, options)| (*name, HostValue::from(mek.action(name, options))));
            actions.chain([("plan", HostValue::from(plan))]).collect::<Vec<_>>()
        })
    }

    fn run(&self, code: &str, labels: &[&str]) -> tokio::task::JoinHandle<Outcome> {
        let options = ProgramOptions::new().run_id("run").bindings([("change", json!({ "labels": labels }))]);
        let program = self.runtime().program(code, &options);
        tokio::spawn(async move { program.run_async().await.expect("not interrupted") })
    }

    async fn until(&self, what: &str, done: impl Fn(&BTreeMap<String, Job>) -> bool) {
        let mut jobs = self.jobs.subscribe();
        let waited = tokio::time::timeout(Duration::from_secs(30), jobs.wait_for(done)).await;
        assert!(matches!(waited, Ok(Ok(_))), "waiting until {what}: {:#?}", self.jobs.borrow());
    }

    /// Ends every job the filter picks that hasn't ended.
    fn finish(&self, ok: bool, pick: impl Fn(&str) -> bool) {
        self.jobs.send_modify(|jobs| {
            for (_, job) in jobs.iter_mut().filter(|(key, job)| job.ok.is_none() && pick(key)) {
                job.ok = Some(ok);
            }
        });
    }

    fn begun(&self) -> Vec<String> {
        self.jobs.borrow().iter().filter(|(_, job)| job.starts > 0).map(|(key, _)| key.clone()).collect()
    }

    /// mek's verdict, not the program's: the program ended well, no call was refused, and every job it
    /// called for passed. A program that called for none has checked nothing.
    fn green(&self, outcome: &Outcome) -> bool {
        let jobs = self.jobs.borrow();
        let passed = !jobs.is_empty() && jobs.values().all(|job| job.ok == Some(true) && !job.cancelled);
        outcome.result.is_ok() && passed && !self.refused.load(Ordering::SeqCst)
    }
}

fn text(data: &Data) -> String {
    data.to_json().as_str().unwrap_or_default().to_owned()
}

fn pipeline() -> String {
    crate::repo_file(PIPELINE)
}

#[tokio::test]
async fn the_example_runs_every_check_for_a_rust_change() {
    let mek = Mek::new(&["rust", "loom"]);
    let run = mek.run(&pipeline(), &[]);
    mek.until("all 19 jobs are known", |jobs| jobs.len() == 19).await;
    // Every one but the TLA+ check, which this change doesn't need: all at once, none waits for another.
    let begun = mek.begun();
    assert_eq!(begun.len(), 18, "{begun:#?}");
    for name in [
        "test ",
        "docs ",
        "repoRules ",
        "lockRules ",
        "publicApi ",
        r#"verify [{"check":"loom""#,
        "checkUnsafe ",
        "shellLint ",
        "shellTest ",
        "textLint ",
    ] {
        assert!(begun.iter().any(|key| key.starts_with(name)), "{name} in {begun:#?}");
    }
    assert_eq!(begun.iter().filter(|key| key.starts_with("lint ")).count(), 4);
    assert!(!run.is_finished(), "it waits for its jobs");
    mek.finish(true, |_| true);
    let outcome = run.await.expect("the run");
    assert!(mek.green(&outcome), "{:?}", outcome.result);
}

#[tokio::test]
async fn the_example_compiles_nothing_for_a_docs_change() {
    let mek = Mek::new(&[]);
    let run = mek.run(&pipeline(), &["breaking-change"]);
    mek.until("all 18 jobs are known", |jobs| jobs.len() == 18).await;
    let begun = mek.begun();
    assert_eq!(begun.len(), 10, "{begun:#?}");
    assert!(!begun.iter().any(|key| ["lint ", "docs ", "test ", "publicApi "].iter().any(|name| key.starts_with(name))), "{begun:#?}");
    mek.finish(true, |_| true);
    assert!(mek.green(&run.await.expect("the run")));
}

#[tokio::test]
async fn a_failed_job_is_red_though_the_program_ends_well() {
    let mek = Mek::new(&["rust"]);
    let run = mek.run(&pipeline(), &[]);
    mek.until("all 19 jobs are known", |jobs| jobs.len() == 19).await;
    mek.finish(false, |key| key.starts_with("test "));
    mek.finish(true, |_| true);
    let outcome = run.await.expect("the run");
    assert!(outcome.result.is_ok() && !mek.green(&outcome));
}

/// mek stops in the middle and starts again, perhaps as a new version: the program runs from its
/// first line, finds its jobs in the table and begins none twice.
#[tokio::test]
async fn a_restart_begins_no_job_twice() {
    let mek = Mek::new(&["rust"]);
    let run = mek.run(&pipeline(), &[]);
    mek.until("all 19 jobs are known", |jobs| jobs.len() == 19).await;
    mek.finish(true, |key| key.starts_with("format ") || key.starts_with("repoRules "));

    mek.stopping.store(true, Ordering::SeqCst);
    run.abort();
    assert!(run.await.is_err_and(|e| e.is_cancelled()));
    mek.stopping.store(false, Ordering::SeqCst);

    // A job can end while mek is down: its machine reports to the table's owner when that is back.
    mek.finish(true, |key| key.starts_with("test "));
    let run = mek.run(&pipeline(), &[]);
    mek.finish(true, |_| true);
    let outcome = run.await.expect("the second run");
    assert!(mek.green(&outcome), "{:?}", outcome.result);
    let jobs = mek.jobs.borrow();
    assert_eq!(jobs.len(), 19);
    assert!(jobs.values().all(|job| job.starts <= 1 && !job.cancelled), "{jobs:#?}");
}

/// What a program can't do, each with the error it gets.
#[tokio::test]
async fn a_pipeline_stays_inside_its_limits() {
    for (code, kind, message) in [
        ("while (true) {}", "StepExceeded", ""),
        ("const a = []; while (true) a.push('x'.repeat(1000) + a.length)", "MemoryLimitExceeded", ""),
        ("await fetch('https://example.com')", "ExecutionFailure", "fetch"),
        ("process.env.DATABASE_URL", "ExecutionFailure", "process"),
        ("await import('fs')", "", ""),
        ("await test({ version: '1.0' })", "ExecutionFailure", "there is no option `version`"),
        ("const needs = await plan({ check: { rust: {} } }); await test({ when: needs.web })", "ExecutionFailure", "`when` has no value"),
        ("await script('scripts/lint.sh')", "ExecutionFailure", "ReferenceError: Unknown identifier 'script'"),
        ("await verify()", "ExecutionFailure", "`check` is one of"),
        ("await verify({ check: 'kani' })", "ExecutionFailure", "`check` is one of"),
        ("await verify({ check: 'tla', args: ['--require'] })", "ExecutionFailure", "there is no option `args`"),
        ("await textLint({ args: ['--require'] })", "ExecutionFailure", "there is no option `args`"),
        ("await Promise.all(Array.from({ length: 100 }, (_, i) => format({ files: [String(i)] })))", "ExecutionFailure", "at most 40 jobs"),
    ] {
        let mek = Mek::new(&["rust"]);
        let outcome = mek.run(code, &[]).await.expect("the run");
        let error = outcome.result.as_ref().expect_err(code);
        assert!(kind.is_empty() || error.kind.name() == kind, "{code}: {error:?}");
        assert!(error.message_lossy().contains(message), "{code}: {error:?}");
        assert!(!mek.green(&outcome) && mek.begun().len() <= MAX_JOBS, "{code}");
    }
    // Without `await` the program ends well and hides both: a job that is stopped, and a refused call.
    for code in ["test(); return 'done'", "test({ version: '1.0' }); return 'done'", "return 'done'"] {
        let mek = Mek::new(&["rust"]);
        let outcome = mek.run(code, &[]).await.expect("the run");
        assert!(outcome.result.is_ok() && !mek.green(&outcome), "{code}");
    }
}

#[test]
fn the_design_shows_the_pipeline_that_runs() {
    let shown = format!("```js\n{}```\n", pipeline());
    assert!(crate::repo_file("docs/design.md").contains(&shown), "docs/design.md must show {PIPELINE} as it is");
}

fn simee() -> String {
    crate::repo_file(SIMEE)
}

/// Every job of simee's pipeline, each with the arguments its `ci.yml` step passes cargo.
#[tokio::test]
async fn simees_linux_jobs_run_as_mek_calls() {
    let mek = Mek { reached: Arc::new(vec!["simee", "simee-core"]), ..Mek::new(&["linux", "mac", "wasm"]) };
    let run = mek.run(&simee(), &[]);
    mek.until("all 18 jobs are known", |jobs| jobs.len() == 18).await;
    let begun = mek.begun();
    assert_eq!(begun.len(), 18, "{begun:#?}");
    let codecs = r#"["simee/openh264","simee/hevc","simee/vp9","simee/av1"]"#;
    for (name, arguments) in [
        ("lockRules", r#""second":["desktop/Cargo.lock","tear/Cargo.lock","website/Cargo.lock"]"#),
        ("shellTest", r#""paths":["scripts/ci/test-*.sh","scripts/test-*.sh"]"#),
        ("test", &format!(r#""env":{{"SIMEE_REQUIRE_FFMPEG":"1"}},"features":{codecs},"profile":"ci","threads":8"#)),
        ("test", r#""packages":["simee-netshape","simee-mcp","simee-api","simee-api-stream","simee-camera"]"#),
        (
            "lint",
            r#""cfg":["simee_no_apple_sdk"],"env":{"LIBSQLITE3_SYS_USE_PKG_CONFIG":"1"},"noDefaultFeatures":true,"profile":"ci","target":"aarch64-apple-darwin""#,
        ),
        ("lint", r#""workspace":"desktop""#),
        // The doc lints of the crates the change reaches, on Linux and for the Mac.
        ("rustdoc", r#""packages":["simee","simee-core"],"profile":"ci""#),
        ("rustdoc", r#""target":"aarch64-apple-darwin""#),
        ("lint", r#""target":"x86_64-pc-windows-msvc""#),
        ("check", r#""packages":["simee-core","simee-body"],"target":"wasm32-unknown-unknown""#),
    ] {
        assert!(
            begun.iter().any(|key| key.starts_with(&format!("{name} ")) && key.contains(arguments)),
            "{name} {arguments} in {begun:#?}"
        );
    }
    mek.finish(true, |_| true);
    assert!(mek.green(&run.await.expect("the run")));
}

/// A change that reaches no crate compiles nothing on Linux: the checks that read no Rust still run.
#[tokio::test]
async fn simee_compiles_nothing_when_no_crate_is_reached() {
    let mek = Mek::new(&["linux"]);
    let run = mek.run(&simee(), &[]);
    mek.until("all 18 jobs are known", |jobs| jobs.len() == 18).await;
    let begun = mek.begun();
    assert_eq!(begun.len(), 7, "{begun:#?}");
    assert!(!begun.iter().any(|key| ["lint ", "rustdoc ", "test ", "check "].iter().any(|name| key.starts_with(name))), "{begun:#?}");
    mek.finish(true, |_| true);
    assert!(mek.green(&run.await.expect("the run")));
}

/// `clippy` takes the crates a change reaches and every target and feature set in one call: one job, however many sets.
#[tokio::test]
async fn clippy_takes_the_reached_crates_and_all_its_sets_in_one_job() {
    let mek = Mek { reached: Arc::new(vec!["simee", "simee-core"]), ..Mek::new(&["linux"]) };
    let code = r#"
      const p = await plan({ check: { linux: { paths: ["**"] } }, reach: true });
      await clippy({
        when: p.linux,
        packages: p.reach.crates,
        sets: [
          { name: "linux", profile: "ci" },
          { name: "codecs", profile: "ci", features: ["simee/openh264"] },
          { name: "mac", target: "aarch64-apple-darwin", noDefaultFeatures: true, cfg: ["simee_no_apple_sdk"] },
        ],
      });
    "#;
    let run = mek.run(code, &[]);
    mek.until("the job is known", |jobs| jobs.len() == 1).await;
    let begun = mek.begun();
    assert_eq!(begun.len(), 1, "{begun:#?}");
    assert!(begun[0].starts_with("clippy ") && begun[0].contains(r#""packages":["simee","simee-core"]"#), "{begun:#?}");
    mek.finish(true, |_| true);
    assert!(mek.green(&run.await.expect("the run")));
    for (code, message) in [
        ("await clippy({ sets: [] })", "`sets` can't be"),
        ("await clippy({ sets: [{ name: 'a', version: '1' }] })", "`sets` can't be"),
        ("await clippy({ sets: [{ name: 'a', target: 'x86_64-unknown-freebsd' }] })", "`sets` can't be"),
        ("await clippy({ sets: [{ name: 'a b' }] })", "`sets` can't be"),
    ] {
        let mek = Mek::new(&["rust"]);
        let outcome = mek.run(code, &[]).await.expect("the run");
        let error = outcome.result.as_ref().expect_err(code);
        assert!(error.message_lossy().contains(message), "{code}: {error:?}");
        assert!(mek.begun().is_empty(), "{code}");
    }
}

/// The options simee needs take data only: no command, URL, version, path out of the repository or toolchain variable.
#[tokio::test]
async fn the_new_options_refuse_what_isnt_data() {
    for (code, message) in [
        ("await test({ threads: 0 })", "`threads` can't be"),
        ("await test({ threads: '8' })", "`threads` can't be"),
        ("await test({ ignored: 'all' })", "`ignored` can't be"),
        ("await test({ profile: 'ci --offline' })", "`profile` can't be"),
        ("await test({ packages: ['a b'] })", "`packages` can't be"),
        ("await test({ env: { RUSTFLAGS: '-C x' } })", "`env` can't be"),
        ("await test({ env: { CARGO_HOME: '/tmp' } })", "`env` can't be"),
        ("await rustdoc({ env: { RUSTDOCFLAGS: '-A warnings' } })", "`env` can't be"),
        ("await rustdoc({ runs: [{ env: { RUSTDOC: 'x' } }] })", "`runs` can't be"),
        ("await rustdoc({ runs: [] })", "`runs` can't be"),
        ("await rustdoc({ runs: [{ when: true }] })", "`runs` can't be"),
        ("await rustdoc({ runs: [{ target: 'x86_64-unknown-freebsd' }] })", "`runs` can't be"),
        ("await rustdoc({ runs: [{ cfg: ['a b'] }] })", "`runs` can't be"),
        ("await test({ env: { MIRROR: 'https://example.com' } })", "`env` can't be"),
        ("await lint({ target: 'x86_64-unknown-freebsd' })", "`target` can't be"),
        ("await lint({ cfg: ['feature=\\\"x\\\"'] })", "`cfg` can't be"),
        ("await lint({ workspace: '../other' })", "`workspace` can't be"),
        ("await lint({ features: ['a/b/c'] })", "`features` can't be"),
        ("await shellTest({ paths: ['scripts/*.py'] })", "`paths` can't be"),
        ("await check({ version: '1.0' })", "there is no option `version`"),
        ("await clippy({ sets: [{ name: 'a', exhaustive: 'yes' }] })", "`sets` can't be"),
        ("await clippy({ sets: [{ name: 'a', exhaustive: 1 }] })", "`sets` can't be"),
        ("await clippy({ sets: [{ name: 'a' }, { name: 'a' }] })", "`sets` can't be"),
        ("await clippy({ sets: [{ name: 'a' }], packages: [] })", "`packages` is empty"),
        ("await clippy({ sets: [{ name: 'a' }], packages: [], when: true })", "`packages` is empty"),
    ] {
        let mek = Mek::new(&["rust"]);
        let outcome = mek.run(code, &[]).await.expect("the run");
        let error = outcome.result.as_ref().expect_err(code);
        assert!(error.message_lossy().contains(message), "{code}: {error:?}");
        assert!(mek.begun().is_empty(), "{code}");
    }
}

/// `when: false` skips the call, whose options are checked all the same: an empty `packages` is a change that
/// reaches no crate, and mek takes it there.
#[tokio::test]
async fn a_clippy_that_is_skipped_may_name_no_crates() {
    for code in [
        "await clippy({ sets: [{ name: 'a', exhaustive: true }], packages: [], when: false })",
        "await clippy({ sets: [{ name: 'a' }, { name: 'b' }], packages: [], when: { run: false } })",
    ] {
        let mek = Mek::new(&["rust"]);
        let outcome = mek.run(code, &[]).await.expect("the run");
        assert!(outcome.result.is_ok(), "{code}: {:?}", outcome.result);
        assert!(mek.begun().is_empty(), "{code}: a skipped call begins no job");
    }
}
