use super::*;
use crate::fake::script::{Script, context, job};
use crate::model::{Quota, State};
use crate::text::Text;
use mek_core::clock::lock;
use std::collections::BTreeSet;

fn find(tool: &str) -> &'static Operation {
    OPERATIONS.iter().find(|o| o.tool() == tool).expect(tool)
}

fn params(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("an object")
}

async fn call(tool: &str, value: Value, script: Script) -> Result<Answer, Error> {
    find(tool).call(&context(script, Limits::TERMINAL).0, params(value)).await
}

fn looks(states: Vec<Result<State, Error>>) -> Script {
    Script { looks: std::sync::Mutex::new(states.into()), ..Default::default() }
}

#[test]
fn every_entry_is_well_formed() {
    let mut tools = BTreeSet::new();
    for o in OPERATIONS {
        assert!(tools.insert(o.tool()), "{} twice", o.tool());
        assert!(GROUPS.iter().any(|(group, _)| *group == o.command.0), "{}: no such group", o.command.0);
        assert!(o.help.ends_with('.') && o.params.iter().all(|p| !p.help.is_empty()));
        assert!(o.fields.is_sorted(), "{}", o.tool());
        assert!(o.params.iter().all(|p| p.name != REPO.name));
        assert!(!o.help.contains("  "));
    }
    let writes = OPERATIONS[..SERVED].iter().filter(|o| o.safety != Safety::ReadOnly).map(Operation::tool).collect::<Vec<_>>();
    // `pr land`: the owner, 2026-12-19, "either can execute mek pr land".
    assert_eq!(writes, ["run_rerun", "run_cancel", "pr_land"], "ask the owner before an agent may do more (docs/cli.md)");
    for o in OPERATIONS {
        if let Safety::Person { instead: Some(other) } = o.safety {
            let other = OPERATIONS.iter().find(|x| x.command == other).unwrap_or_else(|| panic!("{}: no {other:?}", o.tool()));
            assert!(!matches!(other.safety, Safety::Person { .. }), "{}: an agent can't call {}", o.tool(), other.tool());
        }
    }
}

/// The operations mek answers today; the rest are designed and say they aren't served yet (`forge`).
const SERVED: usize = 10;

/// Each designed operation says so, and one only a person may do refuses an agent first.
#[tokio::test]
async fn what_isnt_served_says_so_and_a_person_only_operation_refuses_an_agent() {
    let (person, _) = context(Script::default(), Limits::TERMINAL);
    // `issue list` and `view`, `repo view`, `settings`, `session`, `transfer`, `trust` and `vouch` ask mek's own server, which the e2e suite starts.
    for o in OPERATIONS[SERVED..].iter().filter(|o| !o.built) {
        let mut arguments = Map::new();
        for p in o.params.iter().filter(|p| p.need == Need::Always) {
            let value = match p.kind {
                Kind::Number | Kind::GitHub | Kind::Seconds => json!(1),
                Kind::Switch => json!(true),
                Kind::Commit => json!("a".repeat(40)),
                Kind::Text | Kind::Repository => json!("a/b"),
            };
            arguments.insert(p.name.to_owned(), value);
        }
        let error = o.call(&person, arguments.clone()).await.expect_err("not served");
        assert_eq!(error.code(), "unsupported", "{}: {error}", o.tool());
        if let Safety::Person { .. } = o.safety {
            let agent =
                Context { writes: Some(Arc::new(crate::change::Writes::of_user(&crate::fake::Around::default()))), ..person.clone() };
            let refused = o.call(&agent, arguments).await.expect_err("an agent");
            assert!(refused.to_string().contains("a person's credential"), "{}: {refused}", o.tool());
        }
    }
}

#[test]
fn a_githubs_number_is_gh_12_or_the_12_of_before() {
    for text in ["gh-12", "12"] {
        assert_eq!(Kind::GitHub.read(text), Ok(json!(12)), "{text}");
        assert_eq!(Kind::GitHub.check(&json!(text)), Ok(()), "{text}");
        assert_eq!(Params(params(json!({"number": text}))).number("number"), Some(12), "{text}");
    }
    assert_eq!(Kind::GitHub.check(&json!(12)), Ok(()));
    for bad in [json!(0), json!("gh-0"), json!("GH-12"), json!("#12"), json!(true)] {
        assert_eq!(Kind::GitHub.check(&bad), Err("not a number of GitHub's, as gh-12".to_owned()), "{bad}");
    }
}

