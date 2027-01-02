//! The few calls mek makes to GitHub's API. An answer has a size limit, is read field by field, and is
//! never quoted in an error: it can hold a token or what a stranger wrote.

use crate::PERMISSIONS;
use crate::accounts::Installed;
use crate::lock::Verdict;
use crate::settings::Repository;
use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, StatusCode, header};
use mek_client::{ClientOptions, HttpClient, Response};
use mek_core::clock::SharedClock;
use mek_core::span;
use mek_github_app::{AppKey, Secret};
use mek_settings::action::Name;
use mek_settings::trust::Account;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The longest answer mek reads. A pull request with a long description is some 300 KB.
pub(crate) const MAX_ANSWER: usize = 2 << 20;

/// The longest answer mek reads at all: a repository's whole tree, which [`MAX_ANSWER`] can't hold. GitHub
/// lists at most 100,000 entries, about 30 MB with the fields it sends; auto-mobile-oss/simee's 15,234 were
/// 4.3 MB on 2026-12-18 (`gh api repos/auto-mobile-oss/simee/git/trees/<tree>?recursive=1 | wc -c`). Only
/// [`InstallationApi::tree_entries`] may read more than [`MAX_ANSWER`].
pub(crate) const MAX_TREE: usize = 48 << 20;
/// The most files mek takes from such a listing, as `mek_git` does from the mirror's.
const MAX_LISTED: usize = 100_000;

/// The longest mek waits for a rate limit to end before it gives up on a pull request ("not judged"). GitHub's
/// limit is hourly, so a wait can be minutes: on 2026-12-19 12:25 UTC it was 218 s, and 60 s gave up on every
/// pull request instead of judging them at the reset. A newer push stops the wait (`Worker::run`), and the other
/// pull requests are looked at meanwhile, up to `MAX_LOOKING` at once.
pub(crate) const MAX_WAIT: Duration = Duration::from_mins(15);

/// The most files GitHub's compare lists, all on its first page: a list this long may not be all of them.
/// <https://docs.github.com/en/rest/commits/commits#compare-two-commits>
const MAX_COMPARED_FILES: usize = 300;

/// The name of the check on a commit.
pub(crate) const CHECK: &str = "mek / Cargo.lock";

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Sends a request: [`HttpClient`], or the tests' fake GitHub.
pub trait Http: Send + Sync + 'static {
    fn send<'a>(
        &'a self,
        method: Method,
        url: &'a str,
        headers: &'a [(HeaderName, HeaderValue)],
        body: Option<Bytes>,
    ) -> BoxFut<'a, Result<Response, mek_client::Error>>;
}

impl Http for HttpClient {
    fn send<'a>(
        &'a self,
        method: Method,
        url: &'a str,
        headers: &'a [(HeaderName, HeaderValue)],
        body: Option<Bytes>,
    ) -> BoxFut<'a, Result<Response, mek_client::Error>> {
        Box::pin(HttpClient::send(self, method, url, headers, body))
    }
}

/// The client for GitHub's API, with its limits.
pub fn http_client() -> Result<HttpClient, mek_client::Error> {
    HttpClient::new(ClientOptions { timeout: Duration::from_secs(20), max_body: Some(MAX_TREE), ..ClientOptions::default() })
}

