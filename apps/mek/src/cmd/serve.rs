use crate::backend::DbArgs;
use crate::handover::{Gate, Place};
use crate::tlsargs::ServerTls;
use anyhow::Context as _;
use futures_util::StreamExt as _;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Address to listen on. Everything it serves is public.
    #[arg(long, env = "MEK_ADDR", default_value = "127.0.0.1:8080")]
    addr: String,
    /// Address for `/metrics` and `/readyz`, which show internals and ask for no secret: it must not
    /// be reachable from the internet. Unset: they aren't served.
    #[arg(long, env = "MEK_INTERNAL_ADDR")]
    internal_addr: Option<String>,
    /// Grace period for in-flight requests on shutdown.
    #[arg(long, value_parser = super::duration, default_value = "10s")]
    shutdown_timeout: Duration,
    /// Apply pending migrations before serving. Without a database it only warns.
    #[arg(long, env = "MEK_MIGRATE_ON_BOOT")]
    migrate: bool,
    /// Run background job workers in this process (Postgres-backed with --database-url), and take
    /// `mek jobs ping` on the internal address. Idle, they ask the database nothing
    /// (docs/hosting.md).
    #[arg(long, env = "MEK_JOBS")]
    jobs: bool,
    /// Serve the app's web build from this folder under `/app/` (app/README.md). Unset: `/app/` is a
    /// 404. Its surfaces show sample data until their operations are served.
    #[arg(long, env = "MEK_APP_DIR")]
    app_dir: Option<std::path::PathBuf>,
    #[command(flatten)]
    db: DbArgs,
    #[command(flatten)]
    tls: ServerTls,
}

/// The GitHub App's settings. Without them, or with wrong ones, mek serves the rest and says so.
fn github_settings() -> Option<mek_github::Settings> {
    match mek_github::Settings::from_env(|name| std::env::var(name).ok()) {
        Ok(None) => {
            tracing::warn!(
                "no GitHub App is set up, so mek checks no pull requests and /github/webhook is a 404: see docs/hosting.md, \"The first check\""
            );
            None
        }
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, "the GitHub App is off, and /github/webhook is a 404, until this is corrected");
            None
        }
    }
}

