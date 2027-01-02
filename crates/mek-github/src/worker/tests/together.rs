//! `together()`: several checks on one machine, from the program to the checks, with the fake GitHub.

use super::{job_of, jobs_of, lockfile, pipeline_app};
use crate::fake::sha;
use crate::scrub::MASK;
use mek_core::clock::lock;
use mek_machines::dispatch::{Done, Timing};
use mek_machines::job::{ALL_PARTS, Ending, PartReport, Parts, Phases, Report, Spec, part_line};
use std::sync::{Arc, Mutex};

/// How a machine ends the check `function` in the `nth` machine of the test; `None` is a machine that sent no report.
pub(super) type Plan = fn(nth: usize, function: &str) -> Option<Ending>;

/// Machines that run a spec's parts as `mek job` does, by a plan.
pub(super) struct Grouped {
    plan: Plan,
    specs: Mutex<Vec<Spec>>,
    /// What each check also prints and reports: nothing, but where a test says otherwise.
    says: String,
}

impl crate::Machines for Grouped {
    fn run(
        &self,
        _tenant: String,
        pool: Option<mek_machines::provider::Pool>,
        _job: String,
        _size: mek_machines::Size,
        spec: Spec,
    ) -> crate::Running {
        assert!(pool.is_none(), "quick checks leave the warm slots to builds");
        let nth = lock(&self.specs).len();
        let ended: Option<Vec<PartReport>> = spec
            .parts
            .iter()
            .map(|part| {
                (self.plan)(nth, &part.function).map(|ending| PartReport {
                    ending,
                    exit: Some(i32::from(ending != Ending::Passed)),
                    summary: format!("{} said {ending:?}{}", part.function, self.says),
                    run_ms: 1_000,
                    dropped: 0,
                })
            })
            .collect();
        let mut log = String::new();
        for (at, part) in spec.parts.iter().enumerate() {
            log.push_str(&part_line("m", &at.to_string()));
            log.push_str(&format!("the log of {}{}\n", part.function, self.says));
        }
        log.push_str(&part_line("m", ALL_PARTS));
        lock(&self.specs).push(spec);
        let report = ended.map(|ended| Report {
            ending: Ending::Failed,
            exit: None,
            summary: "the machine's".to_owned(),
            phases: Phases::default(),
            parts: Some(Parts { mark: "m".to_owned(), ended }),
            output_base: None,
            compared: true,
        });
        Box::pin(async move {
            Ok(Done {
                id: "job00001".to_owned(),
                machine: mek_machines::MachineId("m1".to_owned()),
                report,
                log: log.into_bytes(),
                dropped: 0,
                cost: mek_machines::Cents(2),
                over: None,
                timing: Timing::default(),
            })
        })
    }
}

pub(super) fn grouped(program: &str, plan: Plan) -> (super::App, Arc<Grouped>) {
    let mut app = pipeline_app(program, &lockfile("three"));
    app.github.file_at(&sha(3), crate::pipeline::FILE, program);
    let machines = Arc::new(Grouped { plan, specs: Mutex::default(), says: String::new() });
    app.worker.machines = Some(machines.clone());
    (app, machines)
}

/// The functions each machine ran, in order.
pub(super) fn ran(machines: &Grouped) -> Vec<Vec<String>> {
    lock(&machines.specs).iter().map(|spec| spec.parts.iter().map(|part| part.function.clone()).collect()).collect()
}

const THREE: &str = r#"const [text, shell, python] = await together({ checks: [
    { function: "textLint" },
    { function: "shellLint", advisory: true },
    { function: "pythonTest", paths: ["scripts"] },
] });
if (text === null || python === null) throw new Error("no value");"#;

#[tokio::test]
async fn checks_share_one_machine_and_each_has_its_own_answer() {
    let (app, machines) = grouped(THREE, |_, function| Some(if function == "shellLint" { Ending::Failed } else { Ending::Passed }));
    app.deliver("opened");
    app.work().await;
    assert_eq!(ran(&machines), [["textLint", "shellLint", "pythonTest"]]);
    let named = app.named();
    assert_eq!(named.len(), 4, "a job for each check, and mek: {named:?}");
    assert!(named.iter().any(|n| n.starts_with("mek / textLint") && n.ends_with("success")), "{named:?}");
    assert!(named.iter().any(|n| n.starts_with("mek / shellLint") && n.ends_with("failure")), "{named:?}");
    assert_eq!(named.last().map(String::as_str), Some("mek success"), "the one that failed is advisory: {named:?}");
    let specs = lock(&machines.specs);
    let stages: Vec<u8> = specs[0].parts.iter().map(|part| part.stage).collect();
    assert_eq!(stages, [0, 0, 3], "the linters end before the repository's code starts");
}

