//! `mek` — one binary for every face of mek.

mod backend;
mod cmd;
mod handover;
mod tlsargs;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "mek",
    version,
    about = "Ask about a repository's CI, or host mek yourself",
    after_help = "Start here: `gh auth login`, then `mek run list` in a checkout. To host mek: `mek serve` (docs/hosting.md)."
)]
struct Cli {
    /// Log filter, e.g. `info`, `mek_server=debug` (also `RUST_LOG`).
    #[arg(long, global = true, help_heading = "Logging", env = "RUST_LOG", default_value = "info")]
    log: String,
    /// Log format: `text` (human) or `json` (one object per line).
    #[arg(long, global = true, help_heading = "Logging", env = "MEK_LOG_FORMAT", default_value = "text")]
    log_format: mek_telemetry::LogFormat,
    /// Export traces over OTLP/HTTP to this collector (e.g. <http://localhost:4318>). Needs a build
    /// with `--features otel`.
    #[arg(long, global = true, help_heading = "Logging", env = "OTEL_EXPORTER_OTLP_ENDPOINT")]
    otlp_endpoint: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Ask about CI: runs, jobs, logs, a pull request's checks.
    #[command(flatten)]
    Ci(mek_cli::Command),
    /// Sign this command line in to your mek account, see who it is signed in as, or sign it out.
    #[command(subcommand)]
    Auth(cmd::auth::Command),
    /// Run the server (HTTP/1.1 + HTTP/2, optional TLS).
    Serve(cmd::serve::Args),
    /// Make an HTTP request and print the response.
    Get(cmd::get::Args),
    /// A tenant's grotz: let this checkout's Bazel use it; for mek's operator, make an app a tenant's own.
    #[command(subcommand)]
    Grotz(cmd::grotz::Command),
    /// Generate load against a URL and report throughput and latency percentiles.
    Loadgen(cmd::loadgen::Args),
    /// Write a self-signed development certificate and key.
    Cert(cmd::cert::Args),
    /// For mek's operator, where the server runs: strangers' deleted requests, and removing the text of one.
    #[command(subcommand)]
    Requests(cmd::requests::Command),
    /// Schema migrations (golang-migrate compatible; `--fake` needs no database).
    Migrate(cmd::migrate::Args),
    /// For mek's operator: GitHub's ids of the owners recorded before the trust ladder kept them.
    #[command(subcommand)]
    TrustIds(cmd::trust_ids::Command),
    /// Background jobs: enqueue, counts, run workers.
    #[command(subcommand)]
    Jobs(cmd::jobs::Command),
    /// Run a command on the repository's box, a warm machine of its own, over this working tree.
    #[command(subcommand, name = "box")]
    Box(cmd::boxes::Command),
    // Its help is on its arguments: what it runs on this machine has to be said whole.
    Check(cmd::check::Args),
    /// Watch a worktree and send each tracked change to mek, before the push.
    Daemon(cmd::daemon::Args),
    /// Run the job a machine was started for (`MEK_JOB`, `MEK_JOB_TOKEN`), and report it to mek.
    Job(cmd::job::Args),
    /// On a machine: what a function runs when one command isn't enough (shell lint, coverage, ...).
    #[command(subcommand)]
    Tool(cmd::tool::Command),
    /// A machine you keep yourself, such as your Mac: ask mek for jobs and run each with `mek job`.
    #[command(subcommand)]
    Runner(cmd::runner::RunnerCommand),
    /// Record an agent's edits for mek's provenance log: the harness's pre and post hooks.
    #[command(subcommand)]
    Hook(cmd::hook::Command),
    /// Local stack via docker compose: up, down, ps, logs, env.
    Devup(cmd::devup::Args),
    /// Generate a crate or an `mek` subcommand.
    Scaffold(cmd::scaffold::Args),
    /// Event-bus demo: synthetic producers with a live counter report.
    Inspect(cmd::inspect::Args),
}

fn main() -> anyhow::Result<std::process::ExitCode> {
    // cargo runs this binary as `rustdoc` for `mek tool rustdoc`: before the command line is read as mek's own.
    if let Some(code) = cmd::tool::rustdoc_wrapper() {
        return Ok(std::process::ExitCode::from(code));
    }
    // The server starts this binary once more for each parse, with a limit on its size.
    if let Some(code) = mek_github::parser::child() {
        return Ok(std::process::ExitCode::from(code));
    }
    let cli = Cli::parse();
    let telemetry = mek_telemetry::Config {
        filter: cli.log.clone(),
        format: cli.log_format,
        otlp_endpoint: cli.otlp_endpoint.clone(),
        service_name: "mek".into(),
    };

    // Synchronous commands skip building a runtime entirely (and never export traces).
    if matches!(cli.command, Command::Cert(_) | Command::Devup(_) | Command::Grotz(cmd::grotz::Command::Login(_)) | Command::Scaffold(_)) {
        let _guard = mek_telemetry::init(&mek_telemetry::Config { otlp_endpoint: None, ..telemetry })?;
        match cli.command {
            Command::Cert(a) => cmd::cert::run(a)?,
            Command::Devup(a) => cmd::devup::run(a)?,
            Command::Grotz(cmd::grotz::Command::Login(a)) => cmd::grotz::login(a)?,
            Command::Scaffold(a) => cmd::scaffold::run(a)?,
            _ => unreachable!("matched above"),
        }
        return Ok(std::process::ExitCode::SUCCESS);
    }

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let asks = matches!(cli.command, Command::Ci(_));
    let done = rt.block_on(async move {
        // Inside the runtime: the OTLP exporter sends spans on it. The guard flushes on exit.
        let _guard = mek_telemetry::init(&telemetry)?;
        match cli.command {
            Command::Ci(c) => return Ok(mek_cli::run(c).await.into()),
            Command::Auth(c) => cmd::auth::run(c).await?,
            Command::Serve(a) => cmd::serve::run(a).await?,
            Command::Get(a) => cmd::get::run(a).await?,
            Command::Loadgen(a) => cmd::loadgen::run(a).await?,
            Command::Migrate(a) => cmd::migrate::run(a).await?,
            Command::Grotz(cmd::grotz::Command::Assign(a)) => cmd::grotz::assign(a).await?,
            Command::TrustIds(c) => cmd::trust_ids::run(c).await?,
            Command::Requests(c) => cmd::requests::run(c).await?,
            Command::Jobs(c) => cmd::jobs::run(c).await?,
            Command::Box(c) => return cmd::boxes::run(c).await,
            Command::Check(a) => return cmd::check::run(a).await,
            Command::Daemon(a) => cmd::daemon::run(a).await?,
            Command::Job(a) => cmd::job::run(a).await?,
            Command::Tool(c) => cmd::tool::run(c)?,
            Command::Runner(c) => cmd::runner::run(c).await?,
            Command::Hook(c) => cmd::hook::run(c).await?,
            Command::Inspect(a) => cmd::inspect::run(a).await?,
            Command::Cert(_) | Command::Devup(_) | Command::Grotz(cmd::grotz::Command::Login(_)) | Command::Scaffold(_) => {
                unreachable!("handled above")
            }
        }
        Ok(std::process::ExitCode::SUCCESS)
    });
    if asks {
        // Not waiting for a write that nobody reads, or for input that doesn't come: both block a thread.
        rt.shutdown_background();
    }
    done
}