pub(crate) async fn run(a: Args) -> anyhow::Result<()> {
    let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::System);
    // A wrong secret costs the checks, not the server: Fly replaces the one machine in place, so a mek that
    // doesn't start is a mek that is gone (docs/hosting.md).
    let github = github_settings();
    // The repositories mek acts on are the ones that take strangers' requests.
    let served: Vec<String> = github.iter().flat_map(|s| s.repositories().iter().map(ToString::to_string)).collect();
    let tls = a.tls.config(&[mek_tls::ALPN_H2, mek_tls::ALPN_HTTP11])?;

    // A hosted service is deployed before its database exists, and has to pass its health check then.
    if a.db.database_url.is_none() {
        tracing::warn!("DATABASE_URL is not set: running without a database");
    } else if a.migrate {
        let applied = crate::backend::migrator(&a.db, false)?.up_all().await?;
        tracing::info!(?applied, "migrations applied");
    }
    let metrics = Arc::new(mek_telemetry::metrics::Metrics::new("mek", env!("CARGO_PKG_VERSION")));
    // Without its own path mek can't parse within a limit: the empty one starts nothing, and those jobs say so.
    mek_github::parser::use_program(std::env::current_exe().unwrap_or_default(), metrics.clone());
    // Closed while another mek still holds (docs/hosting.md, "Handover"): what acts on shared state waits on it.
    let (open, gate) = Gate::closed();
    // Says when this mek stops acting on machines, before it releases.
    let (machines_stop, machines_stopping) = tokio::sync::watch::channel(false);
    let stoppable = |machines: Arc<dyn mek_github::Machines>| -> Arc<dyn mek_github::Machines> {
        Arc::new(mek_github::Stoppable::new(machines, machines_stopping.clone()))
    };
    // One store for the worker that writes the runs and the routes that read them.
    let logs = log_storage(&clock);
    let runs = crate::backend::run_store(&a.db)?.map(|runs| match &logs {
        Some(logs) => Arc::new(mek_github::logs::LoggedRuns::new(runs, logs.clone())) as Arc<dyn mek_runs::Store>,
        None => runs,
    });
    // One settings store for the worker that reads `trust` and the routes that write it.
    let settings_store = crate::backend::settings_store(&a.db)?;
    let tokens = api_tokens();
    // One trust store for the receiver that records an installation's first owner and the routes that read it.
    let people_stores =
        if github.is_some() || tokens.is_some() { Some(crate::backend::people_stores(&a.db, clock.clone())?) } else { None };
    // The writes of a signed-in admin go in it too.
    let actions = people_stores.as_ref().map(|stores| stores.2.clone());
    // One store for the worker that fetches the mirrors and the routes that read them: it knows which are current.
    let git_dir = std::env::var_os("MEK_GIT_DIR").filter(|dir| !dir.is_empty()).map(std::path::PathBuf::from);
    let git = git_dir.clone().map(mek_git::Store::new);
    let mirrors = mirror_remote(git.as_ref(), &a.db, &clock)?;
    let (github, github_worker) = match github {
        Some(settings) => {
            let repositories: Vec<String> = settings.repositories().iter().map(ToString::to_string).collect();
            tracing::info!(?repositories, "GitHub App: taking deliveries at /github/webhook");
            if !settings.checks() {
                tracing::warn!("MEK_CHECKS=off: no pull request, merge group or push to main gets a check, and no red main is bisected");
            }
            let (mut receiver, mut worker) = github_worker(settings, &a.db, runs.clone(), settings_store.clone(), &clock, metrics.clone())?;
            if let Some(address) = a.app_dir.as_ref().and_then(|_| public_url()) {
                worker = worker.with_app(&address);
            }
            // The git mirrors (#51): on the machine's disk in production (fly.toml), off without the variable.
            if let (Some(store), Some(dir)) = (&git, &git_dir) {
                tracing::info!(dir = %dir.display(), "git mirrors: fetched on each push");
                receiver = receiver.with_mirrors(store.watch().clone());
                worker = worker.with_mirror(store.clone());
            }
            if let Some(remote) = &mirrors {
                worker = worker.with_mirror_remote(remote.clone());
            }
            // Whoever installs the App is the tenant's first owner (docs/platform.md).
            let receiver = match &people_stores {
                Some((trust, _, _)) => receiver.with_founding(trust.clone(), mek_client::TokioSleeper),
                None => receiver,
            };
            (Some(receiver), Some(worker))
        }
        None => (None, None),
    };
    let jobs = if a.jobs { Some(jobs(&a.db, &clock, &metrics)?) } else { None };
    let daemon_token = std::env::var("MEK_DAEMON_TOKEN").ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let provenance = if daemon_token.is_some() { provenance(&a.db)?.map(Arc::new) } else { None };
    // The pipeline's `provenance()` reads the log the intake writes.
    let github_worker = match (github_worker, &provenance) {
        (Some(worker), Some(log)) => Some(worker.with_provenance(log.clone())),
        (worker, _) => worker,
    };
    let daemon = if let Some(token) = daemon_token {
        let store = crate::backend::unpushed_store(&a.db)?;
        tracing::info!("daemon intake on /daemon/*, authorized by MEK_DAEMON_TOKEN");
        Some(mek_server::Daemon::new(mek_server::DaemonToken::new(token), store, clock.clone()))
    } else {
        tracing::info!("MEK_DAEMON_TOKEN is not set: the daemon routes are off, and answer 404");
        None
    };
    let (mut muztazh, through_muztazh) = muztazh(|name| std::env::var(name).ok()).unzip();
    let github_worker = match (github_worker, through_muztazh) {
        (Some(worker), Some(repositories)) => Some(worker.with_muztazh(repositories)),
        (worker, _) => worker,
    };
    let machine_jobs = match std::env::var("MEK_MACHINE_SECRET").ok().map(|v| v.trim().to_owned()) {
        Some(secret) if secret.len() >= 32 => {
            tracing::info!("machine job routes on /machine/jobs/*, tokens signed with MEK_MACHINE_SECRET");
            let board = mek_server::machine_jobs::Board::new(secret.into_bytes());
            Some(Arc::new(match muztazh.take() {
                Some(muztazh) => board.with_muztazh(muztazh),
                None => board,
            }))
        }
        Some(_) => {
            tracing::warn!("MEK_MACHINE_SECRET is shorter than 32 characters: the machine job routes are off, and answer 404");
            None
        }
        None => {
            tracing::info!("MEK_MACHINE_SECRET is not set: the machine job routes are off, and answer 404");
            None
        }
    };
    // The logs of its jobs, for the next mek as this one stops, and from the one before as it starts to act.
    let job_logs = machine_jobs.clone().zip(crate::backend::job_logs(&a.db)?);
    let boxes = boxes_env();
    // One store for the dispatcher that books and the routes that read and set the limits.
    let bookings = crate::backend::bookings_store(&a.db)?;
    // What the machines do once this mek holds: book the volumes, then make Fly match the plan.
    let mut machines_start: Option<MachinesStart> = None;
    let github_worker = match (github_worker, &machine_jobs) {
        (Some(worker), Some(board)) => match machines(bookings.clone(), board.clone(), &clock, &boxes).await? {
            Some((machines, start)) => {
                machines_start = Some(start);
                Some(worker.with_machines(stoppable(machines)))
            }
            None => Some(worker),
        },
        (worker, _) => worker,
    };
    let runners = runners(&clock);
    // `test({ on: "mac" })` on the tenants' own runners, through the same job routes.
    let github_worker = match (github_worker, &machine_jobs, &runners, machine_url()) {
        (Some(worker), Some(board), Some(runners), Some(server)) => {
            let ids: Arc<dyn mek_core::idgen::IdGen> = Arc::new(mek_core::idgen::Random::default());
            let dispatcher = mek_machines::RunnerDispatcher::new(runners.clone(), board.clone(), ids, &server);
            tracing::info!(server, "runners for pipelines' test({{ on: \"mac\" }})");
            Some(worker.with_machines_on("mac", stoppable(Arc::new(Arc::new(dispatcher)))))
        }
        (worker, _, _, _) => worker,
    };
    let github_worker = github_worker.map(|worker| match mek_machines::store::Bucket::from_env(|name| std::env::var(name).ok()) {
        Ok(bucket) => {
            tracing::info!(?bucket, "bazel()'s fetch phase keeps its cache in this bucket");
            let worker = match mek_github::nagz_cache::NagzCache::over_https(bucket.clone(), clock.clone()) {
                Ok(cache) => worker.with_nagz_cache(cache),
                Err(error) => {
                    tracing::warn!(%error, "no client for the bucket: what nagz() found is kept until mek stops");
                    worker
                }
            };
            let worker = worker.with_fetch_cache(bucket);
            let worker = match std::env::var("MEK_CRATE_CACHE").ok().map(|list| mek_github::crate_cache::parse(&list)) {
                Some(Ok(repositories)) => {
                    tracing::info!(?repositories, "what cargo downloads is kept there too, for these repositories");
                    worker.with_crate_cache(repositories)
                }
                Some(Err(why)) => {
                    tracing::warn!(why, "MEK_CRATE_CACHE isn't read: each machine downloads its crates");
                    worker
                }
                None => worker,
            };
            match std::env::var("MEK_BUILT_DEPS_TRIAL").ok().map(|list| mek_github::crate_cache::parse(&list)) {
                Some(Ok(repositories)) => {
                    tracing::info!(?repositories, "main's compiled dependencies are kept there and tried, for these repositories");
                    worker.with_built_deps_trial(repositories)
                }
                Some(Err(why)) => {
                    tracing::warn!(why, "MEK_BUILT_DEPS_TRIAL isn't read: no compiled dependencies are kept or tried");
                    worker
                }
                None => worker,
            }
        }
        Err(variable) => {
            tracing::info!(variable, "no fetch cache bucket: bazel() jobs download everything every time");
            worker
        }
    });
    let github_worker = github_worker.map(|worker| {
        // Each tenant's `grotz` setting names its app and `MEK_GROTZ_ROOT` makes its key; `GROTZ_APP` and
        // `GROTZ_KEY` serve the repositories whose tenant has none. Only variable names are logged.
        let grotz = mek_machines::grotz::Grotz::from_env(|name| std::env::var(name).ok())
            .with_apps(Arc::new(mek_github::grotz::SettingsApps::new(settings_store.clone())));
        for variable in grotz.unusable() {
            tracing::info!(variable, "grotz: not set or malformed, what needs it is left off");
        }
        if grotz.is_on() {
            tracing::info!(?grotz, "bazel() jobs use grotz as their remote cache over Fly's private network");
            worker.with_grotz(grotz)
        } else {
            tracing::info!("no grotz: bazel() jobs build without a remote cache");
            worker
        }
    });
    // Box runs (#277): the repositories `MEK_BOXES` names, on the worker's machines, followed on the job board.
    let boxes = match (&github_worker, &machine_jobs, daemon.is_some(), boxes.is_empty()) {
        (Some(worker), Some(board), true, false) => {
            let made = worker.boxes(boxes.clone());
            if made.is_none() {
                tracing::info!("MEK_BOXES is set but there are no machines: the box routes are off");
            } else {
                tracing::info!(repositories = ?boxes.keys().collect::<Vec<_>>(), "box runs on /api/v1/box/*, authorized by MEK_DAEMON_TOKEN");
            }
            let kept = crate::backend::box_runs(&a.db)?;
            made.map(|made| {
                let gate = gate.clone();
                let api = box_api(made, board.clone(), settings_store.clone(), &clock).held_until(Arc::new(move || gate.is_open()));
                let api = match &logs {
                    Some(logs) => api.with_logs(logs.clone()),
                    None => api,
                };
                Arc::new(match kept {
                    Some(kept) => api.with_runs(kept, clock.clone()),
                    None => api,
                })
            })
        }
        (_, _, _, false) => {
            tracing::info!("MEK_BOXES is set but the GitHub App, MEK_MACHINE_SECRET or MEK_DAEMON_TOKEN isn't: the box routes are off");
            None
        }
        _ => None,
    };
    let settings = tokens.as_ref().map(|tokens| mek_server::settings::SettingsApi::new(tokens.clone(), settings_store.clone()));
    let limits = tokens.as_ref().map(|tokens| mek_server::limits::LimitsApi::new(tokens.clone(), bookings.clone()));
    // A level granted over the routes is bound to the GitHub account that has the login then.
    let accounts_on_github = github.as_ref().map(mek_github::Receiver::accounts);
    let people = match (&tokens, people_stores) {
        (Some(tokens), Some((trust, vouches, actions))) => {
            tracing::info!(
                "the trust ladder and vouches on /api/owners/*/people and /api/repos/*/statements, authorized by MEK_API_TOKENS"
            );
            let api = mek_server::people::PeopleApi::new(tokens.clone(), trust, vouches, actions)
                .for_repositories(&served)
                .with_settings(settings_store.clone());
            Some(match accounts_on_github {
                Some(accounts) => api.with_accounts(accounts),
                None => api,
            })
        }
        _ => None,
    };
    let requests = tokens.as_ref().map(|tokens| requests_api(tokens, &a.db, &served, &clock)).transpose()?;
    // One store: what the app keeps for an account, `mek session` reads.
    let windows = crate::backend::sessions_store(&a.db)?;
    let sessions = tokens.as_ref().map(|tokens| mek_server::sessions::SessionsApi::new(tokens.clone(), windows.clone()));
    let agents = match &tokens {
        Some(tokens) => Some(
            mek_server::agent_api::AgentsApi::new(tokens.clone(), crate::backend::agents_store(&a.db)?, clock.clone())
                .for_repositories(&served),
        ),
        None => None,
    };
    let access = access(&clock);
    let accounts = accounts(&a.db, &clock, access.is_some())?.map(|api| api.with_sessions(windows));
    let act = act(access.is_some(), &clock, actions)?;
    let signers = local_signers();
    let local = signers.as_ref().and_then(|signers| local_intake(signers.clone(), daemon.is_some(), runs.as_ref()));
    let local = local.map(|local| {
        let trust = mek_github::trust::SettingsTrust::new(settings_store.clone());
        local.with_settings(Arc::new(trust), mek_github::packages::SettingsPackages::new(settings_store.clone()))
    });
    let signers: Option<Vec<[u8; 32]>> = signers.map(|signers| signers.into_iter().map(|signer| signer.key).collect());
    let local_answers = runs.clone();
    let runs_page = runs.clone();
    let checks = match (&tokens, runs) {
        (Some(tokens), Some(runs)) => {
            tracing::info!(
                agent_tokens_with_checks_read = tokens.checks_readers(),
                "GitHub's check-runs and status on /repos/*, authorized by MEK_API_TOKENS"
            );
            Some(mek_server::checks::ChecksApi::new(tokens.clone(), runs))
        }
        (Some(_), None) => {
            tracing::info!("no run store without DATABASE_URL: the check-runs and status routes answer 501");
            None
        }
        (None, _) => None,
    };
    let git_http = git_http(git.as_ref(), &served, tokens.as_ref(), &clock);
    // The app reads the mirrors of the repositories mek acts on, and no other's.
    let code = git.filter(|_| !served.is_empty()).map(|store| Arc::new(mek_server::code_api::CodeApi::new(store, &served, clock.clone())));
    let state = mek_server::AppState::new(mek_server::Config {
        access,
        clock: clock.clone(),
        probes: crate::backend::probes(&a.db)?,
        // A suspended Neon compute takes a moment to wake.
        probe_timeout: Duration::from_secs(10),
        github,
        metrics: metrics.clone(),
        jobs: jobs.as_ref().map(|(client, _)| client.clone()),
        daemon,
        local,
        provenance: provenance.clone(),
        settings,
        limits,
        bookings: Some(bookings),
        people,
        requests,
        agents,
        sessions,
        checks,
        runs: runs_page,
        code,
        git: git_http,
        issues: Some(Arc::new(mek_server::issues_api::IssuesApi::new(crate::backend::issue_store(&a.db)?))),
        act,
        accounts,
        app: a.app_dir.clone(),
        machine_jobs,
        runners,
        boxes: boxes.clone(),
        ..Default::default()
    });
    // Once, at boot: the health check never asks the database, so a wrong URL has to fail here.
    if let Some(bad) = state.probe_all().await.into_iter().find(|p| !p.healthy) {
        anyhow::bail!("{} is not answering: {}", bad.name, bad.err.unwrap_or_default());
    }

    let app = mek_server::router(state.clone());
    let listener = bind(&a.addr).await?;
    let internal = match &a.internal_addr {
        Some(addr) => Some(bind(addr).await?),
        None => None,
    };

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    // Whether it has been told to stop, for what asks rather than waits.
    let signaled = stop_rx.clone();
    let signaled_boxes = stop_rx.clone();
    let stopped = move || {
        let mut rx = stop_rx.clone();
        async move {
            let _ = rx.wait_for(|s| *s).await;
        }
    };
    let worker = jobs.map(|(_, runner)| {
        let (gate, stop) = (gate.clone(), stopped());
        tokio::spawn(async move {
            if gate.opened().await {
                runner.run(stop).await;
            }
        })
    });
    let internal = match internal {
        Some(listener) => {
            tracing::info!("metrics and readiness at http://{}", listener.local_addr()?);
            Some(tokio::spawn(serve_internal(listener, state.clone(), stopped())))
        }
        None => None,
    };

    // Stopped after the listener, so that what the last requests queued is still done.
    let (github_stop, github_stopped) = tokio::sync::oneshot::channel::<()>();
    let (book, warm) = machines_start.map(|start| (start.book, start.warm)).unzip();
    let github_worker = github_worker.map(|w| {
        let (gate, signaled) = (gate.clone(), signaled);
        tokio::spawn(async move {
            // Told to stop while it waited, or as its turn came: it starts nothing, and takes over no run.
            if !gate.opened().await || *signaled.borrow() {
                return;
            }
            // After the mek before has stopped taking answers, and before this one takes its runs over.
            let w = if only_listed_signers(local_answers.as_deref(), signers.as_deref()).await { w } else { w.without_trust() };
            let looks = w.run(async {
                let _ = github_stopped.await;
            });
            let machines = async {
                if let Some(warm) = warm {
                    warm.await;
                }
                std::future::pending::<()>().await;
            };
            // The machines' reconcile and prewarm end with the worker, so nothing of them is left once it is done.
            tokio::select! {
                () = looks => {}
                () = machines => {}
            }
        })
    });
    // The box runs the mek before left go on here as soon as this one may act: their machines and followers wait.
    if let Some(boxes) = boxes.clone() {
        let (gate, signaled) = (gate.clone(), signaled_boxes);
        tokio::spawn(async move {
            if gate.opened().await && !*signaled.borrow() {
                boxes.resume().await;
            }
        });
    }
    // The mirrors are filled from object storage before this mek takes over, while the one before still serves:
    // what is written is the local disk and, for a stored index that is no use, its removal from the repository's row.
    let warm_mirrors = mirrors.filter(|_| !served.is_empty()).map(|remote| (remote, served.clone()));
    let place = Arc::new(Place::new(crate::backend::holder(&a.db)?, std::env::var("FLY_MACHINE_ID").ok()));
    // Fly stops the mek before as soon as this one is healthy. So while another holds, this one isn't before its mirrors
    // are filled: nobody would act until they are. With no other mek, deliveries have nowhere else to go.
    state.set_warming(warm_mirrors.is_some() && place.another_holds().await);
    let warming = state.clone();
    let taking = tokio::spawn({
        let (place, stop, warm_stop, job_logs) = (place.clone(), stopped(), stopped(), job_logs.clone());
        async move {
            if let Some((remote, repositories)) = warm_mirrors {
                fill_mirrors(remote, repositories, warm_stop).await;
            }
            warming.set_warming(false);
            // Before anything acts: the mek before has stopped appending by now, and no job is booked before the
            // volumes are.
            let before = async {
                if let Some(provenance) = &provenance {
                    provenance.forget().await;
                }
                if let Some((board, logs)) = &job_logs {
                    take_job_logs(board, logs.as_ref()).await;
                }
                if let Some(book) = book {
                    book.await;
                }
            };
            place.take(open, stop, before).await
        }
    });

    let scheme = if tls.is_some() { "https" } else { "http" };
    tracing::info!(
        addr = %listener.local_addr()?,
        postgres = a.db.database_url.is_some(),
        jobs = a.jobs,
        "listening on {scheme}://{} (h1 + h2{})",
        listener.local_addr()?,
        if tls.is_some() { "" } else { "c" }
    );
    let draining = state.clone();
    let shutdown = async move {
        mek_server::shutdown_signal().await;
        tracing::info!("shutdown requested; failing readiness and draining");
        draining.set_shutting_down();
        let _ = stop_tx.send(true);
    };
    let opts = mek_server::ServeOptions { tls, shutdown_timeout: a.shutdown_timeout, ..Default::default() };
    mek_server::serve(listener, app, opts, shutdown).await?;
    // Nothing new reaches the routes, and the board takes nothing more from a connection that is left, so the logs are
    // whole: the next mek goes on with them. The worker still stores the answers of the jobs that have reported.
    if let Some((board, _)) = &job_logs {
        board.close();
    }
    // Told to stop, so it waits for no one; where it was taking over, the logs it took are on the board after this.
    let held = taking.await.unwrap_or(false);
    let box_logs = async {
        if let Some(boxes) = &boxes
            && tokio::time::timeout(HAND_OVER_LIMIT, boxes.hand_over()).await.is_err()
        {
            tracing::warn!("the box runs' logs aren't all handed over: the next mek goes on without them");
        }
    };
    let logs = async {
        let Some((board, logs)) = job_logs.as_ref().filter(|_| held) else { return };
        match tokio::time::timeout(HAND_OVER_LIMIT, mek_machines::handover::hand_over(board, logs.as_ref())).await {
            Ok(Ok(jobs)) => tracing::info!(jobs, "handover: the logs of the jobs that go on are kept for the next mek"),
            Ok(Err(error)) => tracing::warn!(%error, "handover: not every job's log is kept: the next mek has only what comes after"),
            Err(_) => tracing::warn!("handover: keeping the jobs' logs took too long: the next mek has only what comes after"),
        }
    };
    tokio::join!(logs, box_logs);
    let _ = github_stop.send(());
    if let Some(mut w) = github_worker
        && tokio::time::timeout(a.shutdown_timeout, &mut w).await.is_err()
    {
        tracing::warn!(waiting = state.github_waiting(), "stopping with pull requests not looked at");
        w.abort();
        let _ = w.await;
    }
    // A job's task outlives the worker: it stops writing here.
    let _ = machines_stop.send(true);
    if let Some(w) = worker {
        let _ = w.await;
    }
    // Last, once nothing of this mek acts: the next one starts.
    if held {
        place.release().await;
    }
    if let Some(i) = internal {
        let _ = i.await;
    }
    Ok(())
}

