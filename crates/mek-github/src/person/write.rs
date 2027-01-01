//! What a signed-in person does to a pull request, each call with their own token. A write is sent once: without an
//! answer it may or may not have happened, and only the person can say whether to try again.

use super::{Person, PersonError, UserToken};
use crate::settings::Repository;
use http::{Method, StatusCode, header};
use mek_ux::landing::{self, Ready};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::time::Duration;

/// The longest message of GitHub's handed to the person, in characters.
const MAX_MESSAGE: usize = 500;

/// A pull request as it is now.
pub struct PullNow {
    pub head: String,
    /// The branch it would be merged into.
    pub base: String,
    /// Whether GitHub would merge it there now.
    pub ready: Ready,
}

/// The ways the repository allows a merge, as GitHub shows them to this person; `None` where it doesn't say.
#[derive(Deserialize)]
pub struct MergeMethods {
    #[serde(rename = "allow_merge_commit")]
    pub merge: Option<bool>,
    #[serde(rename = "allow_squash_merge")]
    pub squash: Option<bool>,
    #[serde(rename = "allow_rebase_merge")]
    pub rebase: Option<bool>,
}

/// Where a line comment goes: `side` is `LEFT` or `RIGHT`.
pub struct Line<'a> {
    pub path: &'a str,
    pub line: u64,
    pub start_line: Option<u64>,
    pub side: &'static str,
}

/// GitHub's own words about a refusal: its `message`, then those of its `errors`.
fn message(body: &[u8]) -> String {
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    let errors = body["errors"].as_array().into_iter().flatten();
    let errors = errors.filter_map(|e| e.as_str().or_else(|| e["message"].as_str()));
    let said: Vec<&str> = body["message"].as_str().into_iter().chain(errors).collect();
    said.join(": ").chars().filter(|c| !c.is_control()).take(MAX_MESSAGE).collect()
}

impl Person {
    async fn ask<T: DeserializeOwned>(
        &self,
        what: &'static str,
        method: Method,
        repository: &Repository,
        rest: &str,
        token: &UserToken,
        body: Option<&Value>,
    ) -> Result<T, PersonError> {
        let url = format!("{}/repos/{repository}{rest}", self.api);
        let (status, headers, answer) = self.send(what, method, &url, Some(format!("Bearer {}", token.0)), body).await?;
        if status.is_success() {
            return serde_json::from_slice(&answer).map_err(|_| PersonError::Answer(what));
        }
        let number = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
        let after = number(header::RETRY_AFTER.as_str());
        let spent = number("x-ratelimit-remaining") == Some(0);
        match status {
            StatusCode::UNAUTHORIZED => Err(PersonError::SignedOut),
            StatusCode::TOO_MANY_REQUESTS => Err(PersonError::Limited(Duration::from_secs(after.unwrap_or(60)))),
            StatusCode::FORBIDDEN if after.is_some() || spent => Err(PersonError::Limited(Duration::from_secs(after.unwrap_or(60)))),
            s if s.is_client_error() => Err(PersonError::Refused { status: s, message: message(&answer) }),
            _ => Err(PersonError::Unanswered(what)),
        }
    }

    pub async fn pull(&self, repository: &Repository, number: u64, token: &UserToken) -> Result<PullNow, PersonError> {
        #[derive(Deserialize)]
        struct Head {
            sha: String,
        }
        #[derive(Deserialize)]
        struct Base {
            #[serde(rename = "ref")]
            branch: String,
        }
        #[derive(Deserialize)]
        struct Answer {
            state: String,
            head: Head,
            base: Base,
            #[serde(default)]
            draft: bool,
            mergeable_state: Option<String>,
        }
        let rest = format!("/pulls/{number}");
        let pull: Answer = self.ask("reading the pull request", Method::GET, repository, &rest, token, None).await?;
        let ready = landing::ready(pull.mergeable_state.as_deref(), pull.draft);
        let ready = if pull.state == "open" { ready } else { Ready::No("it is closed") };
        Ok(PullNow { head: pull.head.sha, base: pull.base.branch, ready })
    }

