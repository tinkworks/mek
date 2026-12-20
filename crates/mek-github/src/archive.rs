//! A partitioned `test()` builds once (#407): the shares of one `test({ partition })` that differ only in what they
//! run take one build between them, `cargo nextest archive` on one machine, which puts the archive to the store
//! ([`mek_machines::job::Handoff`]); each share then starts a machine that fetches it and runs its tests with no build.
//!
//! - **The build is shared by the run, not by the pipeline's calls:** the first share's dispatch starts it and the
//!   others wait for it, so a pipeline that calls each share at once or one after the other builds once. It is no job of
//!   `mek_runs`: its time and cost are in the first share's check.
//! - **A build that fails is one failure:** the share that started it answers with the build's own result and log, the
//!   others say they did not run because of it. A build that got no answer (its machine failed, not the code) is
//!   started again by the next share that asks, which is how a share's second attempt gets a build of its own.
//! - **Nothing is read from main:** the archive's name has the merge commit in it ([`mek_machines::fetch::handoff`]), so
//!   no other run, and no pull request, reads or writes what another's jobs use.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use mek_machines::Size;
use mek_machines::dispatch::Done;
use mek_machines::job::{Ending, HANDOFF_FAILED, Spec};
use mek_machines::money::Cents;
use mek_machines::provider::Pool;

use crate::machines::Machines;
use crate::pipeline::time_line;

/// A build on its way or done, which every share of its group waits for.
pub(crate) type Build = Shared<BoxFuture<'static, Result<Done, String>>>;

/// The builds of one run, by [`key`]. When the run is dropped (a newer push supersedes it), the shares still waiting
/// for a build start no machine: the build, already on its machine, ends as it would.
pub(crate) struct Builds {
    known: BTreeMap<String, Build>,
    alive: tokio::sync::watch::Sender<()>,
}

impl Default for Builds {
    fn default() -> Self {
        Builds { known: BTreeMap::new(), alive: tokio::sync::watch::channel(()).0 }
    }
}

/// What a partitioned `test()` call is: the build it shares and the run that is its own.
pub(crate) struct Plan {
    /// Names the build: shares with the same key share it.
    pub key: String,
    /// `cargo nextest archive`, putting its file to the store.
    pub build: Spec,
    /// This share's tests, from the archive.
    pub run: Spec,
    /// This share's call as one command that builds and runs, with the warm slot it may take: what runs when the
    /// archive could not be handed over (the store refused it, or it is over the limit).
    pub fallback: Spec,
    pub fallback_pool: Option<Pool>,
}

/// What the shares that take one build have in common: the group's build options, the commit and the workspace.
pub(crate) fn key(group: &str, commit: &str, workspace: &str) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in [group, commit, workspace] {
        ctx.update(&u64::try_from(part.len()).unwrap_or(u64::MAX).to_le_bytes());
        ctx.update(part.as_bytes());
    }
    ctx.finish().as_ref().iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// Whether a build's answer is the code's, not the machine's: it passed, or its command failed or ran out of time, or
/// the archive could not be handed over (which another build would not change). One that got none is no build another
/// share should wait for again.
fn answered(done: &Result<Done, String>) -> bool {
    matches!(done, Ok(done) if matches!(done.report.as_ref().map(|r| r.ending), Some(Ending::Passed | Ending::Failed | Ending::TimedOut))
        || no_handoff(done))
}

/// Whether the job ended because the archive could not be put or fetched (`HANDOFF_FAILED`): not the code's fault.
fn no_handoff(done: &Done) -> bool {
    done.report.as_ref().is_some_and(|r| r.ending == Ending::Broken && r.summary.starts_with(HANDOFF_FAILED))
}

fn passed(done: &Done) -> bool {
    done.report.as_ref().is_some_and(|r| r.ending == Ending::Passed)
}