/// The longest mek takes, as it stops, to keep the logs of its jobs and box runs for the next one: fly.toml's
/// `kill_timeout` is what everything shares.
const HAND_OVER_LIMIT: Duration = Duration::from_secs(3);

/// The longest a mek that takes over waits for the logs the one before kept: its jobs' machines wait for it.
const TAKE_LOGS_LIMIT: Duration = Duration::from_secs(5);

/// Takes over the logs of the jobs that go on, before their runs are resumed. Without them the jobs still go on.
async fn take_job_logs(board: &mek_server::machine_jobs::Board, logs: &dyn mek_machines::handover::JobLogs) {
    match tokio::time::timeout(TAKE_LOGS_LIMIT, mek_machines::handover::take_over(board, logs)).await {
        Ok(Ok(jobs)) => tracing::info!(jobs, "handover: took over the logs of the jobs that go on"),
        Ok(Err(error)) => tracing::warn!(%error, "handover: the jobs' logs so far can't be read: they are lost"),
        Err(_) => tracing::warn!("handover: reading the jobs' logs so far took too long: they are lost"),
    }
}

/// The longest a boot waits for the mirrors to fill from object storage before it is healthy and takes over anyway. With
/// Fly's check every 15 s it has to stay well below fly.toml's `wait_timeout`, or the deploy fails.
const WARM_LIMIT: Duration = Duration::from_secs(75);

/// Where logs are kept (docs/hosting.md, "Logs"): the fetch cache's bucket, when its variables are there. Otherwise
/// `None`, and mek's log names what is missing: Postgres then keeps them.
fn log_storage(clock: &mek_core::clock::SharedClock) -> Option<Arc<mek_github::logs::Logs>> {
    let bucket = match mek_client::s3::Bucket::from_env(|name| std::env::var(name).ok()) {
        Ok(bucket) => bucket,
        Err(variable) => {
            tracing::info!(variable, "no bucket for logs: the database keeps them");
            return None;
        }
    };
    match mek_github::logs::Logs::over_https(bucket, clock.clone()) {
        Ok(logs) => {
            tracing::info!(prefix = mek_github::logs::PREFIX, "logs are kept in the fetch cache's bucket for 7 days");
            Some(Arc::new(logs))
        }
        Err(error) => {
            tracing::warn!(%error, "no client for the logs' bucket: the database keeps them");
            None
        }
    }
}

/// The mirrors in object storage, when `MEK_GIT_DIR`, `DATABASE_URL` and the bucket's variables are there
/// (docs/hosting.md). Otherwise `None`, and the log names what is missing.
fn mirror_remote(
    store: Option<&mek_git::Store>,
    db: &DbArgs,
    clock: &mek_core::clock::SharedClock,
) -> anyhow::Result<Option<Arc<mek_git::remote::Remote>>> {
    let Some(store) = store else { return Ok(None) };
    let bucket = match mek_git::remote::bucket_from_env(|name| std::env::var(name).ok()) {
        Ok(bucket) => bucket,
        Err(variable) => {
            tracing::info!(variable, "the git mirrors are kept on this disk only: not set or malformed");
            return Ok(None);
        }
    };
    let Some(manifest) = crate::backend::git_manifest(db)? else {
        tracing::info!(variable = "DATABASE_URL", "the git mirrors are kept on this disk only: not set");
        return Ok(None);
    };
    tracing::info!(?bucket, "the git mirrors are kept in this bucket too");
    let http = Arc::new(mek_git::remote::http_client()?);
    Ok(Some(Arc::new(mek_git::remote::Remote::new(store.clone(), bucket, http, manifest, clock.clone()))))
}

