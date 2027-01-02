//! The [`Store`] contract as a suite that any store runs: here on [`MemStore`](crate::MemStore), in the e2e suite
//! on `PgStore` too. [`replay`] is its model test: meks that crash, restart and overlap at any point.

use crate::{
    Answer, Boot, Call, Commit, Contradicted, Ending, Error, Held, Inputs, Job, JobId, LocalAnswer, Log, MAX_ATTEMPTS, MAX_JOBS, NewRun,
    Opened, Outcome, Repository, Run, RunId, Scope, Seen, Source, Store, Timing, Trace,
};
use mek_core::random::{Pcg32, Random as _};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::task::JoinSet;

fn commit(n: u8) -> Commit {
    Commit::new(&format!("{n:02x}").repeat(20)).expect("40 hex digits")
}

/// Each name has a number of its own.
fn repository(name: &str) -> Repository {
    let digest = crate::digest([name]);
    let id = digest.iter().take(7).fold(0, |id, b| id << 8 | u64::from(*b));
    Repository { id, name: name.to_owned() }
}

fn about(name: &str, scope: Scope, files: u8) -> NewRun {
    NewRun { repository: repository(name), scope, files: commit(files), head: Some(commit(0xee)), round: 1 }
}

fn call(function: &str, machine: bool, inputs: Option<&str>) -> Call {
    let inputs = inputs.map(|version| Inputs::new(function, &Value::Null, [("mek", version)], []));
    Call::new(function, Value::Null, machine, inputs).expect("a call")
}

fn answer(outcome: Outcome) -> Answer {
    Answer::new(outcome, json!({"ok": outcome.is_fine()}), outcome.as_str()).expect("an answer")
}

async fn boot(s: &dyn Store) -> Boot {
    s.boot().await.expect("boot")
}

async fn opened(s: &dyn Store, run: &NewRun) -> Held {
    match s.open(boot(s).await, run).await.expect("open") {
        Opened::New(held) => held,
        known => panic!("{known:?}: {run:?}"),
    }
}

async fn seen(s: &dyn Store, run: RunId) -> Seen {
    s.look(run).await.expect("look").expect("the run")
}

/// Every check, on one store: each has a repository of its own.
pub async fn run_all(s: Arc<dyn Store>) {
    // Boxed: together they make a future too large for the stack of whoever awaits this.
    Box::pin(async {
        tokio::join!(
            the_same_files_are_one_run(&*s),
            the_same_call_is_one_job(&*s),
            values_come_back_as_they_were(&*s),
            a_failed_machine_gets_one_more_attempt(&*s),
            the_jobs_decide_how_a_run_ends(&*s),
            advisory_jobs_dont_decide_how_a_run_ends(&*s),
            an_answer_can_be_taken_back(&*s),
            a_repository_is_its_number(&*s),
            answers_go_to_whom_they_may(&*s),
            a_layer_takes_the_answers_of_the_one_below(&*s),
            a_group_takes_the_answers_of_the_run_that_proved_its_tree(&*s),
            a_superseded_run_ends_and_keeps_its_answers(&*s),
            a_run_has_a_limit_of_jobs(&*s),
            work_that_begins_again_has_new_inputs(&*s),
            timing_round_trips(&*s),
            each_attempts_trace_is_kept(&*s),
            what_a_job_started_is_kept_per_attempt(&*s),
            a_job_names_its_run_and_whether_it_goes_on(&*s),
            the_runs_at_a_commit_are_listed(&*s),
            the_newest_runs_are_listed(&*s),
            runs_are_read_in_pages(&*s),
            a_job_knows_where_its_answer_came_from(&*s),
            local_answers_stay_in_their_pull_request(&*s),
            a_local_answer_can_be_taken_back(&*s),
            a_removed_signers_answers_are_revoked(&*s),
            no_copy_escapes_a_take_back(&s),
        )
    })
    .await;
    // After the check that revokes every signer but its own.
    a_contradicted_signer_waits_for_meks_own_pass(&*s).await;
    the_check_of_a_local_answer_outlives_its_pull_request(&*s).await;
    // These take runs over, which takes those of any other check too.
    asking_again_changes_nothing(&*s).await;
    jobs_that_are_no_longer_called_for_dont_count(&*s).await;
    the_mek_before_cant_write(&*s).await;
    only_a_later_mek_takes_over(&*s).await;
    many_at_once_agree(&s).await;
}

pub async fn the_same_files_are_one_run(s: &dyn Store) {
    let run = about("conformance/open", Scope::Pull(5), 1);
    let first = opened(s, &run).await;
    assert_eq!(s.open(boot(s).await, &run).await, Ok(Opened::Known(first.run())), "a delivery that came twice");
    let (found, jobs) = seen(s, first.run()).await;
    assert_eq!((found.about, found.outcome, jobs), (run.clone(), None, vec![]));
    let ended = s.end(first, Ending::Broken, "a\0b").await.expect("end");
    assert_eq!(s.open(boot(s).await, &run).await, Ok(Opened::Known(first.run())), "also after it has ended");
    let found = seen(s, first.run()).await.0;
    assert_eq!((found.outcome, found.summary.as_deref()), (Some(Outcome::Failed), Some("a\u{fffd}b")));
    assert_eq!(found, ended);
    for other in [
        NewRun { round: 2, ..run.clone() },
        NewRun { scope: Scope::Main, head: None, ..run.clone() },
        NewRun { files: commit(2), ..run.clone() },
        NewRun { repository: repository("conformance/open2"), ..run.clone() },
    ] {
        let held = opened(s, &other).await;
        assert_eq!(seen(s, held.run()).await.0.about, other);
        s.end(held, Ending::Cancelled, "").await.expect("end");
    }
    let id = run.repository.id;
    for (id, name) in [(id, String::new()), (id, "a\0".to_owned()), (id, "a".repeat(201)), (u64::MAX, "a".to_owned())] {
        let bad = NewRun { repository: Repository { id, name }, ..run.clone() };
        assert!(matches!(s.open(boot(s).await, &bad).await, Err(Error::Refused(_))));
    }
    assert_eq!(s.look(RunId::MAX).await, Ok(None));
}

/// A newer push replaces the runs of its pull request that are open, and no others. What they answered is reused, what they
/// didn't is not, and whoever still had one writes nothing more.
pub async fn a_superseded_run_ends_and_keeps_its_answers(s: &dyn Store) {
    let name = "conformance/Superseded";
    let earlier = opened(s, &about(name, Scope::Pull(5), 1)).await;
    let old = opened(s, &about(name, Scope::Pull(5), 2)).await;
    let others = [about(name, Scope::Pull(6), 1), about(name, Scope::Main, 1), about("conformance/superseded2", Scope::Pull(5), 1)];
    let mut untouched = Vec::new();
    for other in &others {
        untouched.push(opened(s, other).await);
    }
    let (test, lint) = (call("test", true, Some("1")), call("lint", true, Some("1")));
    let done = s.call(old, &test).await.expect("call");
    s.finish(old, done.id, 1, &answer(Outcome::Passed)).await.expect("finish");
    let open = s.call(old, &lint).await.expect("call");
    let now = boot(s).await;
    let Opened::New(new) = s.open(now, &about(name, Scope::Pull(5), 3)).await.expect("open") else { panic!("a new run") };
    let Opened::New(later) = s.open(boot(s).await, &about(name, Scope::Pull(5), 4)).await.expect("open") else { panic!("a new run") };

    let files = commit(3);
    let end = || s.end_others(now, "Conformance/superseded", Scope::Pull(5), Some(&files), "Superseded by it.");
    assert_eq!(end().await, Ok(vec![earlier.run(), old.run()]));
    assert_eq!(end().await, Ok(vec![]), "asked again");
    let (run, jobs) = seen(s, old.run()).await;
    assert_eq!((run.outcome, run.summary.as_deref()), (Some(Outcome::Cancelled), Some("Superseded by it.")));
    let answers: Vec<_> = jobs.iter().map(|job| job.answer.as_ref().map(|a| (a.outcome, a.summary.as_str()))).collect();
    assert_eq!(answers, [Some((Outcome::Passed, "passed")), Some((Outcome::Cancelled, "Superseded by it."))]);
    for held in untouched.into_iter().chain([new, later]) {
        assert_eq!(seen(s, held.run()).await.0.outcome, None, "{held:?}");
    }
    assert_eq!(s.finish(old, open.id, 1, &answer(Outcome::Passed)).await, Err(Error::Lost), "a late answer");
    assert_eq!(s.end(old, Ending::Done, "").await, Err(Error::Lost));
    assert_eq!(s.open(now, &about(name, Scope::Pull(5), 2)).await, Ok(Opened::Known(old.run())), "it doesn't open again");

    assert_eq!(s.call(new, &test).await.expect("call").answer_from, Some(done.id), "what it answered is reused");
    assert_eq!(s.call(new, &lint).await.expect("call").answer, None, "what it didn't is not");
    assert_eq!(s.end_others(now, name, Scope::Pull(5), None, "closed").await, Ok(vec![new.run()]), "none is current");
    assert_eq!(seen(s, later.run()).await.0.outcome, None, "a later start's run");
}