/// Nobody signs in only to read that a command isn't built: that is said first, with what does the same on GitHub.
#[tokio::test]
async fn what_isnt_built_says_so_before_it_asks_for_a_token() {
    let asked = |tool: &str| crate::Question {
        operation: find(tool),
        params: Map::new(),
        fields: None,
        asked: crate::Asked { host: None, repo: None },
    };
    let around = crate::fake::Around::default();
    let error = crate::ask(asked("issue_create"), &around).await.expect_err("not built");
    assert_eq!(error.to_string(), "`mek issue create` isn't built yet. On GitHub, use `gh issue create`");
    assert_eq!((error.code(), error.exit()), ("unsupported", 7));
    let error = crate::ask(asked("billing_view"), &around).await.expect_err("not built");
    assert_eq!(error.to_string(), "`mek billing view` isn't built yet");

    // An agent isn't sent to GitHub to approve there.
    let error = crate::ask(asked("review_approve"), &around).await.expect_err("only a person");
    assert_eq!((error.code(), error.exit()), ("forbidden", 4), "{error}");
    assert!(!error.to_string().contains("gh "), "{error}");

    assert!(find("issue_create").about().starts_with("Not built yet. ") && !find("run_list").about().contains("Not built yet"));
    assert_eq!(super::group_about("billing", "Spend"), "Spend (not built yet)");
    assert_eq!(super::group_about("pr", "Changes"), "Changes", "`mek pr checks` is built");
}

/// `--json` offers exactly the fields that the answer has.
#[tokio::test]
async fn the_fields_are_those_of_the_answer() {
    for (tool, arguments) in [
        ("run_list", json!({"limit": 1})),
        ("run_view", json!({"run": 1})),
        ("run_why", json!({"run": 1})),
        ("run_wait", json!({"run": 1})),
        ("run_log", json!({"job": 1})),
        ("run_rerun", json!({"run": 1})),
        ("run_cancel", json!({"run": 1})),
        ("pr_checks", json!({"number": 1})),
    ] {
        let script = if tool == "run_cancel" { looks(vec![Ok(State::Running)]) } else { Script::default() };
        let answer = call(tool, arguments, script).await.expect(tool);
        let all = serde_json::to_value(&answer).expect("json");
        let one = if tool == "run_list" { &all["runs"][0] } else { &all };
        let names: Vec<&str> = one.as_object().expect("an object").keys().map(String::as_str).collect();
        assert_eq!(names, find(tool).fields, "{tool}");
        let picked = answer.pick(&[names[0].to_owned()]);
        let picked = if tool == "run_list" { &picked[0] } else { &picked };
        assert_eq!(picked.as_object().map(Map::len), Some(1), "{tool}");
    }
    // `pr_stack` and `pr_land`: in table/land/tests.rs, which has a stack.
    assert_eq!(OPERATIONS[..SERVED].iter().map(Operation::tool).collect::<Vec<_>>().len(), 10, "add the new one above");
}

#[tokio::test]
async fn wrong_parameters_are_refused_before_any_request() {
    for (tool, arguments, why) in [
        ("run_view", json!({}), "parameter `run`: missing"),
        ("run_view", json!({"run": "7"}), "parameter `run`: not a number from 1"),
        ("run_view", json!({"run": 0}), "parameter `run`: not a number from 1"),
        ("run_view", json!({"run": -1}), "parameter `run`: not a number from 1"),
        ("run_view", json!({"run": 7, "host": "evil.example"}), "parameter `host`: unknown"),
        ("run_list", json!({"commit": "abc1234"}), "parameter `commit`: not a full commit id, of 40 hex digits"),
        ("run_list", json!({"branch": ""}), "parameter `branch`: not a text"),
        ("run_list", json!({"repo": "evil.example/o/r"}), "parameter `repo`: not a repository, as OWNER/NAME"),
        ("run_rerun", json!({"run": 1, "failed": "yes"}), "parameter `failed`: not true or false"),
        ("run_rerun", json!({"run": 1, "force": true}), "parameter `force`: unknown"),
        ("run_cancel", json!({"run": 1, "limit": 99}), "parameter `limit`: unknown"),
        ("run_wait", json!({"run": 1, "timeout": "1m"}), "parameter `timeout`: not a number of seconds"),
    ] {
        let error = call(tool, arguments, Script::default()).await.expect_err(why);
        assert_eq!((error.to_string().as_str(), error.exit()), (why, 2));
    }
}

