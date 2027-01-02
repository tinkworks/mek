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
//! - **A restart doesn't build again (#478):** before it builds, the share that would start the build asks the store
//!   ([`Presence`], a signed `HEAD`) whether this key's archive is there, and if it is, only the shares start. What makes
//!   what it finds whole: the object's name has the repository, the merge commit and the key in it; `mek job` puts it
//!   once, after the build passed, with one `PUT` that names its length, and a store makes an object of a `PUT` only when
//!   all of it arrived; and the answer must be a 200 with a length above 0 and within what mek puts. A question that
//!   fails is no answer: the build runs. A share that then can't get the archive runs as a call with no `archive` would.
//! - **A share's token is made when it starts (#477):** the call's token can be an hour old when a share starts after a
//!   long build, so each share's machine gets one from [`Mint`] as it is dispatched.
//! - **Nothing is read from main:** the archive's name has the merge commit in it ([`mek_machines::fetch::handoff`]), so
//!   no other run, and no pull request, reads or writes what another's jobs use.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use mek_machines::Size;
use mek_machines::dispatch::Done;
use mek_machines::job::{Ending, HANDOFF_FAILED, MAX_HANDOFF, Source, Spec};
use mek_machines::money::Cents;
use mek_machines::provider::Pool;

use crate::machines::Machines;
use crate::pipeline::time_line;

/// A build on its way or done, which every share of its group waits for. `Ok(None)` is no build: the archive was in
/// the store already.
pub(crate) type Build = Shared<BoxFuture<'static, Result<Option<Done>, String>>>;

/// A new source token for a machine's job, made as it is dispatched. The error never holds a token.
pub(crate) type Mint = Arc<dyn Fn() -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// What is in the store. The signed URLs are secrets, in no log or error.
pub(crate) trait Presence: Send + Sync {
    /// Whether an archive or a cache's part is there, by its signed `HEAD`.
    fn present(&self, url: String) -> BoxFuture<'static, Result<bool, String>>;
    /// A small text object, by its signed `GET`; `None` when there is none, as in a store that holds no text.
    fn text(&self, _url: String) -> BoxFuture<'static, Result<Option<String>, String>> {
        std::future::ready(Ok(None)).boxed()
    }
}

/// [`Presence`] over mek's HTTP client.
pub(crate) struct HttpPresence(pub Arc<dyn crate::api::Http>);

impl Presence for HttpPresence {
    fn present(&self, url: String) -> BoxFuture<'static, Result<bool, String>> {
        let http = self.0.clone();
        async move {
            // The client's error can quote the URL: it is not passed on.
            let answer = http.send(http::Method::HEAD, &url, &[], None).await.map_err(|_| "the store did not answer".to_owned())?;
            whole(answer.status, answer.headers.get(http::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()))
        }
        .boxed()
    }

    fn text(&self, url: String) -> BoxFuture<'static, Result<Option<String>, String>> {
        let http = self.0.clone();
        async move {
            let answer = http.send(http::Method::GET, &url, &[], None).await.map_err(|_| "the store did not answer".to_owned())?;
            match answer.status {
                http::StatusCode::OK => Ok(Some(String::from_utf8_lossy(&answer.body).into_owned())),
                http::StatusCode::NOT_FOUND => Ok(None),
                status => Err(format!("the store answered {}", status.as_u16())),
            }
        }
        .boxed()
    }
}

/// What the store's answer to a `HEAD` says: `Ok(true)` for an object of a length that `mek job` could have put,
/// `Ok(false)` for none, an error for anything else (a refusal, an outage), which is no answer.
fn whole(status: http::StatusCode, length: Option<&str>) -> Result<bool, String> {
    if status == http::StatusCode::NOT_FOUND {
        return Ok(false);
    }
    if status != http::StatusCode::OK {
        return Err(format!("the store answered {}", status.as_u16()));
    }
    match length.and_then(|l| l.parse::<u64>().ok()) {
        Some(bytes) if (1..=MAX_HANDOFF).contains(&bytes) => Ok(true),
        _ => Ok(false),
    }
}

/// The builds of one run, by [`key`]. When the run is dropped (a newer push supersedes it), the shares still waiting
/// for a build start no machine: the build, already on its machine, ends as it would.
pub(crate) struct Builds {
    known: BTreeMap<String, Build>,
    /// Whether the earlier build's booking was settled, for each build the store's archive made unnecessary.
    settled: BTreeMap<String, Arc<tokio::sync::Mutex<bool>>>,
    alive: tokio::sync::watch::Sender<()>,
}

impl Default for Builds {
    fn default() -> Self {
        Builds { known: BTreeMap::new(), settled: BTreeMap::new(), alive: tokio::sync::watch::channel(()).0 }
    }
}

