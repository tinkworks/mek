//! Sending signed answers to mek (`mek_server::local`).

use http::header::AUTHORIZATION;
use http::{HeaderName, HeaderValue, Method, StatusCode};
use mek_client::{ClientOptions, HttpClient};
use mek_server::local::PULL_SIGNATURE;
use mek_server::local_key::LocalKey;

pub(super) struct Sender {
    http: HttpClient,
    server: String,
    path: String,
    auth: HeaderValue,
    pub(super) number: u64,
}

impl Sender {
    pub(super) fn new(number: u64, repository: &str, server: Option<&str>) -> anyhow::Result<Sender> {
        let token = std::env::var("MEK_DAEMON_TOKEN").unwrap_or_default();
        let token = token.trim();
        anyhow::ensure!(!token.is_empty(), "--pr sends to mek: set MEK_DAEMON_TOKEN to the daemon token");
        let mut auth = HeaderValue::try_from(format!("Bearer {token}"))
            .map_err(|_| anyhow::anyhow!("MEK_DAEMON_TOKEN has a character that no token has"))?;
        auth.set_sensitive(true);
        let server = mek_cli::daemon::server_url(server.unwrap_or("https://mek.fly.dev"))?;
        let path = format!("/daemon/local/{repository}/pulls/{number}");
        Ok(Sender { http: HttpClient::new(ClientOptions::default())?, server, path, auth, number })
    }

    /// Sends one receipt. The error says what to do about it, never what was sent.
    pub(super) async fn send(&self, key: &LocalKey, receipt: &[u8]) -> Result<(), String> {
        let signature = HeaderValue::try_from(key.pull_signature(self.number, receipt)).map_err(|e| e.to_string())?;
        let headers = [(AUTHORIZATION, self.auth.clone()), (HeaderName::from_static(PULL_SIGNATURE), signature)];
        let url = format!("{}{}", self.server, self.path);
        let answer = self
            .http
            .send(Method::POST, &url, &headers, Some(receipt.to_vec().into()))
            .await
            .map_err(|_| format!("{} didn't answer", self.server))?;
        let why = || {
            let body: serde_json::Value = serde_json::from_slice(&answer.body).unwrap_or_default();
            body["error"]["message"]
                .as_str()
                .map_or_else(|| answer.status.to_string(), |said| mek_cli::Text::line(said).as_str().to_owned())
        };
        match answer.status {
            status if status.is_success() => Ok(()),
            StatusCode::UNAUTHORIZED => Err("mek refuses MEK_DAEMON_TOKEN".to_owned()),
            StatusCode::NOT_FOUND => Err(format!("{} takes no answers from a developer's machine", self.server)),
            StatusCode::FORBIDDEN => Err(format!("mek doesn't list your key in MEK_LOCAL_SIGNERS: {}", key.public_hex())),
            _ => Err(why()),
        }
    }
}