/// How many mirrors are filled at once. Downloads gain from it; indexes are built one at a time (mek-git).
const FILLS: usize = 4;

/// Fills each repository's mirror from object storage, [`FILLS`] at once and the largest first, for at most
/// [`WARM_LIMIT`]. What is still going on then goes on: the mirror job of that repository waits for it.
async fn fill_mirrors(remote: Arc<mek_git::remote::Remote>, repositories: Vec<String>, stop: impl Future<Output = ()>) {
    let filling = tokio::spawn(async move {
        let names: Vec<mek_git::Name> = repositories.iter().filter_map(|r| mek_git::Name::parse(r)).collect();
        let sizes = names.into_iter().map(|name| {
            let remote = remote.clone();
            async move { (remote.stored_bytes(&name).await, name) }
        });
        let mut sized: Vec<_> = futures_util::stream::iter(sizes).buffered(FILLS).collect().await;
        // The longest one begun last would be what everything waits for.
        sized.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
        let fills = sized.into_iter().map(|(_, name)| {
            let remote = remote.clone();
            async move { drop(remote.begin(&name).await) }
        });
        futures_util::stream::iter(fills).buffer_unordered(FILLS).collect::<()>().await;
    });
    tokio::select! {
        filled = tokio::time::timeout(WARM_LIMIT, filling) => {
            if filled.is_err() {
                tracing::warn!(limit_s = WARM_LIMIT.as_secs(), "the mirrors are still filling: taking over without waiting");
            }
        }
        () = stop => {}
    }
}

/// The App's receiver and worker, with the database's stores when there is one, and the process
/// metrics for the push-to-verdict timing.
fn github_worker(
    settings: mek_github::Settings,
    db: &DbArgs,
    runs: Option<Arc<dyn mek_runs::Store>>,
    settings_store: Arc<dyn mek_settings::store::Store>,
    clock: &mek_core::clock::SharedClock,
    metrics: std::sync::Arc<mek_telemetry::metrics::Metrics>,
) -> anyhow::Result<(mek_github::Receiver, mek_github::Worker<mek_client::TokioSleeper>)> {
    let http = Arc::new(mek_github::http_client()?);
    let (receiver, mut worker) = mek_github::start(settings, http, clock.clone(), mek_client::TokioSleeper);
    if let Some(runs) = runs {
        worker = worker.with_runs(runs);
    }
    if let Some(main_runs) = crate::backend::main_run_store(db)? {
        worker = worker.with_main_runs(main_runs);
    }
    if let Some(posted) = crate::backend::posted_store(db)? {
        worker = worker.with_posted(posted);
    }
    if let Some(firsts) = crate::backend::firsts_store(db)? {
        worker = worker.with_firsts(firsts);
    }
    worker = worker.with_metrics(metrics);
    // The `trust` setting decides whether a change takes answers from the owner's machine (mek#46).
    worker = worker.with_trust(Arc::new(mek_github::trust::SettingsTrust::new(settings_store.clone())));
    // The `packages` setting says which of mek's system packages a repository's jobs see (#164).
    worker = worker.with_packages(mek_github::packages::SettingsPackages::new(settings_store));
    Ok((receiver, worker))
}

/// What the machines do once this mek holds, and not while another does.
struct MachinesStart {
    /// Writes the volumes' monthly cost: before anything is booked.
    book: mek_core::cache::BoxFut<'static, ()>,
    /// Makes the slots match the plan and prewarms the spares: beside the worker, as Fly may be slow.
    warm: mek_core::cache::BoxFut<'static, ()>,
}

/// Machines on Fly for a pipeline's machine functions, when `MEK_MACHINE_APP`, `MEK_FLY_API_TOKEN` and
/// `MEK_MACHINE_IMAGE` are set (docs/machines.md). Who may spend what is in `bookings` alone: a tenant with no limit
/// there gets no machine. Each limit's warm slots' volumes (`MEK_MACHINE_SLOTS`) are booked as a monthly cost: from the
/// plan at once, then from the volumes on Fly once the reconcile at start has made them match the plan. Without one of them, the boot
/// log names it and pipelines' machine functions answer "no machine".
async fn machines(
    bookings: Arc<dyn mek_machines::Bookings>,
    board: Arc<mek_machines::board::Board>,
    clock: &mek_core::clock::SharedClock,
    boxes: &std::collections::BTreeMap<String, u32>,
) -> anyhow::Result<Option<(Arc<dyn mek_github::Machines>, MachinesStart)>> {
    let var = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let (Some(app), Some(token), Some(image)) = (var("MEK_MACHINE_APP"), var("MEK_FLY_API_TOKEN"), var("MEK_MACHINE_IMAGE")) else {
        let missing: Vec<&str> =
            ["MEK_MACHINE_APP", "MEK_FLY_API_TOKEN", "MEK_MACHINE_IMAGE"].into_iter().filter(|name| var(name).is_none()).collect();
        tracing::info!(?missing, "no machines: a pipeline's test() answers \"no machine\"");
        return Ok(None);
    };
    let Some(server) = machine_url() else {
        tracing::warn!("no machines: none of MEK_MACHINE_URL, FLY_APP_NAME or MEK_PUBLIC_URL says where machines reach mek");
        return Ok(None);
    };
    let (plans, slots_read) = match var("MEK_MACHINE_SLOTS").map(|s| mek_machines::slots::parse(&s)) {
        None => (std::collections::BTreeMap::new(), true),
        Some(Ok(plans)) => (plans, true),
        Some(Err(why)) => {
            tracing::warn!(why, "MEK_MACHINE_SLOTS isn't read: no warm slots");
            (std::collections::BTreeMap::new(), false)
        }
    };
    // Each box is a slot of its own, keyed `box:<owner>/<name>`, and its owner's box limit pays for it (`box:<owner>`).
    let mut plans = plans;
    plans.extend(mek_machines::slots::box_plans(boxes));
    let destroys = reconcile_destroys(var("MEK_MACHINE_SLOTS").as_deref(), var("MEK_BOXES").as_deref());
    let (plans, gb_max, reconcile) = volume_cap(plans, var("MEK_MACHINE_VOLUME_GB_MAX"), slots_read && destroys);
    // Read only: nothing is written until this mek holds (docs/hosting.md, "Handover").
    match bookings.budgets().await.map(|budgets| budgets.len()) {
        Ok(0) => tracing::warn!("no tenant has a monthly limit: no machine starts until one is set (docs/hosting.md)"),
        Ok(tenants) => tracing::info!(tenants, "monthly limits read from the database"),
        Err(error) => {
            tracing::error!(%error, "no machines: couldn't read the monthly limits");
            return Ok(None);
        }
    }
    // The machine image's own ENTRYPOINT (ci/machine/Dockerfile), named again: a wrong image then fails
    // at once instead of serving until the job's limit, as the server's image did on 2026-12-19.
    let entrypoint = ["/usr/local/bin/mek", "job", "--dir", "/work"].map(str::to_owned).to_vec();
    let region = var("MEK_MACHINE_REGION").unwrap_or_else(|| "iad".to_owned());
    let template = mek_machines::Template { image, region, entrypoint, cmd: Vec::new() };
    // Stopped machines with the image on their host, for jobs with no slot: no 20 s pull on a fresh host.
    let spares = match var("MEK_MACHINE_SPARES").map(|s| s.trim().parse::<u8>()) {
        None => 0,
        Some(Ok(n)) => n,
        Some(Err(_)) => {
            tracing::warn!("MEK_MACHINE_SPARES isn't a number from 0 to 255: no spare machines");
            0
        }
    };
    let http = mek_client::HttpClient::new(mek_client::ClientOptions {
        timeout: std::time::Duration::from_secs(30),
        max_body: Some(mek_machines::fly::MAX_BODY),
        ..mek_client::ClientOptions::default()
    })?;
    let provider = mek_machines::FlyProvider::new(http, clock.clone(), &app, &token, template)
        .map_err(|e| anyhow::anyhow!("MEK_MACHINE_APP or MEK_FLY_API_TOKEN: {e}"))?
        .with_slots(Arc::new(mek_machines::slots::Slots::new(plans.clone())))
        .with_spares(spares)
        .with_volume_cap(gb_max)
        .with_seats(board.clone(), &server);
    let ids: Arc<dyn mek_core::idgen::IdGen> = Arc::new(mek_core::idgen::Random::default());
    let dispatcher = mek_machines::dispatch::Dispatcher::new(provider, bookings.clone(), board, clock.clone(), ids, &server);
    let slotted: Vec<&String> = plans.keys().collect();
    tracing::info!(app, server, ?slotted, spares, "machines on Fly for pipelines' test()");
    let dispatcher = Arc::new(dispatcher);
    let warming = dispatcher.clone();
    // A tenant's warm slots cost their volumes every month, run or not: booked from the plan until the volumes on Fly
    // are read.
    let book = {
        let (bookings, plans) = (bookings.clone(), plans.clone());
        Box::pin(async move {
            if let Err(error) = book_volumes(bookings.as_ref(), |tenant| mek_machines::slots::monthly(&plans, tenant)).await {
                tracing::error!(%error, "couldn't book the warm slots' volumes: they stay booked as the mek before left them");
            }
        })
    };
    let warm = Box::pin(async move {
        if !reconcile {
            tracing::warn!("the warm slots' volumes on Fly aren't reconciled with the plan: none is destroyed, they are only booked");
        }
        reconcile_slots(warming.provider(), bookings.as_ref(), &plans, reconcile).await;
        if spares > 0 {
            let (warmed, failed) = warming.provider().prewarm().await;
            for (spare, error) in failed {
                tracing::warn!(spare, %error, "couldn't prewarm a spare machine");
            }
            tracing::info!(warmed, "spare machines prewarmed");
        }
    });
    Ok(Some((Arc::new(dispatcher), MachinesStart { book, warm })))
}