#[tokio::test]
async fn a_failed_check_makes_mek_red_and_its_log_is_its_own() {
    let (app, _) = grouped(THREE, |_, function| Some(if function == "textLint" { Ending::Failed } else { Ending::Passed }));
    app.deliver("opened");
    app.work().await;
    assert_eq!(app.named().last().map(String::as_str), Some("mek failure"));
    let summary = app.summary("mek / textLint");
    assert!(summary.contains("textLint said Failed") && summary.contains("the log of textLint"), "{summary}");
    assert!(!summary.contains("the log of shellLint"), "{summary}");
}

/// Each check of a shared machine gets its own part of the log and its own summary: both are masked (#550).
#[tokio::test]
async fn a_secret_one_of_the_checks_prints_is_in_no_answer_and_no_check() {
    let token = format!("ghs_{}", "a1B2c3D4e5F6g7H8i9J0".repeat(2));
    let mut app = pipeline_app(THREE, &lockfile("three"));
    app.github.file_at(&sha(3), crate::pipeline::FILE, THREE);
    let plan: Plan = |_, _| Some(Ending::Failed);
    app.worker.machines = Some(Arc::new(Grouped { plan, specs: Mutex::default(), says: format!(" with {token}") }));
    app.deliver("opened");
    app.work().await;
    let jobs = jobs_of(&app, 5, &sha(9), &sha(2)).await;
    for function in ["textLint", "shellLint", "pythonTest"] {
        let stored = job_of(&jobs, function).answer.as_ref().expect("an answer");
        let said = [format!("{function} said Failed with {MASK}"), format!("the log of {function} with {MASK}")];
        let kept = format!("{}\n{:?}", stored.summary, stored.log);
        assert!(said.iter().all(|line| kept.contains(line)), "{kept}");
        assert!(!kept.contains(&token) && !stored.value.to_string().contains(&token), "{function}");
    }
    let checks = app.github.checks();
    assert!(checks.iter().all(|check| !check.to_string().contains(&token)), "{checks:?}");
}

#[tokio::test]
async fn a_lockfile_check_takes_a_report_beside_others() {
    let program = r#"await together({ checks: [
        { function: "check", locked: true, report: "lock" }, { function: "format", report: "form" }, { function: "features", runs: [{ function: "test" }, { function: "lint" }] },
    ] });"#;
    let (app, machines) = grouped(program, |_, _| Some(Ending::Passed));
    app.deliver("opened");
    app.work().await;
    assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?} {}", app.named(), app.summary("mek"));
    let stages: Vec<u8> = lock(&machines.specs)[0].parts.iter().map(|part| part.stage).collect();
    assert_eq!(stages, [2, 1, 2], "cargo runs what the repository configures, so `format`'s reusable answer comes first");
    let shallow = lock(&machines.specs)[0].parts.iter().any(|part| part.prepare.iter().any(|argv| argv[2..] == ["shallow-fetch"]));
    assert!(!shallow, "`features` builds with the same cargo home");
}

/// Two workspaces' lockfile checks, with nothing that compiles: each clones its git dependencies without their history, then
/// has the ordinary fetch check and complete that.
#[tokio::test]
async fn lockfile_checks_clone_git_dependencies_without_history() {
    let program = r#"await together({ checks: [
        { function: "check", locked: true, report: "a", workspace: "desktop" },
        { function: "check", locked: true, report: "b", workspace: "website" },
        { function: "format" },
    ] });"#;
    let (app, machines) = grouped(program, |_, _| Some(Ending::Passed));
    app.deliver("opened");
    app.work().await;
    let specs = lock(&machines.specs);
    for part in specs[0].parts.iter().filter(|part| part.function == "check") {
        let commands: Vec<String> = part.prepare.iter().map(|argv| argv.join(" ")).collect();
        assert_eq!(commands[1..], ["mek tool shallow-fetch", "mek tool keep-lock -- cargo fetch"]);
    }
    assert!(specs[0].parts[2].prepare.iter().all(|argv| argv.last().is_none_or(|last| last != "shallow-fetch")));
}

