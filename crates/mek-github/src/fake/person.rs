//! The fake's side of signing in a person (`crate::person`): codes, tokens and what was done with them.

use super::{Answered, FakeGithub, State, ok, refused};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use http::{HeaderMap, Method, StatusCode, header};
use mek_core::clock::lock;
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The second App's client id and secret, and the person who signs in.
pub const CLIENT_ID: &str = "Iv23FakeClient";
pub const CLIENT_SECRET: &str = "a-client-secret-for-tests";
pub const USER: &str = "octocat";

#[derive(Default)]
pub(super) struct People {
    /// Each code not yet traded: the PKCE challenge it was asked with.
    codes: BTreeMap<String, String>,
    /// The tokens that work.
    pub(super) tokens: Vec<String>,
    issued: usize,
    /// Tokens ended through the App.
    revoked: Vec<String>,
    /// The App's tokens don't expire.
    lasting: bool,
}

impl FakeGithub {
    /// A person authorized the App after being sent there with `challenge`: the code GitHub sends them back with.
    pub fn authorize(&self, challenge: &str) -> String {
        let mut state = lock(&self.state);
        state.people.issued = state.people.issued.saturating_add(1);
        let code = format!("fakecode{:04}", state.people.issued);
        state.people.codes.insert(code.clone(), challenge.to_owned());
        code
    }

    /// The App's user tokens stop expiring, or start again.
    pub fn lasting_user_tokens(&self, lasting: bool) {
        lock(&self.state).people.lasting = lasting;
    }

    /// The tokens people were given that still work.
    pub fn user_tokens(&self) -> Vec<String> {
        lock(&self.state).people.tokens.clone()
    }

    /// Every token ended through the App.
    pub fn revoked(&self) -> Vec<String> {
        lock(&self.state).people.revoked.clone()
    }
}

impl State {
    /// Answers what a person's token or the App's client secret may ask; `None` for anything else.
    pub(super) fn person(&mut self, method: &Method, path: &str, headers: &HeaderMap, body: &Value) -> Option<Answered> {
        let state = self;
        if path == "/login/oauth/access_token" && *method == Method::POST {
            return Some(state.people.exchange(body));
        }
        let authorization = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or_default();
        if path == format!("/applications/{CLIENT_ID}/token") && *method == Method::DELETE {
            let basic = format!("Basic {}", STANDARD.encode(format!("{CLIENT_ID}:{CLIENT_SECRET}")));
            if authorization != basic {
                return Some(refused(StatusCode::UNAUTHORIZED));
            }
            return Some(state.people.revoke(body));
        }
        let token = authorization.strip_prefix("Bearer ")?;
        if !token.starts_with("ghu_") {
            return None;
        }
        if !state.people.tokens.iter().any(|t| t == token) {
            return Some(refused(StatusCode::UNAUTHORIZED));
        }
        Some(if path == "/user" && *method == Method::GET { ok(&json!({"login": USER})) } else { refused(StatusCode::NOT_FOUND) })
    }
}

impl People {
    fn exchange(&mut self, body: &Value) -> Answered {
        let text = |name: &str| body[name].as_str().unwrap_or_default();
        let bad = || ok(&json!({"error": "bad_verification_code"}));
        if text("client_id") != CLIENT_ID || text("client_secret") != CLIENT_SECRET {
            return bad();
        }
        // A code is good once, and only with the verifier of the challenge it was asked with.
        let Some(challenge) = self.codes.remove(text("code")) else { return bad() };
        if URL_SAFE_NO_PAD.encode(digest(&SHA256, text("code_verifier").as_bytes())) != challenge {
            return bad();
        }
        let token = format!("ghu_FakeUserToken{:04}", self.issued);
        self.tokens.push(token.clone());
        let mut answer = json!({"access_token": token, "token_type": "bearer"});
        if !self.lasting {
            answer["expires_in"] = json!(28_800);
            answer["refresh_token"] = json!("ghr_FakeRefreshToken");
        }
        ok(&answer)
    }

    fn revoke(&mut self, body: &Value) -> Answered {
        let token = body["access_token"].as_str().unwrap_or_default();
        let Some(at) = self.tokens.iter().position(|t| t == token) else { return refused(StatusCode::NOT_FOUND) };
        self.revoked.push(self.tokens.remove(at));
        (StatusCode::NO_CONTENT, HeaderMap::new(), Vec::new())
    }
}
