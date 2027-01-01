//! `mek box run`: runs a command on the repository's box, a warm Fly machine of its own, over this working tree, and
//! prints its output as it comes (#277, #278, #279; docs/boxes.md).
//!
//! The working tree goes as the daemon sends it: the tracked files that differ from the newest commit the remote has,
//! scanned with erk first, then only the blobs mek lacks, then the manifest with the command. Untracked files and their
//! names stay here. The exit code is the command's.
//!
//! `mek box login` signs a developer in with GitHub's device flow for mek's App (#284): GitHub's own page approves the
//! code, the App's user token goes to mek once, and mek's box token is kept in `box-hosts.toml` beside `mek auth`'s
//! `hosts.toml`, which only its user can read. `MEK_DAEMON_TOKEN`, when set, wins: the operator's.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use base64::Engine as _;
use http::{HeaderValue, Method, header};
use mek_client::{ClientOptions, HttpClient, Response};
use mek_core::clock::Clock;
use mek_core::retry::Sleeper;
use serde_json::{Value, json};

mod trace;

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Run a command on the repository's box over this working tree, e.g. `mek box run -- cargo nextest run -p x`.
    Run(RunArgs),
    /// Sign in for boxes with your GitHub account: approve a code on GitHub, in a browser where you are signed in.
    Login(ServerArgs),
    /// Forget this command line's box token.
    Logout(ServerArgs),
}

#[derive(clap::Args)]
pub(crate) struct ServerArgs {
    /// mek's server. Default: `MEK_URL`, else <https://mek.fly.dev>.
    #[arg(long, env = "MEK_URL")]
    server: Option<String>,
}

#[derive(clap::Args)]
pub(crate) struct RunArgs {
    /// The worktree. Default: the current directory.
    #[arg(long, env = "MEK_WORKTREE")]
    worktree: Option<PathBuf>,
    /// mek's server. Default: `MEK_URL`, else <https://mek.fly.dev>.
    #[arg(long, env = "MEK_URL")]
    server: Option<String>,
    /// The repository, OWNER/NAME. Default: the git remote.
    #[arg(long)]
    repo: Option<String>,
    /// The commit the working tree is sent against: one the remote has. Default: the merge base of HEAD with its
    /// upstream branch, else with origin/HEAD.
    #[arg(long)]
    base: Option<String>,
    /// The machine: 8x (16 GB), 16x (32 GB), 16x-64gb or 16x-128gb.
    #[arg(long, default_value = "16x")]
    size: String,
    /// The longest the command may run, at most 1h.
    #[arg(long, value_parser = super::duration, default_value = "30m")]
    limit: Duration,
    /// What the command may reach: offline (loopback only), registries (HTTPS to package registries), source
    /// (registries and git hosts) or full (the internet, never Fly's private network).
    #[arg(long, default_value = "full")]
    net: String,
    /// Print where the time went when the run ends.
    #[arg(long)]
    trace: bool,
    /// The command and its arguments, after `--`.
    #[arg(required = true, last = true)]
    argv: Vec<String>,
}