#[test]
fn flags_are_read_as_their_kind() {
    assert_eq!(Kind::Seconds.read("30m"), Ok(json!(1800)));
    assert_eq!(Kind::Number.read("7"), Ok(json!(7)));
    assert!(Kind::Seconds.read("soon").is_err() && Kind::Number.read("0").is_err() && Kind::Commit.read("abc").is_err());
    assert!(Kind::Commit.read(&"aB".repeat(20)).is_ok() && Kind::Commit.read(&"g".repeat(40)).is_err());
}

#[tokio::test]
async fn the_repository_is_the_one_named_else_the_one_mek_started_for() {
    let (mut ctx, _) = context(Script::default(), Limits::TERMINAL);
    ctx.repo = None;
    let error = find("run_list").call(&ctx, Map::new()).await.expect_err("no repository").to_string();
    assert_eq!(error, "which repository? Name one, as OWNER/NAME, or start mek in a checkout with a remote on github.com");
    let Answer::Runs(found) = find("run_list").call(&ctx, params(json!({"repo": "a/b", "limit": 999}))).await.expect("runs") else {
        panic!("not runs")
    };
    assert_eq!((found.repo.as_str(), found.runs.runs.len()), ("a/b", 200), "at most 200");
}

#[tokio::test]
async fn a_wait_looks_until_the_run_is_finished() {
    let script = looks(vec![Ok(State::Queued), Ok(State::Running), Ok(State::Blocked), Ok(State::Failed)]);
    let (ctx, sleeps) = context(script, Limits::TERMINAL);
    let answer = find("run_wait").call(&ctx, params(json!({"run": 7}))).await.expect("a run");
    assert_eq!((answer.exit(), lock(&sleeps).clone()), (1, vec![10, 10, 10]));
    let passed = call("run_wait", json!({"run": 7}), looks(vec![Ok(State::Running), Ok(State::Passed)])).await.expect("a run");
    assert_eq!(passed.exit(), 0);
    let skipped = call("run_wait", json!({"run": 7}), looks(vec![Ok(State::Skipped)])).await.expect("a run");
    assert_eq!(skipped.exit(), 8, "what didn't run hasn't passed");
    let unknown = call("run_wait", json!({"run": 7}), looks(vec![Ok(State::Unknown)])).await.expect("a run");
    assert_eq!(unknown.exit(), 1, "what mek doesn't know isn't green");
    let viewed = call("run_view", json!({"run": 7}), looks(vec![Ok(State::Failed)])).await.expect("a run");
    assert_eq!(viewed.exit(), 0, "showing a red run worked");
}

#[tokio::test]
async fn a_wait_ends_at_its_timeout_with_the_run_as_it_is() {
    let (ctx, sleeps) = context(looks(vec![Ok(State::Running)]), Limits::TERMINAL);
    let answer = find("run_wait").call(&ctx, params(json!({"run": 7, "timeout": 25}))).await.expect("a run");
    assert_eq!((answer.exit(), lock(&sleeps).clone()), (8, vec![10, 10, 5]));
    let (ctx, sleeps) = context(looks(vec![Ok(State::Running)]), Limits::TOOL);
    find("run_wait").call(&ctx, params(json!({"run": 7, "timeout": 86_400}))).await.expect("a run");
    assert_eq!(lock(&sleeps).iter().sum::<u64>(), 600, "a tool waits ten minutes at most");
    let (ctx, sleeps) = context(looks(vec![Ok(State::Running)]), Limits::TERMINAL);
    find("run_wait").call(&ctx, params(json!({"run": 7, "timeout": 0}))).await.expect("a run");
    assert!(lock(&sleeps).is_empty(), "one look");
}

