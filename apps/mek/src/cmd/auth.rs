//! `mek auth`: sign this command line in to your mek account, see who it is signed in as, and sign it out.
//!
//! `login` is RFC 8628's device flow: mek's server gives a code, you approve it on the account pages in a
//! browser where you are signed in (in sudo mode), and the command line gets a session of its own. Your
//! password and your two-factor codes never go through the command line. The token is kept in a file only
//! you can read ([`mek_cli::hosts`]), filed under the server it is for; `MEK_TOKEN` wins when it is set.
//! The server is `MEK_URL`, else mek's.

use anyhow::{Context as _, bail};
use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, StatusCode, header};
use mek_cli::MekToken;
use mek_cli::hosts::Hosts;
use mek_client::{ClientOptions, HttpClient, TokioSleeper};
use mek_core::retry::Sleeper;
use std::time::Duration;

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Sign in: approve a code on mek's account pages, in a browser where you are signed in.
    Login,
    /// Who this command line is signed in as, on `MEK_URL` (else mek's server).
    Status,
    /// Sign out: end this command line's session on the server and forget its token.
    Logout,
}

pub(crate) async fn run(command: Command) -> anyhow::Result<()> {
    let around = mek_cli::Machine;
    let server = mek_cli::mek_server(&around)?;
    let hosts = Hosts::of_user(&around);
    let mek = Mek::new(&server)?;
    match command {
        Command::Login => {
            let token = login(&mek, &TokioSleeper, &mut std::io::stderr()).await?;
            // Checked first, so a token the server doesn't take is never kept.
            let who = mek.who(&token).await?.context("the server gave a token it doesn't take")?;
            hosts.save(&server, &token)?;
            let path = hosts.path().map_or_else(String::new, |p| p.display().to_string());
            eprintln!("Signed in to {server} as {who}. The token is in {path}, which only you can read.");
        }
        Command::Status => {
            let (token, from) = match std::env::var("MEK_TOKEN").ok().filter(|t| !t.trim().is_empty()) {
                Some(token) => (MekToken::new(token.trim().to_owned()), "MEK_TOKEN".to_owned()),
                None => match hosts.token(&server)? {
                    Some(token) => (token, hosts.path().map_or_else(String::new, |p| p.display().to_string())),
                    None => bail!("not signed in to {server}: run `mek auth login`"),
                },
            };
            match mek.who(&token).await? {
                Some(who) => println!("Signed in to {server} as {who} (the token is from {from})."),
                None => bail!("{server} refuses the token from {from}: it ended or was revoked; run `mek auth login`"),
            }
        }
        Command::Logout => {
            let Some(token) = hosts.token(&server)? else {
                bail!("not signed in to {server} from this command line, so there is nothing to sign out");
            };
            // Ended on the server first: a token forgotten here but alive there could still be used.
            let ended = mek.sign_out(&token).await?;
            hosts.forget(&server)?;
            if ended {
                eprintln!("Signed out of {server}.");
            } else {
                eprintln!("Forgot the token for {server}. {}. End the session from your account page there.", mek.private());
            }
        }
    }
    Ok(())
}

/// What the server answers when a sign-in starts.
struct Started {
    device_code: String,
    user_code: String,
    verification_path: String,
    expires_in: u64,
    interval: u64,
}

impl Started {
    fn read(body: &[u8]) -> Option<Started> {
        let v: serde_json::Value = serde_json::from_slice(body).ok()?;
        let text = |name: &str| Some(v[name].as_str()?.to_owned());
        Some(Started {
            device_code: text("device_code")?,
            user_code: text("user_code")?,
            verification_path: text("verification_path").filter(|p| p.starts_with('/'))?,
            expires_in: v["expires_in"].as_u64()?,
            interval: v["interval"].as_u64()?,
        })
    }
}

/// A field of the server's JSON answer.
fn field(body: &[u8], name: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    Some(v[name].as_str()?.to_owned())
}

/// RFC 8628 asks for this much more time between polls after each `slow_down`.
const SLOWER: Duration = Duration::from_secs(5);

