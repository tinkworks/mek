//! Taking back a local answer that mek's own run contradicts (#431), with the fake GitHub.

use super::together::{Grouped, Plan, grouped, ran};
use super::{App, Trusting, job_of};
use crate::fake::{REPOSITORY, REPOSITORY_ID, sha};
use crate::queue::Kind;
use mek_machines::job::Ending;
use mek_runs::{Answer, Inputs, Listed, LocalAnswer, Outcome, Scope};
use serde_json::json;
use std::sync::Arc;

const PROGRAM: &str = r#"await together({ checks: [{ function: "format" }, { function: "textLint", report: "text" }] });"#;

/// Pull request 6, whose `textLint` has a passed local answer of `laptop`'s. Pull request 5 has the same files: its run, on
/// the first machine, says what the inputs are. `textLint` is to fail there, as a pass of mek's own would confirm the answer.
async fn with_a_local_answer(plan: Plan) -> (App, Arc<Grouped>, Inputs) {
    let (mut app, machines) = grouped(PROGRAM, plan);
    app.worker.trust = Some(Arc::new(Trusting(true)));
    app.deliver("opened");
    app.work().await;
    let inputs = job_of(&newest(&app, 5).await, "textLint").inputs.expect("a neutral function has inputs");
    report(&app, inputs, 7, "laptop", 1).await;
    app.github.pull(6, &sha(4), &sha(3), &sha(1));
    app.github.merge(6, &sha(9));
    app.deliver_for("opened", 6);
    (app, machines, inputs)
}

async fn report(app: &App, inputs: Inputs, signer: u8, name: &str, receipt: u8) {
    let answer = Answer::new(Outcome::Passed, json!({"local": true, "signer": name}), "Passed.").expect("an answer");
    let local = LocalAnswer {
        repository: mek_runs::Repository { id: REPOSITORY_ID, name: REPOSITORY.to_owned() },
        scope: Scope::Pull(6),
        inputs,
        signer: [signer; 32],
        receipt: vec![receipt; 3],
        pull_signature: [1; 64],
        answer,
    };
    app.worker.runs.report_local(&local).await.expect("reported");
}

/// The pull request's runs, newest first; the check of a local answer is one.
async fn runs(app: &App, number: u64) -> Vec<Listed> {
    let all = app.worker.runs.recent(None).await.expect("runs");
    all.into_iter().filter(|l| l.run.about.scope == Scope::Pull(number)).collect()
}

/// The jobs of the pull request's newest run that isn't such a check.
async fn newest(app: &App, number: u64) -> Vec<mek_runs::Job> {
    let run = runs(app, number).await.into_iter().find(|l| l.run.about.checks().is_none()).expect("a run");
    run.jobs.into_iter().map(|(job, _)| job).collect()
}

/// Nothing waits, and no run is left open: one would be resumed at every start.
async fn all_done(app: &App) {
    assert_eq!(app.worker.queue.len(), 0);
    let open: Vec<_> = app.worker.runs.recent(None).await.expect("runs").into_iter().filter(|l| l.run.outcome.is_none()).collect();
    assert!(open.is_empty(), "{open:?}");
}

/// The titles of pull request 6's checks of local answers, newest first.
async fn checks(app: &App) -> Vec<String> {
    let all = runs(app, 6).await.into_iter().filter(|l| l.run.about.checks().is_some());
    all.map(|l| crate::pipeline::run_verdict(&l.run).title).collect()
}

/// Looks at the next job in the queue: whether it is a check of local answers is `local`.
async fn step(app: &App, local: bool) {
    let job = app.worker.queue.take(false).expect("a job");
    assert_eq!(matches!(job.kind, Kind::Local(_)), local, "{job:?}");
    app.worker.look_all(&job).await;
}

/// The titles of the verdicts on `at`, oldest first.
fn verdicts(app: &App, at: &str) -> Vec<String> {
    let checks = app.github.checks();
    let title = |c: &serde_json::Value| c["output"]["title"].as_str().unwrap_or_default().to_owned();
    checks.iter().filter(|c| c["name"] == "mek" && c["head_sha"] == at).map(title).collect()
}

fn last(app: &App, name: &str, at: &str) -> serde_json::Value {
    app.github.checks().into_iter().rfind(|c| c["name"] == name && c["head_sha"] == at).expect("a check")
}

/// A new commit of pull request 6 whose merge has the same files.
fn push_again(app: &App, at: u8) {
    push(app, 6, at);
}

fn push(app: &App, number: u64, at: u8) {
    let merge = sha(at.saturating_add(0x10));
    app.github.pull(number, &sha(at), &sha(3), &sha(1));
    app.github.file_at(&merge, crate::pipeline::FILE, PROGRAM);
    app.github.lock_at(&merge, &super::lockfile("three"));
    app.github.merge(number, &merge);
    app.deliver_for("synchronize", number);
}

/// The first machine is pull request 5's, the second pull request 6's, which does `format` only, and the later ones do what had
/// a local answer.
const WRONG: Plan = |_, function| Some(if function == "textLint" { Ending::Failed } else { Ending::Passed });

