//! Sending signed answers to mek (`mek_server::local`).

use http::header::AUTHORIZATION;
use http::{HeaderName, HeaderValue, Method, StatusCode};
use mek_client::{ClientOptions, HttpClient};
use mek_server::local::{PULL_SIGNATURE, Terms};
use mek_server::local_key::LocalKey;

pub(super) struct Sender {
    http: HttpClient,
    server: String,
    path: String,
    auth: HeaderValue,
}

impl Sender {
    pub(super) fn new(repository: &str, server: Option<&str>) -> anyhow::Result<Sender> {
        let token = std::env::var("MEK_DAEMON_TOKEN").unwrap_or_default();
        let token = token.trim();
        anyhow::ensure!(!token.is_empty(), "--pr sends to mek: set MEK_DAEMON_TOKEN to the daemon token");
        let mut auth = HeaderValue::try_from(format!("Bearer {token}"))
            .map_err(|_| anyhow::anyhow!("MEK_DAEMON_TOKEN has a character that no token has"))?;
        auth.set_sensitive(true);
        let server = mek_cli::daemon::server_url(server.unwrap_or("https://mek.fly.dev"))?;
        let path = format!("/daemon/local/{repository}");
        Ok(Sender { http: HttpClient::new(ClientOptions::default())?, server, path, auth })
    }

    /// Asks whether answers signed with `key` would count. The error says why not, or that mek can't tell.
    pub(super) async fn terms(&self, key: &LocalKey) -> Result<Terms, String> {
        let url = format!("{}{}/keys/{}", self.server, self.path, key.public_hex());
        let answer = self.http.send(Method::GET, &url, &[(AUTHORIZATION, self.auth.clone())], None).await;
        let answer = answer.map_err(|_| format!("{} didn't answer", self.server))?;
        if !answer.status.is_success() {
            return Err(self.refusal(key, answer.status, &answer.body));
        }
        let terms: Terms =
            serde_json::from_slice(&answer.body).map_err(|_| format!("{} gave no answer that this mek reads", self.server))?;
        refused(&terms, key).map_or(Ok(terms), Err)
    }

    /// Sends one receipt. The error says what to do about it, never what was sent.
    pub(super) async fn send(&self, number: u64, key: &LocalKey, receipt: &[u8]) -> Result<(), String> {
        let signature = HeaderValue::try_from(key.pull_signature(number, receipt)).map_err(|e| e.to_string())?;
        let headers = [(AUTHORIZATION, self.auth.clone()), (HeaderName::from_static(PULL_SIGNATURE), signature)];
        let url = format!("{}{}/pulls/{number}", self.server, self.path);
        let answer = self
            .http
            .send(Method::POST, &url, &headers, Some(receipt.to_vec().into()))
            .await
            .map_err(|_| format!("{} didn't answer", self.server))?;
        if answer.status.is_success() { Ok(()) } else { Err(self.refusal(key, answer.status, &answer.body)) }
    }

    fn refusal(&self, key: &LocalKey, status: StatusCode, body: &[u8]) -> String {
        match status {
            StatusCode::UNAUTHORIZED => "mek refuses MEK_DAEMON_TOKEN".to_owned(),
            StatusCode::NOT_FOUND => format!("{} takes no answers from a developer's machine", self.server),
            StatusCode::FORBIDDEN => unlisted(key),
            _ => {
                let body: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
                let said = body["error"]["message"].as_str();
                said.map_or_else(|| status.to_string(), |said| mek_cli::Text::line(said).as_str().to_owned())
            }
        }
    }
}

fn unlisted(key: &LocalKey) -> String {
    format!("mek doesn't list your key in MEK_LOCAL_SIGNERS: {}", key.public_hex())
}

/// Why no job would take an answer under `terms`.
fn refused(terms: &Terms, key: &LocalKey) -> Option<String> {
    if terms.signer.is_none() {
        Some(unlisted(key))
    } else if !terms.known {
        Some("mek has run nothing for this repository yet".to_owned())
    } else if !terms.trust {
        Some("the repository's `trust` setting is `remote`".to_owned())
    } else if terms.tools != mek_github::local::tools() {
        Some("this mek was built with other tools than the server's: install the mek that is deployed".to_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_reason_to_refuse_is_named() {
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).expect("a key");
        let key = LocalKey::from_pkcs8(pkcs8.as_ref()).expect("a key");
        let good = Terms { signer: Some("owner".to_owned()), known: true, trust: true, tools: mek_github::local::tools(), packages: None };
        assert_eq!(refused(&good, &key), None);
        for (terms, why) in [
            (Terms { signer: None, ..good.clone() }, "MEK_LOCAL_SIGNERS"),
            (Terms { known: false, ..good.clone() }, "has run nothing"),
            (Terms { trust: false, ..good.clone() }, "`trust`"),
            (Terms { tools: "other".to_owned(), ..good.clone() }, "other tools"),
        ] {
            assert!(refused(&terms, &key).is_some_and(|said| said.contains(why)), "{why}");
        }
    }
}