/// Starts a sign-in, tells the person where to approve it, and waits for the answer.
async fn login(mek: &Mek, sleeper: &impl Sleeper, out: &mut impl std::io::Write) -> anyhow::Result<MekToken> {
    let r = mek.post("/api/account/device/code", None, &serde_json::json!({})).await?;
    match r.status {
        StatusCode::OK => {}
        StatusCode::NOT_FOUND => {
            bail!("{} serves no accounts: its MEK_ACCOUNTS isn't on, or its Cloudflare Access isn't set up", mek.server)
        }
        StatusCode::FORBIDDEN => bail!("{}", mek.private()),
        StatusCode::TOO_MANY_REQUESTS => {
            bail!("{} allows no more sign-ins from this network for now; try again in a few minutes", mek.server)
        }
        status => bail!("{} answered {status} when asked for a code", mek.server),
    }
    let started = Started::read(&r.body).context("the server's code isn't what mek expects")?;
    let link = format!("{}{}?code={}", mek.server, started.verification_path, started.user_code);
    writeln!(
        out,
        "Open {link}\nand approve the code {} there, in a browser where you are signed in. It lasts {} minutes.",
        started.user_code,
        started.expires_in.div_ceil(60)
    )?;
    let mut interval = Duration::from_secs(started.interval);
    let mut waited = Duration::ZERO;
    let deadline = Duration::from_secs(started.expires_in);
    let body = serde_json::json!({ "device_code": started.device_code });
    loop {
        sleeper.sleep(interval).await;
        waited = waited.saturating_add(interval);
        let r = mek.post("/api/account/device/token", None, &body).await?;
        if r.status == StatusCode::OK {
            let token = field(&r.body, "access_token").context("the server's token isn't what mek expects")?;
            return Ok(MekToken::new(token));
        }
        let error = (r.status == StatusCode::BAD_REQUEST).then(|| field(&r.body, "error")).flatten();
        match error.as_deref() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval = interval.saturating_add(SLOWER),
            Some("access_denied") => bail!("the sign-in was denied on the account pages"),
            Some("expired_token") => bail!("the code expired before it was approved: run `mek auth login` again"),
            _ if r.status == StatusCode::TOO_MANY_REQUESTS => interval = interval.saturating_add(SLOWER),
            _ => bail!("{} answered {} while the sign-in waited", mek.server, r.status),
        }
        if waited > deadline {
            bail!("the code expired before it was approved: run `mek auth login` again");
        }
    }
}

/// mek's account routes, for this command line.
struct Mek {
    http: HttpClient,
    server: String,
}

impl Mek {
    fn new(server: &str) -> anyhow::Result<Mek> {
        let http =
            HttpClient::new(ClientOptions { timeout: Duration::from_secs(30), max_body: Some(1 << 16), ..ClientOptions::default() })?;
        Ok(Mek { http, server: server.trim_end_matches('/').to_owned() })
    }

    /// What a 403 means: the server keeps accounts behind Cloudflare Access, which a command line can't pass.
    fn private(&self) -> String {
        format!("{} keeps accounts private: they are only for its admins in a browser, so `mek auth` can't use them", self.server)
    }

    /// `mek/VERSION (OS)`: the account pages show the person which device asks.
    fn agent() -> HeaderValue {
        let agent = format!("mek/{} ({})", env!("CARGO_PKG_VERSION"), std::env::consts::OS);
        HeaderValue::from_str(&agent).unwrap_or(HeaderValue::from_static("mek"))
    }

    fn bearer(token: &MekToken) -> anyhow::Result<HeaderValue> {
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", token.reveal())).context("the token isn't a header value")?;
        auth.set_sensitive(true);
        Ok(auth)
    }

    async fn post(&self, path: &str, token: Option<&MekToken>, body: &serde_json::Value) -> anyhow::Result<mek_client::Response> {
        let mut headers: Vec<(HeaderName, HeaderValue)> =
            vec![(header::CONTENT_TYPE, HeaderValue::from_static("application/json")), (header::USER_AGENT, Self::agent())];
        if let Some(token) = token {
            headers.push((header::AUTHORIZATION, Self::bearer(token)?));
        }
        let url = format!("{}{path}", self.server);
        Ok(self.http.send(Method::POST, &url, &headers, Some(Bytes::from(serde_json::to_vec(body)?))).await?)
    }

    /// The account's email and id, or `None` if the server doesn't take the token.
    async fn who(&self, token: &MekToken) -> anyhow::Result<Option<String>> {
        let headers = [(header::AUTHORIZATION, Self::bearer(token)?), (header::USER_AGENT, Self::agent())];
        let r = self.http.send(Method::GET, &format!("{}/api/account", self.server), &headers, None).await?;
        match r.status {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED => return Ok(None),
            StatusCode::NOT_FOUND => {
                bail!("{} serves no accounts: its MEK_ACCOUNTS isn't on, or its Cloudflare Access isn't set up", self.server)
            }
            StatusCode::FORBIDDEN => bail!("{}", self.private()),
            status => bail!("{} answered {status} when asked who is signed in", self.server),
        }
        let found = field(&r.body, "email").zip(field(&r.body, "id")).context("the server's account isn't what mek expects")?;
        Ok(Some(format!("{} (account {})", found.0, found.1)))
    }