/// Starts this share: the group's build if no share has, then, once the archive is there, the share's own machine.
/// The task ends as the share's machine job does, or with the build's failure. When the archive could not be handed
/// over, in either direction, the share runs as a call with no `archive` would: its own machine builds and runs.
pub(crate) fn dispatch(
    builds: &mut Builds,
    machines: &Arc<dyn Machines>,
    tenant: String,
    job: String,
    size: Size,
    plan: Plan,
) -> tokio::task::JoinHandle<Result<Done, String>> {
    let (build, owner) = match builds.known.get(&plan.key) {
        Some(known) if known.peek().is_none_or(answered) => (known.clone(), false),
        _ => {
            // On a clean machine, as the shares: both must see the source and `target/` where the build did.
            let running = tokio::spawn(machines.run(tenant.clone(), None, job.clone(), size, plan.build));
            let build: Build =
                async move { running.await.unwrap_or_else(|e| Err(format!("the build's task ended: {e}"))) }.boxed().shared();
            builds.known.insert(plan.key, build.clone());
            (build, true)
        }
    };
    let machines = machines.clone();
    let (run, fallback, fallback_pool) = (plan.run, plan.fallback, plan.fallback_pool);
    let mut alive = builds.alive.subscribe();
    tokio::spawn(async move {
        let built = tokio::select! {
            built = build => built?,
            _ = alive.changed() => return Err("the run ended before the build did".to_owned()),
        };
        let own = |spec: Spec, pool: Option<Pool>| machines.run(tenant.clone(), pool, job.clone(), size, spec);
        let mut done = if passed(&built) {
            if alive.has_changed().is_err() {
                return Err("the run ended before this share started".to_owned());
            }
            let done = own(run, None).await?;
            if no_handoff(&done) { own(fallback, fallback_pool).await? } else { done }
        } else if no_handoff(&built) {
            own(fallback, fallback_pool).await?
        } else {
            return Ok(if owner { built } else { not_run(built) });
        };
        if owner {
            fold(&mut done, &built);
        }
        Ok(done)
    })
}

/// The share that started a build that failed shows it as it ended; the others show why they didn't run.
fn not_run(built: Done) -> Done {
    let why = "mek: this share's tests did not run: the build all the shares use failed. Its log and time are on the share \
               that started the build, `mek / test` with the same options.\n";
    let mut report = built.report;
    if let Some(report) = &mut report {
        "the build the shares use failed, so this share did not run".clone_into(&mut report.summary);
    }
    Done { report, log: why.as_bytes().to_vec(), dropped: 0, cost: Cents::ZERO, ..built }
}

/// The build's time and cost go to the share that started it, which is in a check unless that share's own machine fails
/// to start (then they are only in the booking ledger).
fn fold(done: &mut Done, built: &Done) {
    let cost = Cents(done.cost.0.saturating_add(built.cost.0));
    let time = time_line(&built.timing, built.report.as_ref().map(|r| &r.phases));
    if let Some(report) = &mut done.report {
        report.summary = format!(
            "{}\n\nThe archive of test binaries was built once for every share ({} ¢ of the {} ¢ here): {time}",
            report.summary, built.cost.0, cost.0
        );
    }
    done.cost = cost;
}

#[cfg(test)]
mod tests {
    use mek_machines::dispatch::Timing;
    use mek_machines::job::{Phases, Report};
    use mek_machines::provider::MachineId;

    use super::*;

    fn done(ending: Option<Ending>, cents: u64) -> Done {
        Done {
            id: "x".to_owned(),
            machine: MachineId("m".to_owned()),
            report: ending.map(|ending| Report { ending, exit: Some(0), summary: "test ran".to_owned(), phases: Phases::default() }),
            log: b"log".to_vec(),
            dropped: 0,
            cost: Cents(cents),
            over: None,
            timing: Timing::default(),
        }
    }

    /// Machines whose build waits to be released, and that count the jobs they were asked to run.
    struct Held {
        gate: Arc<tokio::sync::Notify>,
        runs: std::sync::Mutex<Vec<bool>>,
    }

    impl Machines for Held {
        fn run(&self, _tenant: String, _pool: Option<Pool>, _job: String, _size: Size, spec: Spec) -> crate::Running {
            let build = spec.handoff.as_ref().is_some_and(|h| h.put.is_some());
            self.runs.lock().expect("lock").push(build);
            let gate = self.gate.clone();
            Box::pin(async move {
                if build {
                    gate.notified().await;
                }
                Ok(done(Some(Ending::Passed), 1))
            })
        }
    }