    pub async fn merge_methods(&self, repository: &Repository, token: &UserToken) -> Result<MergeMethods, PersonError> {
        self.ask("reading the repository", Method::GET, repository, "", token, None).await
    }

    async fn post(
        &self,
        what: &'static str,
        repository: &Repository,
        rest: &str,
        token: &UserToken,
        body: Value,
    ) -> Result<u64, PersonError> {
        #[derive(Deserialize)]
        struct Answer {
            id: u64,
        }
        let answer: Answer = self.ask(what, Method::POST, repository, rest, token, Some(&body)).await?;
        Ok(answer.id)
    }

    /// A comment under the description. The caller has seen that `number` is a pull request: an issue takes these too.
    pub async fn comment(&self, repository: &Repository, number: u64, body: &str, token: &UserToken) -> Result<u64, PersonError> {
        self.post("commenting", repository, &format!("/issues/{number}/comments"), token, json!({ "body": body })).await
    }

    /// A review of the commit `head`: `event` is `APPROVE`, `REQUEST_CHANGES` or `COMMENT`.
    pub async fn review(
        &self,
        repository: &Repository,
        number: u64,
        head: &str,
        event: &str,
        body: &str,
        token: &UserToken,
    ) -> Result<u64, PersonError> {
        let review = json!({ "commit_id": head, "event": event, "body": body });
        self.post("reviewing", repository, &format!("/pulls/{number}/reviews"), token, review).await
    }

    pub async fn reply(&self, repository: &Repository, number: u64, to: u64, body: &str, token: &UserToken) -> Result<u64, PersonError> {
        let rest = format!("/pulls/{number}/comments/{to}/replies");
        self.post("replying", repository, &rest, token, json!({ "body": body })).await
    }

    /// A comment on a line of the diff at `head`.
    pub async fn line_comment(
        &self,
        repository: &Repository,
        number: u64,
        head: &str,
        at: &Line<'_>,
        body: &str,
        token: &UserToken,
    ) -> Result<u64, PersonError> {
        let mut comment = json!({ "commit_id": head, "path": at.path, "line": at.line, "side": at.side, "body": body });
        if let Some(start) = at.start_line {
            comment["start_line"] = json!(start);
            comment["start_side"] = json!(at.side);
        }
        self.post("commenting on a line", repository, &format!("/pulls/{number}/comments"), token, comment).await
    }

    /// Merges the pull request if its head is still `head`, which GitHub checks as it merges. The merge commit, whose
    /// text under its title is `message`, or GitHub's own.
    pub async fn merge(
        &self,
        repository: &Repository,
        number: u64,
        head: &str,
        method: &str,
        message: Option<&str>,
        token: &UserToken,
    ) -> Result<String, PersonError> {
        #[derive(Deserialize)]
        struct Answer {
            sha: String,
        }
        let mut body = json!({ "sha": head, "merge_method": method });
        if let Some(message) = message {
            body["commit_message"] = json!(message);
        }
        let rest = format!("/pulls/{number}/merge");
        let answer: Answer = self.ask("merging", Method::PUT, repository, &rest, token, Some(&body)).await?;
        Ok(answer.sha.chars().filter(char::is_ascii_hexdigit).take(64).collect())
    }

    /// Moves the pull request onto the branch `into`.
    pub async fn retarget(&self, repository: &Repository, number: u64, into: &str, token: &UserToken) -> Result<(), PersonError> {
        let rest = format!("/pulls/{number}");
        let _: Value = self.ask("moving", Method::PATCH, repository, &rest, token, Some(&json!({ "base": into }))).await?;
        Ok(())
    }

    /// Closes or reopens the pull request.
    pub async fn set_open(&self, repository: &Repository, number: u64, open: bool, token: &UserToken) -> Result<(), PersonError> {
        let body = json!({ "state": if open { "open" } else { "closed" } });
        let rest = format!("/pulls/{number}");
        let _: Value = self.ask("closing or reopening", Method::PATCH, repository, &rest, token, Some(&body)).await?;
        Ok(())
    }
}