/// Why a call failed. `what` says which.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{what}: {source}")]
    Transport { what: &'static str, source: mek_client::Error },
    #[error("{what}: GitHub answered {status}")]
    Status { what: &'static str, status: StatusCode },
    #[error("{what}: GitHub's rate limit is reached for {wait:?}")]
    RateLimited { what: &'static str, wait: Duration },
    #[error("{what}: GitHub's answer isn't what it documents")]
    Answer { what: &'static str },
    #[error("the App's key can't sign")]
    Key,
    #[error("an earlier Cargo.lock is still being judged")]
    Busy,
    /// GitHub hasn't made the merge of the pull request into its target yet, or made it for an older commit.
    #[error("GitHub hasn't merged the pull request into its target yet")]
    NotMerged,
    #[error("runs: {0}")]
    Runs(mek_runs::Error),
    /// The listing of a commit's files, or of a change's, is longer than mek reads. It is as long the next time.
    #[error("couldn't check: {0}")]
    TooManyFiles(String),
    /// The mirror's git failed, or couldn't run.
    #[error("mirror: {0}")]
    Mirror(mek_git::Error),
}

impl Error {
    /// Whether the same call may work a moment later.
    pub(crate) fn is_transient(&self) -> bool {
        match self {
            Error::Transport { source, .. } => !matches!(source, mek_client::Error::TooLarge(_)),
            Error::Status { status, .. } => status.is_server_error() || *status == StatusCode::TOO_MANY_REQUESTS,
            Error::RateLimited { wait, .. } => *wait <= MAX_WAIT,
            Error::Busy | Error::NotMerged => true,
            Error::Runs(error) => matches!(error, mek_runs::Error::Store(_)),
            // A fetch that failed is most often the network; the others won't change by waiting.
            Error::Mirror(error) => matches!(error, mek_git::Error::Git { .. }),
            Error::Answer { .. } | Error::Key | Error::TooManyFiles(_) => false,
        }
    }
}

/// A commit's id: 40 hex digits, or 64 in a SHA-256 repository. So it is safe in a URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sha(String);

impl Sha {
    fn parse(text: String, what: &'static str) -> Result<Sha, Error> {
        let ok = matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit());
        if ok { Ok(Sha(text)) } else { Err(Error::Answer { what }) }
    }
}

impl Sha {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// A commit's id as mek's stores have it: already 40 or 64 hex digits.
    pub(crate) fn of(commit: &mek_runs::Commit) -> Sha {
        Sha(commit.as_str().to_owned())
    }

    /// The commit, as mek's stores have it; `None` for one GitHub spelled in capitals.
    pub(crate) fn commit(&self) -> Option<mek_runs::Commit> {
        mek_runs::Commit::new(&self.0)
    }
}

impl fmt::Display for Sha {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A pull request as it is now.
pub(crate) struct Pull {
    pub(crate) open: bool,
    /// Whether it would be merged into the repository's default branch.
    pub(crate) into_default: bool,
    /// The repository's default branch, as GitHub said now.
    pub(crate) default_branch: String,
    pub(crate) head: Sha,
    pub(crate) base: Sha,
    /// The target branch's name. Ask GitHub's branch for its current tip: `base` can lag behind it
    /// after the branch moves, while GitHub's merge commit is made on the newer tip.
    pub(crate) base_branch: String,
    /// The commit GitHub made by merging `head` into its target, once it has made one without a conflict.
    pub(crate) merge: Option<Sha>,
    /// `None` while GitHub is still working on the merge, `Some(false)` for a conflict.
    pub(crate) mergeable: Option<bool>,
    /// Whether its commits come from another repository, as GitHub says now. The event isn't believed.
    pub(crate) fork: bool,
    /// The target repository's number, which a name given to another one later can't change.
    pub(crate) repository_id: u64,
    pub(crate) labels: Vec<String>,
}

/// The repository's default branch and its number, as GitHub says now: the event's word is never believed.
pub(crate) struct Repo {
    pub(crate) default_branch: String,
    pub(crate) id: u64,
}

/// One entry of a commit's tree: where it is, what kind of thing it is, and Git's id for its contents
/// (a submodule's commit). Enough to name a job's inputs without reading the contents.
#[derive(Clone, Debug)]
pub(crate) struct TreeEntry {
    pub(crate) path: String,
    pub(crate) kind: mek_runs::Kind,
    pub(crate) sha: String,
}

/// An Actions run as GitHub shows it.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ActionsRun {
    pub(crate) id: u64,
    pub(crate) event: String,
    /// The run's name, from the workflow's `run-name`.
    #[serde(default)]
    pub(crate) display_title: String,
    #[serde(default)]
    pub(crate) html_url: Option<String>,
    /// The latest attempt's; `None` until it has ended.
    #[serde(default)]
    pub(crate) conclusion: Option<String>,
    /// Who started the run: not who ran it again.
    #[serde(default)]
    pub(crate) actor: Option<Actor>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Actor {
    pub(crate) login: String,
}

/// A job of an Actions run that failed: its name, as a stranger may have written it, and its page.
pub(crate) struct FailedJob {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) url: Option<String>,
}

/// An issue that this App opened: its number and its text.
pub(crate) struct Written {
    pub(crate) number: u64,
    pub(crate) body: String,
}

/// An issue as GitHub lists it: who opened it, and the App that did, if one did.
#[derive(Deserialize)]
pub(crate) struct Listed {
    number: u64,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
    #[serde(default)]
    performed_via_github_app: Option<ByApp>,
    #[serde(default)]
    user: Option<User>,
}

#[derive(Deserialize)]
struct ByApp {
    id: u64,
}

#[derive(Deserialize)]
struct User {
    login: String,
    #[serde(rename = "type")]
    kind: String,
}

/// The most bytes one issue takes in GitHub's list of issues: a body of 65,536 characters, each at most
/// 12 bytes of JSON (a character outside the BMP as two `\uXXXX` escapes), and 128 KiB for the rest (title,
/// users, up to 100 labels, assignees, milestone, reactions).
const MAX_LISTED_ISSUE: usize = 65_536 * 12 + 128 * 1024;

/// Issues to a page: as many of the longest as fit in [`MAX_ANSWER`], so no page is ever too large to read.
/// 2,097,152 / 917,504 is 2.
const ISSUES_PER_PAGE: usize = MAX_ANSWER / MAX_LISTED_ISSUE;

/// The most pages of the App's own issues read, newest first: the one of a red main that goes on is among the
/// newest, however many earlier ones there are.
const MAX_ISSUE_PAGES: usize = 5;

/// Whether `listed` is the App's own: opened as the App's bot, `login`, a `Bot`. That is the proof: GitHub
/// leaves `performed_via_github_app` null for what the App does with its installation token, and sets it
/// for what a person does through the App with a token of their own, whose author is that person. So the
/// field may be null or `app_id`, never another App.
pub(crate) fn own(listed: Listed, app_id: u64, login: &str) -> Option<Written> {
    let by_app = listed.performed_via_github_app.is_none_or(|app| app.id == app_id);
    let by_bot = listed.user.is_some_and(|user| user.kind == "Bot" && user.login == login);
    (by_app && by_bot).then(|| Written { number: listed.number, body: listed.body.unwrap_or_default() })
}

/// A file at a commit.
pub(crate) enum File {
    Missing,
    /// Longer than the most mek reads of it.
    TooLarge,
    Bytes(Bytes),
}

/// GitHub, for the App itself.
pub(crate) struct Github {
    pub(crate) http: Arc<dyn Http>,
    pub(crate) api: String,
    pub(crate) app_id: u64,
    /// Shared with the client for work that isn't pushed ([`crate::unpushed`]).
    pub(crate) key: Arc<AppKey>,
    pub(crate) clock: SharedClock,
    /// Installation tokens still good, so a look doesn't wait ~190 ms for a new one (#211).
    pub(crate) tokens: Tokens,
    /// GET answers with their `ETag`, so asking again costs nothing of the rate limit when nothing changed.
    pub(crate) answers: Answers,
    /// What is left of each installation's hourly budget, as GitHub last said.
    pub(crate) budget: Budget,
}

/// Whether a GET of `path` may be asked with `If-None-Match`. Not a pull request: GitHub computes its test merge
/// (`mergeable`, `merge_commit_sha`) when the pull request is read, and a read answered 304 left simee's pull
/// requests without one for minutes after main moved (2026-12-19, 17:04 and 17:25 UTC), so mek gave up on them.
fn conditional(path: &str) -> bool {
    let pull = path.rsplit_once("/pulls/").is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    // Who is an owner decides who owns a tenant, and whose login it is who has a level: both are asked every time.
    !pull && !path.starts_with("/orgs/") && !path.starts_with("/users/")
}

/// The words of GitHub's paths that mek asks for. Any other part of a path is a name or a number.
const WORDS: &[&str] = &[
    "access_tokens",
    "actions",
    "app",
    "attempts",
    "branches",
    "check-runs",
    "check-suites",
    "collaborators",
    "comments",
    "commits",
    "compare",
    "contents",
    "deliveries",
    "dispatches",
    "files",
    "git",
    "hook",
    "installation",
    "installations",
    "issues",
    "jobs",
    "labels",
    "logs",
    "memberships",
    "merge",
    "orgs",
    "permission",
    "pulls",
    "ref",
    "replies",
    "repos",
    "reviews",
    "rules",
    "runs",
    "status",
    "tags",
    "trees",
    "user",
    "users",
    "workflows",
];

/// `path` without what it names, for a trace and a metric's label: `/repos/{owner}/{repo}/pulls/{id}`. What isn't one of
/// [`WORDS`] in its place is left out, and so is the query: a branch's or a file's name can be private.
pub(crate) fn template(path: &str) -> String {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    let mut parts = path.split('/').skip(1);
    let mut out = String::new();
    let mut say = |part: &str| {
        out.push('/');
        out.push_str(part);
    };
    let mut before = "";
    while let Some(part) = parts.next() {
        match before {
            "repos" => {
                say("{owner}");
                if parts.next().is_some() {
                    say("{repo}");
                }
                before = "";
                continue;
            }
            "collaborators" | "memberships" | "orgs" | "users" => say("{login}"),
            // A name that can have a `/` in it: the rest of the path.
            "branches" | "compare" | "contents" | "tags" => {
                say("{name}");
                break;
            }
            // The one that follows is a name or a number, whatever it looks like.
            "workflows" | "trees" | "labels" => say("{id}"),
            _ => match WORDS.iter().find(|word| **word == part) {
                Some(word) => {
                    say(word);
                    before = word;
                    continue;
                }
                None => say("{id}"),
            },
        }
        before = "";
    }
    out
}

/// Earlier GET answers by URL and `Accept`, each with the `ETag` GitHub gave it. Asked again with
/// `If-None-Match`, GitHub answers 304 when nothing changed, and a 304 counts nothing against the hour's
/// budget (docs.github.com, "Rate limits for the REST API", conditional requests). GitHub checks the token
/// before it compares tags, so an answer is only handed back to a caller GitHub let read it. At most
/// [`Answers::MAX_BYTES`] and [`Answers::MAX_ENTRIES`] answers are kept; the oldest go first. A caller of the
/// GitHub-shaped API picks part of the URL, so the URL and the headers count too, not the body alone.
#[derive(Default)]
pub(crate) struct Answers(std::sync::Mutex<AnswersInner>);

#[derive(Default)]
pub(crate) struct AnswersInner {
    by_key: std::collections::HashMap<String, (HeaderValue, Response)>,
    order: std::collections::VecDeque<String>,
    bytes: usize,
}

impl Answers {
    /// The bytes kept, at most: simee's largest reads are trees of a few MiB.
    const MAX_BYTES: usize = 32 << 20;
    /// The answers kept, at most, however small they are.
    const MAX_ENTRIES: usize = 4096;

    /// What keeping `answer` takes: its key, which is held twice, its tag, headers and body.
    fn size(key: &str, tag: &HeaderValue, answer: &Response) -> usize {
        let headers = answer.headers.iter().map(|(name, value)| name.as_str().len().saturating_add(value.len()));
        headers.chain([key.len(), key.len(), tag.len(), answer.body.len()]).fold(0, usize::saturating_add)
    }

    fn tag(&self, key: &str) -> Option<HeaderValue> {
        mek_core::clock::lock(&self.0).by_key.get(key).map(|(tag, _)| tag.clone())
    }

    /// The answer kept for `key`, as a fresh 200.
    fn kept(&self, key: &str) -> Option<Response> {
        let inner = mek_core::clock::lock(&self.0);
        inner.by_key.get(key).map(|(_, answer)| answer.clone())
    }

    fn keep(&self, key: String, tag: HeaderValue, answer: &Response) {
        let size = Self::size(&key, &tag, answer);
        if size > Self::MAX_BYTES {
            return;
        }
        let mut inner = mek_core::clock::lock(&self.0);
        if let Some((tag, old)) = inner.by_key.remove(&key) {
            inner.bytes = inner.bytes.saturating_sub(Self::size(&key, &tag, &old));
            inner.order.retain(|k| k != &key);
        }
        while inner.bytes.saturating_add(size) > Self::MAX_BYTES || inner.order.len() >= Self::MAX_ENTRIES {
            let Some(oldest) = inner.order.pop_front() else { break };
            if let Some((tag, old)) = inner.by_key.remove(&oldest) {
                inner.bytes = inner.bytes.saturating_sub(Self::size(&oldest, &tag, &old));
            }
        }
        inner.bytes = inner.bytes.saturating_add(size);
        inner.order.push_back(key.clone());
        inner.by_key.insert(key, (tag, answer.clone()));
    }
}

/// Installation tokens by installation, repository and permissions, each with GitHub's `expires_at`, an hour after it
/// was made. A 401 for a token forgets it.
#[derive(Default)]
pub(crate) struct Tokens(std::sync::Mutex<std::collections::HashMap<String, (String, i64)>>);

impl Tokens {
    /// What a token must have left when a call to GitHub starts with it, so no call starts with one about to end.
    const MARGIN_MS: i64 = 5 * 60 * 1000;

    /// What a token must have left when a machine is asked for with it: the machine may be waited for
    /// ([`mek_machines::fly::SLOT_LIMIT`]), and boots before it fetches the source. A choice, not a measurement.
    const MACHINE_MS: i64 = 20 * 60 * 1000;

    /// The token kept for `key`, with its `expires_at`, if it has more than `left_ms` left.
    fn get(&self, key: &str, now_ms: i64, left_ms: i64) -> Option<(Secret, i64)> {
        let tokens = mek_core::clock::lock(&self.0);
        let (token, expires) = tokens.get(key).filter(|(_, expires)| lasts(*expires, now_ms, left_ms))?;
        Some((Secret::new(token.clone()), *expires))
    }

    /// Keeps `token` until its `expires_at`, which it gives; one without is not kept.
    fn keep(&self, key: String, token: &str, expires_at: Option<&str>) -> Option<i64> {
        let expires = expires_at.and_then(crate::time::rfc3339_ms)?;
        mek_core::clock::lock(&self.0).insert(key, (token.to_owned(), expires));
        Some(expires)
    }

    fn forget(&self, token: &str) {
        mek_core::clock::lock(&self.0).retain(|_, (kept, _)| kept != token);
    }
}

/// Whether what expires at `expires` has more than `left_ms` left at `now_ms`.
fn lasts(expires: i64, now_ms: i64, left_ms: i64) -> bool {
    now_ms < expires.saturating_sub(left_ms)
}

/// What a token that only reads public accounts may do: the permission every installation has.
pub(crate) const METADATA: &[(&str, &str)] = &[("metadata", "read")];

/// The pages of 100 installations mek reads before it says there are too many to have read them all.
const MAX_INSTALLATION_PAGES: usize = 100;

/// An account as GitHub's API names it.
#[derive(Deserialize)]
struct AccountAnswer {
    login: String,
    id: u64,
    #[serde(rename = "type")]
    kind: String,
}

/// An installation. An enterprise's account has no login.
#[derive(Deserialize)]
struct InstallationAnswer {
    id: u64,
    account: Option<serde_json::Value>,
}

impl InstallationAnswer {
    /// The installation, if it is on a user's or an organization's account.
    fn installed(self) -> Option<Installed> {
        let account: AccountAnswer = serde_json::from_value(self.account?).ok()?;
        let organization = match account.kind.as_str() {
            "Organization" => true,
            "User" => false,
            _ => return None,
        };
        Some(Installed { id: self.id, account: crate::accounts::account(&account.login, account.id)?, organization })
    }
}

/// Whether GitHub says that no account has a login: also when it points to where a renamed one went, which is
/// another login.
fn nobody(status: StatusCode) -> bool {
    matches!(status, StatusCode::NOT_FOUND | StatusCode::MOVED_PERMANENTLY)
}

/// Whether `name` can be a login in a URL: letters, digits, hyphens, and a managed user's `_`.
fn in_url(name: &Name) -> bool {
    name.as_str().bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl Github {
    pub(crate) fn new(http: Arc<dyn Http>, api: String, app_id: u64, key: impl Into<Arc<AppKey>>, clock: SharedClock) -> Github {
        let (tokens, answers, budget) = (Tokens::default(), Answers::default(), Budget::default());
        Github { http, api, app_id, key: key.into(), clock, tokens, answers, budget }
    }

    /// Everywhere the App is installed, as users' and organizations' accounts.
    pub(crate) async fn installations(&self) -> Result<Vec<Installed>, Error> {
        let what = "listing the App's installations";
        let mut out = Vec::new();
        for page in 1..=MAX_INSTALLATION_PAGES {
            let app = self.key.token(self.app_id, self.clock.unix()).ok_or(Error::Key)?;
            let path = format!("/app/installations?per_page=100&page={page}");
            let listed: Vec<InstallationAnswer> = read(what, &self.call(what, Method::GET, &path, &app, false, None).await?)?;
            let last = listed.len() < 100;
            out.extend(listed.into_iter().filter_map(InstallationAnswer::installed));
            if last {
                return Ok(out);
            }
        }
        Err(Error::Answer { what })
    }

    /// The App's installation on the account with the login `tenant`; `None` if there is none.
    pub(crate) async fn installed_on(&self, tenant: &Name) -> Result<Option<Installed>, Error> {
        let what = "finding the App's installation on a tenant";
        if !in_url(tenant) {
            return Ok(None);
        }
        for kind in ["orgs", "users"] {
            let app = self.key.token(self.app_id, self.clock.unix()).ok_or(Error::Key)?;
            let answer = self.call(what, Method::GET, &format!("/{kind}/{tenant}/installation"), &app, false, None).await?;
            if nobody(answer.status) {
                continue;
            }
            let found: InstallationAnswer = read(what, &answer)?;
            return Ok(found.installed().filter(|i| i.account.login == *tenant));
        }
        Ok(None)
    }

    /// A token of installation `id` that reads metadata and no more, in no repository by name; `None` if GitHub
    /// refuses it, as it does for a suspended installation.
    pub(crate) async fn metadata_token(&self, id: u64) -> Result<Option<Secret>, Error> {
        #[derive(Deserialize)]
        struct Token {
            token: String,
            #[serde(default)]
            expires_at: Option<String>,
        }
        let what = "asking for a token that reads accounts";
        let key = format!("{id} metadata");
        let now_ms = crate::time::unix_ms(&*self.clock);
        if let Some((token, _)) = self.tokens.get(&key, now_ms, Tokens::MARGIN_MS) {
            return Ok(Some(token));
        }
        let app = self.key.token(self.app_id, self.clock.unix()).ok_or(Error::Key)?;
        let permissions: serde_json::Map<_, _> = METADATA.iter().map(|(name, level)| ((*name).to_owned(), json!(level))).collect();
        let body = json!({"permissions": permissions});
        let answer = self.call(what, Method::POST, &format!("/app/installations/{id}/access_tokens"), &app, false, Some(body)).await?;
        if refuses(answer.status) {
            return Ok(None);
        }
        let token: Token = read(what, &answer)?;
        self.tokens.keep(key, &token.token, token.expires_at.as_deref());
        Ok(Some(Secret::new(token.token)))
    }

    /// The person whose login is `who` now; `None` if no account has it, or one that is no person's.
    pub(crate) async fn person(&self, token: &Secret, who: &Name) -> Result<Option<Account>, Error> {
        let what = "reading whose login it is";
        if !in_url(who) {
            return Ok(None);
        }
        let answer = self.call(what, Method::GET, &format!("/users/{who}"), token, false, None).await?;
        if nobody(answer.status) {
            return Ok(None);
        }
        let found: AccountAnswer = read(what, &answer)?;
        Ok(crate::accounts::account(&found.login, found.id).filter(|a| found.kind == "User" && a.login == *who))
    }

    async fn call(
        &self,
        what: &'static str,
        method: Method,
        path: &str,
        token: &Secret,
        raw: bool,
        body: Option<serde_json::Value>,
    ) -> Result<Response, Error> {
        self.call_up_to(what, method, path, token, raw, body, MAX_ANSWER).await
    }

    /// [`Github::call`], reading an answer of at most `max` bytes (at most [`MAX_TREE`]: the client stops there).
    #[expect(clippy::too_many_arguments, reason = "`call`'s arguments and the one limit that differs")]
    async fn call_up_to(
        &self,
        what: &'static str,
        method: Method,
        path: &str,
        token: &Secret,
        raw: bool,
        body: Option<serde_json::Value>,
        max: usize,
    ) -> Result<Response, Error> {
        self.call_keeping(&self.answers, what, method, path, token, raw, body, max).await
    }

    /// [`Github::call_up_to`], with the `ETag`s and answers in `answers`: the app's reads keep theirs apart, so that
    /// they never push out what a run reads.
    #[expect(clippy::too_many_arguments, reason = "`call_up_to`'s arguments and where answers are kept")]
    async fn call_keeping(
        &self,
        answers: &Answers,
        what: &'static str,
        method: Method,
        path: &str,
        token: &Secret,
        raw: bool,
        body: Option<serde_json::Value>,
        max: usize,
    ) -> Result<Response, Error> {
        let mut authorization = HeaderValue::try_from(format!("Bearer {}", token.expose())).map_err(|_| Error::Answer { what })?;
        // Keeps it out of every `Debug`, so out of hyper's and h2's trace logs too.
        authorization.set_sensitive(true);
        let accept = if raw { "application/vnd.github.raw+json" } else { "application/vnd.github+json" };
        let mut headers = vec![
            (header::AUTHORIZATION, authorization),
            (header::ACCEPT, HeaderValue::from_static(accept)),
            (header::USER_AGENT, HeaderValue::from_static("mek")),
            (HeaderName::from_static("x-github-api-version"), HeaderValue::from_static("2022-11-28")),
        ];
        let key = (method == Method::GET && conditional(path)).then(|| format!("{accept} {path}"));
        let tag = key.as_deref().and_then(|key| answers.tag(key));
        if let Some(tag) = &tag {
            headers.push((header::IF_NONE_MATCH, tag.clone()));
        }
        let body = body.map(|b| Bytes::from(b.to_string()));
        let mut answer = self.ask(what, method, path, &headers, body).await?;
        budget(&answer);
        // From this answer's own headers: a 304 is swapped below for the answer kept, whose headers are old.
        let now = self.clock.unix();
        let wait = rate_limit(&answer, now);
        self.budget.note(path, &answer, wait, now);
        if let Some(key) = &key {
            if answer.status == StatusCode::NOT_MODIFIED {
                match answers.kept(key) {
                    Some(kept) => answer = kept,
                    None => return Err(Error::Status { what, status: answer.status }),
                }
            } else if answer.status == StatusCode::OK
                && let Some(tag) = answer.headers.get(header::ETAG)
            {
                answers.keep(key.clone(), tag.clone(), &answer);
            }
        }
        if answer.status == StatusCode::UNAUTHORIZED {
            self.tokens.forget(token.expose());
        }
        if answer.body.len() > max {
            return Err(Error::Transport { what, source: mek_client::Error::TooLarge(max) });
        }
        match wait {
            Some(wait) => Err(Error::RateLimited { what, wait }),
            None => Ok(answer),
        }
    }

    /// One request, as a [span]: every request to GitHub's API goes through here. The span has the path's [`template`] and
    /// numbers, and nothing of the headers or bodies but their length.
    async fn ask(
        &self,
        what: &'static str,
        method: Method,
        path: &str,
        headers: &[(HeaderName, HeaderValue)],
        body: Option<Bytes>,
    ) -> Result<Response, Error> {
        let span = span::open(&format!("github {method} {}", template(path)));
        span.note("sent", body.as_ref().map_or(0, Bytes::len));
        let url = format!("{}{path}", self.api);
        let answer = span.around(self.http.send(method, &url, headers, body)).await;
        let answer = answer.map_err(|source| {
            span.note("failed", true);
            Error::Transport { what, source }
        })?;
        span.note("status", answer.status.as_u16());
        span.note("received", answer.body.len());
        let header = |name: &str| answer.headers.get(name)?.to_str().ok();
        if let Some(left) = header("x-ratelimit-remaining").and_then(|left| left.trim().parse::<u64>().ok()) {
            span.note("remaining", left);
        }
        // What GitHub's support asks for.
        let id = |id: &&str| (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b':');
        if let Some(id) = header("x-github-request-id").filter(id) {
            span.note("request_id", id);
        }
        Ok(answer)
    }

    /// Asks for a token for `repository` alone, with [`PERMISSIONS`] alone, also when the App may do
    /// more. It lasts an hour; mek uses it for one look at one pull request.
    pub(crate) async fn installation<'a>(&'a self, id: u64, repository: &'a Repository) -> Result<InstallationApi<'a>, Error> {
        self.installation_with(id, repository, PERMISSIONS).await
    }

    /// The id of the App's installation on `repository`: what a run resumed after a restart is looked at with.
    pub(crate) async fn installation_of(&self, repository: &Repository) -> Result<u64, Error> {
        #[derive(Deserialize)]
        struct Answer {
            id: u64,
        }
        let what = "finding the App's installation";
        let app = self.key.token(self.app_id, self.clock.unix()).ok_or(Error::Key)?;
        let path = format!("/repos/{repository}/installation");
        let answer: Answer = read(what, &self.call(what, Method::GET, &path, &app, false, None).await?)?;
        Ok(answer.id)
    }

    /// The App's newest deliveries, one page of 100, newest first: one call, with the App's own token.
    pub(crate) async fn deliveries(&self) -> Result<Vec<crate::missed::Delivery>, Error> {
        let what = "reading the App's deliveries";
        let app = self.key.token(self.app_id, self.clock.unix()).ok_or(Error::Key)?;
        read(what, &self.call(what, Method::GET, "/app/hook/deliveries?per_page=100", &app, false, None).await?)
    }

    /// Asks GitHub to send delivery `id` again.
    pub(crate) async fn redeliver(&self, id: u64) -> Result<(), Error> {
        let what = "asking for a delivery again";
        let app = self.key.token(self.app_id, self.clock.unix()).ok_or(Error::Key)?;
        success(what, &self.call(what, Method::POST, &format!("/app/hook/deliveries/{id}/attempts"), &app, false, None).await?)
    }

    /// The GitHub login and id a person's own token (the App's user token from `mek box login`) belongs to: one
    /// `GET /user`, never kept in the answers' cache, so one person's answer is never another's.
    pub(crate) async fn user(&self, token: &str) -> Result<(String, u64), Error> {
        #[derive(Deserialize)]
        struct Answer {
            login: String,
            id: u64,
        }
        let what = "reading who signed in";
        let mut authorization = HeaderValue::try_from(format!("Bearer {token}")).map_err(|_| Error::Answer { what })?;
        authorization.set_sensitive(true);
        let headers = vec![
            (header::AUTHORIZATION, authorization),
            (header::ACCEPT, HeaderValue::from_static("application/vnd.github+json")),
            (header::USER_AGENT, HeaderValue::from_static("mek")),
            (HeaderName::from_static("x-github-api-version"), HeaderValue::from_static("2022-11-28")),
        ];
        let answer = self.ask(what, Method::GET, "/user", &headers, None).await?;
        if answer.body.len() > MAX_ANSWER {
            return Err(Error::Transport { what, source: mek_client::Error::TooLarge(MAX_ANSWER) });
        }
        let answer: Answer = read(what, &answer)?;
        if is_login(&answer.login) { Ok((answer.login, answer.id)) } else { Err(Error::Answer { what }) }
    }

    /// The login of the App's bot, `<slug>[bot]`: who GitHub says opened what the App opened.
    pub(crate) async fn bot_login(&self) -> Result<String, Error> {
        #[derive(Deserialize)]
        struct Answer {
            slug: String,
        }
        let what = "reading the App";
        let app = self.key.token(self.app_id, self.clock.unix()).ok_or(Error::Key)?;
        let answer: Answer = read(what, &self.call(what, Method::GET, "/app", &app, false, None).await?)?;
        let slug = answer.slug;
        let fits = (1..=100).contains(&slug.len()) && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if fits { Ok(format!("{slug}[bot]")) } else { Err(Error::Answer { what }) }
    }

    /// The one permission [`Github::installer`]'s token asks for. Never in [`PERMISSIONS`] or in any other
    /// token: GitHub refuses a token that asks for more than the installation has accepted, so one that
    /// asked for it would stop mek for every installation that hasn't.
    pub(crate) const MEMBERS: &[(&str, &str)] = &[("members", "read")];

    /// Whether `user` is an active owner of the organization `org`, as installation `id` can read it: a token
    /// of its own for `members: read` and no repository, then `GET /orgs/{org}/memberships/{user}`
    /// (docs.github.com, "REST API endpoints for organization members": 200 with `role` `admin`, `member` or
    /// `billing_manager` and `state` `active` or `pending`, 403, 404). Only transient failures are errors:
    /// what GitHub answers with, and what it can't be read from, is a final [`Installer`].
    pub(crate) async fn installer(&self, id: u64, org: &str, user: &str) -> Result<Installer, Error> {
        #[derive(Deserialize)]
        struct Token {
            token: String,
            #[serde(default)]
            expires_at: Option<String>,
        }
        #[derive(Deserialize)]
        struct Membership {
            role: String,
            state: String,
            #[serde(default)]
            user: Option<Who>,
        }
        #[derive(Deserialize)]
        struct Who {
            #[serde(default)]
            login: Option<String>,
        }
        let what = "asking whether an installer owns the organization";
        // The names go in a URL: no one but a login that is safe in one.
        if !org.bytes().chain(user.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'-') || org.is_empty() || user.is_empty() {
            return Ok(Installer::Unknowable("a login is not safe in a URL"));
        }
        let permissions: serde_json::Map<_, _> = Self::MEMBERS.iter().map(|(name, level)| ((*name).to_owned(), json!(level))).collect();
        let key = format!("{id} organization {}", serde_json::Value::Object(permissions.clone()));
        let now_ms = crate::time::unix_ms(&*self.clock);
        let token = if let Some((token, _)) = self.tokens.get(&key, now_ms, Tokens::MARGIN_MS) {
            token
        } else {
            let app = self.key.token(self.app_id, self.clock.unix()).ok_or(Error::Key)?;
            let body = json!({"permissions": permissions});
            let answer = self.call(what, Method::POST, &format!("/app/installations/{id}/access_tokens"), &app, false, Some(body)).await?;
            // GitHub's page doesn't say which status refuses permissions the installation hasn't accepted:
            // any answer that is no token and no failure of GitHub's is "can't tell".
            if refuses(answer.status) {
                return Ok(Installer::Unknowable("the installation has not accepted the members permission"));
            }
            let token: Token = match read(what, &answer) {
                Ok(token) => token,
                Err(Error::Answer { .. }) => return Ok(Installer::Unknowable("the token's answer can't be read")),
                Err(error) => return Err(error),
            };
            self.tokens.keep(key, &token.token, token.expires_at.as_deref());
            Secret::new(token.token)
        };
        let path = format!("/orgs/{org}/memberships/{user}");
        let answer = self.call(what, Method::GET, &path, &token, false, None).await?;
        match answer.status {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(Installer::NotOwner),
            status if refuses(status) => {
                return Ok(Installer::Unknowable("GitHub refuses to say who is a member"));
            }
            status => return Err(Error::Status { what, status }),
        }
        let Ok(membership) = serde_json::from_slice::<Membership>(&answer.body) else {
            return Ok(Installer::Unknowable("the membership's answer can't be read"));
        };
        // The answer is about the person asked about: logins are compared without regard to case.
        if let Some(login) = membership.user.and_then(|who| who.login)
            && !login.eq_ignore_ascii_case(user)
        {
            return Ok(Installer::Unknowable("the membership is another person's"));
        }
        Ok(if membership.role == "admin" && membership.state == "active" { Installer::Owner } else { Installer::NotOwner })
    }

    /// [`Github::installation`], with a token that may do exactly `permissions`.
    pub(crate) async fn installation_with<'a>(
        &'a self,
        id: u64,
        repository: &'a Repository,
        permissions: &[(&str, &str)],
    ) -> Result<InstallationApi<'a>, Error> {
        let permissions: serde_json::Map<_, _> = permissions.iter().map(|(name, level)| ((*name).to_owned(), json!(level))).collect();
        let (token, new) = self.installation_token(id, repository, &permissions, Tokens::MARGIN_MS).await?;
        // The token's own request is one of the look's.
        let calls = AtomicU64::new(u64::from(new));
        Ok(InstallationApi { github: self, repository, id, permissions, token: std::sync::Mutex::new(token), calls })
    }

    /// A token for `repository` that may do exactly `permissions` and has more than `left_ms` left: a kept one, or a
    /// new one; and whether GitHub was asked for it. A span says which.
    async fn installation_token(
        &self,
        id: u64,
        repository: &Repository,
        permissions: &serde_json::Map<String, serde_json::Value>,
        left_ms: i64,
    ) -> Result<(Held, bool), Error> {
        let span = span::open("github.token");
        let token = span.around(self.kept_or_new_token(id, repository, permissions, left_ms)).await;
        if let Ok((_, new)) = &token {
            span.note("kept", !new);
        }
        token
    }

    async fn kept_or_new_token(
        &self,
        id: u64,
        repository: &Repository,
        permissions: &serde_json::Map<String, serde_json::Value>,
        left_ms: i64,
    ) -> Result<(Held, bool), Error> {
        #[derive(Deserialize)]
        struct Token {
            token: String,
            #[serde(default)]
            expires_at: Option<String>,
        }
        let what = "asking for a token";
        let key = format!("{id} {repository} {}", serde_json::Value::Object(permissions.clone()));
        let now_ms = crate::time::unix_ms(&*self.clock);
        if let Some((secret, expires)) = self.tokens.get(&key, now_ms, left_ms) {
            return Ok((Held { secret, expires: Some(expires) }, false));
        }
        let app = self.key.token(self.app_id, self.clock.unix()).ok_or(Error::Key)?;
        let body = json!({"repositories": [repository.name()], "permissions": permissions});
        let answer = self.call(what, Method::POST, &format!("/app/installations/{id}/access_tokens"), &app, false, Some(body)).await?;
        let token: Token = read(what, &answer)?;
        let expires = self.tokens.keep(key, &token.token, token.expires_at.as_deref());
        Ok((Held { secret: Secret::new(token.token), expires }, true))
    }
}

/// An installation token and its `expires_at`, if GitHub gave one.
struct Held {
    secret: Secret,
    expires: Option<i64>,
}

/// Whether a status is GitHub saying no, for good: a client error, but not for the App's own token (401), too
/// many requests or a request that took too long, which a later try may get past.
fn refuses(status: StatusCode) -> bool {
    status.is_client_error() && !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT)
}