    /// Ends the token's session. `false`: the server keeps accounts private, so it is still there, and only
    /// the account page can end it.
    async fn sign_out(&self, token: &MekToken) -> anyhow::Result<bool> {
        let r = self.post("/api/account/device/signout", Some(token), &serde_json::json!({})).await?;
        if r.status == StatusCode::FORBIDDEN {
            return Ok(false);
        }
        // A session that already ended is signed out too.
        anyhow::ensure!(
            r.status.is_success() || r.status == StatusCode::UNAUTHORIZED,
            "{} answered {} when asked to end the session",
            self.server,
            r.status
        );
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_cli::fake::{FakeServer, Reply};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn start() -> Reply {
        Reply::json(&serde_json::json!({
            "device_code": "dc", "user_code": "BCDF-GHJK", "verification_path": "/account/device", "expires_in": 900, "interval": 5
        }))
    }

    fn waiting(error: &str) -> Reply {
        Reply::json(&serde_json::json!({ "error": error })).code(400)
    }

    /// A server whose token route answers `answers` in turn, then the last one again.
    async fn server(answers: Vec<Reply>) -> FakeServer {
        let polls = Arc::new(AtomicUsize::new(0));
        FakeServer::start(move |request, _| match request.path.as_str() {
            "/api/account/device/code" => start(),
            "/api/account/device/token" => {
                let n = polls.fetch_add(1, Ordering::SeqCst);
                answers.get(n).or(answers.last()).cloned().unwrap_or_else(|| Reply::status(500))
            }
            _ => Reply::status(404),
        })
        .await
    }

    #[tokio::test]
    async fn login_waits_slows_down_when_asked_and_takes_the_token() {
        let fake = server(vec![
            waiting("authorization_pending"),
            waiting("slow_down"),
            waiting("authorization_pending"),
            Reply::json(&serde_json::json!({ "access_token": "the-token", "token_type": "bearer" })),
        ])
        .await;
        let mek = Mek::new(&format!("http://{}", fake.address)).expect("client");
        let sleeper = mek_core::retry::Instant::default();
        let mut said = Vec::new();
        let token = login(&mek, &sleeper, &mut said).await.expect("signed in");
        assert_eq!(token.reveal(), "the-token");
        let secs: Vec<u64> = sleeper.recorded().iter().map(Duration::as_secs).collect();
        assert_eq!(secs, vec![5, 5, 10, 10]);
        let said = String::from_utf8(said).expect("text");
        assert!(said.contains(&format!("http://{}/account/device?code=BCDF-GHJK", fake.address)), "{said}");
        assert!(said.contains("15 minutes"), "{said}");
        let requests = fake.requests();
        assert!(requests.iter().all(|r| r.header("user-agent").is_some_and(|a| a.starts_with("mek/"))), "{requests:?}");
        assert!(requests.iter().all(|r| r.header("authorization").is_none()), "no token goes with a sign-in");
    }

    #[tokio::test]
    async fn a_denied_or_expired_sign_in_is_an_error() {
        for (answer, says) in [("access_denied", "denied"), ("expired_token", "expired"), ("something_else", "answered 400")] {
            let fake = server(vec![waiting(answer)]).await;
            let mek = Mek::new(&format!("http://{}", fake.address)).expect("client");
            let error = login(&mek, &mek_core::retry::Instant::default(), &mut Vec::new()).await.expect_err(answer).to_string();
            assert!(error.contains(says), "{answer}: {error}");
        }
    }

    #[tokio::test]
    async fn a_sign_in_that_waits_past_its_code_gives_up() {
        let fake = server(vec![waiting("authorization_pending")]).await;
        let mek = Mek::new(&format!("http://{}", fake.address)).expect("client");
        let sleeper = mek_core::retry::Instant::default();
        let error = login(&mek, &sleeper, &mut Vec::new()).await.expect_err("expired").to_string();
        assert!(error.contains("expired"), "{error}");
        // Every 5 seconds for 15 minutes, and one more.
        assert_eq!(sleeper.recorded().len(), 181);
    }

    #[tokio::test]
    async fn a_server_without_accounts_says_so() {
        let fake = FakeServer::start(|_, _| Reply::status(404)).await;
        let mek = Mek::new(&format!("http://{}", fake.address)).expect("client");
        let error = login(&mek, &mek_core::retry::Instant::default(), &mut Vec::new()).await.expect_err("off").to_string();
        assert!(error.contains("MEK_ACCOUNTS isn't on"), "{error}");
    }

    #[tokio::test]
    async fn a_server_with_private_accounts_says_so() {
        let fake = FakeServer::start(|_, _| Reply::status(403)).await;
        let mek = Mek::new(&format!("http://{}", fake.address)).expect("client");
        let error = login(&mek, &mek_core::retry::Instant::default(), &mut Vec::new()).await.expect_err("private").to_string();
        assert!(error.contains("keeps accounts private"), "{error}");
        let token = MekToken::new("t".to_owned());
        let error = mek.who(&token).await.expect_err("private").to_string();
        assert!(error.contains("keeps accounts private"), "{error}");
        assert!(!mek.sign_out(&token).await.expect("an answer"), "the session isn't ended, and `logout` says so");
    }
}