#[tokio::test]
async fn a_wait_spends_little_of_a_small_limit_and_sleeps_through_a_spent_one() {
    let quota = Some(Quota { remaining: 40, limit: None, resets: 1_700_000_000 + 1_200 });
    let (ctx, sleeps) = context(Script { quota, ..looks(vec![Ok(State::Running), Ok(State::Passed)]) }, Limits::TERMINAL);
    find("run_wait").call(&ctx, params(json!({"run": 7}))).await.expect("a run");
    assert_eq!(lock(&sleeps).clone(), [300], "four looks in the 20 minutes left, not 120");

    let spent = |at: u64| Err(Error::RateLimited { host: "github.com".into(), resets: Some((1_700_000_000 + at, 1_700_000_000)) });
    let (ctx, sleeps) = context(looks(vec![spent(600), Ok(State::Passed)]), Limits::TERMINAL);
    let answer = find("run_wait").call(&ctx, params(json!({"run": 7}))).await.expect("a run");
    assert_eq!((answer.exit(), lock(&sleeps).clone()), (0, vec![601]));
    let (ctx, sleeps) = context(looks(vec![spent(0), Ok(State::Passed)]), Limits::TERMINAL);
    find("run_wait").call(&ctx, params(json!({"run": 7}))).await.expect("a run");
    assert_eq!(lock(&sleeps).clone(), [10], "a limit that should be over doesn't make mek ask at once");
    let error = call("run_wait", json!({"run": 7}), looks(vec![spent(3_000)])).await.expect_err("later than the timeout");
    assert_eq!(error.exit(), 6);

    let unsaid = || Err(Error::RateLimited { host: "github.com".into(), resets: None });
    let (ctx, sleeps) = context(looks(vec![unsaid(), unsaid(), Ok(State::Passed)]), Limits::TERMINAL);
    let answer = find("run_wait").call(&ctx, params(json!({"run": 7}))).await.expect("a run");
    assert_eq!((answer.exit(), lock(&sleeps).clone()), (0, vec![60, 120]), "a limit that names no time ends no wait");
    let error = call("run_wait", json!({"run": 7}), looks(vec![unsaid()])).await.expect_err("always");
    assert_eq!(error.exit(), 6);
}

#[tokio::test]
async fn a_wait_survives_a_short_failure_and_no_long_one() {
    let down = || Err(Error::Status { what: "reading the run", host: "github.com".into(), status: 502 });
    let answer = call("run_wait", json!({"run": 7}), looks(vec![down(), down(), Ok(State::Passed)])).await.expect("a run");
    assert_eq!(answer.exit(), 0);
    let (ctx, sleeps) = context(looks(vec![down()]), Limits::TERMINAL);
    assert_eq!(find("run_wait").call(&ctx, params(json!({"run": 7}))).await.expect_err("down").exit(), 3);
    assert_eq!(lock(&sleeps).len(), 5);
    let missing = Error::NotFound { what: "reading the run", host: "github.com".into() };
    assert_eq!(call("run_wait", json!({"run": 7}), looks(vec![Err(missing.clone())])).await.expect_err("missing"), missing);
}