/// What GitHub says about whether a person owns an organization.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Installer {
    /// An active member with the role `admin`.
    Owner,
    /// Another role, still pending, or not a member.
    NotOwner,
    /// GitHub won't say, or says what can't be read. The reason has no names in it.
    Unknowable(&'static str),
}

/// GitHub, for one repository.
pub(crate) struct InstallationApi<'a> {
    github: &'a Github,
    repository: &'a Repository,
    /// The installation and what its token may do, to ask for the next token with.
    id: u64,
    permissions: serde_json::Map<String, serde_json::Value>,
    /// The token of the last call: a run can outlast it, so each call asks [`InstallationApi::fresh`] for it.
    token: std::sync::Mutex<Held>,
    /// Requests made through it, the token's included when it wasn't kept from an earlier look.
    calls: AtomicU64,
}

impl InstallationApi<'_> {
    /// The repository it asks about, as `owner/name`.
    pub(crate) fn repository_name(&self) -> String {
        self.repository.to_string()
    }

    /// The requests made through it so far: what a look cost in GitHub's rate limit.
    pub(crate) fn calls(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }

    /// GitHub, counting one more request.
    fn counted(&self) -> &Github {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.github
    }

    /// The token, replaced first when it has no more than `left_ms` left. If GitHub gives no new one, the old one serves
    /// until it expires.
    async fn fresh(&self, left_ms: i64) -> Result<Secret, Error> {
        let (held, expires) = {
            let held = mek_core::clock::lock(&self.token);
            (Secret::new(held.secret.expose().to_owned()), held.expires)
        };
        let now_ms = crate::time::unix_ms(&*self.github.clock);
        // One with no `expires_at` is used as it is: asking for another at each call would not tell more.
        let Some(expires) = expires.filter(|expires| !lasts(*expires, now_ms, left_ms)) else { return Ok(held) };
        match self.github.installation_token(self.id, self.repository, &self.permissions, left_ms).await {
            Ok((next, new)) => {
                self.calls.fetch_add(u64::from(new), Ordering::Relaxed);
                let secret = Secret::new(next.secret.expose().to_owned());
                *mek_core::clock::lock(&self.token) = next;
                Ok(secret)
            }
            Err(error) if lasts(expires, now_ms, 0) => {
                tracing::warn!(repository = %self.repository, %error, "no new token; the old one has not expired yet");
                Ok(held)
            }
            Err(error) => Err(error),
        }
    }

    /// The installation token as the last call used it, for a machine to fetch the repository's tarball: it reads only
    /// this repository. It may be about to expire: a job gets [`InstallationApi::machine_token`] as it is dispatched.
    pub(crate) fn token(&self) -> String {
        mek_core::clock::lock(&self.token).secret.expose().to_owned()
    }

    /// The installation token, with enough left for a machine that still has to be found and to boot.
    pub(crate) async fn machine_token(&self) -> Result<String, Error> {
        Ok(self.fresh(Tokens::MACHINE_MS).await?.expose().to_owned())
    }

    /// The installation token, for git: it reads the repository with [`PERMISSIONS`]' `contents: read`.
    pub(crate) fn git_token(&self) -> mek_git::Token {
        mek_git::Token::new(self.token())
    }

    async fn get<T: DeserializeOwned>(&self, what: &'static str, path: &str) -> Result<T, Error> {
        let path = format!("/repos/{}{path}", self.repository);
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        read(what, &self.counted().call(what, Method::GET, &path, &token, false, None).await?)
    }

    /// `GET /repos/{repository}{path}` for the app: an answer of at most `max` bytes, kept in `answers`.
    pub(crate) async fn get_keeping<T: DeserializeOwned>(
        &self,
        answers: &Answers,
        what: &'static str,
        path: &str,
        max: usize,
    ) -> Result<T, Error> {
        let path = format!("/repos/{}{path}", self.repository);
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        read(what, &self.counted().call_keeping(answers, what, Method::GET, &path, &token, false, None, max).await?)
    }

    pub(crate) async fn pull(&self, number: u64) -> Result<Pull, Error> {
        #[derive(Deserialize)]
        struct Name {
            full_name: String,
        }
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
            /// GitHub sends `null` when the fork is gone.
            repo: Option<Name>,
        }
        #[derive(Deserialize)]
        struct Repo {
            default_branch: String,
            full_name: String,
            id: u64,
        }
        #[derive(Deserialize)]
        struct Target {
            #[serde(rename = "ref")]
            branch: String,
            sha: String,
            repo: Repo,
        }
        #[derive(Deserialize)]
        struct Label {
            name: String,
        }
        #[derive(Deserialize)]
        struct Answer {
            state: String,
            head: Commit,
            base: Target,
            merge_commit_sha: Option<String>,
            mergeable: Option<bool>,
            #[serde(default)]
            labels: Vec<Label>,
        }
        let what = "reading the pull request";
        let answer: Answer = self.get(what, &format!("/pulls/{number}")).await?;
        let fork = answer.head.repo.is_none_or(|repo| !repo.full_name.eq_ignore_ascii_case(&answer.base.repo.full_name));
        // GitHub keeps the id of an earlier merge while it works on the next one.
        let merge = answer.merge_commit_sha.filter(|_| answer.mergeable == Some(true));
        Ok(Pull {
            open: answer.state == "open",
            into_default: answer.base.branch == answer.base.repo.default_branch,
            default_branch: answer.base.repo.default_branch.clone(),
            head: Sha::parse(answer.head.sha, what)?,
            base: Sha::parse(answer.base.sha, what)?,
            base_branch: answer.base.branch,
            merge: merge.map(|sha| Sha::parse(sha, what)).transpose()?,
            mergeable: answer.mergeable,
            fork,
            repository_id: answer.base.repo.id,
            labels: answer.labels.into_iter().map(|label| label.name).collect(),
        })
    }

    /// The one open pull request from a branch of this repository named `branch`, if exactly one is: its number,
    /// newest commit and the branch it is on. A fork's never counts, whatever its branch is called.
    pub(crate) async fn open_pull_from(&self, branch: &str) -> Result<Option<(u64, Sha, String)>, Error> {
        #[derive(Deserialize)]
        struct Name {
            full_name: String,
        }
        #[derive(Deserialize)]
        struct Head {
            sha: String,
            repo: Option<Name>,
        }
        #[derive(Deserialize)]
        struct Base {
            #[serde(rename = "ref")]
            branch: String,
        }
        #[derive(Deserialize)]
        struct Listed {
            number: u64,
            head: Head,
            base: Base,
        }
        let what = "finding the pull request below";
        let owner = self.repository.to_string();
        let owner = owner.split('/').next().unwrap_or_default();
        let head = encoded(&format!("{owner}:{branch}"));
        let listed: Vec<Listed> = self.get(what, &format!("/pulls?state=open&head={head}&per_page=10")).await?;
        let own = self.repository.to_string();
        let mut own = listed.into_iter().filter(|p| p.head.repo.as_ref().is_some_and(|r| r.full_name.eq_ignore_ascii_case(&own)));
        match (own.next(), own.next()) {
            (Some(one), None) => Ok(Some((one.number, Sha::parse(one.head.sha, what)?, one.base.branch))),
            _ => Ok(None),
        }
    }

    /// What `login` may do in the repository now, as GitHub's role name (`admin`, `maintain`, `write`,
    /// `triage`, `read`, or a custom role's name); `none` for a stranger. The role is the account `id`'s:
    /// `none` unless GitHub answers for it. One call.
    pub(crate) async fn role_of(&self, login: &str, id: u64) -> Result<String, Error> {
        #[derive(Deserialize)]
        struct User {
            id: u64,
        }
        #[derive(Deserialize)]
        struct Answer {
            role_name: String,
            user: Option<User>,
        }
        let what = "reading a person's role";
        if !is_login(login) {
            return Err(Error::Answer { what });
        }
        match self.get::<Answer>(what, &format!("/collaborators/{login}/permission")).await {
            Ok(answer) if answer.user.as_ref().map(|user| user.id) != Some(id) => Ok("none".to_owned()),
            Ok(answer) => Ok(answer.role_name),
            // GitHub's answer for a login it doesn't know, or one it won't say about.
            Err(Error::Status { status: StatusCode::NOT_FOUND, .. }) => Ok("none".to_owned()),
            Err(e) => Err(e),
        }
    }

    /// The repository's default branch and its number, from GitHub. A `workflow_run` event has no default
    /// branch, so mek asks.
    pub(crate) async fn repository(&self) -> Result<Repo, Error> {
        #[derive(Deserialize)]
        struct Answer {
            default_branch: String,
            id: u64,
        }
        let what = "reading the repository";
        let answer: Answer = self.get(what, "").await?;
        Ok(Repo { default_branch: answer.default_branch, id: answer.id })
    }

    /// The commit a branch points to now, from GitHub. A pull request's `base.sha` can lag behind the
    /// branch tip after the branch moves, while the merge commit is made on the newer tip, so the merge's
    /// first parent is checked against this (and it is the base the pipeline runs on).
    pub(crate) async fn branch_sha(&self, branch: &str) -> Result<Sha, Error> {
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
        }
        #[derive(Deserialize)]
        struct Answer {
            commit: Commit,
        }
        let what = "reading the target branch";
        // A branch name is one path segment, so `/` in it is encoded too.
        let path = format!("/branches/{}", encoded(branch).replace('/', "%2F"));
        let answer: Answer = self.get(what, &path).await?;
        Sha::parse(answer.commit.sha, what)
    }

    /// The commit where `head` left `base`: comparing with it shows what the pull request changes, and
    /// not what has changed on the target branch since.
    pub(crate) async fn merge_base(&self, base: &Sha, head: &Sha) -> Result<Sha, Error> {
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
        }
        #[derive(Deserialize)]
        struct Answer {
            merge_base_commit: Commit,
        }
        let what = "comparing the pull request with its target";
        // Only the first page lists the changed files with their diffs, which mek doesn't need.
        let answer: Answer = self.get(what, &format!("/compare/{base}...{head}?per_page=1&page=2")).await?;
        Sha::parse(answer.merge_base_commit.sha, what)
    }

    /// Whether `older` is `newer` or on its line: what a compare of `older...newer` calls identical or ahead.
    pub(crate) async fn on_line(&self, older: &Sha, newer: &Sha) -> Result<bool, Error> {
        #[derive(Deserialize)]
        struct Answer {
            status: String,
        }
        let what = "comparing two commits of the target";
        // The second page of one: the status without the first page's files and diffs.
        let answer: Answer = self.get(what, &format!("/compare/{older}...{newer}?per_page=1&page=2")).await?;
        Ok(matches!(answer.status.as_str(), "identical" | "ahead"))
    }

    /// The parents of a commit, in order: for GitHub's merge of a pull request, its target's commit and then the
    /// pull request's.
    pub(crate) async fn parents(&self, at: &Sha) -> Result<Vec<Sha>, Error> {
        #[derive(Deserialize)]
        struct Parent {
            sha: String,
        }
        #[derive(Deserialize)]
        struct Answer {
            parents: Vec<Parent>,
        }
        let what = "reading a commit";
        let answer: Answer = self.get(what, &format!("/git/commits/{at}")).await?;
        answer.parents.into_iter().map(|parent| Sha::parse(parent.sha, what)).collect()
    }

    /// The id of a commit's tree: two commits with one tree hold the same files, whatever their parents.
    pub(crate) async fn tree_of(&self, at: &Sha) -> Result<String, Error> {
        #[derive(Deserialize)]
        struct Tree {
            sha: String,
        }
        #[derive(Deserialize)]
        struct Answer {
            tree: Tree,
        }
        let answer: Answer = self.get("reading a commit's tree", &format!("/git/commits/{at}")).await?;
        Ok(Sha::parse(answer.tree.sha, "reading a commit's tree")?.to_string())
    }

    /// Whether the repository has the tag `tag`: GitHub's reference of exactly that name.
    pub(crate) async fn has_tag(&self, tag: &str) -> Result<bool, Error> {
        let what = "looking for a tag";
        let path = format!("/repos/{}/git/ref/tags/{}", self.repository, encoded(tag));
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        let answer = self.counted().call(what, Method::GET, &path, &token, false, None).await?;
        if answer.status == StatusCode::NOT_FOUND { Ok(false) } else { success(what, &answer).map(|()| true) }
    }

    /// `Cargo.lock` at the root, at the commit.
    pub(crate) async fn lockfile(&self, at: &Sha) -> Result<File, Error> {
        self.file("reading Cargo.lock", at, "Cargo.lock", crate::lock::MAX_LOCK).await
    }

    /// The paths a compare of `base...head` (three dots: what `head` changed since the two met) lists,
    /// renamed files under both names. For `plan`: `base` is the target's newest commit and `head` GitHub's
    /// merge of the pull request into it, so the answer is what the pull request changes on the files as
    /// they will be merged, and nothing the target gained since the branch left it.
    ///
    /// GitHub lists at most [`MAX_COMPARED_FILES`] files. A list that long, or one too large to read, is
    /// made from the two commits' trees instead ([`Self::differing_files`]): `base` is on `head`'s line, so
    /// they differ in the same files. An error when a tree is too large to list whole, never a part.
    pub(crate) async fn changed_files(&self, base: &Sha, head: &Sha) -> Result<Vec<String>, Error> {
        #[derive(Deserialize)]
        struct Changed {
            filename: String,
            #[serde(default)]
            previous_filename: Option<String>,
        }
        #[derive(Deserialize)]
        struct Answer {
            #[serde(default)]
            files: Vec<Changed>,
        }
        let what = "listing the changed files";
        // The files are on the first page only; later pages hold more of the commits.
        let answer: Answer = match self.get(what, &format!("/compare/{base}...{head}?per_page=100&page=1")).await {
            Ok(answer) => answer,
            Err(Error::Transport { source: mek_client::Error::TooLarge(_), .. }) => return self.differing_files(base, head).await,
            Err(error) => return Err(error),
        };
        if answer.files.len() >= MAX_COMPARED_FILES {
            return self.differing_files(base, head).await;
        }
        let mut out = Vec::new();
        for file in answer.files {
            out.push(file.filename);
            if let Some(previous) = file.previous_filename {
                out.push(previous);
            }
        }
        Ok(out)
    }

    /// The paths that are only in one of two commits' trees, or differ in contents or mode, sorted.
    async fn differing_files(&self, base: &Sha, head: &Sha) -> Result<Vec<String>, Error> {
        let mut before: BTreeMap<String, TreeEntry> =
            self.tree_entries(base).await?.into_iter().map(|entry| (entry.path.clone(), entry)).collect();
        let mut out = Vec::new();
        for entry in self.tree_entries(head).await? {
            let same = before.remove(&entry.path).is_some_and(|was| was.kind == entry.kind && was.sha == entry.sha);
            if !same {
                out.push(entry.path);
            }
        }
        out.extend(before.into_keys());
        out.sort();
        Ok(out)
    }

    /// The merges on a branch after `base`, through `head`, oldest first: the commits a compare of
    /// `base...head` lists that are on `head`'s line of first parents, so a merge commit's other parents
    /// are left out. An error when `base` isn't on that line, or when the compare is longer than mek reads.
    pub(crate) async fn merges(&self, base: &Sha, head: &Sha) -> Result<Vec<Sha>, Error> {
        #[derive(Deserialize)]
        struct Parent {
            sha: String,
        }
        #[derive(Deserialize)]
        struct Listed {
            sha: String,
            #[serde(default)]
            parents: Vec<Parent>,
        }
        #[derive(Deserialize)]
        struct Answer {
            #[serde(default)]
            commits: Vec<Listed>,
        }
        let what = "listing main's merges";
        let mut first_parent = std::collections::BTreeMap::new();
        for page in 1..=10u32 {
            let answer: Answer = self.get(what, &format!("/compare/{base}...{head}?per_page=100&page={page}")).await?;
            let listed = answer.commits.len();
            for commit in answer.commits {
                let parent = commit.parents.into_iter().next().map(|parent| parent.sha);
                first_parent.insert(commit.sha, parent);
            }
            if listed < 100 {
                let mut merges = Vec::new();
                let mut at = head.as_str().to_owned();
                while at != base.as_str() {
                    let parent = first_parent.remove(&at).flatten().ok_or(Error::Answer { what })?;
                    merges.push(Sha::parse(at, what)?);
                    at = parent;
                }
                merges.reverse();
                return Ok(merges);
            }
        }
        Err(Error::Answer { what })
    }

    /// The names of the jobs of an Actions run's latest attempt that failed or timed out, in the order
    /// GitHub lists them, from every page up to 1,000 jobs; an error past that.
    pub(crate) async fn failed_jobs(&self, run: u64) -> Result<Vec<String>, Error> {
        Ok(self.failed_job_list(run).await?.into_iter().map(|job| job.name).collect())
    }

    /// [`InstallationApi::failed_jobs`], each with its page on GitHub.
    pub(crate) async fn failed_job_list(&self, run: u64) -> Result<Vec<FailedJob>, Error> {
        #[derive(Deserialize)]
        struct Job {
            id: u64,
            name: String,
            conclusion: Option<String>,
            #[serde(default)]
            html_url: Option<String>,
        }
        #[derive(Deserialize)]
        struct Answer {
            #[serde(default)]
            total_count: u64,
            #[serde(default)]
            jobs: Vec<Job>,
        }
        let what = "listing the run's jobs";
        let failed = |job: &Job| matches!(job.conclusion.as_deref(), Some("failure" | "timed_out"));
        let mut names = Vec::new();
        let mut seen = 0u64;
        for page in 1..=10u32 {
            let answer: Answer = self.get(what, &format!("/actions/runs/{run}/jobs?filter=latest&per_page=100&page={page}")).await?;
            let listed = answer.jobs.len();
            seen = u64::try_from(listed).ok().and_then(|listed| seen.checked_add(listed)).ok_or(Error::Answer { what })?;
            names.extend(answer.jobs.into_iter().filter(failed).map(|job| FailedJob { id: job.id, name: job.name, url: job.html_url }));
            if listed < 100 || seen >= answer.total_count {
                return Ok(names);
            }
        }
        Err(Error::Answer { what })
    }

    /// Starts `workflow` from `branch`'s copy of it, with these inputs. It needs a token that may write
    /// to Actions.
    pub(crate) async fn dispatch(&self, workflow: &str, branch: &str, inputs: serde_json::Value) -> Result<(), Error> {
        let what = "starting a workflow";
        let path = format!("/repos/{}/actions/workflows/{}/dispatches", self.repository, encoded(workflow).replace('/', "%2F"));
        let body = json!({"ref": branch, "inputs": inputs});
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        success(what, &self.counted().call(what, Method::POST, &path, &token, false, Some(body)).await?)
    }

    /// Starts `workflow` from `branch`'s copy of it, with these inputs, and answers the run it started: its id
    /// and page (GitHub's `return_run_details`, 2026-02). It needs a token that may write to Actions.
    pub(crate) async fn dispatch_run(
        &self,
        workflow: &str,
        branch: &str,
        inputs: serde_json::Value,
    ) -> Result<(u64, Option<String>), Error> {
        #[derive(Deserialize)]
        struct Answer {
            workflow_run_id: u64,
            #[serde(default)]
            html_url: Option<String>,
        }
        let what = "starting a workflow";
        let path = format!("/repos/{}/actions/workflows/{}/dispatches", self.repository, encoded(workflow).replace('/', "%2F"));
        let body = json!({"ref": branch, "inputs": inputs, "return_run_details": true});
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        let answer: Answer = read(what, &self.github.call(what, Method::POST, &path, &token, false, Some(body)).await?)?;
        Ok((answer.workflow_run_id, answer.html_url))
    }

    /// An Actions run's status (`queued`, `in_progress`, `completed`, ...) and, once completed, its conclusion.
    pub(crate) async fn run_state(&self, run: u64) -> Result<(String, Option<String>), Error> {
        #[derive(Deserialize)]
        struct Answer {
            status: String,
            #[serde(default)]
            conclusion: Option<String>,
        }
        let answer: Answer = self.get("reading the run", &format!("/actions/runs/{run}")).await?;
        Ok((answer.status, answer.conclusion))
    }

    /// The newest 100 runs of `workflow` that `login` started by hand or through the API, newest first.
    pub(crate) async fn dispatched_runs(&self, workflow: &str, login: &str) -> Result<Vec<ActionsRun>, Error> {
        #[derive(Deserialize)]
        struct Answer {
            workflow_runs: Vec<ActionsRun>,
        }
        let (workflow, login) = (encoded(workflow).replace('/', "%2F"), encoded(login));
        let path = format!("/actions/workflows/{workflow}/runs?event=workflow_dispatch&actor={login}&per_page=100");
        let answer: Answer = self.get("listing the started runs", &path).await?;
        Ok(answer.workflow_runs)
    }

    /// An Actions run.
    pub(crate) async fn actions_run(&self, run: u64) -> Result<ActionsRun, Error> {
        self.get("reading the run", &format!("/actions/runs/{run}")).await
    }

    /// An Actions run's page on GitHub.
    pub(crate) async fn run_url(&self, run: u64) -> Result<Option<String>, Error> {
        #[derive(Deserialize)]
        struct Answer {
            #[serde(default)]
            html_url: Option<String>,
        }
        let answer: Answer = self.get("reading the run", &format!("/actions/runs/{run}")).await?;
        Ok(answer.html_url)
    }

    /// The pull requests merged as `at`, as number and page: the one that brought a merge to main.
    pub(crate) async fn merged_pulls(&self, at: &Sha) -> Result<Vec<(u64, Option<String>)>, Error> {
        #[derive(Deserialize)]
        struct Listed {
            number: u64,
            #[serde(default)]
            html_url: Option<String>,
            #[serde(default)]
            merged_at: Option<String>,
        }
        let answer: Vec<Listed> = self.get("listing the commit's pull requests", &format!("/commits/{at}/pulls?per_page=10")).await?;
        Ok(answer.into_iter().filter(|pull| pull.merged_at.is_some()).map(|pull| (pull.number, pull.html_url)).collect())
    }

    /// The open pull requests whose newest commit is `at`.
    pub(crate) async fn pulls_at(&self, at: &Sha) -> Result<Vec<u64>, Error> {
        #[derive(Deserialize)]
        struct Head {
            sha: String,
        }
        #[derive(Deserialize)]
        struct Listed {
            number: u64,
            state: String,
            head: Head,
        }
        let answer: Vec<Listed> = self.get("listing the commit's pull requests", &format!("/commits/{at}/pulls?per_page=10")).await?;
        Ok(answer.into_iter().filter(|pull| pull.state == "open" && pull.head.sha == at.as_str()).map(|pull| pull.number).collect())
    }

    /// The newest issues with `label` that the App's bot `login` opened, open or closed, newest first. GitHub filters them:
    /// anyone may open an issue in a public repository and write anything in it, but setting a label takes
    /// triage, and the creator is who opened it, so a stranger's text is never downloaded. Each is checked
    /// again ([`own`]). [`ISSUES_PER_PAGE`] to a page, at most [`MAX_ISSUE_PAGES`].
    pub(crate) async fn own_issues(&self, label: &str, login: &str) -> Result<Vec<Written>, Error> {
        let what = "listing mek's issues";
        let query = format!("/issues?state=all&labels={}&creator={}&per_page={ISSUES_PER_PAGE}", encoded(label), encoded(login));
        let mut out = Vec::new();
        for page in 1..=MAX_ISSUE_PAGES {
            let listed: Vec<Listed> = self.get(what, &format!("{query}&page={page}")).await?;
            let count = listed.len();
            let issues = listed.into_iter().filter(|issue| issue.pull_request.is_none());
            out.extend(issues.filter_map(|issue| own(issue, self.github.app_id, login)));
            if count < ISSUES_PER_PAGE {
                break;
            }
        }
        Ok(out)
    }

    /// Where GitHub keeps the log of job `job`: a URL on its storage host that lets anyone who has it read the log,
    /// for a minute. So it is never logged, nor put in an error.
    pub(crate) async fn job_log_url(&self, job: u64) -> Result<String, Error> {
        let what = "asking for the job's log";
        let path = format!("/repos/{}/actions/jobs/{job}/logs", self.repository);
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        let answer = self.counted().call(what, Method::GET, &path, &token, false, None).await?;
        if answer.status != StatusCode::FOUND {
            return Err(Error::Status { what, status: answer.status });
        }
        let to = answer.headers.get(header::LOCATION).and_then(|to| to.to_str().ok()).filter(|to| to.starts_with("https://"));
        to.map(str::to_owned).ok_or(Error::Answer { what })
    }

    /// Makes the label `name`, unless the repository has it.
    pub(crate) async fn ensure_label(&self, name: &str, color: &str, description: &str) -> Result<(), Error> {
        let what = "making a label";
        let path = format!("/repos/{}/labels", self.repository);
        let body = json!({"name": name, "color": color, "description": description});
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        let answer = self.counted().call(what, Method::POST, &path, &token, false, Some(body)).await?;
        // GitHub answers 422 for a label it has already.
        if answer.status == StatusCode::UNPROCESSABLE_ENTITY { Ok(()) } else { success(what, &answer) }
    }

    /// Opens an issue with `labels`; its number. It needs a token that may write to Issues.
    pub(crate) async fn open_issue(&self, title: &str, body: &str, labels: &[&str]) -> Result<u64, Error> {
        #[derive(Deserialize)]
        struct Answer {
            number: u64,
        }
        let what = "opening an issue";
        let path = format!("/repos/{}/issues", self.repository);
        let body = json!({"title": title, "body": body, "labels": labels});
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        let answer: Answer = read(what, &self.counted().call(what, Method::POST, &path, &token, false, Some(body)).await?)?;
        Ok(answer.number)
    }

    /// Writes issue `issue`'s body anew. It needs a token that may write to Issues.
    pub(crate) async fn edit_issue_body(&self, issue: u64, body: &str) -> Result<(), Error> {
        let what = "editing an issue";
        let path = format!("/repos/{}/issues/{issue}", self.repository);
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        success(what, &self.counted().call(what, Method::PATCH, &path, &token, false, Some(json!({"body": body}))).await?)
    }

    /// Comments on issue `issue`. It needs a token that may write to Issues.
    pub(crate) async fn comment(&self, issue: u64, body: &str) -> Result<(), Error> {
        let what = "commenting on an issue";
        let path = format!("/repos/{}/issues/{issue}/comments", self.repository);
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        success(what, &self.counted().call(what, Method::POST, &path, &token, false, Some(json!({"body": body}))).await?)
    }

    /// Every entry in the tree of `at` that has a kind and a blob id, without reading any contents:
    /// a job's inputs are these ids, so an earlier answer can be reused without re-reading the files.
    pub(crate) async fn tree_entries(&self, at: &Sha) -> Result<Vec<TreeEntry>, Error> {
        #[derive(Deserialize)]
        struct Entry {
            path: String,
            #[serde(rename = "type", default)]
            kind: String,
            #[serde(default)]
            sha: String,
            #[serde(default)]
            mode: String,
        }
        #[derive(Deserialize)]
        struct Answer {
            #[serde(default)]
            tree: Vec<Entry>,
            #[serde(default)]
            truncated: bool,
        }
        let what = "listing the commit's files";
        let path = format!("/repos/{}/git/trees/{at}?recursive=1", self.repository);
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        let answer: Answer = read(what, &self.counted().call_up_to(what, Method::GET, &path, &token, false, None, MAX_TREE).await?)?;
        if answer.truncated || answer.tree.len() > MAX_LISTED {
            return Err(Error::TooManyFiles(format!("the tree has more than {MAX_LISTED} files, or more than GitHub lists in one answer")));
        }
        let mut entries = Vec::new();
        for entry in answer.tree {
            // GitHub types a file, symlink or executable `blob` and a submodule `commit`; the mode says which.
            let typed = matches!(entry.kind.as_str(), "blob" | "commit");
            if typed
                && !entry.sha.is_empty()
                && let Some(kind) = mek_runs::Kind::from_mode(&entry.mode)
            {
                entries.push(TreeEntry { path: entry.path, kind, sha: entry.sha });
            }
        }
        Ok(entries)
    }

    /// The file at `path` at the commit, if it has at most `max` bytes. A fork's commit is read through this
    /// repository too, which has it as the pull request's. `path` is mek's own, or one a parsed rules file
    /// or a pipeline named and mek validated, never raw text from a stranger: it is percent-encoded here.
    pub(crate) async fn file(&self, what: &'static str, at: &Sha, path: &str, max: usize) -> Result<File, Error> {
        self.raw(what, format!("/repos/{}/contents/{}?ref={at}", self.repository, encoded(path)), max).await
    }

    /// The blob with this id, if it has at most `max` bytes. A symbolic link's is the path it points to; asked for by
    /// path ([`InstallationApi::file`]), GitHub answers with the file there instead.
    pub(crate) async fn blob(&self, what: &'static str, id: &str, max: usize) -> Result<File, Error> {
        self.raw(what, format!("/repos/{}/git/blobs/{}", self.repository, encoded(id)), max).await
    }

    async fn raw(&self, what: &'static str, path: String, max: usize) -> Result<File, Error> {
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        match self.counted().call_up_to(what, Method::GET, &path, &token, true, None, max.saturating_add(1).min(MAX_TREE)).await {
            Ok(answer) if answer.status == StatusCode::NOT_FOUND => Ok(File::Missing),
            Ok(answer) if answer.body.len() > max => Ok(File::TooLarge),
            Ok(answer) => success(what, &answer).map(|()| File::Bytes(answer.body)),
            Err(Error::Transport { source: mek_client::Error::TooLarge(_), .. }) => Ok(File::TooLarge),
            Err(e) => Err(e),
        }
    }

    /// The id of the newest check named `name` that this App posted on the commit.
    pub(crate) async fn newest_check(&self, at: &Sha, name: &str) -> Result<Option<String>, Error> {
        Ok(self.newest_checks(at).await?.into_iter().find(|(n, _)| n == name).map(|(_, id)| id))
    }

    /// The newest check named `name` that this App posted on the commit, as GitHub's number for it and mek's id.
    pub(crate) async fn newest_posted(&self, at: &Sha, name: &str) -> Result<Option<(u64, String)>, Error> {
        Ok(self.listed_checks(at, "latest").await?.into_iter().find(|(_, n, _)| n == name).map(|(number, _, id)| (number, id)))
    }

    /// The newest check of each name that this App posted on the commit, as name and id.
    pub(crate) async fn newest_checks(&self, at: &Sha) -> Result<Vec<(String, String)>, Error> {
        self.check_ids(at, "latest").await
    }

    /// The ids of every check named `name` that this App posted on the commit, also of those that a newer one
    /// covers.
    pub(crate) async fn all_checks(&self, at: &Sha, name: &str) -> Result<Vec<String>, Error> {
        Ok(self.check_ids(at, "all").await?.into_iter().filter(|(n, _)| n == name).map(|(_, id)| id).collect())
    }

    async fn check_ids(&self, at: &Sha, filter: &str) -> Result<Vec<(String, String)>, Error> {
        Ok(self.listed_checks(at, filter).await?.into_iter().map(|(_, name, id)| (name, id)).collect())
    }

    /// Each check's number at GitHub, its name and mek's id.
    async fn listed_checks(&self, at: &Sha, filter: &str) -> Result<Vec<(u64, String, String)>, Error> {
        #[derive(Deserialize)]
        struct Run {
            id: u64,
            name: String,
            external_id: Option<String>,
        }
        #[derive(Deserialize)]
        struct Answer {
            check_runs: Vec<Run>,
        }
        let path = format!("/commits/{at}/check-runs?app_id={}&filter={filter}&per_page=100", self.github.app_id);
        let answer: Answer = self.get("listing the commit's checks", &path).await?;
        Ok(answer.check_runs.into_iter().map(|run| (run.id, run.name, run.external_id.unwrap_or_default())).collect())
    }

    /// Posts a check that is still running, so that the check it covers on the commit isn't the newest.
    pub(crate) async fn post_running(
        &self,
        at: &Sha,
        name: &str,
        id: &str,
        verdict: &Verdict,
        started_ms: Option<i64>,
    ) -> Result<(), Error> {
        let body = json!({
            "name": name,
            "head_sha": at.to_string(),
            "external_id": id,
            "status": "in_progress",
            "output": {"title": verdict.title, "summary": verdict.summary},
        });
        self.post_run("posting the running check", body, verdict.details.as_deref(), started_ms).await
    }

    /// Posts a finished check. With `started_ms`, when its work began (milliseconds since the Unix epoch), it
    /// carries `started_at`, and GitHub shows how long it took. `completed_at` is left to GitHub: it orders
    /// `filter=latest` by it, and the newest check must be the last posted by GitHub's clock, not mek's.
    pub(crate) async fn post_check(&self, at: &Sha, name: &str, id: &str, verdict: &Verdict, started_ms: Option<i64>) -> Result<(), Error> {
        let body = json!({
            "name": name,
            "head_sha": at.to_string(),
            "external_id": id,
            "status": "completed",
            "conclusion": verdict.conclusion.as_str(),
            "output": {"title": verdict.title, "summary": verdict.summary},
        });
        self.post_run("posting the check", body, verdict.details.as_deref(), started_ms).await
    }

    /// Posts `check` with its link and its start. GitHub refuses a start after its own now, and a link it can't read. The
    /// check matters more than either: then it is posted without them.
    async fn post_run(&self, what: &'static str, check: Value, link: Option<&str>, started_ms: Option<i64>) -> Result<(), Error> {
        let path = format!("/repos/{}/check-runs", self.repository);
        let now = crate::time::unix_ms(&*self.github.clock);
        // 0 is a delivery restored without its time; a start after now is mek's clock running ahead.
        let started = started_ms.filter(|ms| *ms > 0).map(|ms| ms.min(now)).and_then(crate::time::rfc3339);
        if started.is_some() || link.is_some() {
            let mut whole = check.clone();
            for (key, value) in [("started_at", started.as_deref()), ("details_url", link)] {
                if let Some(value) = value {
                    whole[key] = json!(value);
                }
            }
            let token = self.fresh(Tokens::MARGIN_MS).await?;
            let answer = self.counted().call(what, Method::POST, &path, &token, false, Some(whole)).await?;
            if answer.status != StatusCode::UNPROCESSABLE_ENTITY {
                return success(what, &answer);
            }
        }
        let token = self.fresh(Tokens::MARGIN_MS).await?;
        success(what, &self.counted().call(what, Method::POST, &path, &token, false, Some(check)).await?)
    }
}