#[tokio::test]
async fn a_wrong_local_pass_is_taken_back_and_the_check_says_whose_it_was() {
    let (app, machines, inputs) = with_a_local_answer(WRONG).await;
    step(&app, false).await;
    assert_eq!(verdicts(&app, &sha(4)), ["Passed"], "green at once");
    assert_eq!(ran(&machines)[1..], [vec!["format"]], "before mek did the job itself");

    app.work().await;
    assert_eq!(verdicts(&app, &sha(4)), ["Passed", "Running again", "Failed: textLint (exit code 1)"]);
    assert_eq!(ran(&machines)[1..], [vec!["format"], vec!["textLint"], vec!["textLint"]], "the check, then the next round");
    let check = last(&app, "mek", &sha(4));
    assert_eq!(check["conclusion"], "failure");
    let said = check["output"]["summary"].as_str().unwrap_or_default();
    assert!(said.contains("mek took back a local answer") && said.contains("`laptop`"), "{said}");
    assert_eq!(last(&app, "mek / text", &sha(4))["conclusion"], "failure", "the job's own check too");

    // Its next answer for these files isn't used. Another signer's is.
    report(&app, inputs, 7, "laptop", 2).await;
    push_again(&app, 0x41);
    step(&app, false).await;
    assert_eq!(job_of(&newest(&app, 6).await, "textLint").local_from, None);
    app.work().await;
    let found = app.worker.runs.disagreements().await.expect("disagreements");
    assert_eq!(found.iter().map(|d| (d.name.as_str(), d.inputs)).collect::<Vec<_>>(), [("laptop", 1)]);
    report(&app, inputs, 8, "desktop", 3).await;
    push_again(&app, 0x42);
    step(&app, false).await;
    assert!(job_of(&newest(&app, 6).await, "textLint").local_from.is_some());
    app.work().await;
    all_done(&app).await;
}

/// As [`WRONG`], but mek's own run passes.
const RIGHT: Plan = |nth, function| Some(if nth == 0 && function == "textLint" { Ending::Failed } else { Ending::Passed });

#[tokio::test]
async fn a_right_local_pass_stays_and_is_checked_once() {
    let (app, machines, _) = with_a_local_answer(RIGHT).await;
    app.work().await;
    assert_eq!(verdicts(&app, &sha(4)), ["Passed"]);
    assert_eq!(ran(&machines)[1..], [vec!["format"], vec!["textLint"]]);
    // The next push of the same files has mek's own answer, so there is nothing to check.
    push_again(&app, 0x41);
    app.work().await;
    assert_eq!(verdicts(&app, &sha(0x41)), ["Passed"]);
    assert_eq!(ran(&machines).len(), 3);
    assert_eq!(checks(&app).await, ["Passed"]);
    all_done(&app).await;
}

/// A machine that broke, sent no report or was too slow isn't mek's own word about the files.
#[tokio::test]
async fn a_broken_run_of_meks_takes_nothing_back() {
    let plans: [Plan; 3] = [
        |nth, _| Some([Ending::Failed, Ending::Passed].get(nth).copied().unwrap_or(Ending::Broken)),
        |nth, _| [Ending::Failed, Ending::Passed].get(nth).copied(),
        |nth, _| Some([Ending::Failed, Ending::Passed].get(nth).copied().unwrap_or(Ending::TimedOut)),
    ];
    for (n, plan) in plans.into_iter().enumerate() {
        let (app, machines, _) = with_a_local_answer(plan).await;
        app.work().await;
        assert!(ran(&machines).len() > 2, "plan {n}: mek tried");
        assert_eq!(verdicts(&app, &sha(4)), ["Passed"], "plan {n}");
        assert_eq!(app.worker.runs.disagreements().await, Ok(vec![]), "plan {n}");
        assert_eq!(checks(&app).await, [if n == 2 { "Failed" } else { "Not checked" }], "plan {n}");
        all_done(&app).await;
    }
}

/// The job fails once and then passes: the next round has mek's own pass, and the check is green again.
#[tokio::test]
async fn a_job_that_isnt_deterministic_ends_green_when_it_passes_again() {
    let (app, _, _) = with_a_local_answer(|nth, _| Some(if nth == 0 || nth == 2 { Ending::Failed } else { Ending::Passed })).await;
    app.work().await;
    assert_eq!(verdicts(&app, &sha(4)), ["Passed", "Running again", "Passed"]);
    assert_eq!(app.worker.runs.disagreements().await, Ok(vec![]), "mek agrees now");
    all_done(&app).await;
}

/// A newer push of the same files took the answer too, before mek had checked it: its verdict turns red, the old one's stays.
#[tokio::test]
async fn a_newer_push_meanwhile_is_judged_again_and_the_old_commit_is_left_alone() {
    let (app, _, _) = with_a_local_answer(WRONG).await;
    step(&app, false).await;
    push_again(&app, 0x41);
    app.work().await;
    assert_eq!(verdicts(&app, &sha(4)), ["Passed"]);
    assert_eq!(verdicts(&app, &sha(0x41)), ["Passed", "Running again", "Failed: textLint (exit code 1)"]);
    all_done(&app).await;
}