pub(crate) async fn run(c: Command) -> anyhow::Result<ExitCode> {
    match c {
        Command::Run(a) => run_box(a).await,
        Command::Login(a) => {
            let server = server_of(a.server.as_deref())?;
            let (login, path) = sign_in(&server).await?;
            eprintln!("Signed in to {server}'s boxes as {login}. The token is in {path}, which only you can read.");
            Ok(ExitCode::SUCCESS)
        }
        Command::Logout(a) => {
            let server = server_of(a.server.as_deref())?;
            let forgot = box_hosts()?.forget(&server)?;
            eprintln!("{}", if forgot { "Forgot the box token." } else { "There was no box token for this server." });
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn server_of(server: Option<&str>) -> anyhow::Result<String> {
    Ok(mek_cli::daemon::server_url(server.unwrap_or("https://mek.fly.dev"))?)
}

/// Where box tokens are kept: `box-hosts.toml` beside `mek auth`'s `hosts.toml`, written the same way (0700 folder,
/// 0600 file).
fn box_hosts() -> anyhow::Result<mek_cli::hosts::Hosts> {
    let hosts = mek_cli::hosts::Hosts::of_user(&mek_cli::Machine);
    let path = hosts.path().context("no home directory is set, so there is nowhere to keep the box token")?;
    Ok(mek_cli::hosts::Hosts::at(&path.with_file_name("box-hosts.toml")))
}

/// The token a box run is sent with: `MEK_DAEMON_TOKEN` when set (the operator's), else this user's box token.
fn run_token(server: &str) -> anyhow::Result<String> {
    if let Some(token) = std::env::var("MEK_DAEMON_TOKEN").ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()) {
        return Ok(token);
    }
    match box_hosts()?.token(server)? {
        Some(token) => Ok(token.reveal().to_owned()),
        None => anyhow::bail!("not signed in for boxes on {server}: run `mek box login`"),
    }
}

/// GitHub's device flow for mek's App, then mek's box token for the person GitHub says approved it. Answers the login
/// and where the token is kept.
async fn sign_in(server: &str) -> anyhow::Result<(String, String)> {
    let http = HttpClient::new(ClientOptions { timeout: Duration::from_secs(30), max_body: Some(64 << 10), ..ClientOptions::default() })?;
    let json_accept = (header::ACCEPT, HeaderValue::from_static("application/json"));
    let r = http.send(Method::GET, &format!("{server}/api/v1/box/login"), std::slice::from_ref(&json_accept), None).await?;
    if r.status == http::StatusCode::NOT_FOUND {
        anyhow::bail!("{server} has no box sign-in: its MEK_GITHUB_CLIENT_ID isn't set");
    }
    anyhow::ensure!(r.status.is_success(), "{server} answered {} for its sign-in", r.status);
    let login: Value = r.json()?;
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let client_id = text(&login, "client_id").context("the server named no client id")?;
    anyhow::ensure!(client_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.'), "the server's client id isn't one");

    let form = (header::CONTENT_TYPE, HeaderValue::from_static("application/x-www-form-urlencoded"));
    let started = http
        .send(
            Method::POST,
            "https://github.com/login/device/code",
            &[json_accept.clone(), form.clone()],
            Some(format!("client_id={client_id}").into()),
        )
        .await?;
    anyhow::ensure!(started.status.is_success(), "GitHub answered {} when asked for a code", started.status);
    let started: Value = started.json()?;
    let device_code = text(&started, "device_code").context("GitHub gave no device code")?;
    let user_code = text(&started, "user_code").context("GitHub gave no code")?;
    let uri = text(&started, "verification_uri").filter(|u| u.starts_with("https://github.com/")).context("GitHub gave no page")?;
    let expires = Duration::from_secs(started.get("expires_in").and_then(Value::as_u64).unwrap_or(900));
    let mut interval = Duration::from_secs(started.get("interval").and_then(Value::as_u64).unwrap_or(5).max(1));
    eprintln!("Open {uri}\nand enter the code {user_code} there, in a browser where you are signed in to GitHub.");

    let began = Instant::now();
    let poll = format!("client_id={client_id}&device_code={device_code}&grant_type=urn:ietf:params:oauth:grant-type:device_code");
    let github_token = loop {
        anyhow::ensure!(began.elapsed() < expires, "the code expired before it was approved: run `mek box login` again");
        tokio::time::sleep(interval).await;
        let r = http
            .send(
                Method::POST,
                "https://github.com/login/oauth/access_token",
                &[json_accept.clone(), form.clone()],
                Some(poll.clone().into()),
            )
            .await?;
        anyhow::ensure!(r.status.is_success(), "GitHub answered {} while the sign-in waited", r.status);
        let answer: Value = r.json()?;
        if let Some(token) = text(&answer, "access_token") {
            break token;
        }
        match text(&answer, "error").as_deref() {
            Some("authorization_pending") => {}
            Some("slow_down") => {
                interval = answer.get("interval").and_then(Value::as_u64).map_or(interval + Duration::from_secs(5), Duration::from_secs);
            }
            Some("access_denied") => anyhow::bail!("the sign-in was denied on GitHub"),
            Some("expired_token") => anyhow::bail!("the code expired before it was approved: run `mek box login` again"),
            other => anyhow::bail!("GitHub answered {} while the sign-in waited", other.unwrap_or("something mek doesn't know")),
        }
    };

    let body = json!({ "github_token": github_token });
    let headers = [json_accept, (header::CONTENT_TYPE, HeaderValue::from_static("application/json"))];
    let r = http.send(Method::POST, &format!("{server}/api/v1/box/token"), &headers, Some(serde_json::to_vec(&body)?.into())).await?;
    anyhow::ensure!(r.status.is_success(), "{server} answered {} for the box token: {}", r.status, String::from_utf8_lossy(&r.body));
    let answer: Value = r.json()?;
    let token = text(&answer, "token").filter(|t| t.starts_with("mekbox_")).context("the server gave no box token")?;
    let login = text(&answer, "login").context("the server named no login")?;
    let hosts = box_hosts()?;
    hosts.save(server, &mek_cli::MekToken::new(token))?;
    Ok((login, hosts.path().map_or_else(String::new, |p| p.display().to_string())))
}

/// Whether a 404 is mek's `no_run`, not some other server's.
fn no_run(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).ok().and_then(|v| v.pointer("/error/code").and_then(Value::as_str).map(|c| c == "no_run"))
        == Some(true)
}

/// How long the command line waits for a mek that restarts: one that takes over from a mek that crashed waits 3 minutes
/// before it acts (docs/hosting.md, "Handover").
const RESTART: Duration = Duration::from_mins(5);

/// Makes `ask`, which changes nothing at mek, until mek answers it: while one mek hands over to the next, nothing
/// answers, or the one that does can't say yet (a 5xx). The last answer or error once [`RESTART`] has passed.
async fn across_restart<S, F>(clock: &dyn Clock, sleeper: &S, mut ask: impl FnMut() -> F) -> Result<Response, mek_client::Error>
where
    S: Sleeper,
    F: Future<Output = Result<Response, mek_client::Error>>,
{
    let began = clock.now();
    let mut said = false;
    loop {
        let answer = ask().await;
        let again = answer.as_ref().map_or(true, |r| r.status.is_server_error());
        if !again || clock.now().saturating_duration_since(began) >= RESTART {
            return answer;
        }
        if !said {
            said = true;
            eprintln!("mek box: mek doesn't answer, perhaps for a deploy; the run goes on, and this waits for mek");
        }
        sleeper.sleep(Duration::from_secs(1)).await;
    }
}

/// Scans the working tree against its base and sends its blobs, as the daemon does.
async fn send_tree(a: &RunArgs, began: Instant) -> anyhow::Result<Tree> {
    let worktree = match a.worktree.clone() {
        Some(w) => w,
        None => std::env::current_dir().context("a current directory")?,
    };
    let server = server_of(a.server.as_deref())?;
    let token = run_token(&server)?;
    let repository = match a.repo.clone() {
        Some(repo) => repo,
        None => mek_cli::daemon::remote_repo(&worktree)?,
    };
    let base = match a.base.clone() {
        Some(base) => base,
        None => mek_cli::daemon::pushed_base(&worktree)?,
    };
    let scan = mek_cli::daemon::scan_against(&worktree, &base)?;
    let diffed = began.elapsed();
    let daemon = mek_cli::daemon::Daemon {
        transport: Arc::new(mek_cli::daemon::HttpTransport::new()?),
        server: server.clone(),
        token: token.clone(),
        repository: repository.clone(),
        worktree_id: mek_cli::daemon::worktree_id(&worktree)?,
        worktree,
        poll: Duration::ZERO,
        once: true,
        send_redacted: false,
        known: None,
        sleeper: Arc::new(mek_client::TokioSleeper),
    };
    let (manifest, _) = daemon.manifest(&scan, false);
    match daemon.findings(&scan) {
        Ok(findings) if findings.reports.is_empty() => {}
        Ok(findings) => {
            for report in &findings.reports {
                eprintln!("held: {report}");
            }
            anyhow::bail!("a changed file may hold a secret: nothing was sent. Redact it, or commit and push it, and run again");
        }
        Err(why) => anyhow::bail!("{why}; nothing was sent"),
    }
    let scanned = began.elapsed();
    daemon.send(&scan, &manifest).await.map_err(|error| {
        let refused = matches!(error, mek_cli::Error::Status { status: 401, .. });
        let what = if refused {
            "sending the working tree: mek didn't take the token; run `mek box login` again"
        } else {
            "sending the working tree"
        };
        anyhow::Error::from(error).context(what)
    })?;
    let sent = began.elapsed();
    if !scan.skipped.is_empty() {
        eprintln!("mek box: {} changed files left out (over 4 MiB or unreadable)", scan.skipped.len());
    }
    let bytes: usize = scan.files.iter().filter_map(|f| f.content.as_ref().map(Vec::len)).sum();
    eprintln!(
        "mek box: {} files differ from {} ({} KB), {} untracked left here",
        scan.files.len(),
        &scan.base[..12.min(scan.base.len())],
        bytes / 1024,
        scan.untracked
    );
    Ok(Tree { server, token, manifest, diffed, scanned, uploaded: sent, bytes })
}

/// What was sent, and how long each step took from the command's start.
struct Tree {
    /// The bytes of the changed files.
    bytes: usize,
    server: String,
    token: String,
    manifest: Value,
    diffed: Duration,
    scanned: Duration,
    uploaded: Duration,
}

async fn run_box(a: RunArgs) -> anyhow::Result<ExitCode> {
    let began = Instant::now();
    let Tree { server, token, manifest, diffed, scanned, uploaded, bytes } = send_tree(&a, began).await?;
    let http = HttpClient::new(ClientOptions { timeout: Duration::from_secs(30), max_body: Some(1 << 20), ..ClientOptions::default() })?;
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}")).context("the token isn't a header value")?;
    auth.set_sensitive(true);
    let body = json!({
        "manifest": manifest,
        "argv": a.argv,
        "size": a.size,
        "limit_secs": a.limit.as_secs(),
        "network": a.net,
    });
    let follow = (header::AUTHORIZATION, auth.clone());
    let headers = [(header::AUTHORIZATION, auth), (header::CONTENT_TYPE, HeaderValue::from_static("application/json"))];
    let r = http.send(Method::POST, &format!("{server}/api/v1/box/runs"), &headers, Some(serde_json::to_vec(&body)?.into())).await?;
    if !r.status.is_success() {
        anyhow::bail!("mek answered {} for the run: {}", r.status, String::from_utf8_lossy(&r.body));
    }
    let started: Value = r.json()?;
    let run = started.get("run").and_then(Value::as_str).context("mek's answer names no run")?.to_owned();
    let asked = began.elapsed();

    let mut from = 0usize;
    let mut lost = 0u64;
    let mut first_byte = None;
    let mut out = std::io::stdout();
    loop {
        let url = format!("{server}/api/v1/box/runs/{run}/log?from={from}&lost={lost}");
        let r = across_restart(&mek_core::clock::System, &mek_client::TokioSleeper, || {
            http.send(Method::GET, &url, std::slice::from_ref(&follow), None)
        })
        .await?;
        if r.status == http::StatusCode::NOT_FOUND && no_run(&r.body) {
            anyhow::bail!(
                "mek no longer knows run {run}: it restarted without a record of it, or the run ended over an hour ago. Run it again"
            );
        }
        anyhow::ensure!(r.status.is_success(), "mek answered {} for the log: {}", r.status, String::from_utf8_lossy(&r.body));
        let piece: Value = r.json()?;
        let text = |k: &str| piece.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
        let data = base64::engine::general_purpose::STANDARD.decode(text("data").as_bytes()).context("the log's piece isn't base64")?;
        let now_lost = piece.get("lost").and_then(Value::as_u64).unwrap_or(0);
        if now_lost != lost {
            lost = now_lost;
            if from > 0 {
                eprintln!("mek box: mek stopped without warning, and some of the output is lost; the run goes on");
            }
        }
        if !data.is_empty() {
            first_byte.get_or_insert_with(|| began.elapsed());
            out.write_all(&data)?;
            out.flush()?;
        }
        from = piece.get("next").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).context("no next offset")?;
        if piece.get("done").and_then(Value::as_bool) == Some(true) {
            let ending = text("ending");
            eprintln!(
                "mek box: {ending} in {:.1} s, {} cents: {}",
                began.elapsed().as_secs_f64(),
                piece.get("cents").and_then(Value::as_u64).unwrap_or_default(),
                text("summary")
            );
            if a.trace {
                let local = trace::Local { diffed, scanned, uploaded, asked, first_output: first_byte, wall: began.elapsed(), bytes };
                eprint!("{}", trace::render(&trace::tree(&local, piece.get("timing").unwrap_or(&Value::Null))));
            }
            let exit = piece.get("exit").and_then(Value::as_i64).and_then(|c| i32::try_from(c).ok());
            return Ok(match (ending.as_str(), exit) {
                ("passed", _) => ExitCode::SUCCESS,
                (_, Some(code)) => ExitCode::from(u8::try_from(code.clamp(1, 255)).unwrap_or(1)),
                _ => ExitCode::from(125),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::StatusCode;
    use mek_core::clock::Fake;

    /// A sleep that moves the fake clock.
    struct Moves(Fake);

    impl Sleeper for Moves {
        fn sleep(&self, d: Duration) -> impl Future<Output = ()> + Send {
            self.0.advance(d);
            std::future::ready(())
        }
    }

    fn answer(status: StatusCode) -> Response {
        Response { status, version: http::Version::HTTP_11, headers: http::HeaderMap::new(), body: bytes::Bytes::new() }
    }

    /// Asks a mek that answers with `status` from the nth ask on and a 503 before: how it ended, and after how long.
    async fn asked(nth: u32, status: StatusCode) -> (StatusCode, Duration) {
        let moves = Moves(Fake::at_unix(0));
        let mut asks = 0;
        let got = across_restart(&moves.0, &moves, || {
            asks += 1;
            let status = if asks < nth { StatusCode::SERVICE_UNAVAILABLE } else { status };
            std::future::ready(Ok(answer(status)))
        });
        let status = got.await.expect("an answer").status;
        (status, moves.0.unix())
    }

    #[tokio::test]
    async fn a_follower_waits_for_a_mek_that_restarts_and_takes_a_plain_no_at_once() {
        assert_eq!(asked(1, StatusCode::OK).await, (StatusCode::OK, Duration::ZERO));
        assert_eq!(asked(200, StatusCode::OK).await, (StatusCode::OK, Duration::from_secs(199)), "over a whole handover");
        assert_eq!(asked(1, StatusCode::NOT_FOUND).await, (StatusCode::NOT_FOUND, Duration::ZERO), "a run nobody knows");
        assert_eq!(asked(u32::MAX, StatusCode::OK).await, (StatusCode::SERVICE_UNAVAILABLE, RESTART), "not for ever");
    }
}