/// Whether the reconcile at start may destroy anything: only when `MEK_MACHINE_SLOTS` (`slots`) and `MEK_BOXES` (`boxes`)
/// are both set and each reads as at least one repository; else nothing is destroyed and the log names the variable. An
/// unset, empty or `","` plan is never "keep nothing": a lost secret, a `fly secrets unset` or a second deployment on
/// the same machine app would otherwise destroy every slot and box. To drop every slot, destroy them on Fly by hand.
fn reconcile_destroys(slots: Option<&str>, boxes: Option<&str>) -> bool {
    match reconcile_reads(slots, boxes) {
        Ok(()) => true,
        Err(variable) => {
            tracing::warn!(
                variable,
                "the reconcile at start is off: the variable is unset, empty, names no repository or doesn't read, so no slot or box is destroyed"
            );
            false
        }
    }
}

/// [`reconcile_destroys`]'s answer, or the variable that keeps it off.
fn reconcile_reads(slots: Option<&str>, boxes: Option<&str>) -> Result<(), &'static str> {
    let named = |plans: Result<usize, String>| plans.is_ok_and(|n| n > 0);
    if !slots.is_some_and(|s| named(mek_machines::slots::parse(s).map(|p| p.len()))) {
        return Err("MEK_MACHINE_SLOTS");
    }
    if !boxes.is_some_and(|s| named(mek_machines::slots::parse_boxes(s).map(|b| b.len()))) {
        return Err("MEK_BOXES");
    }
    Ok(())
}

/// The plans within `MEK_MACHINE_VOLUME_GB_MAX` (`gb_max`), the cap, and whether the slots on Fly may be reconciled with
/// them (`read`: the plans' variables read). A cap that doesn't read, or plans over it, leave no warm slots, the
/// variable named in the log, and nothing reconciled: a slot is never destroyed for a plan mek refused.
fn volume_cap(
    plans: std::collections::BTreeMap<String, mek_machines::slots::Plan>,
    gb_max: Option<String>,
    read: bool,
) -> (std::collections::BTreeMap<String, mek_machines::slots::Plan>, Option<u64>, bool) {
    let gb_max = match gb_max.map(|s| mek_machines::slots::parse_gb_max(&s)) {
        None => {
            tracing::info!("MEK_MACHINE_VOLUME_GB_MAX is not set: no cap on the GB of the warm slots' volumes");
            None
        }
        Some(Ok(max)) => Some(max),
        Some(Err(why)) => {
            tracing::warn!(why, "MEK_MACHINE_VOLUME_GB_MAX isn't read: no warm slots");
            return (std::collections::BTreeMap::new(), None, false);
        }
    };
    match mek_machines::slots::within(&plans, gb_max) {
        Ok(()) => (plans, gb_max, read),
        Err(why) => {
            tracing::warn!(why, "MEK_MACHINE_SLOTS and MEK_BOXES pass MEK_MACHINE_VOLUME_GB_MAX: no warm slots");
            (std::collections::BTreeMap::new(), gb_max, false)
        }
    }
}

/// Books what each tenant with a limit pays every month for its volumes, as `monthly` says.
async fn book_volumes(
    bookings: &dyn mek_machines::Bookings,
    monthly: impl Fn(&str) -> mek_machines::Cents,
) -> Result<usize, mek_machines::BookingError> {
    let budgets = bookings.budgets().await?;
    for (tenant, _) in &budgets {
        bookings.set_server(tenant, monthly(tenant)).await?;
    }
    Ok(budgets.len())
}

/// Makes the slots on Fly match `plans` ([`mek_machines::FlyProvider::reconcile`]) when `destroys`, else only lists them,
/// then books the slot volumes of each tenant with a limit ([`mek_machines::slots::monthly_held`]): each planned slot at the plan's
/// size or its size on Fly, the larger, and what else of the tenant's is on Fly, at $0.15 a GB a month.
async fn reconcile_slots<H: mek_machines::fly::Http>(
    provider: &mek_machines::FlyProvider<H>,
    bookings: &dyn mek_machines::Bookings,
    plans: &std::collections::BTreeMap<String, mek_machines::slots::Plan>,
    destroys: bool,
) {
    let done = if destroys { provider.reconcile().await } else { provider.slot_volumes().await };
    let done = match done {
        Ok(done) => done,
        Err(error) => {
            tracing::warn!(%error, "couldn't reconcile the warm slots with their plan: their volumes are booked from the plan");
            return;
        }
    };
    for (slot, why) in &done.kept {
        tracing::info!(slot, why, "a slot that doesn't match the plan is kept until the next start");
    }
    for (slot, error) in &done.failed {
        tracing::warn!(slot, %error, "couldn't reconcile a slot; the next start tries again");
    }
    let gb: u64 = done.left.iter().map(|(_, gb)| u64::from(*gb)).fold(0, u64::saturating_add);
    tracing::info!(destroys, machines = done.machines.len(), volumes = done.volumes.len(), gb, "warm slots' volumes on Fly read");
    for (volume, gb) in mek_machines::slots::unowned(plans, &done.left) {
        tracing::warn!(volume, gb, "a slot volume no plan owns is on Fly and in no budget");
    }
    if let Err(error) = book_volumes(bookings, |tenant| mek_machines::slots::monthly_held(plans, &done.left, tenant)).await {
        tracing::error!(%error, "couldn't book the volumes on Fly: they stay booked from the plan");
    }
}

/// The runner, and the client the internal route adds jobs with. They share the store, so a job
/// added through the route wakes the runner in memory.
fn jobs(
    db: &DbArgs,
    clock: &mek_core::clock::SharedClock,
    metrics: &mek_telemetry::metrics::Metrics,
) -> anyhow::Result<(mek_jobs::Client, mek_jobs::Runner)> {
    let store = crate::backend::job_store(db, clock.clone())?;
    let job_metrics = metrics.with_registry(mek_jobs::JobMetrics::register);
    let client = mek_jobs::Client::new(store.clone(), clock.clone()).with_metrics(job_metrics.clone());
    Ok((client, super::jobs::runner(store, clock.clone()).metrics(job_metrics)))
}

async fn bind(addr: &str) -> anyhow::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(addr).await.with_context(|| format!("listening on {addr}"))
}

/// Serves metrics and probes beside the public listener until `stopped` resolves.
async fn serve_internal(listener: tokio::net::TcpListener, state: mek_server::AppState, stopped: impl Future<Output = ()>) {
    let opts = mek_server::ServeOptions { shutdown_timeout: Duration::from_secs(1), ..Default::default() };
    if let Err(e) = mek_server::serve(listener, mek_server::internal_router(state), opts, stopped).await {
        tracing::error!(error = %e, "the internal listener stopped");
    }
}

/// What asks muztazh for jobs' tokens, and the repositories whose crates come through it: `MEK_MUZTAZH_SECRET` and
/// `MEK_MUZTAZH_REPOSITORIES`, both needed.
fn muztazh(get: impl Fn(&str) -> Option<String>) -> Option<(mek_machines::muztazh::Muztazh, std::collections::BTreeSet<String>)> {
    use mek_machines::muztazh::{Muztazh, SECRET_ENV, URL};
    let off = |variable: &str| {
        tracing::info!(variable, "no crates through muztazh: not set or malformed");
        None
    };
    let Some(repositories) = get("MEK_MUZTAZH_REPOSITORIES").and_then(|list| mek_github::crate_cache::parse(&list).ok()) else {
        return off("MEK_MUZTAZH_REPOSITORIES");
    };
    let Some(muztazh) = get(SECRET_ENV).and_then(|secret| Muztazh::new(URL, secret.trim())) else { return off(SECRET_ENV) };
    tracing::info!(?repositories, "the crates of these repositories' jobs come through muztazh, on clean machines");
    Some((muztazh, repositories))
}

/// The provenance intake, when `MEK_PROVENANCE_KEY` holds the log's key (base64 PKCS#8 Ed25519, as
/// `mek hook keygen` writes it). Without it, or with a malformed one, the routes are off and the log
/// says which variable. `MEK_PROVENANCE_NOTARIES` (comma-separated hex public keys) names the notaries
/// whose proofs count; none by default, so nothing is proven (docs/verification/provenance.md).
/// `MEK_API_TOKENS`, for the settings routes and GitHub's check routes, when it is set and reads. A
/// malformed one leaves them off and says why, by the entry's place, never its text: a wrong secret
/// costs the routes, not the server.
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// Where people reach mek, for a check's link, mailed links and passkeys: `MEK_PUBLIC_URL`, else the Fly app's own address.
fn public_url() -> Option<String> {
    public_url_from(env_var)
}

