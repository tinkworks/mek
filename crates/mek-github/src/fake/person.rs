//! The fake's side of signing in a person (`crate::person`): codes, tokens and what was done with them.

use super::{Answered, FakeGithub, REPOSITORY, State, ok, refused};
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
pub const USER_ID: u64 = 583_231;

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
    /// Every write GitHub got with a person's token: `METHOD /path` under the repository, the token and the body.
    writes: Vec<(String, String, Value)>,
    /// Merge commits, squashes and rebases the repository doesn't allow, in that order.
    forbidden_merges: [bool; 3],
    /// What a merge is refused with.
    merge_refusal: Option<(u16, String)>,
    /// What moving a pull request onto another branch is refused with.
    move_refusal: Option<(u16, String)>,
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

    /// `token`, which begins with `ghu_`, is [`USER`]'s from now on.
    pub fn user_token(&self, token: &str) {
        lock(&self.state).people.tokens.push(token.to_owned());
    }

    /// The tokens people were given that still work.
    pub fn user_tokens(&self) -> Vec<String> {
        lock(&self.state).people.tokens.clone()
    }

    /// Every write made with a person's token, oldest first: `METHOD /path` under the repository, the token, the body.
    pub fn writes(&self) -> Vec<(String, String, Value)> {
        lock(&self.state).people.writes.clone()
    }

    /// Which ways the repository allows a merge.
    pub fn allowed_merges(&self, merge: bool, squash: bool, rebase: bool) {
        lock(&self.state).people.forbidden_merges = [!merge, !squash, !rebase];
    }

    /// GitHub refuses every merge with `status` and `message`.
    pub fn refuse_merge(&self, status: u16, message: &str) {
        lock(&self.state).people.merge_refusal = Some((status, message.to_owned()));
    }

    /// GitHub refuses to move a pull request onto another branch with `status` and `message`.
    pub fn refuse_moves(&self, status: u16, message: &str) {
        lock(&self.state).people.move_refusal = Some((status, message.to_owned()));
    }

    /// GitHub ends every person's token, as when they revoke the App.
    pub fn end_user_tokens(&self) {
        lock(&self.state).people.tokens.clear();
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
        if path == "/user" && *method == Method::GET {
            return Some(ok(&json!({"login": USER, "id": USER_ID})));
        }
        let Some(rest) = path.strip_prefix(&format!("/repos/{REPOSITORY}")) else { return Some(refused(StatusCode::NOT_FOUND)) };
        Some(state.of_person(method, rest, token, body))
    }

    /// What a person's token may do in the repository.
    fn of_person(&mut self, method: &Method, path: &str, token: &str, body: &Value) -> Answered {
        let missing = || refused(StatusCode::NOT_FOUND);
        if *method == Method::GET {
            if path.is_empty() {
                let [merge, squash, rebase] = self.people.forbidden_merges;
                return ok(&json!({"allow_merge_commit": !merge, "allow_squash_merge": !squash, "allow_rebase_merge": !rebase}));
            }
            return path.strip_prefix("/pulls/").map_or_else(missing, |number| self.pull_answer(number));
        }
        self.people.writes.push((format!("{method} {path}"), token.to_owned(), body.clone()));
        let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let Some(number) = parts.get(1).and_then(|n| n.parse::<u64>().ok()).filter(|n| self.pulls.contains_key(n)) else {
            return missing();
        };
        let id = u64::try_from(self.people.writes.len()).unwrap_or_default().saturating_add(9000);
        let made = || (StatusCode::CREATED, HeaderMap::new(), json!({"id": id}).to_string().into_bytes());
        match (method.as_str(), parts.first().copied(), &parts[2..]) {
            ("POST", Some("issues"), ["comments"]) => {
                let comment = json!({"id": id, "body": body["body"], "user": {"login": USER, "type": "User"}});
                self.listed.entry((number, "issue")).or_default().push(comment);
                made()
            }
            ("POST", Some("pulls"), ["reviews" | "comments"]) => made(),
            ("POST", Some("pulls"), ["comments", thread, "replies"]) => {
                let listed = self.listed.get(&(number, "comments"));
                let known = listed.into_iter().flatten().any(|c| c["id"].as_u64() == thread.parse().ok());
                if known { made() } else { missing() }
            }
            ("PUT", Some("pulls"), ["merge"]) => {
                if let Some((status, message)) = &self.people.merge_refusal {
                    let status = StatusCode::from_u16(*status).unwrap_or_default();
                    return (status, HeaderMap::new(), json!({"message": message}).to_string().into_bytes());
                }
                let Some(pull) = self.pulls.get_mut(&number) else { return missing() };
                let unsettled = self.unsettled.entry(number).or_default();
                if !pull.open || *unsettled > 0 {
                    *unsettled = unsettled.saturating_sub(1);
                    return refused(StatusCode::METHOD_NOT_ALLOWED);
                }
                if body["sha"].as_str() != Some(pull.head.as_str()) {
                    return refused(StatusCode::CONFLICT);
                }
                pull.open = false;
                ok(&json!({"merged": true, "sha": super::sha(77)}))
            }
            ("PATCH", Some("pulls"), []) => {
                let Some(pull) = self.pulls.get_mut(&number) else { return missing() };
                if let Some(base) = body["base"].as_str() {
                    if let Some((status, message)) = &self.people.move_refusal {
                        let status = StatusCode::from_u16(*status).unwrap_or_default();
                        return (status, HeaderMap::new(), json!({"message": message}).to_string().into_bytes());
                    }
                    base.clone_into(&mut pull.target);
                    self.unsettled.insert(number, self.settles_after);
                    return ok(&json!({"base": {"ref": base}}));
                }
                pull.open = body["state"] == "open";
                ok(&json!({"state": body["state"]}))
            }
            _ => missing(),
        }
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