#[tokio::test]
async fn the_first_error_is_the_first_jobs_to_fail() {
    let jobs = vec![
        job(1, State::Passed, Some("2026-12-13T14:01:00Z")),
        job(2, State::Cancelled, None),
        job(3, State::Failed, Some("2026-12-13T14:09:00Z")),
        job(4, State::Failed, Some("2026-12-13T14:03:00Z")),
    ];
    let view = async |script: Script| match call("run_view", json!({"run": 7}), script).await {
        Ok(Answer::Run { view, .. }) => *view,
        other => panic!("not a run: {other:?}"),
    };
    let failed = view(Script { jobs: jobs.clone(), ..looks(vec![Ok(State::Failed)]) }).await;
    let error = failed.first_error.expect("an error");
    assert_eq!((error.job_id, error.log.as_str(), error.step), (4, "error: in job 4", Some(crate::Text::line("Tests"))));

    let at = Some("2026-12-13T14:03:00Z");
    let together = vec![job(1, State::Cancelled, at), job(2, State::Failed, at), job(3, State::Cancelled, Some("2026-12-13T14:02:00Z"))];
    let failed = view(Script { jobs: together, ..looks(vec![Ok(State::Failed)]) }).await;
    assert_eq!(failed.first_error.map(|e| e.job_id), Some(2), "the others were cancelled because of it");

    let gone = Error::Gone { what: "reading the job's log", host: "github.com".into() };
    let stopped = Script { jobs: vec![job(1, State::Cancelled, at)], log: Some(Err(gone.clone())), ..looks(vec![Ok(State::Cancelled)]) };
    let note = view(stopped).await.note;
    assert_eq!(note.as_deref(), Some("no job failed, job 1 was cancelled; reading the job's log: gone from github.com"));
    let expired = view(Script { jobs, log: Some(Err(gone)), ..looks(vec![Ok(State::Failed)]) }).await;
    assert_eq!((expired.first_error, expired.note.as_deref()), (None, Some("no first error: reading the job's log: gone from github.com")));
    assert_eq!(expired.jobs.len(), 4, "the rest is there");

    let nothing = view(looks(vec![Ok(State::Failed)])).await;
    assert!(nothing.note.is_some_and(|n| n.starts_with("no job failed")));
    let fine = view(looks(vec![Ok(State::Passed)])).await;
    assert_eq!((fine.first_error, fine.note), (None, None));
}

#[tokio::test]
async fn why_a_run_is_red_fits_in_10_kb() {
    let why = async |script: Script| match call("run_why", json!({"run": 7}), script).await {
        Ok(answer @ Answer::Why(_)) => (serde_json::to_value(&answer).expect("json"), answer.text(0)),
        other => panic!("not an explanation: {other:?}"),
    };
    let mut jobs: Vec<Job> = (1..=300).map(|id| job(id, State::Failed, Some("2026-12-13T14:01:00Z"))).collect();
    for job in &mut jobs {
        job.name = crate::Text::line(&"😀".repeat(500));
        job.failed_step = Some(job.name.clone());
    }
    let log = Some(Ok(format!("error: {}", "\"".repeat(1 << 20))));
    let (json, _) = why(Script { jobs, log, ..looks(vec![Ok(State::Failed)]) }).await;
    assert_eq!((&json["failedJobs"], &json["firstError"]["jobId"]), (&json!(300), &json!(1)));
    assert!(json.to_string().len() <= 9_500, "{} bytes, and MCP adds its label", json.to_string().len());

    let (_, text) = why(Script { jobs: vec![job(1, State::Failed, None)], ..looks(vec![Ok(State::Failed)]) }).await;
    assert_eq!(text, "First error, in job 1, step Tests:\n  error: in job 1\nThe whole log: mek run log 1\n");
    let (json, text) = why(looks(vec![Ok(State::Running)])).await;
    assert_eq!((json["state"].as_str(), text.as_str()), (Some("running"), "no job is red: the run is running\n"));
}

#[tokio::test]
async fn a_tool_gets_less_and_what_it_gets_is_what_matters() {
    let jobs: Vec<Job> = (1..=60).map(|id| job(id, if id == 60 { State::Failed } else { State::Passed }, None)).collect();
    let (ctx, _) = context(Script { jobs, log: Some(Ok("x\n".repeat(40_000))), ..Default::default() }, Limits::TOOL);
    let Answer::Run { view, .. } = find("run_view").call(&ctx, params(json!({"run": 7}))).await.expect("a run") else {
        panic!("not a run")
    };
    assert_eq!((view.jobs.len(), view.omitted, view.jobs[0].id, view.jobs[1].id), (50, 10, 60, 1));
    let Answer::Log(log) = find("run_log").call(&ctx, params(json!({"job": 7}))).await.expect("a log") else { panic!("not a log") };
    assert!(log.cut && log.log.as_str().len() <= 32 << 10);
    let Answer::Runs(runs) = find("run_list").call(&ctx, params(json!({"limit": 200}))).await.expect("runs") else { panic!("not runs") };
    assert_eq!(runs.runs.runs.len(), 50);
}

