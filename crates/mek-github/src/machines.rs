//! What a pipeline's machine functions run on: [`Machines`], which `mek serve` fills with a
//! [`Dispatcher`] over Fly when it has the settings for one.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use mek_core::cache::BoxFut;
use mek_machines::dispatch::{Dispatcher, Done, Request};
use mek_machines::job::Spec;
use mek_machines::provider::{List, Pool};
use mek_machines::{RunState, RunnerDispatcher, Size, SweepError, Swept};

/// A boxed future that owns what it needs: a machine job outlives the call that started it.
pub type Running = Pin<Box<dyn Future<Output = Result<Done, String>> + Send + 'static>>;

/// Runs a spec on a machine paid for by `tenant`, for job `job` of mek-runs. `pool` names the repository when
/// the machine may be a warm slot that keeps its build between jobs (`MEK_MACHINE_SLOTS`).
pub trait Machines: Send + Sync + 'static {
    fn run(&self, tenant: String, pool: Option<Pool>, job: String, size: Size, spec: Spec) -> Running;

    /// Stops the machines nobody waits for and closes their bookings ([`mek_machines::sweep()`]); `runs` tells the runs
    /// of the jobs it is given. Nothing to do where nothing is booked.
    fn sweep<'a>(&'a self, _runs: RunsOf<'a>) -> BoxFut<'a, Result<Swept, SweepError>> {
        Box::pin(std::future::ready(Ok(Swept::default())))
    }

    /// Whether a sweep has something to do that the last one left ([`Dispatcher::unsettled`]).
    fn unsettled(&self) -> bool {
        false
    }

    /// Settles what an earlier start of mek left of the job `spec` (its booking and machine) when its answer is no
    /// longer wanted, and starts nothing ([`Dispatcher::settle_earlier`]). The error says why, with no secret in it.
    /// A provider with no bookings has nothing to settle.
    fn settle_earlier(&self, _tenant: String, _spec: &Spec) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// Tells the run of each job, by the job names of the bookings.
pub type RunsOf<'a> = Box<dyn FnOnce(Vec<String>) -> BoxFut<'a, Result<BTreeMap<String, RunState>, String>> + Send + 'a>;

/// The tenant's own runners (`on: "mac"`): nothing is booked, as a runner costs mek nothing.
impl Machines for Arc<RunnerDispatcher> {
    fn run(&self, tenant: String, _pool: Option<Pool>, _job: String, _size: Size, spec: Spec) -> Running {
        let dispatcher = self.clone();
        Box::pin(async move {
            // Keyed like a Fly machine's job, so a mek that starts again finds the job its runner still runs.
            let key = dispatch_key(&spec);
            RunnerDispatcher::run(&dispatcher, &tenant, spec, Some(&key)).await.map_err(|e| e.to_string())
        })
    }
}

impl<P: List + 'static> Machines for Arc<Dispatcher<P>> {
    fn run(&self, tenant: String, pool: Option<Pool>, job: String, size: Size, spec: Spec) -> Running {
        let dispatcher = self.clone();
        Box::pin(async move {
            let key = Some(dispatch_key(&spec));
            Dispatcher::run(&dispatcher, Request { key, tenant, job, size, spec, pool }).await.map_err(|e| e.to_string())
        })
    }

    fn sweep<'a>(&'a self, runs: RunsOf<'a>) -> BoxFut<'a, Result<Swept, SweepError>> {
        Box::pin(Dispatcher::sweep(self, runs))
    }

    fn unsettled(&self) -> bool {
        Dispatcher::unsettled(self)
    }

    fn settle_earlier(&self, tenant: String, spec: &Spec) -> BoxFuture<'static, Result<(), String>> {
        let (dispatcher, key) = (self.clone(), dispatch_key(spec));
        Box::pin(async move { Dispatcher::settle_earlier(&dispatcher, &tenant, &key).await.map(drop).map_err(|e| e.to_string()) })
    }
}

/// What makes two dispatches the same job: the commit, the workspace, the function and its command. A mek that
/// starts again runs the pull request's pipeline again, with new job ids; with this key, the job it dispatches
/// finds the machine an earlier start left running and takes its report rather than start another
/// ([`Dispatcher::run`]). Tokens and presigned URLs differ between dispatches, so they are left out.
pub(crate) fn dispatch_key(spec: &Spec) -> String {
    let mek_machines::job::Source::Tarball { commit, .. } = &spec.source;
    let mut key = serde_json::json!([commit, spec.workspace, spec.function, spec.argv]);
    // The archive a job builds or runs from is part of what it is: shares of other builds have the same command, as
    // theirs hold no build options.
    if let Some(handoff) = &spec.handoff
        && let serde_json::Value::Array(parts) = &mut key
    {
        parts.push(serde_json::json!(handoff.key));
    }
    // A box run's overlay and run id make it a job of its own: the same command over another working tree, or run
    // again, is another job. Left out for a pipeline's jobs, whose keys stay as they were.
    if (!spec.overlay.is_empty() || spec.env.contains_key("MEK_BOX_RUN"))
        && let serde_json::Value::Array(parts) = &mut key
    {
        parts.push(serde_json::json!(spec.overlay));
        parts.push(serde_json::json!(spec.env));
    }
    // Another set of packages may give another answer: a setting changed while mek restarted starts the job again.
    if let Some(packages) = &spec.packages
        && let serde_json::Value::Array(parts) = &mut key
    {
        parts.push(serde_json::json!({"packages": packages}));
    }
    // A later round does the work again: never the machine of an earlier one. Left out for the first, whose key stays.
    if spec.round > 1
        && let serde_json::Value::Array(parts) = &mut key
    {
        parts.push(serde_json::json!({"round": spec.round}));
    }
    key.to_string()
}

