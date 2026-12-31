//! GitHub for a person who signed in to mek's dashboard: a second GitHub App that acts as people and has no private
//! key (docs/access.md, "Acting as yourself"). Every call here is made with that person's own token or with the
//! App's client secret, never with an installation token, so GitHub applies the person's own rights.
//!
//! No call is retried, no answer is kept, and nothing is logged here: a token, a code or the client secret must not
//! reach a log, and no error quotes one.

mod write;

pub use write::{Line, MergeMethods, PullNow};

use crate::api::{Http, MAX_ANSWER};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, StatusCode, header};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// Where GitHub signs people in.
pub const WEB: &str = "https://github.com";
/// Where GitHub's API is.
pub const API: &str = "https://api.github.com";

/// The longest token mek takes from GitHub. Its user tokens are 40 characters today; it says to allow for more.
const MAX_USER_TOKEN: usize = 1024;

/// A person's token. It has no `Debug`, so it can't be logged by mistake.
#[derive(Clone)]
pub struct UserToken(String);

impl UserToken {
    /// `None` for what can't be a token: empty, too long, or not printable ASCII.
    pub fn new(token: String) -> Option<UserToken> {
        let ok = !token.is_empty() && token.len() <= MAX_USER_TOKEN && token.bytes().all(|b| b.is_ascii_graphic());
        ok.then_some(UserToken(token))
    }

    /// The token itself, to seal it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// What GitHub gave for a code. A refresh token, if it sent one, is not read.
pub struct Grant {
    pub token: UserToken,
    /// How long the token works.
    pub lasts: Duration,
}

/// Why there is no answer.
#[derive(Debug, thiserror::Error)]
pub enum PersonError {
    /// The token no longer works.
    #[error("GitHub no longer takes this sign-in")]
    SignedOut,
    /// GitHub said no. The message is GitHub's own, for the person who asked.
    #[error("GitHub refused ({status})")]
    Refused { status: StatusCode, message: String },
    /// GitHub asks to be left alone this long.
    #[error("GitHub's rate limit is reached for {0:?}")]
    Limited(Duration),
    /// The GitHub App doesn't make its tokens expire: mek takes only tokens that do.
    #[error("the GitHub App's user tokens don't expire: turn on \"Expire user authorization tokens\"")]
    NoExpiry,
    /// No answer, or a server error: what was asked may or may not have happened.
    #[error("{0}: GitHub didn't answer")]
    Unanswered(&'static str),
    #[error("{0}: GitHub's answer isn't what it documents")]
    Answer(&'static str),
}

/// The GitHub App that acts as people.
pub struct Person {
    http: Arc<dyn Http>,
    api: String,
    client_id: String,
    client_secret: String,
}

impl Person {
    /// `api` is [`API`], or a test's.
    pub fn new(http: Arc<dyn Http>, api: &str, client_id: String, client_secret: String) -> Person {
        Person { http, api: api.trim_end_matches('/').to_owned(), client_id, client_secret }
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    async fn send(
        &self,
        what: &'static str,
        method: Method,
        url: &str,
        authorization: Option<String>,
        body: Option<&Value>,
    ) -> Result<(StatusCode, http::HeaderMap, Bytes), PersonError> {
        let mut headers = vec![
            (
                header::ACCEPT,
                HeaderValue::from_static(if url.starts_with(WEB) { "application/json" } else { "application/vnd.github+json" }),
            ),
            (header::USER_AGENT, HeaderValue::from_static("mek")),
            (HeaderName::from_static("x-github-api-version"), HeaderValue::from_static("2022-11-28")),
        ];
        if body.is_some() {
            headers.push((header::CONTENT_TYPE, HeaderValue::from_static("application/json")));
        }
        if let Some(authorization) = authorization {
            let mut value = HeaderValue::try_from(authorization).map_err(|_| PersonError::Answer(what))?;
            value.set_sensitive(true);
            headers.push((header::AUTHORIZATION, value));
        }
        let body = body.map(|b| Bytes::from(b.to_string()));
        let answer = self.http.send(method, url, &headers, body).await.map_err(|_| PersonError::Unanswered(what))?;
        if answer.body.len() > MAX_ANSWER {
            return Err(PersonError::Answer(what));
        }
        Ok((answer.status, answer.headers, answer.body))
    }

    /// Trades the code GitHub sent the person back with for their token. `verifier` is the PKCE secret whose hash
    /// went with the person to GitHub.
    pub async fn exchange(&self, code: &str, verifier: &str, redirect_uri: &str) -> Result<Grant, PersonError> {
        #[derive(Deserialize)]
        struct Answer {
            access_token: Option<String>,
            expires_in: Option<u64>,
        }
        let what = "signing in";
        let body = json!({
            "client_id": self.client_id,
            "client_secret": self.client_secret,
            "code": code,
            "code_verifier": verifier,
            "redirect_uri": redirect_uri,
        });
        let url = format!("{WEB}/login/oauth/access_token");
        let (status, _, body) = self.send(what, Method::POST, &url, None, Some(&body)).await?;
        if status.is_server_error() {
            return Err(PersonError::Unanswered(what));
        }
        // GitHub answers 200 with an `error` field for a code it won't take.
        let answer: Answer = serde_json::from_slice(&body).map_err(|_| PersonError::Answer(what))?;
        let token = answer.access_token.filter(|_| status.is_success()).and_then(UserToken::new);
        let Some(token) = token else {
            return Err(PersonError::Refused { status, message: "GitHub didn't take the code".to_owned() });
        };
        let lasts = answer.expires_in.filter(|s| *s > 0).map(Duration::from_secs).ok_or(PersonError::NoExpiry)?;
        Ok(Grant { token, lasts })
    }

    /// Who the token is of.
    pub async fn login(&self, token: &UserToken) -> Result<String, PersonError> {
        #[derive(Deserialize)]
        struct Answer {
            login: String,
        }
        let what = "reading who signed in";
        let url = format!("{}/user", self.api);
        let (status, _, body) = self.send(what, Method::GET, &url, Some(format!("Bearer {}", token.0)), None).await?;
        if status != StatusCode::OK {
            return Err(PersonError::Refused { status, message: "GitHub didn't say who signed in".to_owned() });
        }
        let answer: Answer = serde_json::from_slice(&body).map_err(|_| PersonError::Answer(what))?;
        if crate::api::is_login(&answer.login) { Ok(answer.login) } else { Err(PersonError::Answer(what)) }
    }

    /// Ends the token at GitHub, so that a copy of it is of no use.
    pub async fn revoke(&self, token: &UserToken) -> Result<(), PersonError> {
        let what = "ending the sign-in";
        let url = format!("{}/applications/{}/token", self.api, self.client_id);
        let basic = STANDARD.encode(format!("{}:{}", self.client_id, self.client_secret));
        let body = json!({ "access_token": token.0 });
        let (status, _, _) = self.send(what, Method::DELETE, &url, Some(format!("Basic {basic}")), Some(&body)).await?;
        // 404 and 422: GitHub doesn't know the token any more.
        match status {
            s if s.is_success() => Ok(()),
            StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY => Ok(()),
            status => Err(PersonError::Refused { status, message: "GitHub didn't end the sign-in".to_owned() }),
        }
    }
}