/// Keeps a split as the one every share of the commit runs by, and answers with the one that is kept: an earlier one, if
/// there was ([`mek_runs::Firsts`]).
pub(crate) type Settle = Arc<dyn Fn(String) -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// How a share learns which tests are its own, when they are split by the time main's run recorded
/// ([`mek_machines::split`]).
///
/// The split is made once, on the machine that built the archive, and kept under the commit before any share starts: a
/// share that builds for itself, one of a later round or one after a restart runs by the same, or a test would be lost.
/// With none made, that is what is kept, and all of them split by count. A store that can't say which is kept is no
/// answer: the share doesn't run on a guess.
pub(crate) struct Split {
    /// This share, from 1, and how many there are.
    pub share: (u8, u8),
    /// A signed `GET` of what the build's machine made (a secret).
    pub made: String,
    pub settle: Settle,
}

impl Split {
    /// Makes `specs`, this share's ways to run, run by the split that is kept; `built`: whether there is an archive, so a
    /// split may have been made with it.
    async fn apply(&self, built: bool, presence: &Arc<dyn Presence>, specs: [&mut Spec; 2]) -> Result<(), String> {
        let (m, n) = self.share;
        let made = if built { presence.text(self.made.clone()).await } else { Ok(None) };
        let made = made.and_then(|text| text.map_or(Ok(String::new()), |text| mek_machines::split::read(&text, n).map(|_| text)));
        let made = made.unwrap_or_else(|why| {
            tracing::warn!(why, "no split of the tests by time: by count");
            String::new()
        });
        let kept = (self.settle)(made).await?;
        let Some(filters) = mek_machines::split::read(&kept, n)? else { return Ok(()) };
        let filter = filters.into_iter().nth(usize::from(m).saturating_sub(1)).ok_or("a split without this share")?;
        for spec in specs {
            let at = spec.argv.iter().position(|a| a == "--partition").ok_or("a share's command with no partition")?;
            spec.argv.splice(at..at.saturating_add(2), ["-E".to_owned(), filter.clone()]);
        }
        Ok(())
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
    /// This share's call as one command that builds and runs: what runs when the archive could not be handed over (the
    /// store refused it, it is over the limit, or a machine's disk filled).
    pub fallback: Spec,
    /// The warm slot that the build and the fallback may take: one kind, as they compile the same. A share takes none.
    pub pool: Option<Pool>,
    /// A signed `HEAD` of the archive's object (a secret).
    pub head: String,
    /// Makes the build's and the share's source tokens as each starts.
    pub mint: Mint,
    /// How the tests are split by time; `None`: by count, whatever was recorded.
    pub split: Option<Split>,
}

/// `spec` with a token made now: what the call's token has left is unknown by the time a machine is asked for. An error
/// when none can be made: a machine that may not get the source isn't started.
pub(crate) async fn minted(spec: Spec, mint: &Mint) -> Result<Spec, String> {
    Ok(with_token(spec, mint().await?))
}

/// `spec` with `token` to fetch its source with.
fn with_token(mut spec: Spec, token: String) -> Spec {
    let Source::Tarball { token: old, .. } = &mut spec.source;
    *old = token;
    spec
}

/// What the shares that take one build have in common: the group's build options, the commit, the workspace and, after
/// the first, the round. A round that runs again never takes an earlier round's archive (docs/design.md, "Which answers
/// a round may take"), so a bad one doesn't outlive the press; the first round's key is as it was before rounds, for a
/// mek deployed in the middle of a run.
pub(crate) fn key(group: &str, commit: &str, workspace: &str, round: i32) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in [group, commit, workspace, mek_runs::MACHINE_RULES] {
        ctx.update(&u64::try_from(part.len()).unwrap_or(u64::MAX).to_le_bytes());
        ctx.update(part.as_bytes());
    }
    if round > 1 {
        ctx.update(b"round");
        ctx.update(&round.to_le_bytes());
    }
    ctx.finish().as_ref().iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// Whether a build's answer is the code's, not the machine's: it passed, or its command failed or ran out of time, or
/// the archive could not be handed over (which another build would not change), or the archive was there already. One
/// that got none is no build another share should wait for again.
fn answered(done: &Result<Option<Done>, String>) -> bool {
    match done {
        Ok(None) => true,
        Ok(Some(done)) => {
            matches!(done.report.as_ref().map(|r| r.ending), Some(Ending::Passed | Ending::Failed | Ending::TimedOut)) || no_handoff(done)
        }
        Err(_) => false,
    }
}

/// Whether the job ended because the archive could not be put or fetched (`HANDOFF_FAILED`): not the code's fault.
fn no_handoff(done: &Done) -> bool {
    done.report.as_ref().is_some_and(|r| r.ending == Ending::Broken && r.summary.starts_with(HANDOFF_FAILED))
}

/// Whether the build passed on files it compared with the commit's: no share runs from the archive of another.
fn passed(done: &Done) -> bool {
    done.report.as_ref().is_some_and(|r| r.ending == Ending::Passed && r.compared)
}

/// Starts this share: the group's build if no share has and the store doesn't hold the archive already, then, once
/// the archive is there, the share's own machine, with a source token made now. The task ends as the share's machine
/// job does, or with the build's failure. When the archive could not be handed over, in either direction, the share
/// runs as a call with no `archive` would: its own machine builds and runs.
pub(crate) fn dispatch(
    builds: &mut Builds,
    machines: &Arc<dyn Machines>,
    presence: &Arc<dyn Presence>,
    tenant: String,
    job: String,
    size: Size,
    plan: Plan,
) -> tokio::task::JoinHandle<Result<Done, String>> {
    let (build, owner) = match builds.known.get(&plan.key) {
        Some(known) if known.peek().is_none_or(answered) => {
            // The archive was there and settling the earlier build failed: the next share tries again.
            if matches!(known.peek(), Some(Ok(None)))
                && let Some(settled) = builds.settled.get(&plan.key)
            {
                settle_earlier(machines, &tenant, size, &plan.build, settled);
            }
            (known.clone(), false)
        }
        _ => {
            let settled = Arc::new(tokio::sync::Mutex::new(false));
            builds.settled.insert(plan.key.clone(), settled.clone());
            let settle = (machines.clone(), tenant.clone(), size, plan.build.clone(), settled);
            let (machines, presence, head, tenant, job) = (machines.clone(), presence.clone(), plan.head, tenant.clone(), job.clone());
            let (build_spec, pool, mint) = (plan.build, plan.pool.clone(), plan.mint.clone());
            let running = tokio::spawn(async move {
                // A restart in the middle of a run finds the archive its earlier start put. A store that can't say is
                // no store that has it: the build runs.
                if presence.present(head).await == Ok(true) {
                    // The earlier build may still be booked, and nothing else will ever settle it. Not waited for:
                    // the shares start now, and a failure is tried again by the next share, never on a timer.
                    settle_earlier(&settle.0, &settle.1, settle.2, &settle.3, &settle.4);
                    return Ok(None);
                }
                machines.run(tenant, pool, job, size, minted(build_spec, &mint).await?).await.map(Some)
            });
            let build: Build =
                async move { running.await.unwrap_or_else(|e| Err(format!("the build's task ended: {e}"))) }.boxed().shared();
            builds.known.insert(plan.key, build.clone());
            (build, true)
        }
    };
    let (machines, presence) = (machines.clone(), presence.clone());
    let (mut run, mut fallback, pool, mint, split) = (plan.run, plan.fallback, plan.pool, plan.mint, plan.split);
    let mut alive = builds.alive.subscribe();
    tokio::spawn(async move {
        let built = tokio::select! {
            built = build => built?,
            _ = alive.changed() => return Err("the run ended before the build did".to_owned()),
        };
        // The token is from now, not from the call: a build can take 30 minutes and a token lasts an hour.
        let own = |spec: Spec, pool: Option<Pool>| {
            let (machines, mint, tenant, job) = (machines.clone(), mint.clone(), tenant.clone(), job.clone());
            async move { crate::machines::answer(&*machines, tenant, pool, job, size, minted(spec, &mint).await?).await }
        };
        // A build that failed, or ran out of time, is the share's answer too; it starts no machine.
        let built = match built {
            Some(b) if !passed(&b) && !no_handoff(&b) => return Ok(if owner { b } else { not_run(b) }),
            other => other,
        };
        if let Some(split) = split {
            split.apply(!built.as_ref().is_some_and(no_handoff), &presence, [&mut run, &mut fallback]).await?;
        }
        let mut done = if built.as_ref().is_some_and(no_handoff) {
            own(fallback, pool).await?
        } else {
            if alive.has_changed().is_err() {
                return Err("the run ended before this share started".to_owned());
            }
            // No slot: nothing of a kept `target/` is any use to it, and the archive's would go over it.
            let done = own(run, None).await?;
            if no_handoff(&done) { own(fallback, pool).await? } else { done }
        };
        if owner {
            fold(&mut done, built.as_ref());
        }
        Ok(done)
    })
}

/// Settles the booking an earlier mek left of `build`, in a task of its own: a failure is logged (its text holds no URL
/// or token) and leaves `settled` false, so the next call tries again.
fn settle_earlier(machines: &Arc<dyn Machines>, tenant: &str, size: Size, build: &Spec, settled: &Arc<tokio::sync::Mutex<bool>>) {
    let (machines, tenant, build, settled) = (machines.clone(), tenant.to_owned(), build.clone(), settled.clone());
    tokio::spawn(async move {
        let mut done = settled.lock().await;
        if *done {
            return;
        }
        match machines.settle_earlier(tenant, size, &build).await {
            Ok(()) => *done = true,
            Err(error) => tracing::warn!(%error, "the booking of an earlier build was not settled; the next share tries again"),
        }
    });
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

/// The build's time and cost go to the share that started it. The time is in its check, unless that share's own machine
/// fails to start; the cost is in no check (#560). A build that was not run, as the archive was there, says so.
fn fold(done: &mut Done, built: Option<&Done>) {
    let Some(built) = built else {
        if let Some(report) = &mut done.report {
            report.summary = format!("{}\n\nThe archive of test binaries was in the store already: no build ran.", report.summary);
        }
        return;
    };
    let time = time_line(&built.timing, built.report.as_ref().map(|r| &r.phases));
    if let Some(report) = &mut done.report {
        report.summary = format!("{}\n\nThe archive of test binaries was built once for every share: {time}", report.summary);
    }
    done.cost = Cents(done.cost.0.saturating_add(built.cost.0));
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
            report: ending.map(|ending| Report {
                ending,
                exit: Some(0),
                summary: "test ran".to_owned(),
                phases: Phases::default(),
                parts: None,
                output_base: None,
                compared: true,
            }),
            log: b"log".to_vec(),
            dropped: 0,
            cost: Cents(cents),
            over: None,
            timing: Timing::default(),
        }
    }