fn public_url_from(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    var("MEK_PUBLIC_URL").or_else(|| var("FLY_APP_NAME").map(|app| format!("https://{app}.fly.dev")))
}

/// The box API, with developers' sign-in when `MEK_GITHUB_CLIENT_ID` (the App's client id, public) is set: their
/// tokens are signed under `MEK_MACHINE_SECRET`, which the box routes already need.
fn box_api(
    boxes: mek_github::boxes::Boxes,
    board: Arc<mek_machines::board::Board>,
    settings: Arc<dyn mek_settings::store::Store>,
    clock: &mek_core::clock::SharedClock,
) -> mek_server::boxes::BoxApi {
    let api = mek_server::boxes::BoxApi::new(boxes, board).with_settings(settings);
    let secret = std::env::var("MEK_MACHINE_SECRET").ok().map(|v| v.trim().to_owned()).filter(|v| v.len() >= 32);
    let client_id = std::env::var("MEK_GITHUB_CLIENT_ID").ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    if let (Some(secret), Some(client_id)) = (secret, client_id) {
        tracing::info!("developers sign in for boxes with GitHub's device flow (MEK_GITHUB_CLIENT_ID)");
        api.with_sign_in(secret.into_bytes(), client_id, clock.clone())
    } else {
        tracing::info!("MEK_GITHUB_CLIENT_ID is not set: only MEK_DAEMON_TOKEN runs boxes");
        api
    }
}

/// `MEK_BOXES` (`owner/name=gb`, comma-separated): the repositories with a box. Empty when unset or unread, and the
/// boot log says why.
fn boxes_env() -> std::collections::BTreeMap<String, u32> {
    match env_var("MEK_BOXES").map(|s| mek_machines::slots::parse_boxes(&s)) {
        None => std::collections::BTreeMap::new(),
        Some(Ok(boxes)) => boxes,
        Some(Err(why)) => {
            tracing::warn!(why, "MEK_BOXES isn't read: no boxes");
            std::collections::BTreeMap::new()
        }
    }
}

/// Where machines and runners reach mek: `MEK_MACHINE_URL`, else the Fly app's own address, else
/// `MEK_PUBLIC_URL`. Not the public address first: that one sits behind Cloudflare Access, which answers a
/// job's spec, log and report with a 302 to its sign-in page (2026-12-19, every runner call from 12:26 UTC).
fn machine_url() -> Option<String> {
    machine_url_from(env_var)
}

fn machine_url_from(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    var("MEK_MACHINE_URL").or_else(|| var("FLY_APP_NAME").map(|app| format!("https://{app}.fly.dev"))).or_else(|| var("MEK_PUBLIC_URL"))
}

/// The runners on people's own computers (`/runner/claim`, #231): `MEK_RUNNER_SECRET` signs their tokens,
/// `MEK_RUNNERS` names each and its tenant (`name=tenant,...`). Off unless both are set and well formed.
fn runners(clock: &mek_core::clock::SharedClock) -> Option<Arc<mek_server::runners::Runners>> {
    let secret = std::env::var("MEK_RUNNER_SECRET").ok().map(|v| v.trim().to_owned());
    let registry = std::env::var("MEK_RUNNERS").ok();
    match (secret, registry) {
        (Some(secret), Some(registry)) if secret.len() >= 32 => match mek_machines::runner::parse_registry(&registry) {
            Ok(registry) if !registry.is_empty() => {
                let names: Vec<&str> = registry.iter().map(|(n, _)| n.as_str()).collect();
                tracing::info!(runners = ?names, "runner claims on /runner/claim, tokens signed with MEK_RUNNER_SECRET");
                Some(Arc::new(mek_server::runners::Runners::new(secret.into_bytes(), registry, clock.clone())))
            }
            Ok(_) => {
                tracing::info!("MEK_RUNNERS names no runner: the runner route is off, and answers 404");
                None
            }
            Err(e) => {
                tracing::warn!(error = e, "MEK_RUNNERS is malformed: the runner route is off, and answers 404");
                None
            }
        },
        (Some(_), Some(_)) => {
            tracing::warn!("MEK_RUNNER_SECRET is shorter than 32 characters: the runner route is off, and answers 404");
            None
        }
        _ => {
            tracing::info!("MEK_RUNNER_SECRET or MEK_RUNNERS is not set: the runner route is off, and answers 404");
            None
        }
    }
}

/// `git clone` and `git fetch` of the repositories mek acts on, and no other's.
fn git_http(
    git: Option<&mek_git::Store>,
    served: &[String],
    tokens: Option<&Arc<mek_server::settings::ApiTokens>>,
    clock: &mek_core::clock::SharedClock,
) -> Option<Arc<mek_server::git_http::GitHttp>> {
    let (Some(store), Some(tokens), false) = (git, tokens, served.is_empty()) else {
        tracing::info!("git clone and git fetch are off: they need MEK_GIT_DIR, MEK_GITHUB_REPOSITORIES and MEK_API_TOKENS");
        return None;
    };
    tracing::info!(repositories = ?served, "git clone and git fetch of the mirrors on /*/*.git, authorized by MEK_API_TOKENS");
    Some(Arc::new(mek_server::git_http::GitHttp::new(store.clone(), served, tokens.clone(), clock.clone())))
}

fn api_tokens() -> Option<Arc<mek_server::settings::ApiTokens>> {
    let Some(text) = std::env::var("MEK_API_TOKENS").ok().filter(|v| !v.trim().is_empty()) else {
        tracing::info!(
            "MEK_API_TOKENS is not set: the routes it authorizes (settings, trust ladder and vouches, requests, sessions, checks) are off"
        );
        return None;
    };
    match mek_server::settings::ApiTokens::parse(&text) {
        Ok(tokens) => {
            tracing::info!(
                "the routes under /api/owners/*, /api/repos/* and /api/sessions, and GitHub's check routes, are authorized by MEK_API_TOKENS"
            );
            Some(Arc::new(tokens))
        }
        Err(error) => {
            tracing::error!(%error, "the routes MEK_API_TOKENS authorizes (settings, trust ladder and vouches, requests, sessions, checks) are off until this is corrected");
            None
        }
    }
}

/// People's accounts, off by default (docs/accounts.md): `MEK_ACCOUNTS=on` serves them to admins signed in
/// through Cloudflare Access, and to nobody without Access; `open` serves them to anyone. Any other value
/// leaves them off and says so.
fn accounts(
    db: &crate::backend::DbArgs,
    clock: &mek_core::clock::SharedClock,
    has_access: bool,
) -> anyhow::Result<Option<mek_server::accounts::AccountsApi>> {
    let open = match std::env::var("MEK_ACCOUNTS").ok().as_deref().map(str::trim) {
        None | Some("") => {
            tracing::info!("MEK_ACCOUNTS is not set: sign-up and sign-in are off, and /api/account* answers 404");
            return Ok(None);
        }
        Some("on") if has_access => false,
        Some("on") => {
            tracing::warn!("MEK_ACCOUNTS=on needs Cloudflare Access (MEK_ACCESS_TEAM): sign-up and sign-in are off, and answer 404");
            return Ok(None);
        }
        Some("open") => true,
        Some(_) => {
            tracing::warn!("MEK_ACCOUNTS is neither `on`, `open` nor empty: sign-up and sign-in are off");
            return Ok(None);
        }
    };
    let mut accounts = mek_accounts::Accounts::new(crate::backend::accounts_store(db)?, clock.clone(), mek_accounts::Policy::default())
        .map_err(|e| anyhow::anyhow!("accounts: {e}"))?;
    // Seals authenticator apps' secrets. Without it, or with a malformed one, two-factor can't be turned
    // on, and an account that has it can't finish signing in, until it is corrected.
    match std::env::var("MEK_ACCOUNTS_KEY").ok().filter(|v| !v.trim().is_empty()) {
        None => tracing::warn!("MEK_ACCOUNTS_KEY is not set: two-factor is off"),
        Some(text) => match mek_accounts::seal::SealKey::from_base64(&text) {
            Ok(key) => accounts = accounts.with_seal(key),
            Err(error) => tracing::error!(%error, "MEK_ACCOUNTS_KEY doesn't read: two-factor is off"),
        },
    }
    // A new password is checked against known breaches, by the first 5 hex digits of its SHA-1.
    if std::env::var("MEK_BREACH_CHECK").is_ok_and(|v| v.trim() == "off") {
        tracing::warn!("MEK_BREACH_CHECK=off: new passwords aren't checked against known breaches");
    } else {
        match mek_server::breach::PwnedPasswords::new() {
            Ok(breaches) => accounts = accounts.with_breaches(Arc::new(breaches)),
            Err(error) => tracing::error!(%error, "Have I Been Pwned's client: new passwords aren't checked against known breaches"),
        }
    }
    // Mailed links lead to mek's public address, and passkeys are bound to its host.
    let public = public_url().map(|u| u.trim_end_matches('/').to_owned()).filter(|u| u.starts_with("https://"));
    accounts = with_mail(accounts, public.as_deref());
    // Passkeys are bound to mek's host: without it they are off.
    if let Some(rp) = public.as_deref().and_then(mek_accounts::webauthn::RelyingParty::from_url) {
        accounts = accounts.with_relying_party(rp);
    } else {
        tracing::warn!("MEK_PUBLIC_URL is not an https:// host: passkeys are off");
    }
    let mut api = mek_server::accounts::AccountsApi::new(Arc::new(accounts));
    if open {
        tracing::info!("sign-up and sign-in on /api/account* for anyone, with MEK_ACCOUNTS=open");
        api = api.open();
    } else {
        tracing::info!("sign-up and sign-in on /api/account* only for an admin signed in through Cloudflare Access");
    }
    // Fly's proxy names the client in `X-Forwarded-For`, as for strangers' requests.
    Ok(Some(if std::env::var_os("FLY_APP_NAME").is_some() { api.behind_proxy() } else { api }))
}