/// The booking id `spec` gets when `tenant` dispatches it: the job's id on its machine and on the board, known
/// before the machine starts, so its log can be read while it runs.
#[must_use]
pub fn booking_id(tenant: &str, spec: &Spec) -> String {
    mek_machines::dispatch::stable_id(tenant, &dispatch_key(spec))
}

#[cfg(test)]
mod tests {
    use mek_machines::fetch::Fetch;
    use mek_machines::job::Source;

    use super::*;

    fn spec(token: &str, argv: &[&str]) -> Spec {
        Spec {
            id: format!("id-{token}"),
            function: "lint".to_owned(),
            source: Source::Tarball { url: format!("https://example.invalid/{token}"), token: token.to_owned(), commit: "abc".to_owned() },
            workspace: String::new(),
            prepare: vec![],
            fetch: Fetch::default(),
            argv: argv.iter().map(|&a| a.to_owned()).collect(),
            env: BTreeMap::new(),
            time_limit_secs: 600,
            overlay: Vec::new(),
            git: false,
            packages: None,
            network: mek_machines::job::Network::None,
            handoff: None,
            round: 0,
        }
    }

    #[test]
    fn a_job_with_other_packages_is_another_job() {
        let with = |packages: &[&str]| Spec { packages: Some(packages.iter().map(|&p| p.to_owned()).collect()), ..spec("t1", &["x"]) };
        assert_ne!(dispatch_key(&with(&["nasm"])), dispatch_key(&with(&[])));
        assert_ne!(dispatch_key(&with(&[])), dispatch_key(&spec("t1", &["x"])), "none is not the same as never set");
        assert_ne!(dispatch_key(&with(&["nasm"])), dispatch_key(&with(&["mold", "nasm"])));
    }

    #[test]
    fn a_later_rounds_job_is_another_dispatch() {
        let of = |round| dispatch_key(&Spec { round, ..spec("t1", &["x"]) });
        assert_eq!(of(1), of(0), "the first round's key is as before");
        assert!(of(2) != of(1) && of(3) != of(2) && of(2) == of(2));
    }

    #[test]
    fn a_box_runs_key_names_its_run_and_overlay() {
        let mut a = spec("t1", &["cargo", "test"]);
        a.env.insert("MEK_BOX_RUN".to_owned(), "r1".to_owned());
        let mut b = a.clone();
        b.env.insert("MEK_BOX_RUN".to_owned(), "r2".to_owned());
        assert_ne!(booking_id("box:o", &a), booking_id("box:o", &b), "another run is another job");
        let mut c = a.clone();
        c.overlay.push(mek_machines::job::OverlayFile { path: "x".to_owned(), sha256: None, mode: None });
        assert_ne!(dispatch_key(&a), dispatch_key(&c), "another working tree is another job");
        assert_eq!(
            dispatch_key(&spec("t1", &["x"])),
            serde_json::json!(["abc", "", "lint", ["x"]]).to_string(),
            "a pipeline job's key is as before"
        );
    }

    #[test]
    fn jobs_of_different_archives_are_different_dispatches() {
        let with = |key: &str| {
            let mut s = spec("t1", &["cargo", "nextest", "run", "--partition", "count:1/2"]);
            s.handoff = Some(mek_machines::job::Handoff {
                key: key.to_owned(),
                path: "a".to_owned(),
                get: Some("https://x/1".to_owned()),
                put: None,
            });
            s
        };
        assert_ne!(dispatch_key(&with("one")), dispatch_key(&with("two")), "same command, another archive");
        let mut moved = with("one");
        moved.handoff.as_mut().expect("a handoff").get = Some("https://x/2".to_owned());
        assert_eq!(dispatch_key(&with("one")), dispatch_key(&moved), "a new signature is the same job");
        assert_ne!(dispatch_key(&with("one")), dispatch_key(&spec("t1", &["cargo", "nextest", "run", "--partition", "count:1/2"])));
    }

    #[test]
    fn a_dispatch_key_is_the_same_for_the_same_job_with_new_tokens_and_differs_by_command() {
        assert_eq!(dispatch_key(&spec("t1", &["cargo", "clippy"])), dispatch_key(&spec("t2", &["cargo", "clippy"])));
        assert_ne!(dispatch_key(&spec("t1", &["cargo", "clippy"])), dispatch_key(&spec("t1", &["cargo", "test"])));
    }
}