    #[test]
    fn a_build_passed_only_on_files_it_compared() {
        let mut built = done(Some(Ending::Passed), 1);
        assert!(passed(&built) && !passed(&done(Some(Ending::Failed), 1)));
        built.report.as_mut().expect("a report").compared = false;
        assert!(!passed(&built));
    }

    /// Machines whose build waits to be released, and that count the jobs they were asked to run.
    struct Held {
        gate: Arc<tokio::sync::Notify>,
        runs: std::sync::Mutex<Vec<bool>>,
        /// The source token of each spec it was asked to run.
        tokens: std::sync::Mutex<Vec<String>>,
        /// Whether a share's run (not the build) ends as an archive that could not be fetched.
        no_archive: bool,
        /// How many times the earlier build was asked to be settled, and how many of the first asks fail.
        settles: std::sync::Mutex<u32>,
        settle_fails: std::sync::Mutex<u32>,
    }

    impl Held {
        fn new(no_archive: bool) -> Arc<Held> {
            Arc::new(Held {
                gate: Arc::new(tokio::sync::Notify::new()),
                runs: std::sync::Mutex::default(),
                tokens: std::sync::Mutex::default(),
                no_archive,
                settles: std::sync::Mutex::default(),
                settle_fails: std::sync::Mutex::default(),
            })
        }
    }