/// Mail to people through Cloudflare Email, with `MEK_MAIL_ACCOUNT_ID`, `MEK_MAIL_TOKEN` and
/// `MEK_MAIL_FROM`, and links to [`public_url`]. Without them no mail is sent: no address can be
/// verified and no password reset, and the log says which is missing.
fn with_mail(accounts: mek_accounts::Accounts, public: Option<&str>) -> mek_accounts::Accounts {
    let settings = match mek_server::mail::Settings::from_env(|name| std::env::var(name).ok()) {
        Ok(Some(settings)) => settings,
        Ok(None) => {
            tracing::warn!("MEK_MAIL_ACCOUNT_ID, MEK_MAIL_TOKEN and MEK_MAIL_FROM are not set: mek mails no one");
            return accounts;
        }
        Err(name) => {
            tracing::error!("{name} is missing or doesn't read: mek mails no one");
            return accounts;
        }
    };
    let Some(public) = public else {
        tracing::error!("MEK_PUBLIC_URL is not an https:// address: mek mails no one, since its links would lead nowhere");
        return accounts;
    };
    match mek_server::mail::Cloudflare::new(&settings) {
        Ok(cloudflare) => {
            tracing::info!(links = %public, "mail to people through Cloudflare Email");
            accounts.with_mail(Arc::new(cloudflare), public)
        }
        Err(error) => {
            tracing::error!(%error, "Cloudflare Email's client: mek mails no one");
            accounts
        }
    }
}

/// The keys whose check receipts count, from `MEK_LOCAL_SIGNERS`, or `None` when it doesn't read ([`read_signers`]).
fn local_signers() -> Option<Vec<mek_server::local::Signer>> {
    let signers = read_signers(std::env::var_os("MEK_LOCAL_SIGNERS").as_deref());
    if signers.is_none() {
        tracing::error!(
            "MEK_LOCAL_SIGNERS is not a list of name=key entries with 64-digit hex keys and no name or key twice: /daemon/local/* is off and answers 404, and no local answer counts, until it is corrected or removed"
        );
    }
    signers
}

/// `name=key` entries, Ed25519 public keys in hex, separated by commas: the owner's and their agents'. Empty only
/// without the variable, since that revokes every stored answer for good: a value that isn't UTF-8 or names no key, an
/// empty one too, is as unreadable as a malformed one.
fn read_signers(value: Option<&std::ffi::OsStr>) -> Option<Vec<mek_server::local::Signer>> {
    let Some(value) = value else { return Some(Vec::new()) };
    mek_server::local::LocalIntake::parse_signers(value.to_str()?).filter(|signers| !signers.is_empty())
}

/// `POST /daemon/local/*`: answers from the owner's machine, as reseetz check receipts signed by one of `signers`. It
/// needs the daemon's token and a run store; without either, or without a signer, the route stays off and answers 404.
fn local_intake(
    signers: Vec<mek_server::local::Signer>,
    daemon: bool,
    runs: Option<&Arc<dyn mek_runs::Store>>,
) -> Option<mek_server::local::LocalIntake> {
    if signers.is_empty() {
        tracing::info!("MEK_LOCAL_SIGNERS is not set: no answer from the owner's machine counts, and /daemon/local/* answers 404");
        return None;
    }
    let (true, Some(runs)) = (daemon, runs) else {
        tracing::warn!("MEK_LOCAL_SIGNERS needs MEK_DAEMON_TOKEN and DATABASE_URL: /daemon/local/* is off, and answers 404");
        return None;
    };
    tracing::info!(signers = signers.len(), "answers from the owner's machine on /daemon/local/*, signed by MEK_LOCAL_SIGNERS");
    Some(mek_server::local::LocalIntake::new(signers, runs.clone()))
}

/// Revokes the stored local answers of every key that `signers` doesn't list (mek#432), and says whether those left may
/// count: not when the list doesn't read, which revokes nothing, for a typing error shouldn't; nor when the store fails.
async fn only_listed_signers(runs: Option<&dyn mek_runs::Store>, signers: Option<&[[u8; 32]]>) -> bool {
    let Some(signers) = signers else { return false };
    let Some(runs) = runs else { return true };
    match runs.revoke_signers(signers).await {
        Ok(ended) => {
            if !ended.is_empty() {
                tracing::warn!(runs = ?ended, "these runs ended with an answer from a key that MEK_LOCAL_SIGNERS no longer lists");
            }
            true
        }
        Err(error) => {
            tracing::error!(%error, "couldn't revoke the answers of removed keys: no local answer counts until mek starts again");
            false
        }
    }
}

fn provenance(db: &crate::backend::DbArgs) -> anyhow::Result<Option<mek_server::provenance::Provenance>> {
    use base64::Engine as _;
    let Some(text) = std::env::var("MEK_PROVENANCE_KEY").ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()) else {
        tracing::info!("MEK_PROVENANCE_KEY is not set: the provenance routes are off, and answer 404");
        return Ok(None);
    };
    let origin = std::env::var("MEK_PROVENANCE_ORIGIN").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| "mek".to_owned());
    let mut notaries = Vec::new();
    for part in std::env::var("MEK_PROVENANCE_NOTARIES").unwrap_or_default().split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let Some(key) = mek_provenance::key::PublicKey::parse(part) else {
            tracing::warn!("MEK_PROVENANCE_NOTARIES has an entry that isn't a hex Ed25519 public key: the provenance routes are off");
            return Ok(None);
        };
        notaries.push(key);
    }
    let config = base64::engine::general_purpose::STANDARD
        .decode(text)
        .ok()
        .and_then(|pkcs8| mek_server::provenance::LogConfig::new(origin, pkcs8, notaries));
    let Some(config) = config else {
        tracing::warn!("MEK_PROVENANCE_KEY isn't a base64 Ed25519 PKCS#8 key: the provenance routes are off");
        return Ok(None);
    };
    tracing::info!(key = %config.public(), "provenance intake on /daemon/provenance/*");
    Ok(Some(mek_server::provenance::Provenance::new(config, crate::backend::provenance_records(db)?)))
}

/// Signing admins in to GitHub, to act there as themselves (docs/access.md, "Acting as yourself"): a second GitHub
/// App's `MEK_GITHUB_ACTIONS_CLIENT_ID` and `MEK_GITHUB_ACTIONS_CLIENT_SECRET`, with Cloudflare Access and an
/// `https://` public address. Without any of them the routes don't exist, and the log says which is missing.
fn act(
    has_access: bool,
    clock: &mek_core::clock::SharedClock,
    actions: Option<Arc<dyn mek_settings::action::Store>>,
) -> anyhow::Result<Option<Arc<mek_server::act::ActApi>>> {
    const ID: &str = "MEK_GITHUB_ACTIONS_CLIENT_ID";
    const SECRET: &str = "MEK_GITHUB_ACTIONS_CLIENT_SECRET";
    let (id, secret) = match (env_var(ID), env_var(SECRET)) {
        (Some(id), Some(secret)) => (id, secret),
        (None, None) => {
            tracing::info!("{ID} and {SECRET} are not set: signing in to GitHub is off, and /auth/github/* answers 404");
            return Ok(None);
        }
        (id, _) => {
            let missing = if id.is_none() { ID } else { SECRET };
            tracing::warn!(variable = missing, "signing in to GitHub is off: its other variable is set and this one isn't");
            return Ok(None);
        }
    };
    if !has_access {
        tracing::warn!("{ID} needs Cloudflare Access (MEK_ACCESS_TEAM): signing in to GitHub is off");
        return Ok(None);
    }
    let api = env_var("MEK_GITHUB_API").unwrap_or_else(|| mek_github::person::API.to_owned());
    let person = mek_github::person::Person::new(Arc::new(mek_github::http_client()?), &api, id, secret.clone());
    let act = public_url().and_then(|public| mek_server::act::ActApi::new(person, &secret, &public, clock.clone()));
    let Some(act) = act else {
        tracing::warn!("signing in to GitHub is off: MEK_PUBLIC_URL is not https://host, or {ID} is not a client id");
        return Ok(None);
    };
    tracing::info!(callback = %act.callback(), "admins sign in to GitHub at /auth/github/start");
    let act = match actions {
        Some(actions) => act.with_actions(actions),
        None => act,
    };
    Ok(Some(Arc::new(act)))
}