pub async fn the_same_call_is_one_job(s: &dyn Store) {
    let held = opened(s, &about("conformance/call", Scope::Main, 1)).await;
    let with = |function: &str, arguments: Value| Call::new(function, arguments, false, None).expect("a call");
    let calls =
        [with("test", json!([])), with("test", json!([{"a": 1, "b": 2}])), with("test", json!([{"a": 1}])), with("lint", json!([]))];
    let mut ids = Vec::new();
    for call in &calls {
        ids.push(s.call(held, call).await.expect("call").id);
    }
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "{ids:?}");
    // Equal JSON, another order.
    let again = with("test", serde_json::from_str(r#"[{"b": 2, "a": 1}]"#).expect("JSON"));
    assert_eq!(s.call(held, &again).await.expect("call").id, ids[1]);
    let job = s.finish(held, ids[0], 1, &answer(Outcome::Failed)).await.expect("finish");
    assert_eq!(job.answer, Some(answer(Outcome::Failed)));
    assert_eq!(s.call(held, &calls[0]).await, Ok(job.clone()), "a call that has an answer gets it");
    assert_eq!(s.finish(held, ids[0], 1, &answer(Outcome::Passed)).await, Ok(job), "the first answer stays");
    assert!(matches!(s.finish(held, ids[3] + 1000, 1, &answer(Outcome::Passed)).await, Err(Error::Refused(_))));
    let order: Vec<_> = seen(s, held.run()).await.1.iter().map(|job| job.id).collect();
    assert_eq!(order, ids);
    s.end(held, Ending::Broken, "").await.expect("end");
    let jobs = seen(s, held.run()).await.1;
    let outcomes: Vec<_> = jobs.iter().map(|j| j.answer.as_ref().map(|a| a.outcome)).collect();
    assert_eq!(outcomes[..2], [Some(Outcome::Failed), Some(Outcome::Cancelled)], "its open jobs end with it");
    assert_eq!(s.finish(held, ids[1], 1, &answer(Outcome::Passed)).await, Err(Error::Ended));
}

pub async fn values_come_back_as_they_were(s: &dyn Store) {
    let held = opened(s, &about("conformance/values", Scope::Main, 1)).await;
    let odd =
        json!({"": null, "é\u{1}\u{202e}": [1.0, 1, -0.5, 1e300, 5e-324, u64::MAX, i64::MIN, true], "\"\\": {"a": []}, "b": "\r\n$1"});
    let call = Call::new("odd", odd.clone(), false, None).expect("a call");
    let job = s.call(held, &call).await.expect("call");
    assert_eq!(job.arguments, odd);
    let given = Answer::new(Outcome::Passed, odd, "\u{1b}[31m\u{feff}'").expect("an answer");
    assert_eq!(s.finish(held, job.id, 1, &given).await.expect("finish").answer.as_ref(), Some(&given));
    assert_eq!(s.call(held, &call).await.expect("call").answer, Some(given));
    s.end(held, Ending::Done, "").await.expect("end");
}

pub async fn a_failed_machine_gets_one_more_attempt(s: &dyn Store) {
    let held = opened(s, &about("conformance/machine", Scope::Main, 1)).await;
    let test = call("test", true, Some("1"));
    let job = s.call(held, &test).await.expect("call");
    let again = s.finish(held, job.id, 1, &answer(Outcome::NoAnswer)).await.expect("finish");
    assert_eq!((again.attempt, &again.answer), (2, &None), "to be tried again");
    assert_eq!(s.finish(held, job.id, 1, &answer(Outcome::NoAnswer)).await, Ok(again.clone()), "told twice, counted once");
    assert_eq!(s.finish(held, job.id, 1, &answer(Outcome::Passed)).await, Ok(again), "the first machine is late");
    let last = s.finish(held, job.id, 2, &answer(Outcome::NoAnswer)).await.expect("finish");
    assert_eq!((last.attempt, last.answer), (2, Some(answer(Outcome::NoAnswer))));
    let ended = s.end(held, Ending::Done, "").await.expect("end");
    assert_eq!(ended.outcome, Some(Outcome::NoAnswer), "nobody knows, so it is neither green nor red");

    let next = opened(s, &about("conformance/machine", Scope::Main, 2)).await;
    let job = s.call(next, &test).await.expect("call");
    assert_eq!(job.answer, None, "no answer is nothing to reuse");
    s.finish(next, job.id, 1, &answer(Outcome::NoAnswer)).await.expect("finish");
    let job = s.finish(next, job.id, 2, &answer(Outcome::Passed)).await.expect("finish");
    assert_eq!(job.answer, Some(answer(Outcome::Passed)), "the second attempt counts");
    s.end(next, Ending::Done, "").await.expect("end");
}

/// The store gives the verdict: nobody can end a run as passed that didn't, or call the machine's failure the code's.
pub async fn the_jobs_decide_how_a_run_ends(s: &dyn Store) {
    use Outcome::{Cancelled, Failed, NoAnswer, Passed, Skipped};
    let mut files = 0;
    for (outcomes, done, gave_up) in [
        (&[][..], Failed, NoAnswer),
        (&[Some(Passed)], Passed, NoAnswer),
        (&[Some(Skipped)], Passed, NoAnswer),
        (&[Some(Passed), Some(Skipped)], Passed, NoAnswer),
        (&[Some(Passed), None], Failed, NoAnswer),
        (&[Some(Passed), Some(Cancelled)], Failed, NoAnswer),
        (&[Some(Failed), Some(Passed)], Failed, Failed),
        (&[Some(NoAnswer)], NoAnswer, NoAnswer),
        (&[Some(Passed), Some(NoAnswer)], NoAnswer, NoAnswer),
        (&[Some(Failed), Some(NoAnswer)], Failed, Failed),
        (&[None, Some(NoAnswer)], Failed, NoAnswer),
    ] {
        for (ending, expected) in
            [(Ending::Done, done), (Ending::GaveUp, gave_up), (Ending::Broken, Failed), (Ending::Cancelled, Cancelled)]
        {
            files += 1;
            let held = opened(s, &about("conformance/verdict", Scope::Main, files)).await;
            for (n, outcome) in outcomes.iter().enumerate() {
                let mut job = s.call(held, &call(&format!("f{n}"), false, None)).await.expect("call");
                while let (Some(outcome), None) = (outcome, &job.answer) {
                    job = s.finish(held, job.id, job.attempt, &answer(*outcome)).await.expect("finish");
                }
            }
            let ended = s.end(held, ending, "").await.expect("end");
            assert_eq!(ended.outcome, Some(expected), "{ending:?} with {outcomes:?}");
        }
    }
}

/// An advisory job (`advisory: true` among its options) is recorded with its answer, but the verdict is the other
/// jobs': its failure, or its having none, leaves a run green, and its pass alone is no pass. Its answers are reused
/// as any job's, by their inputs: a pass, never a failure.
pub async fn advisory_jobs_dont_decide_how_a_run_ends(s: &dyn Store) {
    use Outcome::{Cancelled, Failed, NoAnswer, Passed};
    let advisory = |function: &str, inputs: Option<&str>| {
        let inputs = inputs.map(|version| Inputs::new(function, &Value::Null, [("mek", version)], []));
        Call::new(function, json!([{ "advisory": true }]), true, inputs).expect("a call")
    };
    let mut files = 0;
    // Each case: the advisory job's outcome, the required one's (none: there is no required job), the verdict.
    for (advised, required, expected) in [
        (Some(Failed), Some(Passed), Passed),
        (Some(NoAnswer), Some(Passed), Passed),
        (Some(Cancelled), Some(Passed), Passed),
        (None, Some(Passed), Passed),
        (Some(Passed), Some(Failed), Failed),
        (Some(Failed), Some(Failed), Failed),
        (Some(Passed), None, Failed),
    ] {
        files += 1;
        let held = opened(s, &about("conformance/advisory", Scope::Main, files)).await;
        let job = s.call(held, &advisory("test", None)).await.expect("call");
        assert!(job.advisory(), "{job:?}");
        let mut job = job;
        while let (Some(outcome), None) = (advised, &job.answer) {
            job = s.finish(held, job.id, job.attempt, &answer(outcome)).await.expect("finish");
        }
        if let Some(outcome) = required {
            let job = s.call(held, &call("lint", false, None)).await.expect("call");
            assert!(!job.advisory());
            s.finish(held, job.id, 1, &answer(outcome)).await.expect("finish");
        }
        let ended = s.end(held, Ending::Done, "").await.expect("end");
        assert_eq!(ended.outcome, Some(expected), "advisory {advised:?}, required {required:?}");
        let jobs = seen(s, held.run()).await.1;
        let kept = jobs.iter().find(|j| j.advisory()).and_then(|j| j.answer.as_ref()).map(|a| a.outcome);
        assert_eq!(kept, Some(advised.unwrap_or(Cancelled)), "its answer is recorded: {jobs:?}");
    }

    // Reuse: an advisory pass answers a later call with the same inputs, an advisory failure doesn't.
    let run = |files| about("conformance/advisory-reuse", Scope::Main, files);
    let first = opened(s, &run(1)).await;
    let passed = s.call(first, &advisory("test", Some("passes"))).await.expect("call");
    s.finish(first, passed.id, 1, &answer(Passed)).await.expect("finish");
    let failed = s.call(first, &advisory("lint", Some("fails"))).await.expect("call");
    s.finish(first, failed.id, 1, &answer(Failed)).await.expect("finish");
    let required = s.call(first, &call("format", false, None)).await.expect("call");
    s.finish(first, required.id, 1, &answer(Passed)).await.expect("finish");
    assert_eq!(s.end(first, Ending::Done, "").await.expect("end").outcome, Some(Passed), "the advisory failure");
    let second = opened(s, &run(2)).await;
    let again = s.call(second, &advisory("test", Some("passes"))).await.expect("call");
    assert_eq!((again.answer_from, again.answer.map(|a| a.outcome)), (Some(passed.id), Some(Passed)), "reused");
    assert_eq!(s.call(second, &advisory("lint", Some("fails"))).await.expect("call").answer, None, "a failure is run again");
    s.end(second, Ending::Cancelled, "").await.expect("end");
}

/// A mek that doesn't get the reply asks again, and learns what is true.
pub async fn asking_again_changes_nothing(s: &dyn Store) {
    let run = about("conformance/again", Scope::Main, 1);
    let mine = boot(s).await;
    let Ok(Opened::New(held)) = s.open(mine, &run).await else { panic!("a new run") };
    assert_eq!(s.open(mine, &run).await, Ok(Opened::Mine(held)), "somebody has to run it");
    let test = call("test", false, None);
    let job = s.call(held, &test).await.expect("call");
    assert_eq!(s.call(held, &test).await, Ok(job.clone()));
    let done = s.finish(held, job.id, 1, &answer(Outcome::Passed)).await.expect("finish");
    assert_eq!(s.finish(held, job.id, 1, &answer(Outcome::Passed)).await, Ok(done));
    let ended = s.end(held, Ending::Done, "the first").await.expect("end");
    assert_eq!(ended.outcome, Some(Outcome::Passed));
    assert_eq!(s.end(held, Ending::Broken, "the second").await, Ok(ended), "it stays as it was");
    assert_eq!(s.call(held, &test).await, Err(Error::Ended));
    assert_eq!(s.open(mine, &run).await, Ok(Opened::Known(held.run())), "nothing to run any more");

    let other = opened(s, &about("conformance/again", Scope::Main, 2)).await;
    let later = boot(s).await;
    let found = s.take_over(later).await.expect("take over");
    assert!(found.runs.iter().any(|(held, _)| held.run() == other.run()));
    assert_eq!(s.take_over(later).await, Ok(found.clone()));
    for (held, _) in found.runs.iter().filter(|(_, run)| run.about.repository == repository("conformance/again")) {
        s.end(*held, Ending::Cancelled, "").await.expect("end");
    }
}

/// A deploy can change how a call looks. Then the program gets new jobs, and those of before don't count: nobody
/// would ever finish them.
pub async fn jobs_that_are_no_longer_called_for_dont_count(s: &dyn Store) {
    let old = opened(s, &about("conformance/changed", Scope::Main, 1)).await;
    for n in 0..MAX_JOBS {
        let job = s.call(old, &call(&format!("old{n}"), n % 2 == 0, None)).await.expect("call");
        if n % 3 == 0 {
            s.finish(old, job.id, 1, &answer(Outcome::Failed)).await.expect("finish");
        }
    }
    let found = s.take_over(boot(s).await).await.expect("take over").runs;
    let (held, _) = found.into_iter().find(|(held, _)| held.run() == old.run()).expect("the open run");
    for n in 0..MAX_JOBS {
        let job = s.call(held, &call(&format!("new{n}"), false, None)).await.expect("the old ones take no room");
        s.finish(held, job.id, 1, &answer(Outcome::Passed)).await.expect("finish");
    }
    assert_eq!(s.call(held, &call("old0", true, None)).await, Err(Error::TooManyJobs));
    assert_eq!(s.end(held, Ending::Done, "").await.expect("end").outcome, Some(Outcome::Passed));
    let jobs = seen(s, held.run()).await.1;
    assert!(jobs.len() == 2 * MAX_JOBS && jobs.iter().all(|job| job.answer.is_some()), "{jobs:?}");
}

/// A wrong answer goes with everything that came from it, whichever job of them is named.
pub async fn an_answer_can_be_taken_back(s: &dyn Store) {
    for (round, name_a_copy) in [(0, false), (10, true)] {
        let version = format!("back{round}");
        let test = call("test", false, Some(&version));
        let run = |files: u8| about("conformance/back", Scope::Pull(files.into()), round + files);
        let first = opened(s, &run(1)).await;
        let made = s.call(first, &test).await.expect("call");
        assert!(matches!(s.take_back(made.id).await, Err(Error::Refused(_))), "there is no answer yet");
        s.finish(first, made.id, 1, &answer(Outcome::Passed)).await.expect("finish");
        s.end(first, Ending::Done, "").await.expect("end");
        let (ended, open) = (opened(s, &run(2)).await, opened(s, &run(3)).await);
        let copy = s.call(ended, &test).await.expect("call");
        assert_eq!(copy.answer_from, Some(made.id));
        s.end(ended, Ending::Done, "").await.expect("end");
        s.call(open, &test).await.expect("call");

        let all = vec![first.run(), ended.run(), open.run()];
        let named = if name_a_copy { copy.id } else { made.id };
        assert_eq!(s.take_back(named).await, Ok(all.clone()));
        assert_eq!(s.take_back(named).await, Ok(all.clone()), "asked again");
        for run in &all {
            assert!(seen(s, *run).await.1.iter().all(|job| job.taken_back), "{run}");
        }
        assert_eq!(seen(s, ended.run()).await.0.outcome, Some(Outcome::Passed), "what was said was said");
        let open = s.end(open, Ending::Done, "").await.expect("end");
        assert_eq!(open.outcome, Some(Outcome::NoAnswer), "no run passes with it");

        let next = opened(s, &run(4)).await;
        let job = s.call(next, &test).await.expect("call");
        assert_eq!(job.answer, None, "neither the first nor a copy is used again");
        s.finish(next, job.id, 1, &answer(Outcome::Passed)).await.expect("finish");
        s.end(next, Ending::Done, "").await.expect("end");
        let last = opened(s, &run(5)).await;
        assert_eq!(s.call(last, &test).await.expect("call").answer_from, Some(job.id), "the new answer is");
        s.end(last, Ending::Done, "").await.expect("end");
    }
    assert!(matches!(s.take_back(JobId::MAX).await, Err(Error::Refused(_))));
}

/// A repository that was deleted and made again has its name and not its answers; one with a new name keeps them.
pub async fn a_repository_is_its_number(s: &dyn Store) {
    let test = call("test", true, Some("name"));
    let first = about("conformance/name", Scope::Pull(5), 1);
    let held = opened(s, &first).await;
    let made = s.call(held, &test).await.expect("call");
    s.finish(held, made.id, 1, &answer(Outcome::Passed)).await.expect("finish");
    s.end(held, Ending::Done, "").await.expect("end");
    let with =
        |id, name: &str, files| NewRun { repository: Repository { id, name: name.to_owned() }, files: commit(files), ..first.clone() };
    let id = first.repository.id;
    assert_eq!(s.open(boot(s).await, &with(id, "conformance/renamed", 1)).await, Ok(Opened::Known(held.run())));
    for (run, from) in [(with(id + 1, "conformance/name", 1), None), (with(id, "conformance/renamed", 2), Some(made.id))] {
        let held = opened(s, &run).await;
        assert_eq!(seen(s, held.run()).await.0.about, run);
        assert_eq!(s.call(held, &test).await.expect("call").answer_from, from, "{run:?}");
        s.end(held, Ending::Cancelled, "").await.expect("end");
    }
}

pub async fn answers_go_to_whom_they_may(s: &dyn Store) {
    const MINE: &str = "conformance/share";
    let (main, five, six) = (Scope::Main, Scope::Pull(5), Scope::Pull(6));
    let (group5, group6) = (Scope::Group(5), Scope::Group(6));
    let (unpushed5, unpushed6) = (Scope::Unpushed(5), Scope::Unpushed(6));
    let mut files = 0;
    let mut version = 0;
    for (machine, from, to, user, shared) in [
        (true, main, five, MINE, true),
        (true, main, main, MINE, true),
        (true, five, five, MINE, true),
        (true, five, six, MINE, false),
        (true, five, main, MINE, false),
        // A group may never land: what a machine answered for it is for that group alone.
        (true, group5, group5, MINE, true),
        (true, group5, group6, MINE, false),
        (true, group5, five, MINE, false),
        (true, group5, six, MINE, false),
        (true, group5, main, MINE, false),
        (true, five, group5, MINE, false),
        (true, main, group5, MINE, true),
        // Nor may work that isn't pushed: only what needs no machine waits for its push.
        (true, unpushed5, unpushed5, MINE, true),
        (true, unpushed5, unpushed6, MINE, false),
        (true, unpushed5, five, MINE, false),
        (true, unpushed5, main, MINE, false),
        (true, five, unpushed5, MINE, false),
        (true, main, unpushed5, MINE, true),
        (false, unpushed5, five, MINE, true),
        (false, unpushed5, main, MINE, true),
        (false, group5, six, MINE, true),
        (false, group5, main, MINE, true),
        (false, five, six, MINE, true),
        (false, five, main, MINE, true),
        (false, main, main, "conformance/other", false),
    ] {
        let case = format!("machine {machine}: {from} to {to} of {user}");
        version += 1;
        let test = call("test", machine, Some(&version.to_string()));
        files += 2;
        let source = opened(s, &about(MINE, from, files)).await;
        let made = s.call(source, &test).await.expect("call");
        s.finish(source, made.id, 1, &answer(Outcome::Passed)).await.expect("finish");

        let user = opened(s, &about(user, to, files + 1)).await;
        let got = s.call(user, &test).await.expect("call");
        assert_eq!((got.answer.is_some(), got.answer_from), (shared, shared.then_some(made.id)), "{case}");
        let other = call("lint", machine, Some(&version.to_string()));
        assert_eq!(s.call(user, &other).await.expect("call").answer_from, None, "{case}: another function has other inputs");
        s.end(source, Ending::Done, "").await.expect("end");
        s.end(user, Ending::Broken, "").await.expect("end");
    }
    // Only what passed, and only with inputs.
    for (outcome, inputs) in [(Outcome::Failed, Some("f")), (Outcome::Skipped, Some("s")), (Outcome::Passed, None)] {
        files += 2;
        let (source, user) = (opened(s, &about(MINE, main, files)).await, opened(s, &about(MINE, main, files + 1)).await);
        let test = call("test", false, inputs);
        let made = s.call(source, &test).await.expect("call");
        s.finish(source, made.id, 1, &answer(outcome)).await.expect("finish");
        assert_eq!(s.call(user, &test).await.expect("call").answer, None, "{outcome:?} {inputs:?}");
        for held in [source, user] {
            s.end(held, Ending::Cancelled, "").await.expect("end");
        }
    }
}

/// A machine's answer from pull request 5 goes to 6, stacked on it, only from a run of 5's newest commit, which 6's
/// files have in them; never to 7, and never from a run of an older commit of 5.
pub async fn a_layer_takes_the_answers_of_the_one_below(s: &dyn Store) {
    const MINE: &str = "conformance/stack";
    let below = |head| crate::Below { number: 5, head: commit(head) };
    for (n, (made_at, below, to, shared)) in [
        (0xee, Some(below(0xee)), Scope::Pull(6), true),
        (0xee, Some(below(0xdd)), Scope::Pull(6), false),
        (0xee, None, Scope::Pull(6), false),
        (0xee, Some(crate::Below { number: 4, head: commit(0xee) }), Scope::Pull(7), false),
    ]
    .into_iter()
    .enumerate()
    {
        let n = u8::try_from(n).unwrap_or_default();
        let test = call("test", true, Some(&format!("stack {n}")));
        let source = opened(s, &NewRun { head: Some(commit(made_at)), ..about(MINE, Scope::Pull(5), 2 * n) }).await;
        let made = s.call(source, &test).await.expect("call");
        s.finish(source, made.id, 1, &answer(Outcome::Passed)).await.expect("finish");
        let user = opened(s, &about(MINE, to, 2 * n + 1)).await;
        let asked = match below.clone() {
            Some(below) => test.clone().sharing_below(below),
            None => test.clone(),
        };
        let got = s.call(user, &asked).await.expect("call");
        assert_eq!(got.answer_from, shared.then_some(made.id), "case {n}: {below:?}");
        s.end(source, Ending::Done, "").await.expect("end");
        s.end(user, Ending::Broken, "").await.expect("end");
    }
}

/// A group of pull request 5 alone takes a machine's answer from a passed run of 5 whose tree the caller proved the
/// group has, for a call with the same inputs, none included; nothing else does.
pub async fn a_group_takes_the_answers_of_the_run_that_proved_its_tree(s: &dyn Store) {
    const MINE: &str = "conformance/proof";
    let (five, group5) = (Scope::Pull(5), Scope::Group(5));
    let (named, unnamed) = (call("format", true, Some("proof")), call("test", true, None));
    let (named_other, free) = (call("format", true, Some("other")), call("docs", false, None));
    // The pull request's run: both machine calls passed, and a job that needs no machine and has no inputs.
    let source = opened(s, &about(MINE, five, 1)).await;
    let mut made = BTreeMap::new();
    for call in [&named, &unnamed, &free] {
        let job = s.call(source, call).await.expect("call");
        s.finish(source, job.id, 1, &answer(Outcome::Passed)).await.expect("finish");
        made.insert(job.function.clone(), job.id);
    }
    let open = about(MINE, five, 3);
    let open = opened(s, &open).await;
    let unfinished = s.call(open, &unnamed).await.expect("call");
    let source_run = source.run();
    // Ended: a run that hasn't passed proves nothing.
    assert_eq!(s.end(source, Ending::Done, "").await.expect("end").outcome, Some(Outcome::Passed));

    let from = |scope: Scope, files: u8| about(MINE, scope, files);
    let user = opened(s, &from(group5, 10)).await;
    for (call, machine_made) in [(&named, true), (&unnamed, true), (&free, false)] {
        let got = s.call(user, &call.clone().proved_by(source_run)).await.expect("call");
        let expected = if machine_made { made.get(&call.function).copied() } else { None };
        assert_eq!(got.answer_from, expected, "{}: the proof's machine answers, with or without inputs; nothing else", call.function);
        assert_eq!(got.answer.is_some(), machine_made, "{}", call.function);
    }
    // Other inputs, or a call the proof didn't make, take nothing.
    let wrong = opened(s, &from(group5, 15)).await;
    assert_eq!(s.call(wrong, &named_other.clone().proved_by(source_run)).await.expect("call").answer, None);
    assert_eq!(s.call(wrong, &call("lint", true, None).proved_by(source_run)).await.expect("call").answer, None);
    s.end(wrong, Ending::Cancelled, "").await.expect("end");
    // Without the proof, nothing is taken: a call with no inputs is for its own run alone.
    let bare = opened(s, &from(group5, 11)).await;
    assert_eq!(s.call(bare, &unnamed).await.expect("call").answer, None);
    // Not for another group, nor for the pull request or main, which look for the same files elsewhere.
    for (n, scope) in [Scope::Group(6), Scope::Group(0), Scope::Pull(6), Scope::Main].into_iter().enumerate() {
        let other = opened(s, &from(scope, 20 + u8::try_from(n).unwrap_or_default())).await;
        assert_eq!(s.call(other, &unnamed.clone().proved_by(source_run)).await.expect("call").answer, None, "{scope}");
        s.end(other, Ending::Cancelled, "").await.expect("end");
    }
    // Not from another repository's run, a run that hasn't passed, or an answer that isn't the first.
    let elsewhere = opened(s, &about("conformance/proof-elsewhere", group5, 12)).await;
    assert_eq!(s.call(elsewhere, &unnamed.clone().proved_by(source_run)).await.expect("call").answer, None);
    let open_run = open.run();
    let unproven = opened(s, &from(group5, 13)).await;
    assert_eq!(s.call(unproven, &unnamed.clone().proved_by(open_run)).await.expect("call").answer, None, "a run still open");
    s.finish(open, unfinished.id, 1, &answer(Outcome::Failed)).await.expect("finish");
    s.end(open, Ending::Done, "").await.expect("end");
    assert_eq!(s.call(unproven, &unnamed.clone().proved_by(open_run)).await.expect("call").answer, None, "a failed run");
    // What was taken is a copy of the proof's answer: taking that back takes it from the group too.
    let taken = s.call(user, &unnamed.clone().proved_by(source_run)).await.expect("call");
    assert_eq!(taken.answer_from, made.get("test").copied());
    s.take_back(made["test"]).await.expect("take back");
    let later = opened(s, &from(group5, 14)).await;
    assert_eq!(s.call(later, &unnamed.clone().proved_by(source_run)).await.expect("call").answer, None, "taken back");
    for held in [user, bare, elsewhere, unproven, later] {
        s.end(held, Ending::Cancelled, "").await.expect("end");
    }
}

pub async fn a_job_knows_where_its_answer_came_from(s: &dyn Store) {
    let test = call("test", false, Some("source"));
    let (first, second) =
        (opened(s, &about("conformance/source", Scope::Main, 90)).await, opened(s, &about("conformance/source", Scope::Main, 91)).await);
    let made = s.call(first, &test).await.expect("call");
    assert_eq!(made.source(), Source::Mek);
    s.finish(first, made.id, 1, &answer(Outcome::Passed)).await.expect("finish");
    let copy = s.call(second, &test).await.expect("call");
    assert_eq!((copy.source(), copy.answer_from), (Source::Reused, Some(made.id)));
    for held in [first, second] {
        s.end(held, Ending::Cancelled, "").await.expect("end");
    }
}

fn local(name: &str, scope: Scope, call: &Call, outcome: Outcome, receipt: u8) -> LocalAnswer {
    LocalAnswer {
        repository: repository(name),
        scope,
        inputs: call.inputs.expect("inputs"),
        signer: [7; 32],
        receipt: vec![receipt; 3],
        pull_signature: [1; 64],
        answer: answer(outcome),
    }
}

pub async fn local_answers_stay_in_their_pull_request(s: &dyn Store) {
    let name = "conformance/local";
    let format = call("format", true, Some("local"));
    let trusting = format.clone().trusting_local();
    let id = s.report_local(&local(name, Scope::Pull(1), &format, Outcome::Passed, 1)).await.expect("report");
    assert_eq!(s.report_local(&local(name, Scope::Pull(1), &format, Outcome::Passed, 1)).await, Ok(id), "the same receipt again");
    let elsewhere = s.report_local(&local(name, Scope::Pull(2), &format, Outcome::Passed, 1)).await;
    assert!(matches!(elsewhere, Err(Error::Refused(_))), "the same receipt for another pull request: {elsewhere:?}");
    let signed_again = LocalAnswer { pull_signature: [2; 64], ..local(name, Scope::Pull(1), &format, Outcome::Passed, 1) };
    assert_eq!(s.report_local(&signed_again).await, Ok(id), "the same pull request, signed again");
    s.report_local(&local(name, Scope::Pull(1), &call("lint", true, Some("local")), Outcome::Failed, 2)).await.expect("report");
    for (scope, outcome) in [(Scope::Main, Outcome::Passed), (Scope::Pull(1), Outcome::NoAnswer), (Scope::Pull(1), Outcome::Skipped)] {
        let refused = s.report_local(&local(name, scope, &format, outcome, 3)).await;
        assert!(matches!(refused, Err(Error::Refused(_))), "{scope} {outcome:?}: {refused:?}");
    }

    let mine = opened(s, &about(name, Scope::Pull(1), 1)).await;
    let job = s.call(mine, &trusting).await.expect("call");
    assert_eq!((job.source(), job.local_from, job.answer.map(|a| a.outcome)), (Source::Local, Some(id), Some(Outcome::Passed)));
    let failed = s.call(mine, &call("lint", true, Some("local")).trusting_local()).await.expect("call");
    assert_eq!(failed.answer, None, "only a local answer that passed is used");

    // Not without trust, not for another pull request or main, not for a call that needs no machine, and a copy
    // is never an answer of mek's for another run.
    let again = opened(s, &about(name, Scope::Pull(1), 2)).await;
    assert_eq!(s.call(again, &format).await.expect("call").answer, None, "without trust");
    let plain = call("format", false, Some("local")).trusting_local();
    s.report_local(&local(name, Scope::Pull(1), &plain, Outcome::Passed, 4)).await.expect("report");
    assert_eq!(s.call(again, &plain).await.expect("call").answer, None, "a call that needs no machine");
    for (scope, files) in [(Scope::Pull(2), 3), (Scope::Main, 4)] {
        let other = opened(s, &about(name, scope, files)).await;
        assert_eq!(s.call(other, &trusting).await.expect("call").answer, None, "{scope}");
        s.end(other, Ending::Cancelled, "").await.expect("end");
    }
    let elsewhere = opened(s, &about("conformance/local-other", Scope::Pull(1), 1)).await;
    assert_eq!(s.call(elsewhere, &trusting).await.expect("call").answer, None, "another repository");
    for held in [mine, again, elsewhere] {
        s.end(held, Ending::Cancelled, "").await.expect("end");
    }
}

pub async fn a_local_answer_can_be_taken_back(s: &dyn Store) {
    let name = "conformance/local-back";
    let format = call("format", true, Some("back")).trusting_local();
    s.report_local(&local(name, Scope::Pull(1), &format, Outcome::Passed, 9)).await.expect("report");
    let (first, second) = (opened(s, &about(name, Scope::Pull(1), 1)).await, opened(s, &about(name, Scope::Pull(1), 2)).await);
    let one = s.call(first, &format).await.expect("call");
    let two = s.call(second, &format).await.expect("call");
    assert_eq!(one.local_from, two.local_from);
    assert_eq!(s.take_back(two.id).await, Ok(vec![first.run(), second.run()]));
    for (held, id) in [(first, one.id), (second, two.id)] {
        let (_, jobs) = seen(s, held.run()).await;
        assert!(jobs.iter().any(|j| j.id == id && j.taken_back), "every copy is taken back");
        assert_eq!(s.end(held, Ending::Done, "").await.expect("end").outcome, Some(Outcome::NoAnswer));
    }
    let third = opened(s, &about(name, Scope::Pull(1), 3)).await;
    assert_eq!(s.call(third, &format).await.expect("call").answer, None, "a taken-back answer is never used again");
    s.end(third, Ending::Cancelled, "").await.expect("end");
}

pub async fn a_removed_signers_answers_are_revoked(s: &dyn Store) {
    let name = "conformance/local-signers";
    // The signer that the other checks' answers have stays.
    let (kept, removed) = ([7; 32], [8; 32]);
    let (format, lint) = (call("format", true, Some("signers")).trusting_local(), call("lint", true, Some("signers")).trusting_local());
    s.report_local(&local(name, Scope::Pull(1), &lint, Outcome::Passed, 21)).await.expect("report");
    let theirs = LocalAnswer { signer: removed, ..local(name, Scope::Pull(1), &format, Outcome::Passed, 22) };
    let id = s.report_local(&theirs).await.expect("report");
    let (ended, open) = (opened(s, &about(name, Scope::Pull(1), 1)).await, opened(s, &about(name, Scope::Pull(1), 2)).await);
    for held in [ended, open] {
        assert_eq!(s.call(held, &format).await.expect("call").local_from, Some(id));
        assert!(s.call(held, &lint).await.expect("call").local_from.is_some());
    }
    assert_eq!(s.end(ended, Ending::Done, "").await.expect("end").outcome, Some(Outcome::Passed));

    assert_eq!(s.revoke_signers(&[kept, removed]).await, Ok(vec![]), "every signer is there");
    assert_eq!(s.revoke_signers(&[kept]).await, Ok(vec![ended.run()]));
    assert_eq!(s.revoke_signers(&[kept]).await, Ok(vec![]), "asked again");

    let (run, jobs) = seen(s, ended.run()).await;
    assert_eq!(run.outcome, Some(Outcome::Passed), "what ended stays");
    assert_eq!(jobs.iter().map(|j| (j.taken_back, j.local_from.is_some())).collect::<Vec<_>>(), [(true, true), (false, true)]);
    let job = s.call(open, &format).await.expect("call");
    assert_eq!((job.answer, job.local_from, job.taken_back), (None, None, false), "an open run does the work itself");
    s.finish(open, job.id, 1, &answer(Outcome::Passed)).await.expect("finish");
    assert!(s.call(open, &lint).await.expect("call").answer.is_some(), "the kept signer's answer stays");
    assert_eq!(s.end(open, Ending::Done, "").await.expect("end").outcome, Some(Outcome::Passed));

    // The key comes back, and the same receipt is sent again.
    assert_eq!(s.report_local(&theirs).await, Ok(id));
    let other = opened(s, &about(name, Scope::Pull(1), 3)).await;
    assert_eq!(s.call(other, &format).await.expect("call").local_from, None, "what was revoked stays revoked");
    s.end(other, Ending::Cancelled, "").await.expect("end");
}

/// mek's own run of a job fails where local answers passed: they are taken back in every run, their signers' next answers for
/// these inputs don't count until a machine's own passes, and another signer's does.
pub async fn a_contradicted_signer_waits_for_meks_own_pass(s: &dyn Store) {
    let (name, far, pull) = ("conformance/contradicted", "conformance/contradicted-far", Scope::Pull(1));
    let (wrong, other) = ([0xc1; 32], [0xc2; 32]);
    let format = call("format", true, Some("contradicted"));
    let trusting = format.clone().trusting_local();
    let named = |signer: [u8; 32]| format!("signer {:x}", signer[0]);
    let signed = |signer, scope, receipt| {
        let answer = Answer { value: json!({"local": true, "signer": named(signer)}), ..answer(Outcome::Passed) };
        LocalAnswer { signer, answer, ..local(name, scope, &format, Outcome::Passed, receipt) }
    };
    let count = async || {
        let all = s.disagreements().await.expect("disagreements");
        all.into_iter().filter(|d| [wrong, other].contains(&d.signer)).map(|d| (d.name, d.inputs)).collect::<Vec<_>>()
    };
    let first = s.report_local(&signed(wrong, pull, 31)).await.expect("report");
    let (ended, open) = (opened(s, &about(name, pull, 1)).await, opened(s, &about(name, pull, 2)).await);
    for held in [ended, open] {
        assert_eq!(s.call(held, &trusting).await.expect("call").local_from, Some(first));
    }
    assert_eq!(s.end(ended, Ending::Done, "").await.expect("end").outcome, Some(Outcome::Passed));
    // Other inputs, and the same ones in another repository, are not this job's business.
    let lint = call("lint", true, Some("contradicted")).trusting_local();
    let kept = LocalAnswer { signer: wrong, ..local(name, pull, &lint, Outcome::Passed, 32) };
    let kept = s.report_local(&kept).await.expect("report");
    let there = LocalAnswer { repository: repository(far), ..signed(wrong, pull, 33) };
    let there = s.report_local(&there).await.expect("report");

    // Another pull request's run, whose own job fails.
    let own = opened(s, &about(name, Scope::Pull(2), 3)).await;
    let job = s.call(own, &format).await.expect("call");
    let plain = s.call(own, &call("test", true, None)).await.expect("call");
    assert!(matches!(s.contradict(plain.id).await, Err(Error::Refused(_))), "it has no inputs");
    let theirs = s.call(open, &trusting).await.expect("call");
    assert!(matches!(s.contradict(theirs.id).await, Err(Error::Refused(_))), "a local answer contradicts nothing");
    let found = Contradicted { signers: vec![], runs: vec![ended.run(), open.run()] };
    assert_eq!(s.contradict(job.id).await, Ok(found.clone()), "no signer of its own pull request's");
    s.finish(own, job.id, 1, &answer(Outcome::Failed)).await.expect("finish");
    assert_eq!(s.contradict(job.id).await, Ok(found), "asked again");
    s.end(open, Ending::Done, "").await.expect("end");
    for (held, outcome) in [(ended, Outcome::Passed), (open, Outcome::NoAnswer)] {
        let (run, jobs) = seen(s, held.run()).await;
        assert!(jobs.iter().all(|j| j.taken_back && j.local_from == Some(first)), "{jobs:?}");
        assert_eq!(run.outcome, Some(outcome), "what had ended stays");
    }
    assert_eq!(count().await, [(named(wrong), 1)]);

    // The same signer's next answer isn't used. Another signer's is.
    s.report_local(&signed(wrong, pull, 34)).await.expect("report");
    let third = opened(s, &about(name, pull, 4)).await;
    assert_eq!(s.call(third, &lint).await.expect("call").local_from, Some(kept), "other inputs");
    let mine = s.call(third, &trusting).await.expect("call");
    assert_eq!((mine.answer, mine.local_from), (None, None));
    let seconds = s.report_local(&signed(other, pull, 35)).await.expect("report");
    let fourth = opened(s, &about(name, pull, 5)).await;
    assert_eq!(s.call(fourth, &trusting).await.expect("call").local_from, Some(seconds));
    let elsewhere = opened(s, &about(far, pull, 1)).await;
    assert_eq!(s.call(elsewhere, &trusting).await.expect("call").local_from, Some(there), "another repository");

    // A job of the pull request itself says whose answers were wrong, also those that another job took back.
    let found = s.contradict(mine.id).await.expect("contradicted");
    assert_eq!(found, Contradicted { signers: vec![named(wrong), named(other)], runs: vec![fourth.run()] });
    assert_eq!(count().await, [(named(wrong), 1), (named(other), 1)]);

    // mek's own run agrees at last, so the next answers count again.
    s.finish(third, mine.id, 1, &answer(Outcome::Passed)).await.expect("finish");
    assert!(matches!(s.contradict(mine.id).await, Err(Error::Refused(_))), "it passed");
    assert_eq!(count().await, []);
    let next = s.report_local(&signed(wrong, Scope::Pull(3), 36)).await.expect("report");
    let fifth = opened(s, &about(name, Scope::Pull(3), 6)).await;
    assert_eq!(s.call(fifth, &trusting).await.expect("call").local_from, Some(next));

    // That pass confirms it: one failure more, in another pull request, takes nothing back.
    let odd = opened(s, &about(name, Scope::Pull(4), 7)).await;
    let failed = s.call(odd, &format).await.expect("call");
    assert_eq!(s.contradict(failed.id).await, Ok(Contradicted::default()));
    s.finish(odd, failed.id, 1, &answer(Outcome::Failed)).await.expect("finish");
    assert!(seen(s, fifth.run()).await.1.iter().all(|j| !j.taken_back && j.local_from == Some(next)));
    assert_eq!(count().await, []);
    for held in [own, third, fourth, elsewhere, fifth, odd] {
        s.end(held, Ending::Cancelled, "").await.expect("end");
    }
}

/// The run that checks another's local answers isn't ended with its pull request's, and no commit has it.
pub async fn the_check_of_a_local_answer_outlives_its_pull_request(s: &dyn Store) {
    let (name, pull) = ("conformance/checking", Scope::Pull(1));
    let run = opened(s, &about(name, pull, 1)).await;
    let listed = seen(s, run.run()).await.0;
    let checking = NewRun::checking(&listed).expect("a pull request's run");
    assert_eq!((checking.checks(), listed.about.checks()), (Some(run.run()), None));
    let check = opened(s, &checking).await;
    assert_eq!(NewRun::checking(&seen(s, check.run()).await.0), None, "it has none of its own");
    assert_eq!(s.end_others(boot(s).await, name, pull, None, "closed").await, Ok(vec![run.run()]));
    assert_eq!(seen(s, check.run()).await.0.outcome, None);
    let at = listed.about.head.expect("a head");
    let of: Vec<_> = s.at_head(name, &at).await.expect("runs").into_iter().map(|l| l.run.id).collect();
    assert_eq!(of, [run.run()]);
    s.end(check, Ending::Cancelled, "").await.expect("end");
}

pub async fn a_run_has_a_limit_of_jobs(s: &dyn Store) {
    let held = opened(s, &about("conformance/limit", Scope::Main, 1)).await;
    for n in 0..MAX_JOBS {
        s.call(held, &call(&format!("f{n}"), false, None)).await.expect("call");
    }
    assert_eq!(s.call(held, &call("more", false, None)).await, Err(Error::TooManyJobs));
    assert!(s.call(held, &call("f0", false, None)).await.is_ok(), "a call it has is no new job");
    assert_eq!(seen(s, held.run()).await.1.len(), MAX_JOBS);
    s.end(held, Ending::Broken, "").await.expect("end");
}

pub async fn the_mek_before_cant_write(s: &dyn Store) {
    let run = about("conformance/restart", Scope::Main, 1);
    let old = opened(s, &run).await;
    let test = call("test", false, None);
    let job = s.call(old, &test).await.expect("call");
    let later = boot(s).await;
    let open = s.take_over(later).await.expect("take over").runs;
    let (new, found) = open.into_iter().find(|(held, _)| held.run() == old.run()).expect("the open run");
    assert_eq!((found.about, found.outcome), (run, None));
    let before = seen(s, old.run()).await;
    assert_eq!(s.call(old, &call("lint", false, None)).await, Err(Error::Lost));
    assert_eq!(s.finish(old, job.id, 1, &answer(Outcome::Failed)).await, Err(Error::Lost));
    assert_eq!(s.end(old, Ending::Cancelled, "").await, Err(Error::Lost));
    assert_eq!(seen(s, old.run()).await, before, "a mek that stops cancels nothing");
    assert_eq!(s.call(new, &test).await, Ok(job.clone()), "the program finds its job");
    s.finish(new, job.id, 1, &answer(Outcome::Passed)).await.expect("finish");
    s.end(new, Ending::Done, "").await.expect("end");
    let open = s.take_over(boot(s).await).await.expect("take over").runs;
    assert!(open.iter().all(|(held, _)| held.run() != new.run()), "it has ended");
}

/// A deploy, in which both meks run for a while: what the old one opens goes to the new one at its next look, and
/// nothing goes back.
pub async fn only_a_later_mek_takes_over(s: &dyn Store) {
    let (old, new) = (boot(s).await, boot(s).await);
    assert!(new > old);
    let run = |files| about("conformance/deploy", Scope::Main, files);
    let open = async |boot, files| match s.open(boot, &run(files)).await.expect("open") {
        Opened::New(held) => held,
        known => panic!("{known:?}"),
    };
    let taken = async |boot| {
        let open = s.take_over(boot).await.expect("take over");
        let mine = open.runs.into_iter().filter(|(_, run)| run.about.repository == repository("conformance/deploy"));
        mine.map(|(held, _)| held).collect::<Vec<_>>()
    };
    let runs = |held: &[Held]| held.iter().map(|h| h.run()).collect::<Vec<_>>();
    let (first, mine) = (open(old, 1).await, open(new, 2).await);
    let found = taken(new).await;
    assert_eq!(runs(&found), [first.run(), mine.run()], "and its own, as they were");
    assert_eq!(found[1], mine);
    let late = open(old, 3).await;
    assert_eq!(taken(old).await, [late], "only its own, not a later mek's");
    assert_eq!(s.end(first, Ending::Cancelled, "").await, Err(Error::Lost));
    let found = taken(new).await;
    assert_eq!(runs(&found), [first.run(), mine.run(), late.run()]);
    assert_eq!(taken(old).await, []);
    for held in found {
        s.end(held, Ending::Cancelled, "").await.expect("still its own");
    }
}

/// A deploy or a changed setting between the two calls. Work without a machine is the second mek's, so the answer is for
/// its inputs; a machine may have run with either, so the answer is for none, and nobody gets it.
pub async fn work_that_begins_again_has_new_inputs(s: &dyn Store) {
    let held = opened(s, &about("conformance/versions", Scope::Main, 1)).await;
    // A run for each of the inputs asked for later: a run that has the call already doesn't look again.
    let later = opened(s, &about("conformance/versions", Scope::Main, 2)).await;
    let last = opened(s, &about("conformance/versions", Scope::Main, 3)).await;
    for machine in [false, true] {
        let name = if machine { "test" } else { "lint" };
        let (one, two) = (call(name, machine, Some("1")), call(name, machine, Some("2")));
        let first = s.call(held, &one).await.expect("call");
        let then = s.call(held, &two).await.expect("call");
        assert_eq!((then.id, then.inputs), (first.id, if machine { None } else { two.inputs }), "machine: {machine}");
        // The first inputs again, as when a setting is changed back: what ran in between isn't known to be theirs.
        let back = s.call(held, &one).await.expect("call");
        assert_eq!(back.inputs, if machine { None } else { one.inputs }, "machine: {machine}");
        let then = if machine { back } else { s.call(held, &two).await.expect("call") };
        s.finish(held, first.id, 1, &answer(Outcome::Passed)).await.expect("finish");
        assert_eq!(s.call(held, &call(name, machine, Some("3"))).await.expect("call").inputs, then.inputs, "an answer keeps its inputs");
        assert_eq!(s.call(later, &one).await.expect("call").answer_from, None, "machine: {machine}");
        assert_eq!(s.call(last, &two).await.expect("call").answer_from, (!machine).then_some(first.id), "machine: {machine}");
    }
    // Called again with the inputs it has, as by any restart, a machine job keeps them, and its answer is reused.
    let same = call("same", true, Some("1"));
    let first = s.call(held, &same).await.expect("call");
    assert_eq!(s.call(held, &same).await.expect("call").inputs, same.inputs);
    s.finish(held, first.id, 1, &answer(Outcome::Passed)).await.expect("finish");
    assert_eq!(s.call(later, &same).await.expect("call").answer_from, Some(first.id));
    s.end(held, Ending::Done, "").await.expect("end");
    s.end(later, Ending::Done, "").await.expect("end");
    s.end(last, Ending::Done, "").await.expect("end");
}

/// A finished run's timing is stored once and read back whole: a second write (a verdict posted
/// again) never overwrites the first, and a run that isn't there stores nothing.
pub async fn timing_round_trips(s: &dyn Store) {
    let held = opened(s, &about("conformance/timing", Scope::Pull(5), 1)).await;
    s.end(held, Ending::Done, "").await.expect("end");
    let timing = Timing {
        push_to_verdict_ms: Some(700),
        webhook_ms: Some(300),
        run_ms: 400,
        reused_jobs: 1,
        computed_jobs: 2,
        open_jobs: 0,
        computed_ms: 40,
        api_calls: Some(12),
    };
    assert_eq!(s.record_timing(held.run(), timing.clone()).await, Ok(true), "the first write stores");
    assert_eq!(s.record_timing(held.run(), Timing::default()).await, Ok(false), "a later write loses");
    assert_eq!(s.record_timing(RunId::MAX, timing.clone()).await, Ok(false), "no run, no timing");
    assert_eq!(seen(s, held.run()).await.0.timing, Some(timing), "the first timing stays");
}

/// Each attempt at a run keeps its own trace, whole and in order, also after the run has ended. The same one again is no
/// new attempt.
pub async fn each_attempts_trace_is_kept(s: &dyn Store) {
    let trace = |end: i64| {
        let mut trace = Trace::new("push to verdict", 1_700_000_000_000);
        let plan = trace.record(trace.root(), "plan", 1_700_000_000_000, 1_700_000_000_250);
        trace.note(plan, "merge_polls", 3);
        trace.own(trace.root(), 2);
        trace.close(trace.root(), 1_700_000_000_000 + end);
        trace
    };
    let (first, second) = (trace(300), trace(900));
    let held = opened(s, &about("conformance/trace", Scope::Pull(5), 1)).await;
    let other = opened(s, &about("conformance/trace", Scope::Pull(6), 1)).await;
    let run = held.run();
    assert_eq!(s.traces(run).await, Ok(vec![]));
    assert_eq!(s.record_trace(run, &first).await, Ok(1));
    s.end(held, Ending::Done, "").await.expect("end");
    assert_eq!(s.record_trace(run, &second).await, Ok(2));
    assert_eq!(s.record_trace(run, &first).await, Ok(1), "its reply was lost");
    assert_eq!(s.record_trace(other.run(), &second).await, Ok(1), "each run counts its own");
    assert_eq!(s.traces(run).await, Ok(vec![first.clone(), second]));
    let open = Trace::new("push to verdict", 0);
    assert!(matches!(s.record_trace(run, &open).await, Err(Error::Refused(_))), "an open span");
    assert!(matches!(s.record_trace(RunId::MAX, &first).await, Err(Error::Refused(_))), "no run");
    assert_eq!(s.traces(RunId::MAX).await, Ok(vec![]));
}

/// What a job started outside mek is kept per attempt: the first note stays, a later start of mek reads it,
/// and the next attempt starts with none.
pub async fn what_a_job_started_is_kept_per_attempt(s: &dyn Store) {
    let held = opened(s, &about("conformance/started", Scope::Pull(5), 1)).await;
    let job = s.call(held, &call("actions", false, None)).await.expect("call");
    assert_eq!(s.started(job.id, 1).await, Ok(None), "nothing started yet");
    assert_eq!(s.note_started(held, job.id, 1, "run 7").await, Ok("run 7".to_owned()), "the first note");
    assert_eq!(s.note_started(held, job.id, 1, "run 8").await, Ok("run 7".to_owned()), "the first note stays");
    assert_eq!(s.started(job.id, 1).await, Ok(Some("run 7".to_owned())));
    assert_eq!(s.started(job.id, 2).await, Ok(None), "another attempt has its own");
    assert!(s.note_started(held, job.id, 1, "").await.is_err(), "an empty note");
    assert!(s.note_started(held, job.id, 1, &"x".repeat(crate::MAX_NOTE + 1)).await.is_err(), "a long note");
    assert!(s.note_started(held, JobId::MAX, 1, "run 9").await.is_err(), "not this run's job");
    s.end(held, Ending::Done, "").await.expect("end");
    assert_eq!(s.started(job.id, 1).await, Ok(Some("run 7".to_owned())), "kept after the run ends");
}

/// A job's log is its key or its text. The text is there for 7 days from when the job ran, also in a job that reuses the
/// answer; a key says itself how old it is. `later` lets that many hours pass for the store.
pub async fn a_log_is_kept_for_7_days_from_when_its_job_ran(s: &dyn Store, later: impl AsyncFn(u32)) {
    let (text, key) = (Log::Text("the log".to_owned()), Log::Key("logs/1/job/1/a".to_owned()));
    let run = async |files: u8, function: &str| {
        let held = opened(s, &about("conformance/logs", Scope::Pull(1), files)).await;
        (held, s.call(held, &call(function, true, Some("1"))).await.expect("call"))
    };
    for (files, function, log) in [(1, "text", &text), (2, "key", &key)] {
        let (held, job) = run(files, function).await;
        let passed = Answer { log: Some(log.clone()), ..answer(Outcome::Passed) };
        assert_eq!(s.finish(held, job.id, 1, &passed).await.expect("finish").answer, Some(passed));
    }
    let reused = async |files: u8, function: &str| {
        let job = run(files, function).await.1;
        assert!(job.answer_from.is_some(), "{job:?}");
        job.answer.and_then(|answer| answer.log)
    };
    assert_eq!((reused(3, "text").await, reused(4, "key").await), (Some(text.clone()), Some(key.clone())));
    later(100).await;
    assert_eq!(reused(5, "text").await, Some(text.clone()));
    let logs = async || {
        let runs = s.recent(Some("conformance/logs")).await.expect("runs");
        runs.into_iter().flat_map(|listed| listed.jobs).map(|(job, _)| job.answer.and_then(|answer| answer.log)).collect::<Vec<_>>()
    };
    let (text, key, gone) = (Some(text), Some(key), Some(Log::Expired));
    assert_eq!(logs().await, [text.clone(), key.clone(), text.clone(), key.clone(), text]);
    later(69).await;
    assert_eq!(logs().await, [gone.clone(), key.clone(), gone.clone(), key.clone(), gone.clone()], "the copies end with the first");
    assert_eq!((reused(6, "text").await, reused(7, "key").await), (gone, key), "reusing an answer doesn't bring its log back");
}

/// What the sweep of machines asks: the run of a job is open until it ends, and then says when, if the store keeps time.
pub async fn a_job_names_its_run_and_whether_it_goes_on(s: &dyn Store) {
    let (open, ended) = (
        opened(s, &about("conformance/runs-of", Scope::Pull(5), 1)).await,
        opened(s, &about("conformance/runs-of", Scope::Pull(5), 2)).await,
    );
    let test = s.call(open, &call("test", true, None)).await.expect("call").id;
    let lint = s.call(open, &call("lint", true, None)).await.expect("call").id;
    let gone = s.call(ended, &call("test", true, None)).await.expect("call").id;
    // A job's own answer doesn't end its run.
    s.finish(open, lint, 1, &answer(Outcome::Passed)).await.expect("finish");
    s.end(ended, Ending::Cancelled, "").await.expect("end");
    let found = s.runs_of(&[test, lint, gone, JobId::MAX]).await.expect("runs");
    let goes_on = crate::RunOf { run: open.run(), main: false, open: true, ended_ms: None };
    assert_eq!(found.len(), 3, "{found:?}");
    assert_eq!((found[&test], found[&lint]), (goes_on, goes_on));
    assert_eq!((found[&gone].run, found[&gone].open), (ended.run(), false));
    let main = opened(s, &about("conformance/runs-of", Scope::Main, 3)).await;
    let its = s.call(main, &call("test", true, None)).await.expect("call").id;
    assert!(s.runs_of(&[its]).await.expect("runs")[&its].main);
    s.end(main, Ending::Done, "").await.expect("end");
    let listed = s.at_head("conformance/runs-of", &commit(0xee)).await.expect("listed");
    let times = listed.iter().find(|l| l.run.id == ended.run()).expect("the run").times;
    assert_eq!(found[&gone].ended_ms, times.ended_ms);
    assert!(s.runs_of(&[]).await.expect("runs").is_empty());
    s.end(open, Ending::Done, "").await.expect("end");
}

/// The runs whose checks go on a commit: of the repository by its name in any case, newest first, each
/// with its jobs in the order of their calls; when the store keeps time, a job that has ended has both
/// times and one that hasn't has only its start.
pub async fn the_runs_at_a_commit_are_listed(s: &dyn Store) {
    let head = commit(0xab);
    let at = |name: &str, files: u8| NewRun { head: Some(head.clone()), ..about(name, Scope::Pull(7), files) };
    let older = opened(s, &at("conformance/At-Head", 1)).await;
    let job = s.call(older, &call("test", false, None)).await.expect("call");
    s.finish(older, job.id, 1, &answer(Outcome::Failed)).await.expect("finish");
    s.end(older, Ending::Done, "").await.expect("end");
    let newer = opened(s, &at("conformance/At-Head", 2)).await;
    let passed = s.call(newer, &call("lint", false, None)).await.expect("call");
    s.finish(newer, passed.id, 1, &answer(Outcome::Passed)).await.expect("finish");
    let open = s.call(newer, &call("test", false, None)).await.expect("call");
    // Another repository, and another commit of this one.
    s.end(opened(s, &at("conformance/at-head2", 3)).await, Ending::Done, "").await.expect("end");
    let elsewhere = NewRun { head: Some(commit(0xac)), ..at("conformance/At-Head", 4) };
    s.end(opened(s, &elsewhere).await, Ending::Done, "").await.expect("end");

    let listed = s.at_head("CONFORMANCE/at-head", &head).await.expect("at head");
    let ids: Vec<RunId> = listed.iter().map(|l| l.run.id).collect();
    assert_eq!(ids, [newer.run(), older.run()], "newest first, this repository and commit only");
    let jobs: Vec<JobId> = listed[0].jobs.iter().map(|(j, _)| j.id).collect();
    assert_eq!(jobs, [passed.id, open.id]);
    assert_eq!(listed[1].jobs[0].0.answer, Some(answer(Outcome::Failed)));
    assert_eq!((listed[0].run.outcome, listed[1].run.outcome), (None, Some(Outcome::Failed)));
    let keeps_time = listed[0].times.started_ms.is_some();
    let (_, ended) = listed[0].jobs[0];
    let (_, running) = listed[0].jobs[1];
    assert_eq!((ended.started_ms.is_some(), ended.ended_ms.is_some()), (keeps_time, keeps_time));
    assert_eq!((running.started_ms.is_some(), running.ended_ms), (keeps_time, None));
    assert_eq!((listed[0].times.ended_ms, listed[1].times.ended_ms.is_some()), (None, keeps_time));
    assert!(ended.ended_ms >= ended.started_ms, "{ended:?}");
    assert_eq!(s.at_head("conformance/at-head", &commit(0xad)).await, Ok(vec![]), "a commit without runs");
    s.end(newer, Ending::Done, "").await.expect("end");

    // At most MAX_AT_HEAD, the newest.
    let many: Vec<NewRun> = (0..=crate::MAX_AT_HEAD).map(|n| at("conformance/at-head-many", u8::try_from(n).expect("small"))).collect();
    let mut opened_ids = Vec::new();
    for run in &many {
        let held = opened(s, run).await;
        s.end(held, Ending::Cancelled, "").await.expect("end");
        opened_ids.push(held.run());
    }
    let listed = s.at_head("conformance/at-head-many", &head).await.expect("at head");
    opened_ids.reverse();
    opened_ids.truncate(crate::MAX_AT_HEAD);
    assert_eq!(listed.iter().map(|l| l.run.id).collect::<Vec<_>>(), opened_ids);
}

/// The newest runs of a repository, by its name in any case, newest first and at most `MAX_RECENT`; without a name,
/// every repository's, among which this one's keep their order.
pub async fn the_newest_runs_are_listed(s: &dyn Store) {
    let runs: Vec<NewRun> =
        (0..=crate::MAX_RECENT).map(|n| about("conformance/Recent", Scope::Pull(9), u8::try_from(n).expect("small"))).collect();
    let mut ids = Vec::new();
    for run in &runs {
        let held = opened(s, run).await;
        let job = s.call(held, &call("lint", false, None)).await.expect("call");
        s.finish(held, job.id, 1, &answer(Outcome::Passed)).await.expect("finish");
        s.end(held, Ending::Done, "").await.expect("end");
        ids.push(held.run());
    }
    s.end(opened(s, &about("conformance/recent-other", Scope::Main, 1)).await, Ending::Done, "").await.expect("end");
    ids.reverse();
    let listed = s.recent(Some("CONFORMANCE/recent")).await.expect("recent");
    assert_eq!(listed.iter().map(|l| l.run.id).collect::<Vec<_>>(), ids[..crate::MAX_RECENT], "newest first, this repository only");
    assert!(listed.iter().all(|l| l.jobs.len() == 1 && l.run.outcome == Some(Outcome::Passed)), "{listed:?}");
    let all = s.recent(None).await.expect("recent");
    let mine: Vec<RunId> = all.iter().map(|l| l.run.id).filter(|id| ids.contains(id)).collect();
    assert!(mine.windows(2).all(|w| w[0] > w[1]), "newest first: {mine:?}");
    assert!(all.len() <= crate::MAX_RECENT);
}

/// A repository's runs in pages, newest first, each page older than the last; the newest run of each repository;
/// and one run with its jobs.
pub async fn runs_are_read_in_pages(s: &dyn Store) {
    let mut ids = Vec::new();
    for files in 1..=5 {
        let held = opened(s, &about("conformance/Pages", Scope::Pull(3), files)).await;
        let job = s.call(held, &call("lint", false, None)).await.expect("call");
        s.finish(held, job.id, 1, &answer(Outcome::Passed)).await.expect("finish");
        s.end(held, Ending::Done, "").await.expect("end");
        ids.push(held.run());
    }
    ids.reverse();
    let of = |dated: Vec<crate::Dated>| dated.into_iter().map(|(run, _)| run.id).collect::<Vec<_>>();
    let first = of(s.history(Some("CONFORMANCE/pages"), None, 2).await.expect("first page"));
    assert_eq!(first, ids[..2]);
    let second = of(s.history(Some("conformance/pages"), Some(first[1]), 2).await.expect("second page"));
    assert_eq!(second, ids[2..4]);
    assert_eq!(of(s.history(Some("conformance/pages"), Some(second[1]), 2).await.expect("last page")), ids[4..]);
    assert!(s.history(None, None, usize::MAX).await.expect("all").len() <= crate::MAX_RECENT);

    let newest = s.repositories().await.expect("repositories");
    let mine: Vec<RunId> =
        newest.iter().filter(|(run, _)| run.about.repository.name.eq_ignore_ascii_case("conformance/pages")).map(|(r, _)| r.id).collect();
    assert_eq!(mine, ids[..1], "one per repository, its newest");
    assert!(newest.windows(2).all(|w| w[0].0.id > w[1].0.id), "newest first");

    let one = s.one(ids[0]).await.expect("one").expect("the run");
    assert_eq!((one.run.id, one.jobs.len()), (ids[0], 1));
    assert_eq!(s.one(i64::MAX).await, Ok(None));
}

pub async fn many_at_once_agree(s: &Arc<dyn Store>) {
    async fn all<T: Send + 'static, F: Future<Output = T> + Send + 'static>(
        work: impl Fn(Arc<dyn Store>) -> F,
        s: &Arc<dyn Store>,
    ) -> Vec<T> {
        let tasks: JoinSet<T> = (0..8).map(|_| work(s.clone())).collect();
        tasks.join_all().await
    }
    let run = about("conformance/many", Scope::Main, 1);
    let opened = all(
        move |s| {
            let run = run.clone();
            async move { s.open(s.boot().await.expect("boot"), &run).await.expect("open") }
        },
        s,
    )
    .await;
    let new: Vec<Held> = opened.iter().filter_map(|o| if let Opened::New(held) = o { Some(*held) } else { None }).collect();
    assert_eq!(new.len(), 1, "{opened:?}");
    let held = new[0];
    let jobs = all(move |s| async move { s.call(held, &call("test", true, Some("many"))).await.expect("call").id }, s).await;
    assert!(jobs.iter().all(|id| *id == jobs[0]), "{jobs:?}");
    let take = |s: Arc<dyn Store>| async move { s.take_over(s.boot().await.expect("boot")).await.expect("take over") };
    let taken = all(take, s).await;
    let rights: Vec<Held> = taken.into_iter().flat_map(|found| found.runs).map(|(h, _)| h).filter(|h| h.run() == held.run()).collect();
    assert_ne!(rights, [], "somebody has it");
    let mut last = 0;
    for right in rights {
        match s.call(right, &call("lint", false, None)).await {
            Ok(_) => last += 1,
            Err(e) => assert_eq!(e, Error::Lost),
        }
    }
    assert_eq!(last, 1, "one of them has the run");
    for (held, run) in s.take_over(boot(&**s).await).await.expect("take over").runs {
        if run.about.repository == repository("conformance/many") {
            s.end(held, Ending::Cancelled, "").await.expect("end");
        }
    }
}

/// Runs take an answer at the moment it is taken back: whoever got it loses it too.
pub async fn no_copy_escapes_a_take_back(s: &Arc<dyn Store>) {
    for round in 0..8 {
        let test = call("test", false, Some(&format!("escape{round}")));
        let source = opened(&**s, &about("conformance/escape", Scope::Main, round)).await;
        let made = s.call(source, &test).await.expect("call");
        s.finish(source, made.id, 1, &answer(Outcome::Passed)).await.expect("finish");
        let mut copies = JoinSet::new();
        let mut held = vec![source];
        for n in 1..=6 {
            let run = opened(&**s, &about("conformance/escape", Scope::Pull(n), round)).await;
            held.push(run);
            let (s, test) = (s.clone(), test.clone());
            copies.spawn(async move { s.call(run, &test).await.expect("call") });
        }
        // After one of them, so that it meets the others.
        copies.join_next().await.expect("a copy").expect("no panic");
        s.take_back(made.id).await.expect("take back");
        copies.join_all().await;
        for run in held {
            for job in seen(&**s, run.run()).await.1 {
                assert!(job.taken_back || job.answer.is_none(), "round {round}: {job:?}");
            }
            s.end(run, Ending::Cancelled, "").await.expect("end");
        }
    }
}

/// How often a [`replay`] got to what it is for.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reached {
    /// Writes of a mek that no longer had the run.
    pub lost: usize,
    pub reused: usize,
    pub second_attempts: usize,
    pub passed: usize,
    /// Open runs that a mek found when it looked.
    pub found: usize,
    /// Answers that were taken back with at least one copy.
    pub taken_back: usize,
    /// Runs that passed at the end next to a job of before, which nobody will finish.
    pub left_behind: usize,
    /// Open runs that a newer push, or the end of their pull request, ended.
    pub superseded: usize,
}