/// The second machine has only the checks the first gave no answer.
#[tokio::test]
async fn checks_without_an_answer_go_to_one_second_machine_together() {
    let (app, machines) =
        grouped(THREE, |nth, function| Some(if nth == 0 && function != "shellLint" { Ending::Broken } else { Ending::Passed }));
    app.deliver("opened");
    app.work().await;
    assert_eq!(ran(&machines), [vec!["textLint", "shellLint", "pythonTest"], vec!["textLint", "pythonTest"]]);
    assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}", app.named());
}

#[tokio::test]
async fn a_machine_that_sent_no_report_is_tried_once_more_and_no_further() {
    let (app, machines) = grouped(THREE, |_, _| None);
    app.deliver("opened");
    app.work().await;
    assert_eq!(ran(&machines).len(), 2);
    assert_eq!(app.named().last().map(String::as_str), Some("mek failure"), "{:?}", app.named());
}

#[tokio::test]
async fn a_check_left_out_or_asked_for_twice_is_on_no_machine_of_its_own() {
    let program = r#"const got = await together({ checks: [
        { function: "textLint", when: false },
        { function: "shellLint" },
        { function: "shellLint" },
    ] });
    if (got.length !== 3 || !got[0].skipped || !got[1] || !got[2]) throw new Error("not a value for each");
    await shellLint();"#;
    let (app, machines) = grouped(program, |_, _| Some(Ending::Passed));
    app.deliver("opened");
    app.work().await;
    assert_eq!(ran(&machines), [["shellLint"]]);
    assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}", app.named());
    let (none, idle) = grouped(r#"await together({ checks: [{ function: "textLint", when: false }] });"#, |_, _| None);
    none.deliver("opened");
    none.work().await;
    assert!(ran(&idle).is_empty(), "nothing to run starts no machine");
}

#[tokio::test]
async fn a_refused_call_starts_nothing_and_is_red() {
    for check in [
        r#"{ function: "textLint", report: "a" }, { function: "shellLint", report: "a" }"#,
        r#"{ function: "test" }"#,
        r#"{ function: "textLint", tools: ["none-such"] }"#,
        r#"{ function: "textLint", nonsense: 1 }"#,
    ] {
        let program = format!("try {{ await together({{ checks: [{{ function: \"format\" }}, {check}] }}); }} catch {{}}");
        let (app, machines) = grouped(&program, |_, _| Some(Ending::Passed));
        app.deliver("opened");
        app.work().await;
        assert!(ran(&machines).is_empty(), "{check}");
        assert_eq!(app.named(), ["mek failure"], "no job is made of the other either: {check}");
    }
}

#[tokio::test]
async fn a_forks_checks_get_no_machine() {
    let (app, machines) = grouped(THREE, |_, _| Some(Ending::Passed));
    app.github.fork(5);
    app.deliver("opened");
    app.work().await;
    assert_eq!(ran(&machines).len(), 0);
    assert!(app.summary("mek / textLint").contains("no machine for this change"), "{}", app.summary("mek / textLint"));
    assert_eq!(app.named().last().map(String::as_str), Some("mek failure"));
}

/// Main's run starts a machine for `shellLint` alone, whose answer the pull requests with the same inputs then take: their
/// machine runs the other checks.
#[tokio::test]
async fn mains_run_takes_only_shell_lint_and_a_pull_request_the_rest() {
    let program = r#"await together({ checks: [
        { function: "textLint" }, { function: "shellLint" }, { function: "format" }, { function: "pythonTest", paths: ["scripts"] },
    ] });"#;
    let (app, machines) = grouped(program, |_, _| Some(Ending::Passed));
    app.github.lock_at(&sha(3), &lockfile("three"));
    app.github.file_at(&sha(9), "src/lib.rs", "changed");
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    assert_eq!(ran(&machines), [["shellLint"]]);
    assert_eq!(app.checks(), Vec::<String>::new(), "nothing is posted on main's commit");
    app.deliver("opened");
    app.work().await;
    assert_eq!(ran(&machines)[1..], [["textLint", "format", "pythonTest"]]);
    assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}", app.named());
}