/// Cloudflare Access in front of the pages, when `MEK_ACCESS_TEAM`, `MEK_ACCESS_AUD` and
/// `MEK_ADMIN_EMAILS` are set. Missing or malformed, the pages stay as public as they were and the log
/// names the variable: a refusal to start would take mek down (docs/access.md).
fn access(clock: &mek_core::clock::SharedClock) -> Option<Arc<mek_server::access::Access>> {
    let settings = match mek_server::access::Settings::from_env(|name| std::env::var(name).ok()) {
        Ok(Some(settings)) => settings,
        Ok(None) => {
            tracing::info!("MEK_ACCESS_TEAM is not set: /, /app/ are public and /admin/ is off");
            return None;
        }
        Err(variable) => {
            tracing::warn!(
                variable,
                "Cloudflare Access is off: a variable is missing or malformed; /, /app/ are public and /admin/ is off"
            );
            return None;
        }
    };
    let source = match mek_server::access::CertsUrl::new(&settings.team) {
        Ok(source) => source,
        Err(error) => {
            tracing::warn!(%error, "Cloudflare Access is off: no HTTP client for its keys");
            return None;
        }
    };
    tracing::info!(team = %settings.team, admins = settings.admins.len(), "/, /app/ and /admin/ only for an admin signed in through Cloudflare Access");
    Some(Arc::new(mek_server::access::Access::new(settings, Box::new(source), clock.clone())))
}

/// Strangers' requests, for the repositories of `served`.
fn requests_api(
    tokens: &Arc<mek_server::settings::ApiTokens>,
    db: &crate::backend::DbArgs,
    served: &[String],
    clock: &mek_core::clock::SharedClock,
) -> anyhow::Result<mek_server::requests::RequestsApi> {
    tracing::info!(
        repositories = ?served,
        "strangers' requests on /api/repos/*/requests, kept for these repositories of MEK_GITHUB_REPOSITORIES whose tenant MEK_API_TOKENS names"
    );
    let api = mek_server::requests::RequestsApi::new(tokens.clone(), crate::backend::requests_store(db, clock.clone())?, clock.clone())
        .for_repositories(served)
        .take_back_for(take_back_ms(std::env::var("MEK_REQUEST_UNDO_DAYS").ok().as_deref()))
        .removal_waits(removal_wait_ms(std::env::var("MEK_REQUEST_REMOVAL_WAIT_HOURS").ok().as_deref()));
    // On Fly, its proxy appends the client's address and then the app's IP to `X-Forwarded-For`;
    // elsewhere nothing vouches for that header, so the connection's address is the client.
    Ok(if std::env::var_os("FLY_APP_NAME").is_some() { api.behind_proxy() } else { api })
}

/// How long a removal of a request's text waits: `MEK_REQUEST_REMOVAL_WAIT_HOURS`, or a day.
fn removal_wait_ms(hours: Option<&str>) -> u64 {
    mek_server::requests::removal_wait_ms(hours).unwrap_or_else(|| {
        tracing::error!("MEK_REQUEST_REMOVAL_WAIT_HOURS isn't 1 to 720 whole hours: a removal of a request waits 24 hours");
        mek_server::requests::REMOVAL_WAIT_MS
    })
}

/// How long who deleted strangers' requests can take it back: `MEK_REQUEST_UNDO_DAYS`, 1 to 365 whole days, or 7 days
/// without it or with a malformed one.
fn take_back_ms(days: Option<&str>) -> u64 {
    let Some(days) = days.map(str::trim).filter(|d| !d.is_empty()) else { return mek_server::requests::TAKE_BACK_MS };
    if let Ok(n @ 1..=365) = days.parse::<u64>() {
        return n * 24 * 60 * 60 * 1000;
    }
    tracing::error!("MEK_REQUEST_UNDO_DAYS isn't 1 to 365 whole days: a deleted request can be taken back for 7 days");
    mek_server::requests::TAKE_BACK_MS
}

#[cfg(test)]
mod take_back_tests {
    use super::take_back_ms;

    #[test]
    fn a_deleted_request_can_be_taken_back_for_as_long_as_set() {
        const DAY: u64 = 24 * 60 * 60 * 1000;
        for (set, days) in
            [(None, 7), (Some(""), 7), (Some(" 1 "), 1), (Some("365"), 365), (Some("0"), 7), (Some("366"), 7), (Some("x"), 7)]
        {
            assert_eq!(take_back_ms(set), days * DAY, "{set:?}");
        }
    }
}

#[cfg(test)]
mod url_tests {
    use super::{machine_url_from, public_url_from};

    fn vars(set: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| set.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_owned())
    }

    #[test]
    fn machines_reach_the_fly_address_not_the_public_one_behind_access() {
        let on_fly = vars(&[("MEK_PUBLIC_URL", "https://mekkee.com"), ("FLY_APP_NAME", "mek")]);
        assert_eq!(machine_url_from(&on_fly).as_deref(), Some("https://mek.fly.dev"));
        assert_eq!(public_url_from(&on_fly).as_deref(), Some("https://mekkee.com"));
    }

    #[test]
    fn the_machine_address_can_be_named_and_falls_back_to_the_public_one() {
        let named = vars(&[("MEK_MACHINE_URL", "https://m.example"), ("FLY_APP_NAME", "mek")]);
        assert_eq!(machine_url_from(&named).as_deref(), Some("https://m.example"));
        let off_fly = vars(&[("MEK_PUBLIC_URL", "https://mek.example")]);
        assert_eq!(machine_url_from(&off_fly).as_deref(), Some("https://mek.example"));
        assert_eq!(machine_url_from(vars(&[])), None);
    }
}

#[cfg(test)]
mod reconcile_tests {
    use super::reconcile_reads;

    /// Review of #545: the reconcile at start destroys only when both plans' variables name a repository. An unset,
    /// empty or `","` `MEK_MACHINE_SLOTS` once read as "keep no slot" and destroyed every stopped warm slot; an unset
    /// `MEK_BOXES` destroyed the boxes.
    #[test]
    fn the_reconcile_destroys_nothing_unless_both_plans_name_a_repository() {
        let boxes = Some("o/r=100");
        for slots in [None, Some(""), Some(","), Some(" , "), Some("o/r=0:10"), Some("simee=2:100")] {
            assert_eq!(reconcile_reads(slots, boxes), Err("MEK_MACHINE_SLOTS"), "{slots:?}");
        }
        let slots = Some("o/r=2:50");
        for boxes in [None, Some(""), Some(","), Some("o/r")] {
            assert_eq!(reconcile_reads(slots, boxes), Err("MEK_BOXES"), "{boxes:?}");
        }
        assert_eq!(reconcile_reads(slots, Some("o/r=100")), Ok(()));
    }
}

#[cfg(test)]
mod volume_tests {
    use super::book_volumes;
    use mek_machines::{Bookings as _, Budget, Cents, MemBookings};

    /// A start books each tenant's volumes and leaves its limit as the database has it, a warning included.
    #[tokio::test]
    async fn a_start_books_volumes_and_changes_no_limit() {
        let bookings = MemBookings::new();
        assert_eq!(book_volumes(&bookings, |_| Cents(300)).await, Ok(0), "no tenant, nothing to book against");
        for (tenant, warns) in [("acme", true), ("box:acme", false)] {
            bookings.set_budget(tenant, Budget { limit: Cents(4_200), server: Cents::ZERO, warns }).await.expect("budget");
        }
        let monthly = |tenant: &str| if tenant == "acme" { Cents(300) } else { Cents(150) };
        assert_eq!(book_volumes(&bookings, monthly).await, Ok(2));
        let expected = [("acme", 300, true), ("box:acme", 150, false)]
            .map(|(tenant, server, warns)| (tenant.to_owned(), Budget { limit: Cents(4_200), server: Cents(server), warns }));
        assert_eq!(bookings.budgets().await.expect("budgets"), expected);
        assert_eq!(bookings.limit_log("acme", 10).await.expect("log").len(), 1, "a start isn't a change of a limit");
    }
}

#[cfg(test)]
mod signer_tests {
    use super::read_signers;

    #[test]
    fn only_a_missing_signer_list_is_empty() {
        let read = |value: &str| read_signers(Some(value.as_ref()));
        assert_eq!(read_signers(None), Some(Vec::new()), "no variable: every key was removed");
        for unreadable in ["", " ", ",", " , ,\n", "owner=zz"] {
            assert_eq!(read(unreadable), None, "{unreadable:?}");
        }
        let signers = read(&format!("owner={},", "ab".repeat(32))).expect("a good list");
        assert_eq!(signers.iter().map(|s| (s.name.as_str(), s.key)).collect::<Vec<_>>(), [("owner", [0xab; 32])]);
    }

    #[cfg(unix)]
    #[test]
    fn a_signer_list_that_is_not_utf8_is_unreadable() {
        use std::os::unix::ffi::OsStrExt as _;
        assert_eq!(read_signers(Some(std::ffi::OsStr::from_bytes(b"owner=\xff"))), None);
    }
}

#[cfg(test)]
mod muztazh_tests {
    #[test]
    fn crates_come_through_muztazh_only_with_a_list_and_a_secret_that_can_be_one() {
        let on = |list: Option<&str>, secret: Option<&str>| {
            super::muztazh(|name| match name {
                "MEK_MUZTAZH_REPOSITORIES" => list.map(str::to_owned),
                "MEK_MUZTAZH_SECRET" => secret.map(str::to_owned),
                other => panic!("{other}"),
            })
            .map(|(_, repositories)| repositories)
        };
        let secret = format!("mzt_{}\n", "0".repeat(64));
        assert_eq!(on(Some("Octo/Repo"), Some(&secret)), Some(std::collections::BTreeSet::from(["octo/repo".to_owned()])));
        for (list, secret) in
            [(None, Some(&*secret)), (Some("octo"), Some(&*secret)), (Some("octo/repo"), None), (Some("octo/repo"), Some("x"))]
        {
            assert_eq!(on(list, secret), None, "{list:?}");
        }
    }
}