/// `len` steps for [`replay`].
pub fn steps(seed: u64, len: usize) -> Vec<u32> {
    let mut random = Pcg32::seeded(seed);
    std::iter::repeat_with(|| random.next_u32()).take(len).collect()
}

/// Picks one of `of` with the bits of `step` from `bit` on.
fn pick(step: u32, bit: u32, of: usize) -> usize {
    usize::try_from(step >> bit).expect("32 bits") % of
}

type All = BTreeMap<RunId, Seen>;

/// How a job ends in a [`replay`]: mostly well, or no run would ever be green.
const JOBS_END: &[Outcome] = &[
    Outcome::Passed,
    Outcome::Passed,
    Outcome::Passed,
    Outcome::Passed,
    Outcome::Passed,
    Outcome::Passed,
    Outcome::NoAnswer,
    Outcome::NoAnswer,
    Outcome::Failed,
];

/// What the model knows: how the store has to look, and who has which run.
struct Model<'a> {
    s: &'a dyn Store,
    name: &'a str,
    runs: All,
    holders: BTreeMap<RunId, Held>,
    /// What each run's program called for since its holder has it.
    called: BTreeMap<RunId, BTreeSet<JobId>>,
    boots: [Boot; 2],
    /// What each mek believes to have.
    meks: [BTreeMap<RunId, Held>; 2],
    reached: Reached,
}