/// What each installation has left of its hourly budget, by the owner of the repositories: an App has one
/// installation for an account. mek's runs and the app's reads spend the same budget, so what either is told counts.
#[derive(Default)]
pub(crate) struct Budget(std::sync::Mutex<std::collections::HashMap<String, Left>>);

#[derive(Clone, Copy, Default)]
struct Left {
    /// `x-ratelimit-remaining` of the hour that ends at `reset`.
    remaining: u64,
    reset: Duration,
    /// Until when GitHub asked to be left alone.
    until: Duration,
}

/// The app's reads stop when the hour has fewer calls left than this, so that runs keep the rest. The smallest
/// budget of an installation is 5,000 calls an hour (docs.github.com, "Rate limits for the REST API").
pub(crate) const APP_FLOOR: u64 = 1_500;

impl Budget {
    /// Takes what an answer about `path` says. Only calls under a repository with its installation's token count:
    /// `/repos/{owner}/{repo}/installation` is asked with the App's own, which has a budget of its own.
    fn note(&self, path: &str, answer: &Response, wait: Option<Duration>, now: Duration) {
        let Some(owner) = path.strip_prefix("/repos/").filter(|_| !path.ends_with("/installation")) else { return };
        let Some((owner, _)) = owner.split_once('/') else { return };
        let number = |name: &str| answer.headers.get(name)?.to_str().ok()?.trim().parse::<u64>().ok();
        let told = number("x-ratelimit-remaining").zip(number("x-ratelimit-reset").map(Duration::from_secs));
        if told.is_none() && wait.is_none() {
            return;
        }
        let mut owners = mek_core::clock::lock(&self.0);
        let left = owners.entry(owner.to_ascii_lowercase()).or_default();
        if let Some((remaining, reset)) = told {
            // Answers can arrive out of order: within one hour the least is the truth.
            if reset > left.reset {
                (left.remaining, left.reset) = (remaining, reset);
            } else if reset == left.reset {
                left.remaining = left.remaining.min(remaining);
            }
        }
        if let Some(wait) = wait {
            left.until = left.until.max(now.saturating_add(wait));
        }
    }