#[tokio::test]
async fn a_closed_pull_request_gets_a_red_check_that_says_so() {
    let (app, _, _) = with_a_local_answer(WRONG).await;
    step(&app, false).await;
    app.github.close(6);
    app.work().await;
    assert_eq!(verdicts(&app, &sha(4)), ["Passed", "Taken back after the pull request was closed: textLint"]);
    let check = last(&app, "mek", &sha(4));
    assert_eq!(check["conclusion"], "failure");
    assert!(check["output"]["summary"].as_str().is_some_and(|s| s.contains("`laptop`") && s.contains("undoes nothing")), "{check}");
    all_done(&app).await;
}

/// Another pull request's own run of the same files fails: that is mek's word about them too.
#[tokio::test]
async fn another_pull_requests_failure_takes_the_answer_back() {
    // The check of 6's own answer breaks twice, so only 7's run says no.
    let (app, _, _) = with_a_local_answer(|nth, function| match (nth, function) {
        (1, _) | (_, "format") => Some(Ending::Passed),
        (2 | 3, _) => Some(Ending::Broken),
        _ => Some(Ending::Failed),
    })
    .await;
    app.work().await;
    assert_eq!(verdicts(&app, &sha(4)), ["Passed"]);
    push(&app, 7, 0x61);
    app.work().await;
    assert_eq!(verdicts(&app, &sha(0x61)), ["Failed: textLint (exit code 1)"]);
    assert_eq!(verdicts(&app, &sha(4)), ["Passed", "Running again", "Failed: textLint (exit code 1)"]);
    all_done(&app).await;
}

/// mek's own run confirmed the answer. One failure later, in another pull request, doesn't make the commit red.
#[tokio::test]
async fn a_confirmed_answer_outlives_a_failure_elsewhere() {
    let plan: Plan = |nth, function| Some(if function == "textLint" && nth != 2 { Ending::Failed } else { Ending::Passed });
    let (app, _, _) = with_a_local_answer(plan).await;
    app.work().await;
    app.github.close(6);
    push(&app, 7, 0x61);
    app.work().await;
    assert_eq!(verdicts(&app, &sha(0x61)), ["Failed: textLint (exit code 1)"]);
    assert_eq!(verdicts(&app, &sha(4)), ["Passed"]);
    all_done(&app).await;
}

/// The key was removed before mek did the job: there is nothing to check any more, and the run for it ends.
#[tokio::test]
async fn an_answer_revoked_meanwhile_leaves_no_run_open() {
    let (app, _, _) = with_a_local_answer(WRONG).await;
    step(&app, false).await;
    app.worker.runs.revoke_signers(&[]).await.expect("revoked");
    app.work().await;
    assert_eq!(checks(&app).await, ["Not checked"]);
    all_done(&app).await;
}

/// A deploy changed mek's tools, or someone the `packages`: the job would have other inputs, so no machine starts.
#[tokio::test]
async fn an_answer_for_other_inputs_is_shown_as_not_checked() {
    use mek_settings::store::{Actor, MemStore as Settings, Scope as At, Store as _, Write};
    let (mut app, machines, _) = with_a_local_answer(WRONG).await;
    step(&app, false).await;
    let settings = Arc::new(Settings::new());
    let at = At::parse(REPOSITORY).expect("a repository");
    let write = Write::set(at, mek_settings::Key::Packages, "nasm", Actor::new("owner").expect("an actor"), 1);
    settings.write(&write.expect("a write")).await.expect("stored");
    app.worker.packages = Some(Arc::new(crate::packages::SettingsPackages::new(settings)));
    app.work().await;
    assert_eq!(ran(&machines).len(), 2);
    assert_eq!(checks(&app).await, ["Not checked"]);
    assert_eq!(verdicts(&app, &sha(4)), ["Passed"]);
    all_done(&app).await;
}

/// A deploy after the verdict and before the check: the next start goes on with it.
#[tokio::test]
async fn a_deploy_in_between_resumes_the_check() {
    let (app, _, _) = with_a_local_answer(WRONG).await;
    step(&app, false).await;
    assert!(matches!(app.worker.queue.take(false).expect("the check").kind, Kind::Local(_)), "the queue is lost");
    let App { github, mut worker, .. } = app;
    let store = worker.runs.clone();
    worker.boot = tokio::sync::OnceCell::new();
    worker.run(std::future::ready(())).await;
    let titles: Vec<_> = github.checks().into_iter().filter(|c| c["name"] == "mek" && c["head_sha"] == sha(4)).collect();
    assert_eq!(titles.last().map(|c| c["output"]["title"].clone()), Some(json!("Failed: textLint (exit code 1)")), "{titles:?}");
    assert!(store.recent(None).await.expect("runs").iter().all(|l| l.run.outcome.is_some()), "nothing is left open");
}
