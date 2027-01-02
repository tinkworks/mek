//! The two ways a machine was left working for nobody (#505), from the webhook to its closed booking, with the fake
//! GitHub and the fake provider. Each start of mek has a runtime of its own: dropped, it takes the jobs it waited for
//! with it, as a process does.

use super::{App, lockfile, pipeline_app, posted_in};
use crate::fake::{rerun_delivery, sha, sign};
use crate::machines::RunsOf;
use crate::pipeline::{FILE, VERDICT};
use crate::webhook::{Answer, Signature};
use futures_util::FutureExt as _;
use mek_core::clock::Fake;
use mek_core::idgen::Random;
use mek_machines::board::Board;
use mek_machines::dispatch::Dispatcher;
use mek_machines::job::{Ending, Phases, Report, Spec};
use mek_machines::{Bookings as _, Budget, Cents, FakeProvider, List as _, MachineId, MemBookings, State};
use mek_runs::{MemStore, Store as _};
use std::sync::Arc;
use std::time::Duration;

type Machines = Arc<Dispatcher<Arc<FakeProvider>>>;

/// What outlives a start of mek: Fly, the database and the clock.
struct Outside {
    clock: Arc<Fake>,
    provider: Arc<FakeProvider>,
    bookings: Arc<MemBookings>,
    runs: Arc<MemStore>,
}

/// One start's machines, and the jobs it waits for.
struct Start {
    machines: Machines,
    board: Arc<Board>,
}

impl Outside {
    fn new() -> Outside {
        let clock = Arc::new(Fake::at_unix(1_766_000_000));
        let (provider, runs) = (Arc::new(FakeProvider::new(clock.clone())), Arc::new(MemStore::with_clock(clock.clone())));
        Outside { provider, runs, clock, bookings: Arc::new(MemBookings::new()) }
    }

    fn start(&self) -> Start {
        let board = Arc::new(Board::new(b"a secret of thirty-two characters".to_vec()));
        let ids = Arc::new(Random::default());
        let (provider, bookings) = (self.provider.clone(), self.bookings.clone());
        let dispatcher = Dispatcher::new(provider, bookings, board.clone(), self.clock.clone(), ids, "https://mek.example");
        Start { machines: Arc::new(dispatcher), board }
    }