/// Two meks on one store, each step one thing that one of them does: open a run, call, finish a job, take an answer
/// back, end a run, look for runs, or crash and start again. A reply can be lost: then the mek asks again, or never
/// learns. After each step it looks at every run and says what is wrong, if anything is.
///
/// `name` is a repository that is new to the store, and no one else may take runs over meanwhile.
pub async fn replay(s: &dyn Store, name: &str, steps: &[u32]) -> Result<Reached, String> {
    let mut model = Model {
        s,
        name,
        runs: All::new(),
        holders: BTreeMap::new(),
        called: BTreeMap::new(),
        boots: [boot(s).await, boot(s).await],
        meks: Default::default(),
        reached: Reached::default(),
    };
    for (n, &step) in steps.iter().enumerate() {
        model.step(step).await.map_err(|what| format!("step {n}, {step:#010x}: {what}"))?;
    }
    model.finish_all().await?;
    Ok(model.reached)
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn expect<T: PartialEq + std::fmt::Debug>(what: &str, found: &T, expected: &T) -> Result<(), String> {
    if found == expected { Ok(()) } else { Err(format!("{what}: {found:?}, expected {expected:?}")) }
}

impl Model<'_> {
    async fn step(&mut self, step: u32) -> Result<(), String> {
        // Of eight replies one is lost and asked for again, and one is never seen.
        let (again, unseen) = (step.is_multiple_of(8), step % 8 == 1);
        let mek = pick(step, 3, 2);
        let ends = pick(step, 8, 16) == 15;
        let mine = || self.meks[mek].values().copied();
        // An end goes to a run with all its answers, if there is one, or hardly any would be green.
        let ready = mine().find(|held| ends && pick(step, 20, 4) > 0 && self.all_answered(held.run()));
        let held = ready.or_else(|| mine().nth(pick(step, 4, self.meks[mek].len().max(1))));
        let before = self.runs.clone();
        match (pick(step, 8, 16), held) {
            (0, _) => {
                self.look(step, mek, again, unseen).await?;
                self.refresh().await?;
            }
            (7, _) if pick(step, 28, 2) == 0 => self.end_others(step, mek, again).await?,
            (1..=2, _) | (_, None) => {
                self.open(step, mek, again, unseen).await?;
                self.refresh().await?;
            }
            (14, _) => self.take_back(step, again).await?,
            (act, Some(held)) => {
                let wrote = match act {
                    3..=7 => self.call(step, held, again).await?,
                    8..=13 => self.finish(step, held, again).await?,
                    _ => self.end(step, held, again).await?,
                };
                let (mine, ended) = (self.holders.get(&held.run()) == Some(&held), before[&held.run()].0.outcome.is_some());
                let expected = if !mine {
                    Err(Error::Lost)
                } else if ended && act < 15 {
                    Err(Error::Ended)
                } else {
                    Ok(())
                };
                expect("a write", &wrote, &expected)?;
                self.reached.lost += usize::from(!mine);
                self.refresh().await?;
                if (!mine || ended) && self.runs != before {
                    return Err("a run changed that mustn't".to_owned());
                }
            }
        }
        self.runs.values().find_map(|(run, jobs)| wrong(run, jobs, before.get(&run.id)?, &before)).map_or(Ok(()), Err)
    }

    fn all_answered(&self, run: RunId) -> bool {
        let (run, jobs) = &self.runs[&run];
        run.outcome.is_none() && !jobs.is_empty() && jobs.iter().all(|job| job.answer.is_some())
    }

    async fn refresh(&mut self) -> Result<(), String> {
        for (id, seen) in &mut self.runs {
            *seen = self.s.look(*id).await.map_err(text)?.ok_or(format!("run {id} is gone"))?;
        }
        Ok(())
    }

    /// Takes over what a mek may, and checks that it is every open run of its own or of an earlier one.
    async fn look(&mut self, step: u32, mek: usize, again: bool, unseen: bool) -> Result<(), String> {
        if pick(step, 12, 2) == 0 {
            self.meks[mek].clear();
            self.boots[mek] = self.s.boot().await.map_err(text)?;
        }
        let boot = self.boots[mek];
        let open = self.runs.values().filter(|(run, _)| run.outcome.is_none()).map(|(run, _)| run.id);
        let may: Vec<RunId> = open.filter(|id| self.holders[id].epoch <= boot.0).collect();
        let mut found = self.s.take_over(boot).await.map_err(text)?;
        if again {
            expect("asked again", &self.s.take_over(boot).await.map_err(text)?, &found)?;
        }
        found.runs.retain(|(_, run)| run.about.repository == repository(self.name));
        expect("the open runs", &found.runs.iter().map(|(held, _)| held.run()).collect(), &may)?;
        for (held, _) in found.runs {
            if self.holders.insert(held.run(), held) != Some(held) {
                self.called.remove(&held.run());
                self.reached.found += 1;
            }
            if !unseen {
                self.meks[mek].insert(held.run(), held);
            }
        }
        Ok(())
    }

    async fn open(&mut self, step: u32, mek: usize, again: bool, unseen: bool) -> Result<(), String> {
        let (which, boot) = (pick(step, 12, 12), self.boots[mek]);
        let scope = [Scope::Main, Scope::Pull(5), Scope::Pull(6)][which % 3];
        let new = about(self.name, scope, u8::try_from(which).expect("below 12"));
        let opened = self.s.open(boot, &new).await.map_err(text)?;
        let known = self.runs.values().map(|(run, _)| run).find(|run| run.about == new);
        let held = match (opened, known) {
            (Opened::New(held), None) => {
                self.holders.insert(held.run(), held);
                self.runs.insert(
                    held.run(),
                    (Run { id: held.run(), about: new.clone(), outcome: None, summary: None, timing: None }, Vec::new()),
                );
                Some(held)
            }
            (opened, Some(run)) => {
                let held = self.holders[&run.id];
                let mine = run.outcome.is_none() && held.epoch == boot.0;
                expect("a known run", &opened, &if mine { Opened::Mine(held) } else { Opened::Known(run.id) })?;
                mine.then_some(held)
            }
            (opened, None) => return Err(format!("{opened:?}, and there is no such run")),
        };
        if again {
            let now = held.map_or(opened, Opened::Mine);
            expect("asked again", &self.s.open(boot, &new).await.map_err(text)?, &now)?;
        }
        self.meks[mek].extend(held.filter(|_| !unseen).map(|held| (held.run(), held)));
        Ok(())
    }

    async fn call(&mut self, step: u32, held: Held, again: bool) -> Result<Result<(), Error>, String> {
        let (function, machine) = [("plan", false), ("test", true), ("lint", true)][pick(step, 12, 3)];
        let version = ["1", "2"][pick(step, 16, 2)];
        let inputs = (pick(step, 18, 8) > 0).then_some(version);
        // Sometimes an advisory `check`, which the run's verdict leaves out (`Model::outcome`), whatever crashes and
        // takeovers do. Its own function: the model has one job for a function in a run.
        let call = if pick(step, 20, 5) == 0 {
            let inputs = inputs.map(|version| Inputs::new("check", &Value::Null, [("mek", version)], []));
            Call::new("check", json!([{ "advisory": true }]), true, inputs).expect("a call")
        } else {
            call(function, machine, inputs)
        };
        let job = self.s.call(held, &call).await;
        if again {
            expect("asked again", &self.s.call(held, &call).await, &job)?;
        }
        Ok(job.map(|job| {
            self.reached.reused += usize::from(job.answer_from.is_some());
            self.called.entry(held.run()).or_default().insert(job.id);
        }))
    }

    async fn finish(&mut self, step: u32, held: Held, again: bool) -> Result<Result<(), Error>, String> {
        let jobs = &self.runs[&held.run()].1;
        // Without a job nothing can be finished, and what the store says is the same for any other write.
        let Some(job) = jobs.get(pick(step, 12, jobs.len().max(1))) else { return self.call(step, held, again).await };
        // Sometimes the machine of the attempt before.
        let attempt = if pick(step, 16, 4) == 0 { 1 } else { job.attempt };
        let answer = answer(JOBS_END[pick(step, 18, JOBS_END.len())]);
        let after = self.s.finish(held, job.id, attempt, &answer).await;
        if again {
            expect("asked again", &self.s.finish(held, job.id, attempt, &answer).await, &after)?;
        }
        Ok(after.map(|after| self.reached.second_attempts += usize::from(after.attempt > job.attempt)))
    }

    /// Any answer that passed, of any run.
    async fn take_back(&mut self, step: u32, again: bool) -> Result<(), String> {
        let passed = |job: &&Job| job.answer.as_ref().is_some_and(|a| a.outcome == Outcome::Passed);
        let jobs: Vec<&Job> = self.runs.values().flat_map(|(_, jobs)| jobs).filter(passed).collect();
        let Some(job) = jobs.get(pick(step, 12, jobs.len().max(1))) else { return Ok(()) };
        let (id, first) = (job.id, job.answer_from.unwrap_or(job.id));
        let mut expected = self.runs.clone();
        let mut with = Vec::new();
        for (run, jobs) in expected.values_mut() {
            for job in jobs.iter_mut().filter(|j| j.id == first || j.answer_from == Some(first)) {
                job.taken_back = true;
                with.push(run.id);
            }
        }
        self.reached.taken_back += usize::from(with.len() > 1);
        with.dedup();
        for _ in 0..=u8::from(again) {
            expect("the runs with the answer", &self.s.take_back(id).await.map_err(text)?, &with)?;
        }
        self.refresh().await?;
        expect("what was taken back", &self.runs, &expected)
    }

    /// A newer push, or none: the other open runs of a scope end, those of a later start apart.
    async fn end_others(&mut self, step: u32, mek: usize, again: bool) -> Result<(), String> {
        let (boot, which) = (self.boots[mek], pick(step, 12, 12));
        let scope = [Scope::Main, Scope::Pull(5), Scope::Pull(6)][which % 3];
        let current = (pick(step, 16, 4) > 0).then(|| commit(u8::try_from(which).expect("below 12")));
        let mut expected = self.runs.clone();
        let mut ended = Vec::new();
        for (id, (run, jobs)) in &mut expected {
            let theirs = run.about.scope == scope && current.as_ref() != Some(&run.about.files);
            if run.outcome.is_some() || !theirs || self.holders[id].epoch > boot.0 {
                continue;
            }
            (run.outcome, run.summary) = (Some(Outcome::Cancelled), Some("superseded".to_owned()));
            for job in jobs {
                job.answer.get_or_insert_with(|| Answer::new(Outcome::Cancelled, Value::Null, "superseded").expect("an answer"));
            }
            self.holders.insert(*id, Held { run: *id, epoch: boot.0 });
            ended.push(*id);
        }
        self.reached.superseded += ended.len();
        let end = || self.s.end_others(boot, self.name, scope, current.as_ref(), "superseded");
        expect("the runs that ended", &end().await.map_err(text)?, &ended)?;
        if again {
            expect("asked again", &end().await.map_err(text)?, &Vec::new())?;
        }
        self.refresh().await?;
        expect("what a newer push ended", &self.runs, &expected)
    }

    async fn end(&mut self, step: u32, held: Held, again: bool) -> Result<Result<(), Error>, String> {
        let endings = [Ending::Done, Ending::Done, Ending::Done, Ending::GaveUp, Ending::Broken, Ending::Cancelled];
        let ending = endings[pick(step, 12, endings.len())];
        let (before, jobs) = &self.runs[&held.run()];
        let outcome = before.outcome.unwrap_or_else(|| self.outcome(held.run(), jobs, ending));
        let ended = self.s.end(held, ending, "the end").await;
        if again {
            expect("asked again", &self.s.end(held, ending, "again").await, &ended)?;
        }
        match ended {
            Ok(run) => {
                expect("how it ended", &run.outcome, &Some(outcome))?;
                self.reached.passed += usize::from(before.outcome.is_none() && outcome == Outcome::Passed);
                Ok(Ok(()))
            }
            Err(e) => Ok(Err(e)),
        }
    }

    /// How a run has to end: the rule of docs/design.md in other words than the store's.
    fn outcome(&self, run: RunId, jobs: &[Job], ending: Ending) -> Outcome {
        let called = self.called.get(&run);
        let jobs: Vec<&Job> = jobs.iter().filter(|job| called.is_some_and(|c| c.contains(&job.id)) && !job.advisory()).collect();
        let outcome = |job: &Job| job.answer.as_ref().map(|a| a.outcome);
        let good = |job: &&Job| outcome(job).is_some_and(Outcome::is_fine) && !job.taken_back;
        let open = jobs.iter().any(|job| outcome(job).is_none());
        let code_failed = jobs.iter().any(|job| outcome(job) == Some(Outcome::Failed));
        match ending {
            Ending::Cancelled => Outcome::Cancelled,
            Ending::Done if !jobs.is_empty() && jobs.iter().all(good) => Outcome::Passed,
            Ending::Broken => Outcome::Failed,
            Ending::Done if open || jobs.is_empty() || code_failed => Outcome::Failed,
            Ending::GaveUp if code_failed => Outcome::Failed,
            Ending::Done | Ending::GaveUp => Outcome::NoAnswer,
        }
    }

    /// Whatever happened, a mek that starts can bring every open run to a green end, also if its program now makes
    /// other calls than before.
    async fn finish_all(&mut self) -> Result<(), String> {
        for (held, run) in self.s.take_over(boot(self.s).await).await.map_err(text)?.runs {
            if run.about.repository != repository(self.name) {
                continue;
            }
            let job = self.s.call(held, &call("another", false, None)).await.map_err(text)?;
            self.s.finish(held, job.id, 1, &answer(Outcome::Passed)).await.map_err(text)?;
            let run = self.s.end(held, Ending::Done, "").await.map_err(text)?;
            expect("a program that starts again", &run.outcome, &Some(Outcome::Passed))?;
            let (_, jobs) = seen(self.s, held.run()).await;
            self.reached.left_behind +=
                usize::from(jobs.iter().any(|j| j.answer.as_ref().is_some_and(|a| a.outcome == Outcome::Cancelled)));
        }
        Ok(())
    }
}