    /// Presence with a fixed answer, counting its questions.
    struct Says(Result<bool, String>, std::sync::Mutex<u32>);

    impl Presence for Says {
        fn present(&self, _url: String) -> BoxFuture<'static, Result<bool, String>> {
            let mut asked = self.1.lock().expect("lock");
            *asked = asked.saturating_add(1);
            std::future::ready(self.0.clone()).boxed()
        }
    }

    fn says(answer: Result<bool, String>) -> Arc<Says> {
        Arc::new(Says(answer, std::sync::Mutex::default()))
    }

    /// A mint that gives a token naming the fake time it was made at.
    fn mint_at(clock: &mek_core::clock::Fake) -> Mint {
        use mek_core::clock::Clock as _;
        let clock = clock.clone();
        Arc::new(move || std::future::ready(Ok(format!("minted-at-{}", clock.unix().as_secs()))).boxed())
    }

    fn plan(mint: Mint) -> Plan {
        Plan {
            key: "k".to_owned(),
            build: spec(true),
            run: spec(false),
            fallback: Spec { handoff: None, ..spec(false) },
            pool: None,
            head: "https://x/h".to_owned(),
            mint,
            split: None,
        }
    }

    fn token_of(spec: &Spec) -> String {
        let Source::Tarball { token, .. } = &spec.source;
        token.clone()
    }

    impl Machines for Held {
        fn settle_earlier(&self, _tenant: String, _size: Size, _spec: &Spec) -> BoxFuture<'static, Result<(), String>> {
            let mut asked = self.settles.lock().expect("lock");
            *asked = asked.saturating_add(1);
            let mut fails = self.settle_fails.lock().expect("lock");
            let answer = if *fails > 0 {
                *fails = fails.saturating_sub(1);
                Err("the store of bookings is down".to_owned())
            } else {
                Ok(())
            };
            std::future::ready(answer).boxed()
        }

        fn run(&self, _tenant: String, _pool: Option<Pool>, _job: String, _size: Size, spec: Spec) -> crate::Running {
            let build = spec.handoff.as_ref().is_some_and(|h| h.put.is_some());
            self.runs.lock().expect("lock").push(build);
            self.tokens.lock().expect("lock").push(token_of(&spec));
            let gate = self.gate.clone();
            let lost = self.no_archive && !build && spec.handoff.is_some();
            Box::pin(async move {
                if build {
                    gate.notified().await;
                }
                if lost {
                    let mut gone = done(Some(Ending::Broken), 1);
                    if let Some(r) = &mut gone.report {
                        r.summary = format!("{HANDOFF_FAILED}: no archive");
                    }
                    return Ok(gone);
                }
                Ok(done(Some(Ending::Passed), 1))
            })
        }
    }

    fn spec(put: bool) -> Spec {
        use mek_machines::job::{Handoff, Network};
        Spec {
            id: String::new(),
            function: "test".to_owned(),
            source: Source::Tarball { url: "https://x/t".to_owned(), token: "t".to_owned(), commit: "abc".to_owned() },
            workspace: String::new(),
            prepare: Vec::new(),
            fetch: mek_machines::fetch::Fetch::default(),
            git: false,
            tree: None,
            packages: None,
            round: 0,
            argv: Vec::new(),
            env: BTreeMap::new(),
            time_limit_secs: 60,
            overlay: Vec::new(),
            network: Network::None,
            handoff: Some(Handoff {
                split: None,
                record: None,
                key: "k".to_owned(),
                path: "a".to_owned(),
                root: None,
                get: (!put).then(|| "https://x/g".to_owned()),
                put: put.then(|| "https://x/p".to_owned()),
            }),
            parts: Vec::new(),
        }
    }

    /// A run that ends (a newer push supersedes it) while the build is on its machine starts no share's machine.
    #[tokio::test]
    async fn a_run_that_ended_starts_no_share_machine() {
        let held = Held::new(false);
        let machines: Arc<dyn Machines> = held.clone();
        let presence: Arc<dyn Presence> = says(Ok(false));
        let mut builds = Builds::default();
        let clock = mek_core::clock::Fake::default();
        let share =
            dispatch(&mut builds, &machines, &presence, "t".to_owned(), "j".to_owned(), Size::PERFORMANCE_8X, plan(mint_at(&clock)));
        tokio::task::yield_now().await;
        drop(builds);
        held.gate.notify_one();
        let ended = share.await.expect("the task ends");
        assert!(ended.is_err(), "{ended:?}");
        assert_eq!(*held.runs.lock().expect("lock"), [true], "only the build was started, no share");
    }

    /// #477: a build that outlasts the call's token. The share gets a token made when it starts, not the one the call
    /// had, which by then has expired.
    #[tokio::test]
    async fn a_share_after_a_long_build_gets_a_token_made_when_it_starts() {
        let held = Held::new(false);
        let machines: Arc<dyn Machines> = held.clone();
        let presence: Arc<dyn Presence> = says(Ok(false));
        let clock = mek_core::clock::Fake::default();
        let mut builds = Builds::default();
        let share =
            dispatch(&mut builds, &machines, &presence, "t".to_owned(), "j".to_owned(), Size::PERFORMANCE_8X, plan(mint_at(&clock)));
        let started = mek_core::clock::Clock::unix(&clock).as_secs();
        tokio::task::yield_now().await;
        clock.advance(std::time::Duration::from_mins(50));
        held.gate.notify_one();
        share.await.expect("the task ends").expect("the share ran");
        let tokens = held.tokens.lock().expect("lock").clone();
        assert_eq!(tokens[0], format!("minted-at-{started}"), "the build's token is from its start too");
        assert_eq!(tokens[1], format!("minted-at-{}", started + 50 * 60), "the share's token is from its own start: {tokens:?}");
    }

    /// The fallback, a machine that builds and runs, gets a new token too.
    #[tokio::test]
    async fn the_fallback_gets_a_token_made_when_it_starts() {
        let held = Held::new(true);
        let machines: Arc<dyn Machines> = held.clone();
        let presence: Arc<dyn Presence> = says(Ok(false));
        let clock = mek_core::clock::Fake::default();
        let mut builds = Builds::default();
        let share =
            dispatch(&mut builds, &machines, &presence, "t".to_owned(), "j".to_owned(), Size::PERFORMANCE_8X, plan(mint_at(&clock)));
        tokio::task::yield_now().await;
        held.gate.notify_one();
        share.await.expect("the task ends").expect("the fallback ran");
        let tokens = held.tokens.lock().expect("lock").clone();
        assert_eq!(tokens.len(), 3, "build, share, fallback: {tokens:?}");
        assert!(tokens[1].starts_with("minted-at-") && tokens[2].starts_with("minted-at-"), "{tokens:?}");
    }

    /// A share whose token can't be made is no green check: it ends with an error, and starts no machine.
    #[tokio::test]
    async fn a_share_with_no_token_starts_no_machine() {
        let held = Held::new(false);
        let machines: Arc<dyn Machines> = held.clone();
        let presence: Arc<dyn Presence> = says(Ok(true));
        let broken: Mint = Arc::new(|| std::future::ready(Err("asking for a token failed".to_owned())).boxed());
        let mut builds = Builds::default();
        let share = dispatch(&mut builds, &machines, &presence, "t".to_owned(), "j".to_owned(), Size::PERFORMANCE_8X, plan(broken));
        assert!(share.await.expect("the task ends").is_err());
        assert!(held.runs.lock().expect("lock").is_empty());
    }

    /// #478: after a restart the archive is in the store: no build, only the shares, and the share that asked says so.
    #[tokio::test]
    async fn an_archive_in_the_store_is_not_built_again() {
        let held = Held::new(false);
        let machines: Arc<dyn Machines> = held.clone();
        let probe = says(Ok(true));
        let presence: Arc<dyn Presence> = probe.clone();
        let clock = mek_core::clock::Fake::default();
        let mut builds = Builds::default();
        let mut shares = Vec::new();
        for job in ["a", "b"] {
            shares.push(dispatch(
                &mut builds,
                &machines,
                &presence,
                "t".to_owned(),
                job.to_owned(),
                Size::PERFORMANCE_8X,
                plan(mint_at(&clock)),
            ));
        }
        let mut summaries = Vec::new();
        for share in shares {
            let done = share.await.expect("the task ends").expect("the share ran");
            summaries.push(done.report.expect("a report").summary);
        }
        assert_eq!(*held.runs.lock().expect("lock"), [false, false], "no build, two shares");
        assert_eq!(*probe.1.lock().expect("lock"), 1, "the store is asked once for the key");
        assert_eq!(summaries.iter().filter(|s| s.contains("was in the store already")).count(), 1, "{summaries:?}");
    }

    /// An archive that is there but can't be fetched is no green share: the share runs as a call with no `archive`.
    #[tokio::test]
    async fn an_archive_that_is_gone_when_the_share_fetches_it_runs_the_fallback() {
        let held = Held::new(true);
        let machines: Arc<dyn Machines> = held.clone();
        let presence: Arc<dyn Presence> = says(Ok(true));
        let clock = mek_core::clock::Fake::default();
        let mut builds = Builds::default();
        let share =
            dispatch(&mut builds, &machines, &presence, "t".to_owned(), "j".to_owned(), Size::PERFORMANCE_8X, plan(mint_at(&clock)));
        let done = share.await.expect("the task ends").expect("the fallback ran");
        assert_eq!(done.report.map(|r| r.ending), Some(Ending::Passed));
        assert_eq!(held.runs.lock().expect("lock").len(), 2, "the share, then the fallback: no build");
    }

    /// #478: with the archive there, the earlier build's booking is settled, the shares do not wait for it, a failure
    /// to settle fails no share, and the next share tries again until it works; then nothing asks again.
    #[tokio::test]
    async fn an_earlier_build_is_settled_without_the_shares_waiting_and_again_after_a_failure() {
        let held = Held::new(false);
        *held.settle_fails.lock().expect("lock") = 1;
        let machines: Arc<dyn Machines> = held.clone();
        let presence: Arc<dyn Presence> = says(Ok(true));
        let clock = mek_core::clock::Fake::default();
        let mut builds = Builds::default();
        let asked = |n: u32| *held.settles.lock().expect("lock") == n;
        let mut run = |job: &str| {
            dispatch(&mut builds, &machines, &presence, "t".to_owned(), job.to_owned(), Size::PERFORMANCE_8X, plan(mint_at(&clock)))
        };
        let done = run("a").await.expect("the task ends").expect("a failure to settle fails no share");
        assert_eq!(done.report.map(|r| r.ending), Some(Ending::Passed));
        while !asked(1) {
            tokio::task::yield_now().await;
        }
        // The first ask failed: the next share asks again, and it works.
        run("b").await.expect("the task ends").expect("the share ran");
        while !asked(2) {
            tokio::task::yield_now().await;
        }
        // Settled: no share after that asks.
        run("c").await.expect("the task ends").expect("the share ran");
        tokio::task::yield_now().await;
        assert!(asked(2));
        assert_eq!(held.runs.lock().expect("lock").iter().filter(|build| **build).count(), 0, "no build ran");
    }

    /// #478: a build that runs has nothing earlier to settle.
    #[tokio::test]
    async fn a_build_that_ran_settles_nothing_earlier() {
        let held = Held::new(false);
        let machines: Arc<dyn Machines> = held.clone();
        let presence: Arc<dyn Presence> = says(Ok(false));
        let clock = mek_core::clock::Fake::default();
        let mut builds = Builds::default();
        let share =
            dispatch(&mut builds, &machines, &presence, "t".to_owned(), "a".to_owned(), Size::PERFORMANCE_8X, plan(mint_at(&clock)));
        held.gate.notify_one();
        share.await.expect("the task ends").expect("the share ran");
        assert_eq!(*held.settles.lock().expect("lock"), 0);
    }

    /// A store that can't say, or says no, is no archive: the build runs.
    #[tokio::test]
    async fn a_store_that_cannot_say_means_a_build() {
        for answer in [Ok(false), Err("the store answered 503".to_owned())] {
            let held = Held::new(false);
            let machines: Arc<dyn Machines> = held.clone();
            let presence: Arc<dyn Presence> = says(answer.clone());
            let clock = mek_core::clock::Fake::default();
            let mut builds = Builds::default();
            let share =
                dispatch(&mut builds, &machines, &presence, "t".to_owned(), "j".to_owned(), Size::PERFORMANCE_8X, plan(mint_at(&clock)));
            tokio::task::yield_now().await;
            held.gate.notify_one();
            share.await.expect("the task ends").expect("the share ran");
            assert_eq!(*held.runs.lock().expect("lock"), [true, false], "{answer:?}");
        }
    }

    /// Answers every request with `Ok(response)` or a failure that quotes the URL, and notes the method.
    struct Store(Option<(http::StatusCode, &'static str)>, std::sync::Mutex<Vec<http::Method>>);

    impl crate::api::Http for Store {
        fn send<'a>(
            &'a self,
            method: http::Method,
            url: &'a str,
            _headers: &'a [(http::HeaderName, http::HeaderValue)],
            _body: Option<bytes::Bytes>,
        ) -> BoxFuture<'a, Result<mek_client::Response, mek_client::Error>> {
            self.1.lock().expect("lock").push(method);
            let answer = match self.0 {
                Some((status, length)) => {
                    let mut headers = http::HeaderMap::new();
                    headers.insert(http::header::CONTENT_LENGTH, http::HeaderValue::from_static(length));
                    Ok(mek_client::Response { status, version: http::Version::HTTP_11, headers, body: bytes::Bytes::new() })
                }
                None => Err(mek_client::Error::Url(url.to_owned(), "refused".to_owned())),
            };
            std::future::ready(answer).boxed()
        }
    }

    #[tokio::test]
    async fn the_question_is_a_head_and_a_failure_of_it_quotes_no_url() {
        let ok = Arc::new(Store(Some((http::StatusCode::OK, "10")), std::sync::Mutex::default()));
        assert_eq!(HttpPresence(ok.clone()).present("https://s/o?X-Amz-Signature=secret".to_owned()).await, Ok(true));
        assert_eq!(*ok.1.lock().expect("lock"), [http::Method::HEAD]);
        let down = Arc::new(Store(None, std::sync::Mutex::default()));
        let error = HttpPresence(down).present("https://s/o?X-Amz-Signature=secret".to_owned()).await.expect_err("no answer");
        assert!(!error.contains("secret") && !error.contains("https"), "{error}");
    }

    #[test]
    fn only_a_whole_object_counts_as_there() {
        use http::StatusCode as S;
        assert_eq!(whole(S::OK, Some("1048576")), Ok(true));
        assert_eq!(whole(S::NOT_FOUND, None), Ok(false));
        assert_eq!(whole(S::OK, Some("0")), Ok(false), "empty");
        assert_eq!(whole(S::OK, None), Ok(false), "no length");
        assert_eq!(whole(S::OK, Some("x")), Ok(false));
        assert_eq!(whole(S::OK, Some(&(MAX_HANDOFF + 1).to_string())), Ok(false), "more than mek puts");
        assert!(whole(S::FORBIDDEN, Some("5")).is_err(), "a refusal is no answer");
        assert!(whole(S::INTERNAL_SERVER_ERROR, None).is_err());
        assert!(!format!("{:?}", whole(S::FORBIDDEN, None)).contains("http"), "no URL in an error");
    }

    #[test]
    fn shares_with_the_same_build_share_a_key_and_nothing_else_does() {
        let a = key(r#"{"n":2}"#, "abc", "", 1);
        assert_eq!(a, key(r#"{"n":2}"#, "abc", "", 1));
        assert_eq!(a.len(), 32);
        assert_ne!(a, key(r#"{"n":3}"#, "abc", "", 1));
        assert_ne!(a, key(r#"{"n":2}"#, "abe", "", 1), "another commit's archive is another object");
        assert_ne!(a, key(r#"{"n":2}"#, "abc", "sub", 1));
        assert_ne!(key("ab", "c", "", 1), key("a", "bc", "", 1), "parts are told apart, not only joined");
    }

    #[test]
    fn a_later_round_has_an_archive_of_its_own_and_the_first_keeps_its_key() {
        let of = |round| key("g", "abc", "", round);
        assert_eq!(of(1), of(0), "the first round's key is as before rounds, so a deploy finds the version before's archives");
        assert_ne!(of(1), of(2), "a re-run never finds the round before's archive");
        assert_ne!(of(2), of(3));
        assert_eq!(of(2), of(2));
    }

    /// What the store holds: the objects whose signed `HEAD` names them.
    struct Objects(std::sync::Mutex<Vec<String>>);

    impl Presence for Objects {
        fn present(&self, url: String) -> BoxFuture<'static, Result<bool, String>> {
            std::future::ready(Ok(self.0.lock().expect("lock").contains(&url))).boxed()
        }
    }

    fn plan_in(round: i32, mint: Mint) -> Plan {
        let key = key("g", "abc", "", round);
        Plan { key: key.clone(), head: format!("https://x/{key}"), ..plan(mint) }
    }

    /// A re-run builds its own archive though the round before's is in the store; a restart inside the re-run, with
    /// its own archive put, builds nothing; and a late share of the round before reads and answers for it only.
    #[tokio::test]
    async fn a_rerun_builds_its_own_archive_and_a_restart_inside_it_does_not() {
        let clock = mek_core::clock::Fake::default();
        let first = plan_in(1, mint_at(&clock));
        let store = Arc::new(Objects(std::sync::Mutex::new(vec![first.head.clone()])));
        let presence: Arc<dyn Presence> = store.clone();
        let held = Held::new(false);
        let machines: Arc<dyn Machines> = held.clone();
        let mut builds = Builds::default();
        // Round 2: the round before's archive is there, and is not taken: the build runs.
        let share =
            dispatch(&mut builds, &machines, &presence, "t".to_owned(), "a".to_owned(), Size::PERFORMANCE_8X, plan_in(2, mint_at(&clock)));
        held.gate.notify_one();
        share.await.expect("the task ends").expect("the share ran");
        assert_eq!(*held.runs.lock().expect("lock"), [true, false], "a build, then the share");
        // A late share of round 1 (the same Builds, as a run's shares are) has its own build: it never answers for round 2.
        let late = dispatch(
            &mut builds,
            &machines,
            &presence,
            "t".to_owned(),
            "late".to_owned(),
            Size::PERFORMANCE_8X,
            plan_in(1, mint_at(&clock)),
        );
        late.await.expect("the task ends").expect("the share ran");
        assert_eq!(*held.runs.lock().expect("lock"), [true, false, false], "round 1's archive is there: its share runs, no build");
        // The restart inside round 2, with its archive put: no build.
        store.0.lock().expect("lock").push(plan_in(2, mint_at(&clock)).head);
        let mut again = Builds::default();
        dispatch(&mut again, &machines, &presence, "t".to_owned(), "b".to_owned(), Size::PERFORMANCE_8X, plan_in(2, mint_at(&clock)))
            .await
            .expect("the task ends")
            .expect("the share ran");
        assert_eq!(*held.runs.lock().expect("lock"), [true, false, false, false], "only the share");
    }

    #[test]
    fn a_build_is_the_codes_answer_unless_it_got_none() {
        assert!(answered(&Ok(Some(done(Some(Ending::Passed), 1)))));
        assert!(answered(&Ok(None)), "an archive in the store is an answer");
        assert!(answered(&Ok(Some(done(Some(Ending::Failed), 1)))), "a build that doesn't compile fails every share, once");
        assert!(answered(&Ok(Some(done(Some(Ending::TimedOut), 1)))));
        assert!(!answered(&Ok(Some(done(Some(Ending::Broken), 1)))), "the machine's fault: the next share builds again");
        assert!(!answered(&Ok(Some(done(None, 1)))));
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
        fold(&mut share, Some(&done(Some(Ending::Passed), 70)));
        assert_eq!(share.cost, Cents(100));
        let summary = share.report.expect("a report").summary;
        assert!(summary.contains("built once for every share: Time: ") && !summary.contains('¢'), "{summary}");
    }
}
