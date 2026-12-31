//! What was said on a pull request: the comments under it, the reviews and the threads on its diff. GitHub's three
//! lists, with the App's `pull_requests: read`. Whether a thread is resolved is only in its GraphQL API, and is not
//! read.

use super::{KEPT_FOR, Key, MAX_BODY, MAX_LINE, MAX_LIST, PullReads, Refused, User, Value, author, cut, ms, refused};
use crate::api::InstallationApi;
use crate::settings::Repository;
use mek_ux::wire;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::sync::Arc;

/// Items to a page, and the most pages read of each list.
const PER_PAGE: usize = 50;
const PAGES: usize = 4;
/// The most characters of bodies sent, all together.
const MAX_TEXT: usize = 2 << 20;

#[derive(Deserialize)]
struct Said {
    id: u64,
    user: Option<User>,
    body: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
struct Reviewed {
    id: u64,
    user: Option<User>,
    body: Option<String>,
    #[serde(default)]
    state: String,
    commit_id: Option<String>,
    submitted_at: Option<String>,
}

#[derive(Deserialize)]
struct OnDiff {
    #[serde(flatten)]
    said: Said,
    in_reply_to_id: Option<u64>,
    #[serde(default)]
    path: String,
    line: Option<u64>,
    start_line: Option<u64>,
    original_line: Option<u64>,
    original_start_line: Option<u64>,
    side: Option<String>,
    subject_type: Option<String>,
    original_commit_id: Option<String>,
}

/// The characters of bodies still to be sent.
struct Left(usize);

impl Left {
    /// `body`, cut to one body's most and to what is left, and whether it was cut.
    fn take(&mut self, body: Option<String>) -> (String, bool) {
        let body = body.unwrap_or_default();
        let kept = cut(&body, MAX_BODY.min(self.0));
        self.0 = self.0.saturating_sub(kept.chars().count());
        let truncated = kept.len() < body.len();
        (kept, truncated)
    }

    fn comment(&mut self, said: Said) -> wire::Comment {
        let (body, body_truncated) = self.take(said.body);
        wire::Comment {
            id: said.id,
            author: author(said.user),
            body,
            body_truncated,
            created_ms: ms(said.created_at.as_ref()),
            updated_ms: ms(said.updated_at.as_ref()),
        }
    }
}

/// The replies under their thread's first comment. A reply whose first isn't here starts a thread of its own.
fn threads(listed: Vec<OnDiff>, left: &mut Left) -> Vec<wire::Thread> {
    let mut threads: Vec<wire::Thread> = Vec::new();
    let mut at: HashMap<u64, usize> = HashMap::new();
    for comment in listed {
        let id = comment.said.id;
        if let Some(index) = comment.in_reply_to_id.and_then(|first| at.get(&first).copied())
            && let Some(thread) = threads.get_mut(index)
        {
            at.insert(id, index);
            thread.comments.push(left.comment(comment.said));
            continue;
        }
        at.insert(id, threads.len());
        let on_file = comment.subject_type.as_deref() == Some("file");
        threads.push(wire::Thread {
            path: comment.path,
            line: comment.line,
            start_line: comment.start_line,
            original_line: comment.original_line,
            original_start_line: comment.original_start_line,
            side: if comment.side.as_deref() == Some("LEFT") { "left" } else { "right" }.to_owned(),
            on_file,
            outdated: !on_file && comment.line.is_none(),
            commit: cut(&comment.original_commit_id.unwrap_or_default(), 64),
            comments: vec![left.comment(comment.said)],
        });
    }
    threads
}

impl PullReads {
    /// Every page of the list at `path`, up to [`PAGES`], and whether there may be more.
    async fn pages<T: DeserializeOwned>(
        &self,
        api: &InstallationApi<'_>,
        repository: &Repository,
        what: &'static str,
        path: &str,
    ) -> Result<(Vec<T>, bool), Refused> {
        let mut all = Vec::new();
        for page in 1..=PAGES {
            // Each page is a call: the budget may have run low since the last.
            self.spare(repository)?;
            let path = format!("{path}?per_page={PER_PAGE}&page={page}");
            let mut listed: Vec<T> = api.get_keeping(&self.etags, what, &path, MAX_LIST).await.map_err(refused)?;
            let full = listed.len() >= PER_PAGE;
            listed.truncate(PER_PAGE);
            all.append(&mut listed);
            if !full {
                return Ok((all, false));
            }
        }
        Ok((all, true))
    }

    /// The conversation of pull request `number`.
    pub async fn conversation(&self, repository: &str, number: u64) -> Result<Arc<wire::Conversation>, Refused> {
        // An issue has comments under the same path: it must be a pull request.
        self.one(repository, number).await?;
        let repository = self.repository(repository)?;
        let key = Key::Conversation(repository.to_string(), number);
        if let Some(Value::Conversation(conversation)) = self.kept(&key) {
            return Ok(conversation);
        }
        let api = self.api(repository).await?;
        let path = format!("/issues/{number}/comments");
        let (comments, more_comments) = self.pages::<Said>(&api, repository, "listing the comments", &path).await?;
        let path = format!("/pulls/{number}/reviews");
        let (reviews, more_reviews) = self.pages::<Reviewed>(&api, repository, "listing the reviews", &path).await?;
        let path = format!("/pulls/{number}/comments");
        let (on_diff, more_on_diff) = self.pages::<OnDiff>(&api, repository, "listing the review comments", &path).await?;
        let mut left = Left(MAX_TEXT);
        let comments = comments.into_iter().map(|said| left.comment(said)).collect();
        let reviews = reviews
            .into_iter()
            // A review being written is its author's alone.
            .filter(|review| review.state != "PENDING")
            .map(|review| {
                let (body, body_truncated) = left.take(review.body);
                wire::Review {
                    id: review.id,
                    author: author(review.user),
                    state: cut(&review.state.to_ascii_lowercase(), MAX_LINE),
                    body,
                    body_truncated,
                    commit: cut(&review.commit_id.unwrap_or_default(), 64),
                    submitted_ms: ms(review.submitted_at.as_ref()),
                }
            })
            .collect();
        let threads = threads(on_diff, &mut left);
        let truncated = more_comments || more_reviews || more_on_diff;
        let conversation = Arc::new(wire::Conversation { comments, reviews, threads, truncated });
        self.keep(key, Value::Conversation(conversation.clone()), KEPT_FOR);
        Ok(conversation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replies_join_their_thread_and_bodies_share_one_limit() {
        let on_diff = |id: u64, reply: Option<u64>, line: Option<u64>| -> OnDiff {
            serde_json::from_value(json!({"id": id, "in_reply_to_id": reply, "path": "a", "line": line, "body": "abcd"}))
                .expect("a comment")
        };
        let mut left = Left(10);
        let threads = threads(
            vec![on_diff(1, None, None), on_diff(2, None, Some(3)), on_diff(3, Some(1), None), on_diff(4, Some(99), None)],
            &mut left,
        );
        let shape: Vec<_> = threads.iter().map(|t| (t.comments.iter().map(|c| c.id).collect::<Vec<_>>(), t.outdated)).collect();
        assert_eq!(shape, [(vec![1, 3], true), (vec![2], false), (vec![4], true)]);
        let bodies: Vec<_> = threads.iter().flat_map(|t| &t.comments).map(|c| (c.body.len(), c.body_truncated)).collect();
        assert_eq!(bodies, [(4, false), (2, true), (4, false), (0, true)]);
    }
}
