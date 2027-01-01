//! Reads of a repository answered in GitHub's own shapes, for programs written against GitHub's REST API
//! (docs/github-api.md).
//!
//! **Only named fields leave here** ([`Shape`]): what GitHub answers an installation can hold a credential (a
//! private repository's `temp_clone_token`, the token in a file's `download_url`), the `email` of a commit's people, and whatever
//! GitHub adds next. **A request's text can't change which call is made**: a name or a path is checked and
//! percent-encoded before it goes in a URL ([`Ask`]), and a parameter GitHub's endpoint doesn't have is dropped.

use super::{MAX_LIST, PullReads, Refused, refused};
use crate::api::Error;
use http::StatusCode;
use serde_json::{Map, Value};

/// GitHub's largest page, and its usual one.
const MAX_PER_PAGE: u32 = 100;
const PER_PAGE: usize = 30;
/// The files GitHub puts in a page of a commit's when none is asked for.
const COMMIT_FILES: usize = 300;
/// The longest name, path or parameter sent to GitHub, in bytes.
const MAX_NAME: usize = 1024;

/// The part of GitHub's answer that is passed on.
#[derive(Clone, Copy)]
enum Shape {
    /// A string, number, boolean or null; anything else becomes null.
    Plain,
    /// The named fields, those of an object in turn. A field GitHub left out stays out.
    Of(&'static [&'static str], &'static [(&'static str, Shape)]),
    Each(&'static Shape),
    /// A file is one object, a directory a list of them.
    OneOrEach(&'static Shape),
}

use Shape::{Each, Of, OneOrEach, Plain};

const PLAINS: Shape = Each(&Plain);
const USER: Shape = Of(&["login", "id", "node_id", "type"], &[]);
const LABEL: Shape = Of(&["id", "name", "color", "description", "default"], &[]);
const REPOSITORY: Shape = Of(
    &[
        "id",
        "node_id",
        "name",
        "full_name",
        "private",
        "visibility",
        "html_url",
        "description",
        "fork",
        "default_branch",
        "archived",
        "disabled",
        "language",
        "size",
        "created_at",
        "updated_at",
        "pushed_at",
    ],
    &[("owner", USER), ("topics", PLAINS)],
);
const END: Shape = Of(&["label", "ref", "sha"], &[("user", USER), ("repo", REPOSITORY)]);
const PULL: Shape = Of(
    &[
        "id",
        "node_id",
        "number",
        "html_url",
        "state",
        "locked",
        "title",
        "body",
        "draft",
        "created_at",
        "updated_at",
        "closed_at",
        "merged_at",
        "merge_commit_sha",
        "author_association",
        "merged",
        "mergeable",
        "rebaseable",
        "mergeable_state",
        "comments",
        "review_comments",
        "maintainer_can_modify",
        "commits",
        "additions",
        "deletions",
        "changed_files",
    ],
    &[
        ("user", USER),
        ("labels", Each(&LABEL)),
        ("assignees", Each(&USER)),
        ("requested_reviewers", Each(&USER)),
        ("milestone", Of(&["id", "number", "title", "state"], &[])),
        ("head", END),
        ("base", END),
        ("auto_merge", Of(&["merge_method"], &[("enabled_by", USER)])),
        ("merged_by", USER),
    ],
);
const FILE: Shape = Of(&["sha", "filename", "previous_filename", "status", "additions", "deletions", "changes", "patch"], &[]);
/// Without the `email`: nothing that reads commits here needs it. The message may still name one.
const SIGNED: Shape = Of(&["name", "date"], &[]);
const COMMIT: Shape = Of(
    &["sha", "node_id", "html_url"],
    &[
        (
            "commit",
            Of(
                &["message", "comment_count"],
                &[
                    ("author", SIGNED),
                    ("committer", SIGNED),
                    ("tree", Of(&["sha"], &[])),
                    ("verification", Of(&["verified", "reason"], &[])),
                ],
            ),
        ),
        ("author", USER),
        ("committer", USER),
        ("parents", Each(&Of(&["sha", "html_url"], &[]))),
        ("stats", Of(&["additions", "deletions", "total"], &[])),
        ("files", Each(&FILE)),
    ],
);
const REVIEW: Shape =
    Of(&["id", "node_id", "body", "state", "html_url", "submitted_at", "commit_id", "author_association"], &[("user", USER)]);
const COMMENT: Shape = Of(
    &[
        "id",
        "node_id",
        "pull_request_review_id",
        "in_reply_to_id",
        "diff_hunk",
        "path",
        "position",
        "original_position",
        "commit_id",
        "original_commit_id",
        "body",
        "created_at",
        "updated_at",
        "html_url",
        "author_association",
        "line",
        "original_line",
        "start_line",
        "original_start_line",
        "side",
        "start_side",
        "subject_type",
    ],
    &[("user", USER)],
);
const BRANCH: Shape = Of(
    &["name", "protected"],
    &[
        ("commit", COMMIT),
        (
            "protection",
            Of(
                &["enabled"],
                &[(
                    "required_status_checks",
                    Of(&["enforcement_level"], &[("contexts", PLAINS), ("checks", Each(&Of(&["context", "app_id"], &[])))]),
                )],
            ),
        ),
    ],
);
const COMPARE: Shape = Of(
    &["html_url", "status", "ahead_by", "behind_by", "total_commits"],
    &[("base_commit", COMMIT), ("merge_base_commit", COMMIT), ("commits", Each(&COMMIT)), ("files", Each(&FILE))],
);
const TREE: Shape = Of(&["sha", "truncated"], &[("tree", Each(&Of(&["path", "mode", "type", "size", "sha"], &[])))]);
const CONTENT: Shape = Of(&["type", "encoding", "size", "name", "path", "content", "sha", "target", "html_url"], &[]);

/// What of `value` has the shape `shape`.
fn shaped(shape: Shape, value: Value) -> Value {
    match (shape, value) {
        (Plain, value) if !value.is_array() && !value.is_object() => value,
        (Of(plain, nested), Value::Object(mut fields)) => {
            let nested = nested.iter().copied();
            let fields: Map<String, Value> = plain
                .iter()
                .map(|name| (*name, Plain))
                .chain(nested)
                .filter_map(|(name, shape)| fields.remove(name).map(|value| (name.to_owned(), shaped(shape, value))))
                .collect();
            Value::Object(fields)
        }
        (Each(each) | OneOrEach(each), Value::Array(items)) => items.into_iter().map(|item| shaped(*each, item)).collect(),
        (OneOrEach(one), value) => shaped(*one, value),
        _ => Value::Null,
    }
}

/// How an answer says that there may be another page.
#[derive(Clone, Copy)]
enum Pages {
    One,
    /// The answer is the list.
    List,
    /// The list is the answer's field, with so many items to a page when none is asked for. `None`: GitHub pages it
    /// only when asked to.
    Field(&'static str, Option<usize>),
}

/// One of GitHub's `GET` endpoints on a repository, ready to ask.
pub struct Ask {
    what: &'static str,
    path: String,
    shape: Shape,
    takes: &'static [&'static str],
    pages: Pages,
    query: Vec<(&'static str, String)>,
}

fn encoded(text: &str, slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(char::from(byte)),
            b'/' if slash => out.push('/'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Names joined by `/`, none of them empty, `.` or `..`, which a server on the way could resolve to another path.
fn names(text: &str) -> bool {
    text.len() <= MAX_NAME && !text.chars().any(char::is_control) && text.split('/').all(|name| !matches!(name, "" | "." | ".."))
}

/// A branch, a tag or a commit id as it goes in a URL; `None` for what git wouldn't take as one. Another
/// repository's `owner:branch` is none either.
fn reference(text: &str) -> Option<String> {
    let odd = |c: char| matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\');
    (names(text) && !text.starts_with('-') && !text.contains("..") && !text.contains(odd)).then(|| encoded(text, false))
}

const PAGED: &[&str] = &["per_page", "page"];

impl Ask {
    fn new(what: &'static str, path: String, shape: Shape) -> Ask {
        Ask { what, path, shape, takes: &[], pages: Pages::One, query: Vec::new() }
    }

    fn list(what: &'static str, path: String, shape: Shape) -> Ask {
        Ask { takes: PAGED, pages: Pages::List, ..Ask::new(what, path, shape) }
    }

    /// The repository itself.
    #[must_use]
    pub fn repository() -> Ask {
        Ask::new("reading the repository", String::new(), REPOSITORY)
    }

    /// Its pull requests.
    #[must_use]
    pub fn pulls() -> Ask {
        let takes = &["state", "head", "base", "sort", "direction", "per_page", "page"];
        Ask { takes, ..Ask::list("listing the pull requests", "/pulls".to_owned(), Each(&PULL)) }
    }

    /// Pull request `number`.
    #[must_use]
    pub fn pull(number: u64) -> Ask {
        Ask::new("reading the pull request", format!("/pulls/{number}"), PULL)
    }

    /// A list of pull request `number`: its `files`, `commits`, `reviews` or `comments` (on its diff). `None` for
    /// any other.
    #[must_use]
    pub fn of_pull(number: u64, list: &str) -> Option<Ask> {
        let (what, shape): (_, &'static Shape) = match list {
            "files" => ("listing the pull request's files", &FILE),
            "commits" => ("listing the pull request's commits", &COMMIT),
            "reviews" => ("listing the reviews", &REVIEW),
            "comments" => ("listing the review comments", &COMMENT),
            _ => return None,
        };
        let ask = Ask::list(what, format!("/pulls/{number}/{list}"), Each(shape));
        Some(if list == "comments" { Ask { takes: &["sort", "direction", "since", "per_page", "page"], ..ask } } else { ask })
    }

    /// The commit at `at`, a branch, tag or commit id.
    #[must_use]
    pub fn commit(at: &str) -> Option<Ask> {
        let ask = Ask::new("reading the commit", format!("/commits/{}", reference(at)?), COMMIT);
        Some(Ask { takes: PAGED, pages: Pages::Field("files", Some(COMMIT_FILES)), ..ask })
    }

    /// The pull requests that the commit `at` is in.
    #[must_use]
    pub fn pulls_of(at: &str) -> Option<Ask> {
        Some(Ask::list("listing the commit's pull requests", format!("/commits/{}/pulls", reference(at)?), Each(&PULL)))
    }

    #[must_use]
    pub fn branch(name: &str) -> Option<Ask> {
        Some(Ask::new("reading the branch", format!("/branches/{}", reference(name)?), BRANCH))
    }

    /// What `range`, `BASE...HEAD`, changed.
    #[must_use]
    pub fn compare(range: &str) -> Option<Ask> {
        let (base, head) = range.split_once("...")?;
        let ask = Ask::new("comparing two commits", format!("/compare/{}...{}", reference(base)?, reference(head)?), COMPARE);
        Some(Ask { takes: PAGED, pages: Pages::Field("commits", None), ..ask })
    }

    /// The tree at `at`, a tree's or a commit's id, or a branch or tag.
    #[must_use]
    pub fn tree(at: &str) -> Option<Ask> {
        let ask = Ask::new("reading the tree", format!("/git/trees/{}", reference(at)?), TREE);
        Some(Ask { takes: &["recursive"], ..ask })
    }

    /// The file or the directory at `path`, empty for the top.
    #[must_use]
    pub fn contents(path: &str) -> Option<Ask> {
        let path = path.strip_suffix('/').unwrap_or(path);
        if !path.is_empty() && !names(path) {
            return None;
        }
        let ask = Ask::new("reading a file", format!("/contents/{}", encoded(path, true)), OneOrEach(&CONTENT));
        Some(Ask { takes: &["ref"], ..ask })
    }

    /// Adds the request's parameters, decoded; one the endpoint doesn't take is dropped, as GitHub drops it. The
    /// page's are read as GitHub reads them: a size over 100 is 100, and what isn't a number from 1 is no value.
    ///
    /// # Errors
    /// For a value no GitHub parameter has.
    pub fn with(mut self, query: &[(String, String)]) -> Result<Ask, &'static str> {
        for (name, value) in query {
            let Some(name) = self.takes.iter().copied().find(|takes| takes == name) else { continue };
            let value = if PAGED.contains(&name) {
                let Some(number) = value.parse::<u32>().ok().filter(|n| *n > 0) else { continue };
                if name == "per_page" { number.min(MAX_PER_PAGE) } else { number }.to_string()
            } else if value.len() > MAX_NAME || value.chars().any(char::is_control) {
                return Err("a parameter is too long or has a control character");
            } else {
                value.clone()
            };
            self.query.retain(|(had, _)| *had != name);
            self.query.push((name, value));
        }
        Ok(self)
    }

    fn url(&self) -> String {
        let query: Vec<String> = self.query.iter().map(|(name, value)| format!("{name}={}", encoded(value, false))).collect();
        if query.is_empty() { self.path.clone() } else { format!("{}?{}", self.path, query.join("&")) }
    }

    /// Whether `answer` is a full page, so that there may be another.
    fn full(&self, answer: &Value) -> bool {
        let asked = self.query.iter().any(|(name, _)| PAGED.contains(name));
        let per_page = self.query.iter().find(|(name, _)| *name == "per_page").and_then(|(_, n)| n.parse().ok());
        let (list, usual) = match self.pages {
            Pages::List => (Some(answer), PER_PAGE),
            Pages::Field(name, Some(usual)) => (answer.get(name), usual),
            Pages::Field(name, None) if asked => (answer.get(name), PER_PAGE),
            Pages::One | Pages::Field(..) => return false,
        };
        list.and_then(Value::as_array).is_some_and(|items| items.len() >= per_page.unwrap_or(usual))
    }
}

/// GitHub's answer, with the fields mek passes on.
#[derive(Debug)]
pub struct Answered {
    pub body: Value,
    /// Whether there may be another page.
    pub more: bool,
}

impl Refused {
    /// The status GitHub refused the request itself with: nothing is wrong between mek and GitHub.
    #[must_use]
    pub fn of_the_request(&self) -> Option<StatusCode> {
        match self {
            Refused::Missing => Some(StatusCode::NOT_FOUND),
            Refused::Github(Error::Status { status, .. }) => {
                Some(*status).filter(|s| matches!(*s, StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY))
            }
            _ => None,
        }
    }
}

impl PullReads {
    /// Asks GitHub for `ask` of `repository`, one of mek's. Nothing is kept but what a 304 is answered from: a
    /// script that merges must see the head as it is now.
    ///
    /// # Errors
    /// [`Refused`].
    pub async fn as_github(&self, repository: &str, ask: &Ask) -> Result<Answered, Refused> {
        let repository = self.repository(repository)?;
        let api = self.api(repository).await?;
        let mut body: Value = api.get_keeping(&self.etags, ask.what, &ask.url(), MAX_LIST).await.map_err(refused)?;
        // Counted before anything is left out.
        let more = ask.full(&body);
        if let (Value::Array(items), true) = (&mut body, ask.path.ends_with("/reviews")) {
            // A review being written is its author's alone.
            items.retain(|review| review.get("state").and_then(Value::as_str) != Some("PENDING"));
        }
        match shaped(ask.shape, body) {
            Value::Null => Err(Refused::Github(Error::Answer { what: ask.what })),
            body => Ok(Answered { body, more }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_named_fields_pass() {
        let repository = json!({
            "id": 1, "full_name": "o/r", "temp_clone_token": "secret", "permissions": {"admin": true},
            "description": {"odd": "secret"}, "owner": {"login": "o", "email": "secret"}, "topics": ["a", {"b": "secret"}],
        });
        assert_eq!(
            shaped(REPOSITORY, repository),
            json!({"id": 1, "full_name": "o/r", "description": null, "owner": {"login": "o"}, "topics": ["a", null]})
        );
        let file = json!({"type": "file", "name": "a", "content": "YQ==\n", "download_url": "https://x/a?token=secret", "_links": {}});
        let kept = json!({"type": "file", "name": "a", "content": "YQ==\n"});
        assert_eq!(shaped(OneOrEach(&CONTENT), file.clone()), kept);
        assert_eq!(shaped(OneOrEach(&CONTENT), json!([file])), json!([kept]));
        let commit = json!({"sha": "1", "commit": {"author": {"name": "A", "email": "secret", "date": "d"}}, "author": null});
        assert_eq!(shaped(COMMIT, commit), json!({"sha": "1", "commit": {"author": {"name": "A", "date": "d"}}, "author": null}));
        assert!(shaped(Each(&PULL), json!({"message": "x"})).is_null());
    }

    #[test]
    fn a_requests_text_stays_in_its_place() {
        let url = |ask: Option<Ask>| ask.map(|a| a.url());
        for odd in ["", "..", "../x", "a/../b", "a//b", "/a", "a/", "a\n", "--all", "a..b", "o:main", "a?b", "a b", "main~1", "HEAD^"] {
            for ask in [Ask::commit(odd), Ask::pulls_of(odd), Ask::branch(odd), Ask::tree(odd), Ask::compare(&format!("main...{odd}"))] {
                assert!(ask.is_none(), "{odd:?}");
            }
        }
        for odd in ["..", "../x", "a/../../b", "a//b", "/a", "./a", "a\0"] {
            assert!(Ask::contents(odd).is_none(), "{odd:?}");
        }
        assert!(Ask::compare("main").is_none() && Ask::compare("a..b").is_none() && Ask::of_pull(1, "merge").is_none());
        assert_eq!(url(Ask::branch("work/a#%2F")).as_deref(), Some("/branches/work%2Fa%23%252F"));
        assert_eq!(url(Ask::compare("main...v1.0")).as_deref(), Some("/compare/main...v1.0"));
        assert_eq!(url(Ask::contents("a b/c?ref=x&é")).as_deref(), Some("/contents/a%20b/c%3Fref%3Dx%26%C3%A9"));
        assert_eq!(url(Ask::contents("")).as_deref(), Some("/contents/"));
    }

    #[test]
    fn parameters_are_read_as_github_reads_them() {
        let with = |ask: Ask, query: &[(&str, &str)]| {
            let query: Vec<_> = query.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect();
            ask.with(&query).map(|a| a.url())
        };
        let asked = with(Ask::pulls(), &[("head", "o:a&page=9"), ("per_page", "500"), ("page", "0"), ("token", "x"), ("state", "all")]);
        assert_eq!(asked.as_deref(), Ok("/pulls?head=o%3Aa%26page%3D9&per_page=100&state=all"));
        assert_eq!(with(Ask::pulls(), &[("page", "1"), ("page", "2")]).as_deref(), Ok("/pulls?page=2"));
        assert_eq!(with(Ask::pull(1), &[("page", "2")]).as_deref(), Ok("/pulls/1"));
        assert!(with(Ask::pulls(), &[("head", "a\r\nb")]).is_err());
    }

    #[test]
    fn a_full_page_may_have_another_after_it() {
        let full = |ask: Ask, query: &[(&str, &str)], answer: Value| {
            let query: Vec<_> = query.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect();
            ask.with(&query).expect("a query").full(&answer)
        };
        let items = |n: usize| json!(vec![json!({}); n]);
        assert!(full(Ask::pulls(), &[], items(30)) && !full(Ask::pulls(), &[], items(29)));
        assert!(full(Ask::pulls(), &[("per_page", "2")], items(2)) && !full(Ask::pulls(), &[("per_page", "100")], items(30)));
        let commit = || Ask::commit("main").expect("a commit");
        assert!(full(commit(), &[], json!({"files": items(300)})) && !full(commit(), &[], json!({"files": items(100)})));
        // GitHub pages a compare's commits only when asked to.
        let compare = || Ask::compare("a...b").expect("a range");
        assert!(!full(compare(), &[], json!({"commits": items(250)})) && full(compare(), &[("page", "1")], json!({"commits": items(30)})));
        assert!(!full(Ask::pull(1), &[], items(100)));
    }
}