#[tokio::test]
async fn checks_have_one_verdict() {
    for (checks, exit, start) in [
        (vec![State::Passed, State::Skipped], 0, "green: gh-3 A title, at bbbbbbb\n\nSTATE"),
        (vec![State::Skipped], 8, "none: gh-3 A title, at bbbbbbb\n  Nothing is running, so waiting may not help.\n\nSTATE"),
        (vec![State::Passed, State::Failed, State::Running], 1, "red: "),
        (vec![State::Running], 8, "pending: "),
        (
            vec![],
            8,
            "none: gh-3 A title, at bbbbbbb\n  Nothing is running, so waiting may not help.\n\nNo check has been posted on this commit.\n",
        ),
    ] {
        let answer = call("pr_checks", json!({"number": 3}), Script { checks, ..Default::default() }).await.expect("checks");
        assert_eq!(answer.exit(), exit, "{start}");
        assert!(answer.text(0).starts_with(start), "{}", answer.text(0));
    }
}

/// A job has no check before its turn comes, such as the one that needs all others. Until then it isn't
/// green, and the answer says whether waiting helps. What mek can't find out stands in it too.
#[tokio::test]
async fn checks_that_are_still_to_come_are_named_and_whether_waiting_helps() {
    let names = |names: &[&str]| names.iter().map(|name| Text::line(name)).collect::<Vec<_>>();
    let unseen = || vec!["which checks are required: git.example.com doesn't let this token do that".to_owned()];
    let green = || Script { checks: vec![State::Passed], ..Default::default() };
    let (useless, unclear) =
        ("  Waiting alone won't make it green: somebody has to act.\n", "  Nothing is running, so waiting may not help.\n");
    let head = "pending: gh-3 A title, at bbbbbbb\n";
    for (script, exit, waiting, start) in [
        (Script { unfinished: names(&["CI", "Docs"]), ..green() }, 8, json!("helps"), format!("{head}  Not finished: CI, Docs\n\nSTATE")),
        (Script { checks: vec![State::Passed, State::Running], ..Default::default() }, 8, json!("helps"), format!("{head}\nSTATE")),
        (
            Script { unfinished: names(&["CI"]), missing: names(&["ci"]), skipped: names(&["lint"]), ..green() },
            8,
            json!("helps"),
            format!("{head}  Not finished: CI\n  Required, and not there: ci\n  Required, but skipped: lint\n\nSTATE"),
        ),
        (
            Script { blocked: names(&["Deploy"]), unfinished: names(&["CI"]), ..green() },
            8,
            json!("helps"),
            format!("{head}  Not finished: CI\n  Waits for a person's approval: Deploy\n\nSTATE"),
        ),
        (
            Script { blocked: names(&["CI"]), missing: names(&["ci"]), ..green() },
            8,
            json!("useless"),
            format!("{head}  Waits for a person's approval: CI\n  Required, and not there: ci\n{useless}\nSTATE"),
        ),
        (
            Script { held: names(&["Deploy"]), blocked: names(&["CI"]), ..green() },
            8,
            json!("unclear"),
            format!("{head}  Waits for a person's approval: CI\n  Waits for a deployment's approval or timer: Deploy\n{unclear}\nSTATE"),
        ),
        (Script { skipped: names(&["ci"]), missing: names(&["lint"]), ..green() }, 8, json!("unclear"), head.to_owned()),
        (Script { skipped: names(&["ci"]), unknown: unseen(), ..green() }, 8, json!("unclear"), "pending, as far as mek can see: ".into()),
        (
            Script { checks: vec![State::Passed, State::Blocked], ..Default::default() },
            8,
            json!("useless"),
            format!("{head}  Waits for a person's approval: check 1\n{useless}\nSTATE"),
        ),
        (Script { skipped: names(&["ci"]), ..green() }, 8, json!("useless"), format!("{head}  Required, but skipped: ci\n{useless}\nSTATE")),
        (Script { missing: names(&["ci"]), ..green() }, 8, json!("unclear"), format!("{head}  Required, and not there: ci\n{unclear}\nSTATE")),
        (Script::default(), 8, json!("unclear"), format!("none: gh-3 A title, at bbbbbbb\n{unclear}\nNo check")),
        (Script { missing: names(&["ci"]), checks: vec![State::Failed], ..Default::default() }, 1, Value::Null, "red: ".into()),
        (
            Script { unknown: unseen(), ..green() },
            0,
            Value::Null,
            "green, as far as mek can see: gh-3 A title, at bbbbbbb\n  mek can't tell which checks are required: git.example.com doesn't let this token do that\n"
                .into(),
        ),
        (Script { unknown: unseen(), missing: names(&["ci"]), ..green() }, 8, json!("unclear"), "pending, as far as mek can see: ".into()),
    ] {
        let unknown = !script.unknown.is_empty();
        let answer = call("pr_checks", json!({"number": 3}), script).await.expect("checks");
        assert_eq!(answer.exit(), exit, "{start}");
        assert!(answer.text(0).starts_with(&start), "{}\nisn't\n{start}", answer.text(0));
        let json = serde_json::to_value(&answer).expect("json");
        assert_eq!((&json["waiting"], json["note"].is_string()), (&waiting, unknown), "{json}");
    }
}

