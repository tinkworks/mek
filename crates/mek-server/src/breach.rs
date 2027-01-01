//! Breached passwords from Have I Been Pwned's range API (docs/accounts.md): `GET /range/{prefix}`, no key needed. It
//! gets 5 hex digits of a SHA-1 and nothing of whose password it is; `Add-Padding` hides from the network how many it
//! lists.
#![deny(clippy::arithmetic_side_effects)]

use http::{HeaderName, HeaderValue, Method, header};
use mek_accounts::Breaches;
use mek_core::cache::BoxFut;
use std::time::Duration;

const API: &str = "https://api.pwnedpasswords.com";

/// A sign-up waits for the answer, so not long.
const TIMEOUT: Duration = Duration::from_secs(3);

/// The longest answer read: some 2000 lines of about 40 bytes, and room to grow.
const MAX_ANSWER: usize = 512 * 1024;

pub struct PwnedPasswords {
    client: mek_client::HttpClient,
    api: String,
}

impl PwnedPasswords {
    pub fn new() -> Result<PwnedPasswords, mek_client::Error> {
        Self::at(API)
    }

    /// At another address: a test's server.
    pub fn at(api: &str) -> Result<PwnedPasswords, mek_client::Error> {
        let client = mek_client::HttpClient::new(mek_client::ClientOptions {
            timeout: TIMEOUT,
            max_body: Some(MAX_ANSWER),
            ..mek_client::ClientOptions::default()
        })?;
        Ok(PwnedPasswords { client, api: api.trim_end_matches('/').to_owned() })
    }
}

impl Breaches for PwnedPasswords {
    fn range(&self, prefix: &str) -> BoxFut<'static, Result<String, String>> {
        let (client, url) = (self.client.clone(), format!("{}/range/{prefix}", self.api));
        let asking = async move {
            let headers = [
                (header::USER_AGENT, HeaderValue::from_static("mek")),
                (HeaderName::from_static("add-padding"), HeaderValue::from_static("true")),
            ];
            let answer = client.send(Method::GET, &url, &headers, None).await.map_err(|e| format!("Have I Been Pwned: {e}"))?;
            if !answer.status.is_success() {
                return Err(format!("Have I Been Pwned answered {}", answer.status.as_u16()));
            }
            String::from_utf8(answer.body.to_vec()).map_err(|_| "Have I Been Pwned's answer isn't text".to_owned())
        };
        // In a task of its own, so outside the sign-up's span: the client's span has the URL, and a trace that names
        // both would keep a part of the hash beside whose it is.
        let asked = tokio::spawn(asking);
        Box::pin(async move { asked.await.map_err(|e| e.to_string())? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;

    /// A stand-in for the range API, which answers 503 for the prefix `00000`.
    async fn api() -> (String, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new().route(
            "/range/{prefix}",
            get(|axum::extract::Path(prefix): axum::extract::Path<String>, headers: HeaderMap| async move {
                let sent = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
                let status = if prefix == "00000" { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::OK };
                (status, format!("{prefix} {} {}", sent("add-padding"), sent("user-agent")))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        (format!("http://{addr}"), server)
    }

    #[tokio::test]
    async fn a_range_is_asked_with_padding_and_a_failure_never_quotes_the_prefix() {
        let (at, server) = api().await;
        let breaches = PwnedPasswords::at(&at).expect("client");
        assert_eq!(breaches.range("5BAA6").await.as_deref(), Ok("5BAA6 true mek"));
        assert_eq!(breaches.range("00000").await, Err("Have I Been Pwned answered 503".to_owned()));
        server.abort();
        let _ = server.await;
        let gone = PwnedPasswords::at(&at).expect("client").range("5BAA6").await.expect_err("no server");
        assert!(!gone.contains("5BAA6"), "{gone}");
    }
}