    fn spec(put: bool) -> Spec {
        use mek_machines::job::{Handoff, Network, Source};
        Spec {
            id: String::new(),
            function: "test".to_owned(),
            source: Source::Tarball { url: "https://x/t".to_owned(), token: "t".to_owned(), commit: "abc".to_owned() },
            workspace: String::new(),
            prepare: Vec::new(),
            fetch: mek_machines::fetch::Fetch::default(),
            git: false,
            packages: None,
            round: 0,
            argv: Vec::new(),
            env: BTreeMap::new(),
            time_limit_secs: 60,
            overlay: Vec::new(),
            network: Network::None,
            handoff: Some(Handoff {
                key: "k".to_owned(),
                path: "a".to_owned(),
                get: (!put).then(|| "https://x/g".to_owned()),
                put: put.then(|| "https://x/p".to_owned()),
            }),
        }
    }

    /// A run that ends (a newer push supersedes it) while the build is on its machine starts no share's machine.
    #[tokio::test]
    async fn a_run_that_ended_starts_no_share_machine() {
        let held = Arc::new(Held { gate: Arc::new(tokio::sync::Notify::new()), runs: std::sync::Mutex::default() });
        let machines: Arc<dyn Machines> = held.clone();
        let mut builds = Builds::default();
        let plan = Plan { key: "k".to_owned(), build: spec(true), run: spec(false), fallback: spec(false), fallback_pool: None };
        let share = dispatch(&mut builds, &machines, "t".to_owned(), "j".to_owned(), Size::PERFORMANCE_8X, plan);
        tokio::task::yield_now().await;
        drop(builds);
        held.gate.notify_one();
        let ended = share.await.expect("the task ends");
        assert!(ended.is_err(), "{ended:?}");
        assert_eq!(*held.runs.lock().expect("lock"), [true], "only the build was started, no share");
    }

    #[test]
    fn shares_with_the_same_build_share_a_key_and_nothing_else_does() {
        let a = key(r#"{"n":2}"#, "abc", "");
        assert_eq!(a, key(r#"{"n":2}"#, "abc", ""));
        assert_eq!(a.len(), 32);
        assert_ne!(a, key(r#"{"n":3}"#, "abc", ""));
        assert_ne!(a, key(r#"{"n":2}"#, "abe", ""), "another commit's archive is another object");
        assert_ne!(a, key(r#"{"n":2}"#, "abc", "sub"));
        assert_ne!(key("ab", "c", ""), key("a", "bc", ""), "parts are told apart, not only joined");
    }

    #[test]
    fn a_build_is_the_codes_answer_unless_it_got_none() {
        assert!(answered(&Ok(done(Some(Ending::Passed), 1))));
        assert!(answered(&Ok(done(Some(Ending::Failed), 1))), "a build that doesn't compile fails every share, once");
        assert!(answered(&Ok(done(Some(Ending::TimedOut), 1))));
        assert!(!answered(&Ok(done(Some(Ending::Broken), 1))), "the machine's fault: the next share builds again");
        assert!(!answered(&Ok(done(None, 1))));
        assert!(!answered(&Err("no machine".to_owned())));
    }

    #[test]
    fn a_share_that_didnt_run_says_why_and_costs_nothing() {
        let shown = not_run(done(Some(Ending::Failed), 40));
        assert_eq!(shown.cost, Cents::ZERO);
        assert!(String::from_utf8_lossy(&shown.log).contains("did not run"), "{:?}", shown.log);
        assert_eq!(shown.report.map(|r| r.ending), Some(Ending::Failed), "red, with the build's ending");
    }

    #[test]
    fn the_share_that_started_the_build_carries_its_time_and_cost() {
        let mut share = done(Some(Ending::Passed), 30);
        fold(&mut share, &done(Some(Ending::Passed), 70));
        assert_eq!(share.cost, Cents(100));
        let summary = share.report.expect("a report").summary;
        assert!(summary.contains("built once for every share (70 ¢ of the 100 ¢ here)"), "{summary}");
    }
}