/// A wait that ran out because nobody approved the run says so.
#[tokio::test]
async fn a_run_that_waits_for_a_person_says_so() {
    let answer = call("run_wait", json!({"run": 7, "timeout": 20}), looks(vec![Ok(State::Blocked)])).await.expect("a run");
    let json = serde_json::to_value(&answer).expect("json");
    let note = "it waits for a person to approve it: waiting alone won't finish it";
    assert_eq!((answer.exit(), &json["state"], &json["note"]), (8, &json!("blocked"), &json!(note)));
    assert!(answer.text(0).contains(note), "{}", answer.text(0));
}

#[tokio::test]
async fn mek_itself_says_that_it_cant_answer_yet() {
    let (mut ctx, _) = context(Script::default(), Limits::TERMINAL);
    ctx.backend = std::sync::Arc::new(crate::Mek::at("https://mek.example", None));
    for (tool, arguments, what) in [
        ("run_list", json!({}), "list runs"),
        ("run_view", json!({"run": 1}), "show a run"),
        ("run_why", json!({"run": 1}), "show a run"),
        ("run_wait", json!({"run": 1}), "show a run"),
        ("run_log", json!({"job": 1}), "show a job's log"),
        ("run_rerun", json!({"run": 1}), "show a run"),
        ("run_cancel", json!({"run": 1}), "show a run"),
        ("pr_checks", json!({"number": 1}), "list a pull request's checks"),
    ] {
        let error = find(tool).call(&ctx, params(arguments)).await.expect_err(tool);
        assert_eq!((error.exit(), error.code()), (7, "unsupported"));
        assert!(error.to_string().starts_with(&format!("mek can't {what}: it has no API for this yet")), "{error}");
    }
}

/// Review of #102, finding 4: an agent could send `MEK_TOKEN` to any server it named. It may name only
/// `MEK_URL`'s; a person may name another. Without a token set, a server that passes fails on the token,
/// before any request.
#[tokio::test]
async fn an_agent_cannot_send_mek_token_to_another_server() {
    let (person, _) = context(Script::default(), Limits::TERMINAL);
    let agent = Context { writes: Some(Arc::new(crate::change::Writes::of_user(&crate::fake::Around::default()))), ..person.clone() };
    let refused = "--server: an agent asks only the server MEK_URL names, since MEK_TOKEN goes there";
    for tool in ["settings_list", "settings_get", "settings_set", "settings_delete", "settings_log"] {
        let mut arguments = json!({"server": "https://attacker.example"});
        for (name, value) in [("key", "trust"), ("value", "local")] {
            if find(tool).params.iter().any(|p| p.name == name) {
                arguments[name] = json!(value);
            }
        }
        let error = find(tool).call(&agent, params(arguments.clone())).await.expect_err(tool).to_string();
        assert_eq!(error, refused, "{tool}");
        let error = find(tool).call(&person, params(arguments.clone())).await.expect_err(tool).to_string();
        assert!(error.contains("MEK_TOKEN"), "a person may name it: {tool}: {error}");
        arguments["server"] = json!("http://127.0.0.1:9/");
        let error = find(tool).call(&agent, params(arguments)).await.expect_err(tool).to_string();
        assert!(error != refused && error.contains("MEK_TOKEN"), "MEK_URL's own: {tool}: {error}");
    }
}