/// What no run may ever show, given how all of them were one step before.
fn wrong(run: &Run, jobs: &[Job], (run_before, jobs_before): &Seen, before: &All) -> Option<String> {
    let outcome = |job: &Job| job.answer.as_ref().map(|a| a.outcome);
    if run_before.outcome.is_some() && (run != run_before || jobs.len() != jobs_before.len()) {
        return Some(format!("run {} changed after its end", run.id));
    }
    for (n, job) in jobs.iter().enumerate() {
        let wrong = |what: &str| Some(format!("{what}: {job:?}, before {:?}", jobs_before.get(n)));
        if jobs[..n].iter().any(|other| other.function == job.function) {
            return wrong("one call, two jobs");
        }
        if run.outcome.is_some() && job.answer.is_none() {
            return wrong("the run has ended and its job hasn't");
        }
        if !(1..=MAX_ATTEMPTS).contains(&job.attempt) || (outcome(job) == Some(Outcome::NoAnswer) && job.attempt < MAX_ATTEMPTS) {
            return wrong("a wrong number of attempts");
        }
        let old = jobs_before.get(n);
        if let Some(old) = old
            && (old.id != job.id || old.attempt > job.attempt || (old.taken_back && !job.taken_back))
        {
            return wrong("a job lost what it had");
        }
        if let Some(old) = old.filter(|old| old.answer.is_some()) {
            if (&old.answer, old.answer_from, old.inputs) != (&job.answer, job.answer_from, job.inputs) {
                return wrong("an answer changed");
            }
        } else if let Some(from) = job.answer_from {
            let source = before.values().find_map(|(r, jobs)| jobs.iter().find(|j| j.id == from).map(|j| (r, j)));
            let may = source.is_some_and(|(r, j)| {
                let shared = !j.machine || r.about.scope == Scope::Main || r.about.scope == run.about.scope;
                let first = j.answer_from.is_none() && !j.taken_back;
                shared && first && j.answer == job.answer && j.inputs == job.inputs && j.inputs.is_some()
            });
            if !may || outcome(job) != Some(Outcome::Passed) {
                return wrong("an answer it may not have");
            }
        }
    }
    (jobs.len() < jobs_before.len()).then(|| format!("run {} lost a job", run.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemStore;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mem_store_meets_the_contract() {
        run_all(Arc::new(MemStore::default())).await;
        let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::Fake::at_unix(1_700_000_000));
        run_all(Arc::new(MemStore::with_clock(clock))).await;
    }

    #[tokio::test]
    async fn mem_store_keeps_a_log_for_7_days() {
        let clock = Arc::new(mek_core::clock::Fake::at_unix(1_700_000_000));
        let later = async |hours: u32| clock.advance(std::time::Duration::from_hours(hours.into()));
        a_log_is_kept_for_7_days_from_when_its_job_ran(&MemStore::with_clock(clock.clone()), later).await;
    }

    mod model {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        #[test]
        fn no_crash_loses_doubles_or_misplaces_an_answer() {
            let runtime = tokio::runtime::Builder::new_current_thread().build().expect("a runtime");
            property(gens::vec(gens::u32_range(0..=u32::MAX), 20..=160), move |cx, steps: Vec<u32>| {
                let reached = runtime.block_on(replay(&MemStore::default(), "model/model", &steps));
                prop_assert!(reached.is_ok(), "{reached:?}");
                let reached = reached.unwrap_or_default();
                for (what, times) in [
                    ("a write after the run was lost", reached.lost),
                    ("an answer reused", reached.reused),
                    ("a second attempt", reached.second_attempts),
                    ("a green run", reached.passed),
                    ("an open run found at start", reached.found),
                    ("an answer taken back with a copy", reached.taken_back),
                    ("a job left behind", reached.left_behind),
                    ("a superseded run", reached.superseded),
                ] {
                    if times > 0 {
                        cx.collect(what);
                    }
                }
            })
            .cover("a write after the run was lost", 10.0)
            .cover("an answer reused", 5.0)
            .cover("a second attempt", 10.0)
            .cover("a green run", 3.0)
            .cover("an open run found at start", 10.0)
            .cover("an answer taken back with a copy", 1.0)
            .cover("a job left behind", 10.0)
            .cover("a superseded run", 10.0)
            .check();
        }
    }
}
