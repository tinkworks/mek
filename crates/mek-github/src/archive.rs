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
use mek_machines::job::{Ending, Spec};
use mek_machines::money::Cents;
use mek_machines::provider::Pool;

use crate::machines::Machines;
use crate::pipeline::time_line;

/// A build on its way or done, which every share of its group waits for.
pub(crate) type Build = Shared<BoxFuture<'static, Result<Done, String>>>;

/// The builds of one run, by [`key`].
pub(crate) type Builds = BTreeMap<String, Build>;

/// What a partitioned `test()` call is: the build it shares and the run that is its own.
pub(crate) struct Plan {
    /// Names the build: shares with the same key share it.
    pub key: String,
    /// `cargo nextest archive`, putting its file to the store.
    pub build: Spec,
    /// The warm slot the build may take, as any build does.
    pub pool: Option<Pool>,
    /// This share's tests, from the archive.
    pub run: Spec,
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

/// Whether a build's answer is the code's, not the machine's: it passed, or its command failed or ran out of time. One
/// that got none is no build another share should wait for again.
fn answered(done: &Result<Done, String>) -> bool {
    matches!(done, Ok(done) if matches!(done.report.as_ref().map(|r| r.ending), Some(Ending::Passed | Ending::Failed | Ending::TimedOut)))
}

fn passed(done: &Done) -> bool {
    done.report.as_ref().is_some_and(|r| r.ending == Ending::Passed)
}

/// Starts this share: the group's build if no share has, then, once the archive is there, the share's own machine.
/// The task ends as the share's machine job does, or with the build's failure.
pub(crate) fn dispatch(
    builds: &mut Builds,
    machines: &Arc<dyn Machines>,
    tenant: String,
    job: String,
    size: Size,
    plan: Plan,
) -> tokio::task::JoinHandle<Result<Done, String>> {
    let (build, owner) = match builds.get(&plan.key) {
        Some(known) if known.peek().is_none_or(answered) => (known.clone(), false),
        _ => {
            let running = tokio::spawn(machines.run(tenant.clone(), plan.pool, job.clone(), size, plan.build));
            let build: Build =
                async move { running.await.unwrap_or_else(|e| Err(format!("the build's task ended: {e}"))) }.boxed().shared();
            builds.insert(plan.key, build.clone());
            (build, true)
        }
    };
    let machines = machines.clone();
    let run = plan.run;
    tokio::spawn(async move {
        let built = build.await?;
        if !passed(&built) {
            return Ok(if owner { built } else { not_run(built) });
        }
        let mut done = machines.run(tenant, None, job, size, run).await?;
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

/// The build's time and cost go to the share that started it, so the run's cost and its time are all in some check.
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
            timing: Timing::default(),
        }
    }

    #[test]
    fn shares_with_the_same_build_share_a_key_and_nothing_else_does() {
        let a = key(r#"{"n":2}"#, "abc", "");
        assert_eq!(a, key(r#"{"n":2}"#, "abc", ""));
        assert_eq!(a.len(), 32);
        assert_ne!(a, key(r#"{"n":3}"#, "abc", ""));
        assert_ne!(a, key(r#"{"n":2}"#, "abd", ""), "another commit's archive is another object");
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