    /// Runs `app`'s worker on `machines` until `until` is done, then ends that mek.
    fn mek(&self, mut app: App, machines: Arc<dyn crate::Machines>, until: impl Future<Output = ()>) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().expect("a runtime");
        runtime.block_on(async {
            let budget = Budget { limit: Cents(2_600), server: Cents::ZERO, warns: false };
            self.bookings.set_budget("octo", budget).await.expect("a budget");
            app.worker.runs = self.runs.clone();
            app.worker.clock = self.clock.clone();
            app.worker.machines = Some(machines);
            tokio::time::timeout(Duration::from_secs(600), app.worker.run(until)).await.expect("it came to its end");
        });
    }

    /// The machine that runs and isn't `not`, with its booking, once there is one.
    async fn running(&self, not: Option<&MachineId>) -> (MachineId, String) {
        loop {
            let listed = self.provider.list().await.expect("a list");
            if let Some(m) = listed.into_iter().find(|m| m.state == State::Running && Some(&m.id) != not) {
                return (m.id, m.job.expect("a label"));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Booking `id`'s cost, once it is closed.
    async fn closed(&self, id: &str) -> Option<Cents> {
        loop {
            let booked = self.bookings.get(id).await.expect("the store").expect("a booking");
            if booked.closed {
                return booked.cost;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn report(ending: Ending) -> Report {
    Report {
        ending,
        exit: Some(0),
        summary: "it ran".to_owned(),
        phases: Phases::default(),
        parts: None,
        output_base: None,
        compared: true,
    }
}

/// What 10 minutes of the pipeline's machine cost: less than the booking, which is for its whole limit.
fn ten_minutes() -> Cents {
    mek_machines::Size::PERFORMANCE_8X.cost(Duration::from_mins(10)).expect("a price")
}

/// A push arrives while mek restarts: the next start takes over the old commit's run, sees the new commit and ends that
/// run. Its machine is stopped, its booking closed at what it cost, and the new commit's machine goes on.
#[test]
fn a_push_while_mek_restarts_leaves_no_machine_for_the_old_commit() {
    let (w, app) = (Outside::new(), pipeline_app("await test();", &lockfile("three")));
    let (github, later) = (app.github.clone(), app.another());
    app.deliver("opened");
    let old = std::cell::OnceCell::new();
    w.mek(app, Arc::new(w.start().machines), async {
        let _ = old.set(w.running(None).await);
    });
    let (machine, booking) = old.into_inner().expect("the old commit's machine");

    w.clock.advance(Duration::from_mins(10));
    github.pull(5, &sha(0x40), &sha(3), &sha(1));
    github.file_at(&sha(0x50), FILE, "await test();");
    github.lock_at(&sha(0x50), &lockfile("three"));
    github.merge(5, &sha(0x50));
    w.mek(later, Arc::new(w.start().machines), async {
        assert_eq!(w.closed(&booking).await, Some(ten_minutes()));
        let (new, its) = w.running(None).await;
        assert_ne!(new, machine);
        // It has had its time to stop the wrong one.
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(w.provider.running(), vec![new]);
        assert!(!w.bookings.get(&its).await.expect("the store").expect("a booking").closed);
    });
}

/// A newer push while the old commit's job runs on this mek's machine: that machine is stopped and its booking closed at
/// what it cost, and the new commit's goes on.
#[test]
fn a_newer_push_stops_the_old_commits_machine() {
    let (w, mut app) = (Outside::new(), pipeline_app("await test();", &lockfile("three")));
    app.deliver("opened");
    let (github, other) = (app.github.clone(), app.another());
    let receiver = std::mem::replace(&mut app.receiver, other.receiver);
    w.mek(app, Arc::new(w.start().machines), async {
        let (machine, booking) = w.running(None).await;
        w.clock.advance(Duration::from_mins(10));
        github.pull(5, &sha(0x40), &sha(3), &sha(1));
        github.file_at(&sha(0x50), FILE, "await test();");
        github.lock_at(&sha(0x50), &lockfile("three"));
        github.merge(5, &sha(0x50));
        let body = super::delivery("synchronize", 5);
        let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
        assert_eq!(receiver.receive(&signature, Some(b"pull_request"), &body), Answer::Queued);
        assert_eq!(w.closed(&booking).await, Some(ten_minutes()));
        let (new, its) = w.running(Some(&machine)).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(w.provider.running(), vec![new]);
        assert!(!w.bookings.get(&its).await.expect("the store").expect("a booking").closed);
    });
}

/// A first try took a merge group for another pull request's, and its machine still works when a later try has judged the
/// group: mek ends that run, stops its machine and pays for what it ran.
#[test]
fn a_merge_groups_run_that_mek_ends_leaves_no_machine() {
    let w = Outside::new();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().expect("a runtime");
    let (app, boot, spec, receiver) = runtime.block_on(async {
        // The pull request's pass is in the store that this mek goes on with.
        let (mut app, machines) = super::queued_app_on("await shellTest();", w.runs.clone()).await;
        let spec = mek_core::clock::lock(&machines.specs)[0].clone();
        let boot = *app.worker.boot.get_or_try_init(|| w.runs.boot()).await.expect("a boot");
        let other = app.another();
        let receiver = std::mem::replace(&mut app.receiver, other.receiver);
        (app, boot, spec, receiver)
    });
    let github = app.github.clone();
    let start = w.start();
    w.mek(app, Arc::new(start.machines.clone()), async {
        // The start's own takeover is over, which ends every merge group's run.
        tokio::time::sleep(Duration::from_secs(5)).await;
        let about = mek_runs::NewRun {
            repository: mek_runs::Repository { id: crate::fake::REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: mek_runs::Scope::Group(0),
            files: super::commit(&sha(0x30)),
            head: Some(super::commit(&sha(0x30))),
            round: 1,
        };
        let Ok(mek_runs::Opened::New(held)) = w.runs.open(boot, &about).await else { panic!("a new run") };
        let call = mek_runs::Call::new("shellTest", serde_json::json!([]), true, None).expect("a call");
        let job = w.runs.call(held, &call).await.expect("the job").id.to_string();
        let size = mek_machines::Size::PERFORMANCE_8X;
        let _job = tokio::spawn(crate::Machines::run(&start.machines, "octo".to_owned(), None, job, size, spec));
        let (machine, booking) = w.running(None).await;
        w.clock.advance(Duration::from_mins(10));
        github.trouble(crate::fake::Trouble::Status(502));
        let body = super::group_delivery_of(&sha(0x30), &sha(3), 5);
        let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
        assert_eq!(receiver.receive(&signature, Some(b"merge_group"), &body), Answer::Queued);
        let (_, its) = w.running(Some(&machine)).await;
        assert!(start.board.finish(&its, report(Ending::Passed)));
        assert_eq!(w.closed(&booking).await, Some(ten_minutes()));
        assert!(!w.provider.running().contains(&machine));
    });
}

/// mek restarts and nothing was pushed: the resumed run takes its machine's report, and the sweep leaves it alone.
#[test]
fn a_resumed_run_keeps_its_machine() {
    let (w, app) = (Outside::new(), pipeline_app("await test();", &lockfile("three")));
    let (github, later) = (app.github.clone(), app.another());
    app.deliver("opened");
    w.mek(app, Arc::new(w.start().machines), async {
        w.running(None).await;
    });
    w.clock.advance(Duration::from_mins(10));
    let start = w.start();
    w.mek(later, Arc::new(start.machines.clone()), async {
        let (_, booking) = w.running(None).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(w.provider.running().len(), 1);
        assert!(start.board.finish(&booking, report(Ending::Passed)), "it waits for this machine");
        assert_eq!(w.closed(&booking).await, Some(ten_minutes()));
    });
    assert!(posted_in(&github, VERDICT).last().expect("a verdict").starts_with("completed success "));
    // Ten minutes before the restart; the worker's clock stands still after it.
    let listed = w.runs.recent(None).now_or_never().expect("in memory").expect("the runs");
    let value = &listed[0].jobs[0].0.answer.as_ref().expect("an answer").value;
    assert_eq!(
        (&value["timing"]["report_ms"], &value["timing"]["taken_over"]),
        (&serde_json::json!(600_000), &serde_json::json!("booked"))
    );
    let timing = listed[0].run.timing.as_ref().expect("the run's timing");
    assert_eq!((timing.run_ms, timing.computed_ms, timing.push_to_verdict_ms), (600_000, 600_000, None), "from its start, not the restart");
}

/// mek stops while a merge group's machine works. No look goes on with the group's run, so the next start ends it, stops
/// the machine and closes its booking: left open, the run kept the booking at the most it could cost, for good.
#[test]
fn a_restart_leaves_no_machine_for_a_merge_group() {
    let (w, app) = (Outside::new(), pipeline_app("await lockRules();", &lockfile("three")));
    let booking = std::cell::OnceCell::new();
    let earlier = app.another();
    w.mek(earlier, Arc::new(w.start().machines), async {
        // The start's own takeover is over: what this mek opens from here is what it leaves.
        tokio::time::sleep(Duration::from_secs(5)).await;
        let about = mek_runs::NewRun {
            repository: mek_runs::Repository { id: crate::fake::REPOSITORY_ID, name: crate::fake::REPOSITORY.to_owned() },
            scope: mek_runs::Scope::Group(5),
            files: super::commit(&sha(0x30)),
            head: Some(super::commit(&sha(0x30))),
            round: 1,
        };
        let boot = w.runs.boot().await.expect("a boot");
        let Ok(mek_runs::Opened::New(held)) = w.runs.open(boot, &about).await else { panic!("a new run") };
        let call = mek_runs::Call::new("test", serde_json::json!([]), true, None).expect("a call");
        let job = w.runs.call(held, &call).await.expect("the job").id.to_string();
        let (size, time_limit) = (mek_machines::Size::PERFORMANCE_8X, Duration::from_hours(1));
        let id = "groups01".to_owned();
        let ask = mek_machines::Ask {
            id: id.clone(),
            tenant: "octo".to_owned(),
            job,
            size,
            time_limit,
            now: mek_core::clock::Clock::unix(&*w.clock),
        };
        w.bookings.book(&ask).await.expect("booked");
        let job = mek_machines::provider::Job { id: id.clone(), size, time_limit, env: Vec::new(), pool: None };
        let machine = mek_machines::provider::Provider::start(&*w.provider, &job).await.expect("started");
        w.bookings.placed(&id, &machine.0).await.expect("placed");
        let _ = booking.set(id);
    });
    w.clock.advance(Duration::from_mins(10));
    w.mek(app, Arc::new(w.start().machines), async {
        assert_eq!(w.closed(booking.get().expect("the booking")).await, Some(ten_minutes()));
    });
    assert_eq!(w.provider.running(), Vec::<MachineId>::new());
}

/// #408: the verdict is posted once the machine has reported, and never before: it doesn't wait for the machine's stop,
/// which goes on after it. If mek ends before that, the next start stops the machine and closes its booking.
#[test]
fn the_verdict_is_posted_while_the_machine_still_stops() {
    for (ending, conclusion) in [(Ending::Passed, "success"), (Ending::Failed, "failure")] {
        for dies in [false, true] {
            let (w, app) = (Outside::new(), pipeline_app("await test();", &lockfile("three")));
            let (github, later) = (app.github.clone(), app.another());
            app.deliver("opened");
            w.provider.hold_stops();
            let start = w.start();
            let left = std::cell::OnceCell::new();
            w.mek(app, Arc::new(start.machines.clone()), async {
                let (machine, booking) = w.running(None).await;
                tokio::time::sleep(Duration::from_secs(60)).await;
                let early = posted_in(&github, VERDICT);
                assert!(early.iter().all(|check| !check.starts_with("completed")), "no verdict before the report: {early:?}");
                w.clock.advance(Duration::from_mins(10));
                assert!(start.board.finish(&booking, report(ending)));
                while !posted_in(&github, VERDICT).last().is_some_and(|check| check.starts_with("completed ")) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert_eq!(w.provider.running(), vec![machine.clone()], "it still stops");
                assert!(!w.bookings.get(&booking).await.expect("the store").expect("a booking").closed);
                if !dies {
                    w.provider.let_stops();
                    assert_eq!(w.closed(&booking).await, Some(ten_minutes()));
                }
                let _ = left.set(booking);
            });
            let booking = left.into_inner().expect("a booking");
            if dies {
                w.mek(later, Arc::new(w.start().machines), async {
                    assert_eq!(w.closed(&booking).await, Some(ten_minutes()));
                });
            }
            assert_eq!(w.provider.running(), vec![]);
            let posted = posted_in(&github, VERDICT);
            let verdicts: Vec<_> = posted.iter().filter(|check| check.starts_with("completed ")).collect();
            assert_eq!(verdicts.len(), 1, "{posted:?}");
            assert!(verdicts[0].starts_with(&format!("completed {conclusion} ")), "{posted:?}");
        }
    }
}

/// An older mek, which knows no rounds: it gives a later round's job the first round's key.
struct Older(Machines);

impl crate::Machines for Older {
    fn run(
        &self,
        tenant: String,
        pool: Option<mek_machines::provider::Pool>,
        job: String,
        size: mek_machines::Size,
        spec: Spec,
    ) -> crate::Running {
        crate::Machines::run(&self.0, tenant, pool, job, size, Spec { round: 0, ..spec })
    }

    fn sweep<'a>(&'a self, runs: RunsOf<'a>) -> mek_core::cache::BoxFut<'a, Result<mek_machines::Swept, mek_machines::SweepError>> {
        crate::Machines::sweep(&self.0, runs)
    }

    fn unsettled(&self) -> bool {
        crate::Machines::unsettled(&self.0)
    }
}

/// mek is rolled back while a job runs again: the old version starts a machine of its own for the round. When the run
/// ends, the newer version's machine is stopped and its booking closed, in the same start.
#[test]
fn a_rollback_during_a_rerun_round_leaves_no_machine() {
    let (w, app) = (Outside::new(), pipeline_app(r#"await test({ report: "tests" });"#, &lockfile("three")));
    let (github, later) = (app.github.clone(), app.another());
    app.deliver("opened");
    let second = std::cell::OnceCell::new();
    let start = w.start();
    // The worker is at work while someone presses: the receiver stays here.
    let receiver = app.receiver;
    let app = App { receiver: later.another().receiver, ..app };
    w.mek(app, Arc::new(start.machines.clone()), async {
        let (_, first) = w.running(None).await;
        assert!(start.board.finish(&first, report(Ending::Failed)));
        while !posted_in(&github, VERDICT).last().is_some_and(|c| c.starts_with("completed failure ")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let at = github.checks().iter().rposition(|c| c["name"] == VERDICT).expect("the check");
        let body = rerun_delivery(&sha(2), u64::try_from(at).expect("small").saturating_add(1), VERDICT);
        let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
        assert_eq!(receiver.receive(&signature, Some(b"check_run"), &body), Answer::Queued);
        let _ = second.set(w.running(None).await);
    });
    let (newer, booking) = second.into_inner().expect("the round's machine");

    w.clock.advance(Duration::from_mins(10));
    let start = w.start();
    w.mek(later, Arc::new(Older(start.machines.clone())), async {
        let (_, own) = w.running(Some(&newer)).await;
        assert!(!start.board.has(&booking), "this mek doesn't know the id, and refuses its report");
        assert!(w.provider.running().contains(&newer), "its run is open, so mek can't know yet");
        assert!(start.board.finish(&own, report(Ending::Passed)));
        assert_eq!(w.closed(&booking).await, Some(ten_minutes()));
    });
    assert_eq!(w.provider.running(), Vec::<MachineId>::new());
}

/// The provider fails at the start: pull requests are looked at all the same, and the sweep is tried again.
#[test]
fn a_sweep_that_fails_holds_up_no_pull_request() {
    for lists in [1, u32::MAX] {
        let (w, app) = (Outside::new(), pipeline_app("await test();", &lockfile("three")));
        let (github, later) = (app.github.clone(), app.another());
        app.deliver("opened");
        let old = std::cell::OnceCell::new();
        w.mek(app, Arc::new(w.start().machines), async {
            let _ = old.set(w.running(None).await);
        });
        let (machine, booking) = old.into_inner().expect("a machine");
        github.close(5);
        w.provider.fail_lists(lists);
        w.provider.fail_stops(1);
        w.mek(later, Arc::new(w.start().machines), async { tokio::time::sleep(Duration::from_secs(120)).await });
        let booked = w.bookings.get(&booking).now_or_never().expect("at once").expect("the store").expect("a booking");
        assert_eq!((booked.closed, w.provider.running().contains(&machine)), (lists == 1, lists != 1), "{lists}");
        let boot = w.runs.boot().now_or_never().expect("at once").expect("a boot");
        let open = w.runs.take_over(boot).now_or_never().expect("at once").expect("found").runs;
        assert_eq!(open.len(), 0, "the closed pull request's run was ended");
    }
}

/// Fly gives no answer to any start: the job is tried twice, and one maximum is held for it. An hour later another run
/// ends, and the booking is closed, in the same start of mek. Of a job whose second try did make a machine, that machine
/// is stopped as soon as its own run has ended, and paid.
#[test]
fn a_start_that_got_no_answer_is_swept_when_a_run_ends() {
    for made in [false, true] {
        let (w, app) = (Outside::new(), pipeline_app(r#"await test({ report: "tests" });"#, &lockfile("three")));
        let (github, later) = (app.github.clone(), app.another());
        let start = w.start();
        let receiver = app.receiver;
        let app = App { receiver: later.another().receiver, ..app };
        let receive = |event: &[u8], body: &[u8]| {
            let signature = Signature::parse(sign(body).as_bytes()).expect("a signature");
            assert_eq!(receiver.receive(&signature, Some(event), body), Answer::Queued);
        };
        w.mek(app, Arc::new(start.machines.clone()), async {
            // The sweep of the start is over.
            tokio::time::sleep(Duration::from_secs(5)).await;
            w.provider.drop_starts(if made { 1 } else { 2 });
            w.provider.lose_starts(u32::from(made));
            receive(b"pull_request", &crate::fake::delivery("opened", 5));
            while !posted_in(&github, VERDICT).last().is_some_and(|c| c.starts_with("completed ")) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert_eq!(w.provider.running(), vec![]);
            let open = w.bookings.all_open().await.expect("the store");
            if made {
                assert_eq!(open.len(), 0);
                return;
            }
            assert_eq!(open.iter().map(|b| b.most).collect::<Vec<_>>(), vec![Cents(22)], "two tries, one maximum");

            w.clock.advance(Duration::from_hours(1));
            let at = github.checks().iter().rposition(|c| c["name"] == VERDICT).expect("the check");
            receive(b"check_run", &rerun_delivery(&sha(2), u64::try_from(at).expect("small").saturating_add(1), VERDICT));
            let (_, second) = w.running(None).await;
            assert!(start.board.finish(&second, report(Ending::Passed)));
            assert_eq!(w.closed(&open[0].id).await, Some(Cents(22)));
        });
    }
}