#[tokio::test]
async fn a_person_reads_aligned_columns() {
    let now = crate::time::unix("2026-12-13T14:03:00Z").expect("a time");
    let text = call("run_list", json!({"limit": 2}), Script::default()).await.expect("runs").text(now);
    assert_eq!(
        text,
        "STATE   RUN  WORKFLOW  BRANCH  AGE  TITLE\npassed  1    CI        main    3m   Fix it\npassed  2    CI        main    3m   Fix it\n"
    );
    let jobs = vec![job(1, State::Failed, Some("2026-12-13T14:01:00Z")), job(22, State::Running, None)];
    let text = call("run_view", json!({"run": 7}), Script { jobs, ..looks(vec![Ok(State::Failed)]) }).await.expect("a run").text(now);
    assert_eq!(
        text,
        "failed: Fix it\n  CI, push on main at aaaaaaa, attempt 1, 3m old\n  https://github.com/o/r/actions/runs/1\n\n\
         STATE    JOB  TIME  NAME\nfailed   1    60s   job 1\nrunning  22   3m    job 22\n\n\
         First error, in job 1, step Tests:\n  error: in job 1\nThe whole log: mek run log 1\n"
    );
}

/// mek's own limit stops a wait for a while, not for good, and what it has seen is still its answer.
#[tokio::test]
async fn a_wait_fits_into_the_budget() {
    for (states, spent_first, spent_later, state, slept) in [
        (vec![Ok(State::Running), Ok(State::Passed)], 310, 0, "passed", vec![24, 10]),
        (vec![Ok(State::Running), Ok(State::Passed)], 0, 400, "running", vec![10]),
    ] {
        let (mut ctx, sleeps) = context(looks(states), Limits::TOOL);
        let budget = std::sync::Arc::new(Budget::new(ctx.clock.clone()));
        let spend = |times: u32| (0..times).for_each(|_| budget.spend());
        spend(spent_first);
        let later = budget.clone();
        // Other calls spend it all after the first look.
        ctx.progress = std::sync::Arc::new(move |doing| {
            if doing.ends_with("running") {
                (0..spent_later).for_each(|_| later.spend());
            }
        });
        ctx.budget = Some(budget);
        let repo = Repository::parse("o/r").expect("a repository");
        let run = finished(&ctx, &repo, 7, Duration::from_secs(50)).await.expect("a run");
        assert_eq!((run.state.word(), mek_core::clock::lock(&sleeps).clone()), (state, slept));
    }
}

#[tokio::test]
async fn the_reserve_stops_a_call_before_any_request() {
    let quota = Some(Quota { remaining: 999, limit: Some(5_000), resets: 1_700_000_000 + 1_200 });
    let script = Script { quota, ..Default::default() };
    let changes = script.changes.clone();
    let (mut ctx, _) = context(script, Limits::TOOL);
    ctx.budget = Some(std::sync::Arc::new(Budget::new(ctx.clock.clone())));
    for tool in ["run_view", "run_wait"] {
        let refused = find(tool).call(&ctx, json!({"run": 7}).as_object().cloned().expect("an object")).await;
        assert_eq!(refused.expect_err("the reserve").code(), "reserved", "{tool}");
    }
    assert!(mek_core::clock::lock(&changes).is_empty());
    ctx.budget = None;
    assert!(find("run_view").call(&ctx, json!({"run": 7}).as_object().cloned().expect("an object")).await.is_ok(), "a person");
}
