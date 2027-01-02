//! No amount of the machine budget in any text that mek gives strangers (#560): below the limit, at it and past one that
//! only warns, over the real dispatcher and bookings, and in an answer that an older mek stored.

use super::*;
use mek_machines::board::Board;
use mek_machines::dispatch::Dispatcher;
use mek_machines::job::{Ending, Phases, Report};
use mek_machines::{Bookings as _, Budget, Cents, FakeProvider, List as _, MemBookings, State};

/// A job on its own, the shares of a build, and a pipeline that puts all it learns of a job in its error, which is on the check.
const PROGRAM: &str = "const r = await format();\n\
    await Promise.all([test({ partition: \"1/2\", archive: true }), test({ partition: \"2/2\", archive: true })]);\n\
    throw new Error(`told: ${JSON.stringify(r)}`);";

/// The amounts in `text`: a dollar sign before a digit, a cent sign, or the word.
fn amounts(text: &str) -> Vec<&str> {
    let dollars = text.match_indices('$').filter(|(at, _)| text[*at..].chars().nth(1).is_some_and(|c| c.is_ascii_digit()));
    let cents = text.match_indices("cents").chain(text.match_indices('¢'));
    dollars
        .chain(cents)
        .map(|(at, _)| &text[text.floor_char_boundary(at.saturating_sub(60))..text.ceil_char_boundary(at.saturating_add(60))])
        .collect()
}

/// Every text `app` gave GitHub, and what mek's API and `/runs/` make of its runs.
async fn public(app: &App) -> String {
    let github = [app.github.checks(), app.github.issues(), app.github.dispatches()].concat();
    let mut texts: Vec<String> = github.iter().map(ToString::to_string).chain(app.github.labels()).collect();
    let mut show = |v: crate::Verdict| texts.extend([v.title, v.summary]);
    let mut lines = Vec::new();
    for listed in app.worker.runs.recent(None).await.expect("runs") {
        show(crate::run_verdict(&listed.run));
        for (job, _) in &listed.jobs {
            show(crate::job_verdict(job));
            lines.extend([crate::check_name(job)].into_iter().chain(crate::job_time_line(job)));
        }
    }
    texts.extend(lines);
    texts.join("\n")
}

/// `PROGRAM`'s run with a monthly limit of `limit`, every machine of it reporting that its job passed after a minute.
async fn ran(limit: Cents, warns: bool) -> App {
    let clock = Arc::new(Fake::at_unix(1_766_000_000));
    let (provider, bookings) = (Arc::new(FakeProvider::new(clock.clone())), Arc::new(MemBookings::new()));
    bookings.set_budget("octo", Budget { limit, server: Cents::ZERO, warns }).await.expect("a budget");
    let board = Arc::new(Board::new(b"a secret of thirty-two characters".to_vec()));
    let ids = Arc::new(mek_core::idgen::Random::default());
    let dispatcher = Dispatcher::new(provider.clone(), bookings, board.clone(), clock.clone(), ids, "https://mek.example");
    let (mut app, _) = archiving_app(PROGRAM, true, |_| None);
    app.worker.machines = Some(Arc::new(Arc::new(dispatcher)));
    app.deliver("opened");
    let machines = async {
        loop {
            for machine in provider.list().await.expect("a list") {
                if let (State::Running, Some(job)) = (machine.state, machine.job) {
                    clock.advance(Duration::from_mins(1));
                    let report = Report {
                        ending: Ending::Passed,
                        exit: Some(0),
                        summary: "it ran".to_owned(),
                        phases: Phases::default(),
                        parts: None,
                        output_base: None,
                        compared: true,
                    };
                    board.finish(&job, report);
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let work = tokio::time::timeout(Duration::from_secs(600), app.work());
    tokio::select! { done = work => done.expect("it ended"), () = machines => {} }
    app
}

/// What an older mek stored of a passed `format()`, reused by a run of this mek.
async fn reused() -> App {
    let first = ran(Cents(100_000), false).await;
    let listed = first.worker.runs.recent(None).await.expect("runs").remove(0);
    let format = listed.jobs.iter().map(|(job, _)| job).find(|job| job.function == "format").expect("the job").clone();
    let said = "it ran\n\nThe archive of test binaries was built once for every share (70 ¢ of the 100 ¢ here): Time: 1.00 s in all.\n\n\
                Booked past the budget: $210.20 was spent or booked in 2026-12, past the limit of $200.00.\n\nTime: 2.00 s in all.\n\n";
    let answer = format.answer.expect("an answer");
    let old = mek_runs::Answer::new(answer.outcome, answer.value, said).expect("an answer");

    let store: Arc<dyn Store> = Arc::new(MemStore::default());
    let earlier = store.boot().await.expect("a boot");
    let about = NewRun { files: mek_runs::Commit::new(&sha(8)).expect("a commit"), ..listed.run.about };
    let Ok(Opened::New(held)) = store.open(earlier, &about).await else { panic!("not new") };
    let call = mek_runs::Call::new("format", format.arguments, true, format.inputs).expect("a call");
    let job = store.call(held, &call).await.expect("a job");
    store.finish(held, job.id, job.attempt, &old).await.expect("stored");
    store.end(held, mek_runs::Ending::Done, "").await.expect("ended");

    // The same files, so the same inputs.
    let (mut app, _) = archiving_app(PROGRAM, true, |_| Some(Ending::Passed));
    app.worker = app.worker.with_runs(store);
    app.deliver("opened");
    app.work().await;
    app
}

#[tokio::test(start_paused = true)]
async fn no_text_for_strangers_has_an_amount() {
    keep_logs();
    let past = "The monthly limit for machines is reached. It only warns here, so this job got its machine all the same.";
    let refused = "no booking: the monthly limit for machines is reached, so no machine starts";
    let built = "built once for every share";
    let reuse = "Result: reused from an earlier run";
    // What the check must say, so that the case is the one it is meant to be; what mek's log must.
    let cases: [(&str, App, &[&str], &[&str]); 4] = [
        ("below", ran(Cents(100_000), false).await, &["told: {", built], &[]),
        ("past a warning", ran(Cents(1), true).await, &["told: {", built, past], &["only warns", "$0.01"]),
        ("at the limit", ran(Cents(1), false).await, &["told: {", refused], &["no machine starts", "$0.01"]),
        ("reused", reused().await, &["told: {", built, past, reuse], &[]),
    ];
    let log = String::from_utf8(LOG.take()).expect("text");
    let mut found = Vec::new();
    for (case, app, says, logged) in cases {
        let text = public(&app).await;
        found.extend(amounts(&text).into_iter().map(|a| format!("{case}: {a}")));
        found.extend(says.iter().filter(|s| !text.contains(**s)).map(|s| format!("{case}: not said: {s}")));
        found.extend(logged.iter().filter(|s| !log.contains(**s)).map(|s| format!("{case}: not logged: {s}")));
    }
    assert!(found.is_empty(), "{}", found.join("\n---\n"));
}