    /// How long the app's reads of `owner`'s repositories must wait at `now`, if they must. Unknown after a start:
    /// the first answer tells.
    pub(crate) fn held(&self, owner: &str, now: Duration) -> Option<Duration> {
        let left = *mek_core::clock::lock(&self.0).get(&owner.to_ascii_lowercase())?;
        let low = (left.remaining < APP_FLOOR && now < left.reset).then_some(left.reset);
        low.into_iter().chain((now < left.until).then_some(left.until)).max().map(|at| at.saturating_sub(now))
    }
}

/// Below this many calls left in the hour, each answer logs what is left, so a run that spends the budget shows
/// in the log before GitHub refuses.
const LOW_BUDGET: u64 = 500;

/// Logs the hour's budget when it runs low, from GitHub's `x-ratelimit-*` headers.
fn budget(answer: &Response) {
    let number = |name: &str| answer.headers.get(name)?.to_str().ok()?.trim().parse::<u64>().ok();
    if let Some(left) = number("x-ratelimit-remaining").filter(|left| *left < LOW_BUDGET) {
        tracing::warn!(left, limit = number("x-ratelimit-limit"), reset = number("x-ratelimit-reset"), "GitHub's hourly budget is low");
    }
}

/// How long GitHub wants to be left alone, if that is why it refused. It says so with a 429, or with the
/// 403 that also means "not allowed", and then only its headers tell the two apart.
fn rate_limit(answer: &Response, now: Duration) -> Option<Duration> {
    if !matches!(answer.status, StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS) {
        return None;
    }
    let number = |name: &str| answer.headers.get(name)?.to_str().ok()?.trim().parse::<u64>().ok();
    if let Some(seconds) = number("retry-after") {
        return Some(Duration::from_secs(seconds));
    }
    if number("x-ratelimit-remaining") == Some(0) {
        // Without a time, GitHub asks for at least a minute.
        let reset = number("x-ratelimit-reset").map(Duration::from_secs);
        return Some(reset.map_or(Duration::from_secs(60), |at| at.saturating_sub(now)));
    }
    None
}

/// `path` as a URL path: each segment's bytes but the unreserved ones and `/` percent-encoded, so a
/// file's name with a space or a `?` in it is read as that file and not as another part of the URL.
fn encoded(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn success(what: &'static str, answer: &Response) -> Result<(), Error> {
    if answer.status.is_success() { Ok(()) } else { Err(Error::Status { what, status: answer.status }) }
}

/// Reads an answer. serde's own message is dropped: it can quote the value it didn't expect.
/// Whether `login` is a GitHub login: 1 to 39 letters, digits and single hyphens, not at either end.
pub fn is_login(login: &str) -> bool {
    (1..=39).contains(&login.len())
        && login.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !login.starts_with('-')
        && !login.ends_with('-')
        && !login.contains("--")
}

fn read<T: DeserializeOwned>(what: &'static str, answer: &Response) -> Result<T, Error> {
    success(what, answer)?;
    serde_json::from_slice(&answer.body).map_err(|_| Error::Answer { what })
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_template_has_nothing_that_a_path_names() {
        for (path, expected) in [
            ("/repos/octo/secret/pulls/12?per_page=100", "/repos/{owner}/{repo}/pulls/{id}"),
            ("/repos/pulls/issues/contents/plans/merge/app.rs?ref=abc", "/repos/{owner}/{repo}/contents/{name}"),
            ("/repos/o/r/branches/release/git", "/repos/{owner}/{repo}/branches/{name}"),
            ("/repos/o/r/rules/branches/issues", "/repos/{owner}/{repo}/rules/branches/{name}"),
            ("/repos/o/r/compare/pulls...user", "/repos/{owner}/{repo}/compare/{name}"),
            ("/repos/o/r/git/ref/tags/app", "/repos/{owner}/{repo}/git/ref/tags/{name}"),
            ("/repos/o/r/git/trees/abc?recursive=1", "/repos/{owner}/{repo}/git/trees/{id}"),
            ("/repos/o/r/actions/workflows/runs/dispatches", "/repos/{owner}/{repo}/actions/workflows/{id}/dispatches"),
            ("/repos/o/r/collaborators/user/permission", "/repos/{owner}/{repo}/collaborators/{login}/permission"),
            ("/repos/o/r/actions/jobs/7/logs", "/repos/{owner}/{repo}/actions/jobs/{id}/logs"),
            ("/repos/o/r/issues/7/comments", "/repos/{owner}/{repo}/issues/{id}/comments"),
            ("/repos/o/r/unheard-of/thing", "/repos/{owner}/{repo}/{id}/{id}"),
            ("/app/installations/7/access_tokens", "/app/installations/{id}/access_tokens"),
            ("/app/hook/deliveries?per_page=100", "/app/hook/deliveries"),
            ("/orgs/app/memberships/user", "/orgs/{login}/memberships/{login}"),
            ("/users/orgs/installation", "/users/{login}/installation"),
            ("/user", "/user"),
            ("/repos", "/repos"),
            ("", ""),
        ] {
            assert_eq!(super::template(path), expected, "{path}");
        }
    }

    use super::*;

    /// A token is handed out until 5 minutes before it expires, never without an expiry, and not after a 401.
    #[test]
    fn a_token_is_kept_until_shortly_before_it_expires() {
        let tokens = Tokens::default();
        let expires = "2026-12-18T21:00:00Z";
        let at = crate::time::rfc3339_ms(expires).expect("a time");
        tokens.keep("k".to_owned(), "ghs_a", Some(expires));
        tokens.keep("never".to_owned(), "ghs_b", None);
        let left = Tokens::MARGIN_MS;
        assert_eq!(tokens.get("k", at - left - 1, left).map(|(t, _)| t.expose().to_owned()), Some("ghs_a".to_owned()));
        assert!(tokens.get("k", at - left, left).is_none(), "5 minutes before it expires");
        assert!(tokens.get("k", at - left - 1, Tokens::MACHINE_MS).is_none(), "too little for a machine's job");
        assert!(tokens.get("never", 0, left).is_none(), "no expiry, not kept");
        assert!(tokens.get("other", 0, left).is_none());
        tokens.forget("ghs_a");
        assert!(tokens.get("k", 0, left).is_none(), "a 401 forgets it");
    }

    /// GitHub's tokens as they are: each lasts an hour, and a call with one that has expired is a 401.
    struct Hourly {
        clock: Arc<mek_core::clock::Fake>,
        /// When each token was made, in Unix ms.
        made: std::sync::Mutex<Vec<i64>>,
        /// GitHub gives no token.
        down: std::sync::atomic::AtomicBool,
    }

    const HOUR_MS: i64 = 60 * 60 * 1000;

    impl Http for Hourly {
        fn send<'a>(
            &'a self,
            _method: Method,
            url: &'a str,
            headers: &'a [(HeaderName, HeaderValue)],
            _body: Option<Bytes>,
        ) -> BoxFut<'a, Result<Response, mek_client::Error>> {
            let now = crate::time::unix_ms(&*self.clock);
            let mut made = mek_core::clock::lock(&self.made);
            let (status, body) = if url.ends_with("/access_tokens") {
                if self.down.load(Ordering::Relaxed) {
                    (StatusCode::BAD_GATEWAY, json!({}))
                } else {
                    let name = format!("ghs_{}", made.len());
                    made.push(now);
                    let expires = crate::time::rfc3339(now.saturating_add(HOUR_MS)).expect("a time");
                    (StatusCode::CREATED, json!({"token": name, "expires_at": expires}))
                }
            } else {
                let bearer = headers.iter().find(|(k, _)| k == header::AUTHORIZATION).map(|(_, v)| v.to_str().expect("ascii"));
                let n = bearer.and_then(|b| b.strip_prefix("Bearer ghs_")).and_then(|n| n.parse::<usize>().ok());
                let valid = n.and_then(|n| made.get(n)).is_some_and(|made| now < made.saturating_add(HOUR_MS));
                (if valid { StatusCode::OK } else { StatusCode::UNAUTHORIZED }, json!({"id": 7}))
            };
            let body = Bytes::from(body.to_string());
            Box::pin(std::future::ready(Ok(Response { status, version: http::Version::HTTP_2, headers: http::HeaderMap::new(), body })))
        }
    }

    fn hourly() -> (Arc<Hourly>, Arc<mek_core::clock::Fake>, Github) {
        let clock = Arc::new(mek_core::clock::Fake::default());
        let http = Arc::new(Hourly { clock: clock.clone(), made: std::sync::Mutex::default(), down: false.into() });
        let github = Github {
            http: http.clone(),
            api: "https://api.github.test".to_owned(),
            app_id: 1,
            key: AppKey::parse(&mek_testkit::rsa_key()).expect("a key").into(),
            clock: clock.clone(),
            tokens: Tokens::default(),
            answers: Answers::default(),
            budget: Budget::default(),
        };
        (http, clock, github)
    }

    /// A run that begins with a kept token of 6 minutes and lasts 12 ends with a token that works: on 2026-12-27 two
    /// such runs of simee ended "Not judged" for GitHub's 401.
    #[tokio::test]
    async fn a_run_that_outlasts_its_token_gets_the_next_one() {
        let (http, clock, github) = hourly();
        let repository = Repository::parse("o/r").expect("a name");
        github.installation(1, &repository).await.expect("a token");
        clock.advance(std::time::Duration::from_mins(54));
        let run = github.installation(1, &repository).await.expect("the kept token");
        run.get::<serde_json::Value>("reading", "/pulls/1").await.expect("6 minutes left");
        assert_eq!((run.token().as_str(), run.calls()), ("ghs_0", 1));
        clock.advance(std::time::Duration::from_mins(12));
        run.get::<serde_json::Value>("reading", "/pulls/1").await.expect("a new token, not a 401");
        assert_eq!((run.token().as_str(), run.calls()), ("ghs_1", 3), "the new token's request is counted");
        run.get::<serde_json::Value>("reading", "/pulls/1").await.expect("the same token");
        assert_eq!(mek_core::clock::lock(&http.made).len(), 2, "one new token, not one a call");
    }

    /// A machine that is still to be found and to boot gets a token with 20 minutes left, and a call then uses it too.
    #[tokio::test]
    async fn a_machines_token_has_time_left_for_the_machine_to_come() {
        let (_, clock, github) = hourly();
        let repository = Repository::parse("o/r").expect("a name");
        let run = github.installation(1, &repository).await.expect("a token");
        clock.advance(std::time::Duration::from_mins(39));
        assert_eq!(run.machine_token().await.expect("a token"), "ghs_0", "21 minutes left");
        clock.advance(std::time::Duration::from_mins(1));
        assert_eq!(run.machine_token().await.expect("a token"), "ghs_1", "20 minutes left");
        assert_eq!(run.token(), "ghs_1");
    }

    /// While GitHub gives no new token the old one serves, until it expires.
    #[tokio::test]
    async fn an_old_token_serves_while_github_gives_no_new_one() {
        let (http, clock, github) = hourly();
        let repository = Repository::parse("o/r").expect("a name");
        let run = github.installation(1, &repository).await.expect("a token");
        http.down.store(true, Ordering::Relaxed);
        clock.advance(std::time::Duration::from_mins(57));
        run.get::<serde_json::Value>("reading", "/pulls/1").await.expect("3 minutes left");
        clock.advance(std::time::Duration::from_mins(4));
        run.get::<serde_json::Value>("reading", "/pulls/1").await.expect_err("expired, and no new one");
    }

    /// Answers 200 with an `ETag` the first time, then 304 to a request that names it; records each request's
    /// `If-None-Match`.
    #[derive(Default)]
    struct Tagged {
        asked: std::sync::Mutex<Vec<Option<String>>>,
    }

    impl Http for Tagged {
        fn send<'a>(
            &'a self,
            _method: Method,
            _url: &'a str,
            headers: &'a [(HeaderName, HeaderValue)],
            _body: Option<Bytes>,
        ) -> BoxFut<'a, Result<Response, mek_client::Error>> {
            let tag = headers.iter().find(|(k, _)| k == header::IF_NONE_MATCH).map(|(_, v)| v.to_str().expect("ascii").to_owned());
            mek_core::clock::lock(&self.asked).push(tag.clone());
            let mut answer = Response {
                status: StatusCode::OK,
                version: http::Version::HTTP_2,
                headers: http::HeaderMap::new(),
                body: Bytes::from_static(b"{\"id\":7}"),
            };
            answer.headers.insert(header::ETAG, HeaderValue::from_static("\"t1\""));
            let mut left = 5000;
            if tag.as_deref() == Some("\"t1\"") {
                answer.status = StatusCode::NOT_MODIFIED;
                answer.body = Bytes::new();
                left = 10;
            }
            answer.headers.insert("x-ratelimit-remaining", HeaderValue::from(left));
            answer.headers.insert("x-ratelimit-reset", HeaderValue::from(4_000_000_000_u64));
            Box::pin(std::future::ready(Ok(answer)))
        }
    }

    /// A GET asked again names the `ETag` it got, and GitHub's 304 (which costs nothing of the hour's budget)
    /// is answered with the body kept from the first time. A POST is never kept or tagged.
    #[tokio::test]
    async fn a_get_asked_again_is_answered_from_its_etag() {
        let http = Arc::new(Tagged::default());
        let github = Github {
            http: http.clone(),
            api: "https://api.github.test".to_owned(),
            app_id: 1,
            key: AppKey::parse(&mek_testkit::rsa_key()).expect("a key").into(),
            clock: Arc::new(mek_core::clock::Fake::default()),
            tokens: Tokens::default(),
            answers: Answers::default(),
            budget: Budget::default(),
        };
        let token = Secret::new("ghs_t".to_owned());
        for _ in 0..2 {
            let answer = github.call("reading", Method::GET, "/repos/o/r/branches/main", &token, false, None).await.expect("an answer");
            assert_eq!(answer.status, StatusCode::OK);
            assert_eq!(&answer.body[..], b"{\"id\":7}");
        }
        github.call("writing", Method::POST, "/repos/o/r/pulls/1", &token, false, None).await.expect("an answer");
        for _ in 0..2 {
            github.call("reading", Method::GET, "/repos/o/r/pulls/1", &token, false, None).await.expect("an answer");
        }
        assert_eq!(
            *mek_core::clock::lock(&http.asked),
            [None, Some("\"t1\"".to_owned()), None, None, None],
            "a pull request is read whole"
        );
    }

    /// A 304 says what is left of the budget now; the kept answer it stands for said what was left then.
    #[tokio::test]
    async fn a_304_tells_the_budget_by_its_own_headers() {
        use mek_core::clock::Clock as _;
        let clock = Arc::new(mek_core::clock::Fake::default());
        let github = Github {
            http: Arc::new(Tagged::default()),
            api: "https://api.github.test".to_owned(),
            app_id: 1,
            key: AppKey::parse(&mek_testkit::rsa_key()).expect("a key").into(),
            clock: clock.clone(),
            tokens: Tokens::default(),
            answers: Answers::default(),
            budget: Budget::default(),
        };
        let token = Secret::new("ghs_t".to_owned());
        let read = || github.call("reading", Method::GET, "/repos/o/r/branches/main", &token, false, None);
        read().await.expect("an answer");
        assert_eq!(github.budget.held("o", clock.unix()), None);
        read().await.expect("the kept answer");
        assert!(github.budget.held("o", clock.unix()).is_some());
    }

    /// Bodies past the cap push out the oldest answers, never the newest.
    #[test]
    fn the_kept_answers_stay_under_their_cap() {
        let answers = Answers::default();
        let big = |n: u8| Response {
            status: StatusCode::OK,
            version: http::Version::HTTP_2,
            headers: http::HeaderMap::new(),
            body: Bytes::from(vec![n; Answers::MAX_BYTES / 2 + 1]),
        };
        let tag = HeaderValue::from_static("\"t\"");
        answers.keep("a".to_owned(), tag.clone(), &big(1));
        answers.keep("b".to_owned(), tag.clone(), &big(2));
        assert!(answers.kept("a").is_none(), "the oldest went");
        assert_eq!(answers.kept("b").map(|r| r.body[0]), Some(2));
        answers.keep("huge".to_owned(), tag, &Response { body: Bytes::from(vec![0; Answers::MAX_BYTES + 1]), ..big(3) });
        assert!(answers.kept("huge").is_none(), "one answer past the cap isn't kept");
        assert!(answers.kept("b").is_some());
    }

    /// Whoever asks picks part of the URL: small answers under ever new URLs must not pile up.
    #[test]
    fn small_answers_under_new_urls_stay_under_the_caps() {
        let small = |header: usize| Response {
            status: StatusCode::OK,
            version: http::Version::HTTP_2,
            headers: http::HeaderMap::from_iter([(header::LINK, HeaderValue::from_str(&"x".repeat(header)).expect("a header"))]),
            body: Bytes::from_static(b"[]"),
        };
        let tag = HeaderValue::from_static("\"t\"");
        let held = |answers: &Answers| {
            let inner = mek_core::clock::lock(&answers.0);
            let size: usize = inner.by_key.iter().map(|(key, (tag, answer))| Answers::size(key, tag, answer)).sum();
            assert_eq!((inner.order.len(), inner.bytes), (inner.by_key.len(), size), "the count is what is kept");
            (inner.by_key.len(), inner.bytes)
        };
        let answers = Answers::default();
        for n in 0..Answers::MAX_ENTRIES + 10 {
            answers.keep(format!("/pulls?head={n}"), tag.clone(), &small(0));
        }
        assert_eq!(held(&answers).0, Answers::MAX_ENTRIES);
        assert!(answers.kept("/pulls?head=9").is_none() && answers.kept("/pulls?head=10").is_some(), "the oldest went");
        // Asked again, it takes its own place and no other's.
        answers.keep("/pulls?head=10".to_owned(), tag.clone(), &small(5));
        assert!(held(&answers).0 == Answers::MAX_ENTRIES && answers.kept("/pulls?head=11").is_some());

        // Long URLs and headers count, though the bodies are two bytes.
        let (answers, part) = (Answers::default(), Answers::MAX_BYTES / 16);
        for n in 0..20 {
            answers.keep(format!("{n}{}", "k".repeat(part)), tag.clone(), &small(part));
        }
        let (kept, bytes) = held(&answers);
        assert!(kept == 5 && bytes <= Answers::MAX_BYTES, "{kept} {bytes}");
    }
}
