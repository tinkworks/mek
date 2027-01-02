//! A GitHub in memory, as strict as the real one about who asks and for what.

use crate::api::{Http, MAX_TREE};
#[cfg(test)]
use crate::settings::Repository;
use crate::settings::Settings;
use crate::{PERMISSIONS, READ_PERMISSIONS};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use mek_client::Response;
use mek_core::clock::{SharedClock, lock};
use mek_github_app::AppKey;
use ring::{hmac, signature};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

/// The one repository the fake has.
pub const REPOSITORY: &str = "octo/repo";
/// The webhook secret deliveries are signed with.
pub const SECRET: &str = "a-webhook-secret-for-tests";
const DEFAULT_BRANCH: &str = "trunk";
/// The repository's number.
pub(crate) const REPOSITORY_ID: u64 = 9001;
pub(crate) const APP_ID: u64 = 4242;
/// The App's installation.
pub(crate) const INSTALLATION: u64 = 77;

/// The repository, as mek's settings have it.
#[cfg(test)]
pub(crate) fn repository() -> Repository {
    Repository::parse(REPOSITORY).expect("a name")
}

/// A commit's id, made from a number.
pub fn sha(n: u8) -> String {
    format!("{n:040x}")
}

/// The body of a `pull_request` event.
pub fn delivery(action: &str, number: u64) -> Vec<u8> {
    delivery_with_time(action, number, None)
}

/// [`delivery`] with a pinned `pull_request.updated_at`, for tests of the push-to-verdict timing.
pub fn delivery_with_time(action: &str, number: u64, updated_at: Option<&str>) -> Vec<u8> {
    json!({
        "action": action,
        "number": number,
        // What the event says about the commits is wrong on purpose: mek has to ask.
        "pull_request": {
            "state": "open",
            "updated_at": updated_at,
            "head": {"sha": sha(0xee)},
            "base": {"sha": sha(0xef)},
        },
        "repository": {"full_name": REPOSITORY},
        "installation": {"id": INSTALLATION},
    })
    .to_string()
    .into_bytes()
}

/// An `installation` event as GitHub documents it: the App installed on the organization `acme` by its owner
/// `olive`, with no requester. Tests change what a case is about, then serialize it.
pub fn installation_event(action: &str) -> Value {
    json!({
        "action": action,
        "installation": {
            "id": INSTALLATION,
            "app_id": APP_ID,
            "account": {"login": "acme", "id": 1, "type": "Organization"},
        },
        "requester": null,
        "sender": {"login": "olive", "id": 2, "type": "User"},
    })
}

/// The body of a `workflow_run` event.
pub fn run_delivery(action: &str, run: u64, head_branch: &str, head_sha: &str, conclusion: Option<&str>) -> Vec<u8> {
    json!({
        "action": action,
        "workflow_run": {
            "id": run,
            "event": "push",
            "path": crate::webhook::CI_WORKFLOW,
            "head_branch": head_branch,
            "head_sha": head_sha,
            "conclusion": conclusion,
            "run_attempt": 1,
        },
        "repository": {"full_name": REPOSITORY},
        "installation": {"id": INSTALLATION},
    })
    .to_string()
    .into_bytes()
}

/// The `workflow_run` event for the end of `run`, one of [`FakeGithub::tests`]: as GitHub's, its head is the default
/// branch's newest commit, not the merge that was tested.
pub fn test_delivery(run: &Value, newest: &str) -> Vec<u8> {
    let mut of = run.clone();
    of["path"] = json!(crate::webhook::CI_WORKFLOW);
    of["head_branch"] = json!("trunk");
    of["head_sha"] = json!(newest);
    of["run_attempt"] = json!(1);
    let repository = json!({"full_name": REPOSITORY});
    json!({"action": "completed", "workflow_run": of, "repository": repository, "installation": {"id": INSTALLATION}})
        .to_string()
        .into_bytes()
}

/// The body of a `push` event: `pushed` is the ref that moved, such as `refs/heads/trunk`, and the event names
/// the default branch as GitHub does. What it says of the commits is a hint that mek checks.
pub fn push_delivery(pushed: &str, after: &str) -> Vec<u8> {
    json!({
        "ref": pushed,
        "after": after,
        "repository": {"full_name": REPOSITORY, "default_branch": DEFAULT_BRANCH},
        "installation": {"id": INSTALLATION},
    })
    .to_string()
    .into_bytes()
}

/// The body of the `check_run` event of someone asking for mek's check `id` again: the fake's nth check, from 1.
pub fn rerun_delivery(head_sha: &str, id: u64, name: &str) -> Vec<u8> {
    json!({
        "action": "rerequested",
        "check_run": {"id": id, "name": name, "head_sha": head_sha, "app": {"id": APP_ID}, "pull_requests": []},
        "repository": {"full_name": REPOSITORY},
        "installation": {"id": INSTALLATION},
    })
    .to_string()
    .into_bytes()
}

/// The body of the `check_suite` event of someone asking for all of mek's checks on a commit again.
pub fn suite_delivery(head_sha: &str, updated_at: &str) -> Vec<u8> {
    json!({
        "action": "rerequested",
        "check_suite": {"id": 1, "head_sha": head_sha, "updated_at": updated_at, "app": {"id": APP_ID}, "pull_requests": []},
        "repository": {"full_name": REPOSITORY},
        "installation": {"id": INSTALLATION},
    })
    .to_string()
    .into_bytes()
}

/// The body of a `merge_group` event.
pub fn group_delivery(action: &str, head_sha: &str, base_sha: &str, base_ref: &str) -> Vec<u8> {
    json!({
        "action": action,
        "merge_group": {
            "head_sha": head_sha,
            "head_ref": format!("refs/heads/gh-readonly-queue/{DEFAULT_BRANCH}/pr-1-{base_sha}"),
            "base_sha": base_sha,
            "base_ref": base_ref,
        },
        "repository": {"full_name": REPOSITORY},
        "installation": {"id": INSTALLATION},
    })
    .to_string()
    .into_bytes()
}

/// [`group_delivery`] for the group of pull request `number`, as the queue names its branch.
pub fn group_delivery_of(head_sha: &str, base_sha: &str, number: u64) -> Vec<u8> {
    let mut body: Value =
        serde_json::from_slice(&group_delivery("checks_requested", head_sha, base_sha, "refs/heads/trunk")).unwrap_or_default();
    body["merge_group"]["head_ref"] = json!(format!("refs/heads/gh-readonly-queue/{DEFAULT_BRANCH}/pr-{number}-{base_sha}"));
    body.to_string().into_bytes()
}

/// [`group_delivery`] for a group whose commit the queue made at `timestamp`.
pub fn group_delivery_at(action: &str, head_sha: &str, base_sha: &str, base_ref: &str, timestamp: &str) -> Vec<u8> {
    let mut body: Value = serde_json::from_slice(&group_delivery(action, head_sha, base_sha, base_ref)).unwrap_or_default();
    body["merge_group"]["head_commit"] = json!({"id": head_sha, "timestamp": timestamp});
    body.to_string().into_bytes()
}

/// The `X-Hub-Signature-256` header GitHub sends with `body`.
pub fn sign(body: &[u8]) -> String {
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, SECRET.as_bytes()), body);
    format!("sha256={}", tag.as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// Git's id for a blob is a digest of its contents; the fake needs only that equal contents give equal ids.
fn blob_id(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

mod person;
pub use person::{CLIENT_ID, CLIENT_SECRET, USER, USER_ID};

/// Something to go wrong with a later request.
pub enum Trouble {
    /// The next request gets this status and has no effect.
    Status(u16),
    /// The next request for this method and path works, but its answer doesn't arrive.
    LostAfter(&'static str),
    /// The next request gets this status with these headers.
    Limited(u16, Vec<(&'static str, u64)>),
    /// The next check that is posted comes just after this one, from another mek.
    Overtaken(Value),
    /// Every request for a path that starts like this fails, until [`FakeGithub::unbreak`].
    Broken(&'static str),
    /// Every request for this method and path fails with no effect, until [`FakeGithub::unbreak`].
    BrokenRequest(&'static str),
    /// Every request for a path that starts like this is refused with 403, until [`FakeGithub::unbreak`].
    Forbidden(&'static str),
    /// The next token comes as bare text, which a careless error message would quote.
    TokenAsText,
}

/// A timer that never fires: for a limit that no test means to reach, so that a store that has to wait for a
/// moment isn't given up on (an instant timer fires at the first wait).
pub struct NeverFires;

impl mek_core::retry::Sleeper for NeverFires {
    fn sleep(&self, _: std::time::Duration) -> impl Future<Output = ()> + Send {
        std::future::pending()
    }
}

/// How `GET /orgs/{org}/memberships/{username}` goes wrong, for a token that may ask.
#[derive(Clone, Copy)]
pub enum MembershipTrouble {
    /// 403, as for a token without the permission.
    Forbidden,
    /// 200 with a body that isn't a membership.
    Unreadable,
    /// 200 for another person.
    Another,
    /// 200 with the person's login in other letters than asked: GitHub's logins are not case-sensitive.
    OtherCase,
}

/// GitHub's merge of a pull request into its target: made as a commit, a conflict, or not made yet.
enum Merge {
    Pending,
    Conflict,
    Made(String),
}

struct Pull {
    open: bool,
    target: String,
    head: String,
    base: String,
    merge_base: String,
    /// GitHub's merge into the target.
    merge: Merge,
    fork: bool,
    labels: Vec<String>,
    /// What a compare of the pull request lists: each file, and its earlier name when it was renamed.
    changed: Vec<(String, Option<String>)>,
    /// The branch its commits are on: `pr-<number>` unless a test names one.
    branch: Option<String>,
}

#[derive(Default)]
struct State {
    /// Whole answers to `GET` of a path of the repository's, with its query.
    says: BTreeMap<String, Value>,
    /// What people signed in through the second App did and hold.
    people: person::People,
    /// The App's deliveries, newest first, as `GET /app/hook/deliveries` lists them.
    deliveries: Vec<Value>,
    /// The deliveries mek asked for again, in order.
    redelivered: Vec<u64>,
    pulls: BTreeMap<u64, Pull>,
    /// Where each branch points now; a pull's remembered `base` can be older.
    branches: BTreeMap<String, String>,
    /// The files at each commit, by commit and path.
    files: BTreeMap<(String, String), Vec<u8>>,
    /// Which of the files are symbolic links: the text is the target.
    links: BTreeSet<(String, String)>,
    /// The repository's tags, by name.
    tags: BTreeSet<String>,
    /// Each commit's parents, for those that tests make.
    parents: BTreeMap<String, Vec<String>>,
    /// The tree of a commit that has one of another's; a commit with no entry has a tree of its own, named by its id.
    trees: BTreeMap<String, String>,
    /// Whether a recursive tree answers `truncated`, as GitHub does for one too large to list.
    truncated: bool,
    files_read: Vec<String>,
    /// Every contents, tree and compare read, as `path@commit` or the call: what a skipped job must not add to.
    reads: Vec<String>,
    checks_listed: usize,
    checks: Vec<Value>,
    tokens: Vec<String>,
    credentials: Vec<String>,
    trouble: VecDeque<Trouble>,
    /// Refuses a check with a link.
    no_links: bool,
    /// Only checks that are posted, how many requests still work, and how many after those fail.
    refuse: Option<(bool, usize, usize)>,
    broken: Vec<&'static str>,
    broken_requests: Vec<&'static str>,
    forbidden: Vec<&'static str>,
    /// The tokens that may write to Actions.
    actions_tokens: Vec<String>,
    /// Each Actions run's jobs, as name and conclusion.
    jobs: BTreeMap<u64, Vec<(String, String)>>,
    /// The log of each job that has one, by the job's id.
    job_logs: BTreeMap<u64, Vec<u8>>,
    /// Every workflow started, oldest first, as `{workflow, ref, inputs}`.
    dispatches: Vec<Value>,
    /// The runs of the bisect's tests, oldest first, as GitHub shows them.
    tests: Vec<Value>,
    /// The conclusion each run started with `return_run_details` ends with (`success` unless a test says), and
    /// how many reads it is in progress for first.
    dispatched_conclusion: String,
    dispatched_reads: BTreeMap<u64, u32>,
    /// The tokens that may write to Issues.
    issues_tokens: Vec<String>,
    /// Each organization member, by lowercased organization and person: role and state, as GitHub says them.
    members: BTreeMap<(String, String), (String, String)>,
    /// Whether the installation has accepted the "Members: read" permission (it has unless a test says).
    members_refused: bool,
    /// How the membership answers go wrong, if a test says.
    membership_trouble: Option<MembershipTrouble>,
    /// The tokens that may read members, and every membership asked for, as `org/person`.
    members_tokens: Vec<String>,
    memberships_asked: Vec<String>,
    /// Every account, by lowercased login, as GitHub shows it; and the logins the App is installed on, in order.
    accounts: BTreeMap<String, Value>,
    installed: Vec<String>,
    /// Each login's role in the repository, lowercased; its account is in `accounts`.
    roles: BTreeMap<String, String>,
    /// The pull request each merge commit came from.
    merged: BTreeMap<String, u64>,
    /// Every issue, oldest first; numbered from 1000 up.
    issues: Vec<Issue>,
    /// Issues as GitHub lists them by change, whole, by number; kept apart from `issues`, which the App writes.
    listed_issues: BTreeMap<u64, Value>,
    /// Milestones as GitHub lists them, by number.
    milestones: BTreeMap<u64, Value>,
    /// The tokens that may read issues, and whether the installation hasn't accepted that permission.
    issue_readers: Vec<String>,
    issues_refused: bool,
    /// The repository's labels.
    labels: Vec<String>,
    /// The files a compare of two commits on a line lists, by `base...head`: a merge group's change.
    compared: BTreeMap<String, Vec<String>>,
    /// What a test says of a pull request beyond its commits, field by field as GitHub names them.
    about: BTreeMap<u64, Value>,
    /// Check runs that other Apps posted, as GitHub lists them.
    others: Vec<Value>,
    /// The checks the default branch's ruleset requires: each one's name, and its App when the rule names one.
    required: Vec<(String, Option<u64>)>,
    /// How many approvals that ruleset requires, and the pull requests another rule of that branch blocks there.
    approvals: u64,
    blocked: Vec<u64>,
    /// Check suites and commit statuses as GitHub lists them, each with its `head_sha`.
    suites: Vec<Value>,
    statuses: Vec<Value>,
    /// How many merges of a pull request that was just moved GitHub answers 405, and how many are left for each.
    settles_after: u32,
    unsettled: BTreeMap<u64, u32>,
    /// Each pull request's lists, by its number and the list's path: its files and what was said on it.
    listed: BTreeMap<(u64, &'static str), Vec<Value>>,
    /// What every answer says is left of the hour's budget, and when the hour ends (Unix seconds).
    remaining: Option<(u64, u64)>,
}

/// Who wrote an issue or a comment.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Author {
    /// The App, as its bot.
    App,
    /// A person, not through the App.
    Stranger,
    /// A person, through the App with a token of their own: GitHub says the App performed it.
    PersonThroughApp,
}

impl Author {
    fn json(self) -> (Value, Value) {
        let (login, kind) = if self == Author::App { (APP_LOGIN, "Bot") } else { ("a-stranger", "User") };
        // As on GitHub: null for what the App does with its installation token.
        let app = if self == Author::PersonThroughApp { json!({"id": APP_ID}) } else { Value::Null };
        (json!({"login": login, "type": kind}), app)
    }
}

struct Issue {
    title: String,
    body: String,
    by: Author,
    labels: Vec<String>,
    closed: bool,
    /// Each comment's text and who wrote it.
    comments: Vec<(String, Author)>,
}

/// The first issue's number.
const FIRST_ISSUE: u64 = 1000;

/// The first id of a run a dispatch started with `return_run_details`.
const DISPATCHED_RUNS: u64 = 70_000;

/// Where GitHub's storage host keeps the jobs' logs, each under its job's id.
const STORED_LOGS: &str = "https://logs.example/";

/// The id of the `at`th job of Actions run `run`.
fn job_id(run: u64, at: u64) -> u64 {
    run.saturating_mul(1_000).saturating_add(at)
}

/// The first id of a run of the bisect's.
const TESTS: u64 = 60_000;

/// The App's slug, and so its bot's login.
const APP_SLUG: &str = "mek-fake";
const APP_LOGIN: &str = "mek-fake[bot]";

/// The fake. It knows the App by its public key.
pub struct FakeGithub {
    public_key: Vec<u8>,
    clock: SharedClock,
    state: Mutex<State>,
}

type Answered = (StatusCode, HeaderMap, Vec<u8>);

fn ok(body: &Value) -> Answered {
    (StatusCode::OK, HeaderMap::new(), body.to_string().into_bytes())
}

/// A URL path segment as mek sent it: `%XX` bytes back to the file's name.
fn decoded(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let hex = |i: usize| -> Option<u8> {
            let pair = segment.get(i..i.checked_add(2)?)?;
            u8::from_str_radix(pair, 16).ok()
        };
        match (bytes.get(at), hex(at.saturating_add(1))) {
            (Some(b'%'), Some(byte)) => {
                out.push(byte);
                at = at.saturating_add(3);
            }
            (Some(byte), _) => {
                out.push(*byte);
                at = at.saturating_add(1);
            }
            (None, _) => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `per_page=N&page=M`, as GitHub bounds them.
fn per_page_and_page(query: &str) -> Option<(usize, usize)> {
    let (per_page, page) = query.strip_prefix("per_page=")?.split_once("&page=")?;
    Some((per_page.parse().ok().filter(|n| (1..=100).contains(n))?, page.parse().ok()?))
}

fn refused(status: StatusCode) -> Answered {
    (status, HeaderMap::new(), br#"{"message":"refused"}"#.to_vec())
}

impl FakeGithub {
    /// A GitHub whose App has the key `pem`.
    ///
    /// # Panics
    /// If `pem` isn't an RSA key.
    pub fn new(pem: &str, clock: SharedClock) -> FakeGithub {
        FakeGithub { public_key: AppKey::parse(pem).expect("an RSA key").public(), clock, state: Mutex::default() }
    }

    /// The environment of a mek that is this App, with GitHub's API at `api`.
    pub fn env(pem: &str, api: &str) -> Vec<(&'static str, String)> {
        vec![
            ("MEK_GITHUB_API", api.to_owned()),
            ("MEK_GITHUB_APP_ID", APP_ID.to_string()),
            // As docs/hosting.md's command sends it.
            ("MEK_GITHUB_APP_KEY", base64::engine::general_purpose::STANDARD.encode(pem)),
            ("MEK_GITHUB_REPOSITORIES", REPOSITORY.to_owned()),
            ("MEK_GITHUB_WEBHOOK_SECRET", SECRET.to_owned()),
        ]
    }

    /// [`FakeGithub::env`], read.
    ///
    /// # Panics
    /// If `pem` isn't an RSA key or `api` no URL.
    pub fn settings(pem: &str, api: &str) -> Settings {
        let env = FakeGithub::env(pem, api);
        let get = |name: &str| env.iter().find(|(n, _)| *n == name).map(|(_, v)| v.clone());
        Settings::from_env(get).expect("good settings").expect("all settings")
    }

    /// GitHub delivered event `event` (`guid`) to the App at `delivered_at`, and mek answered `status_code`
    /// (0: no answer). Newest first in the list, as GitHub lists them.
    pub fn delivered(&self, id: u64, guid: &str, event: &str, delivered_at: &str, status_code: u16) {
        let delivery = json!({"id": id, "guid": guid, "event": event, "delivered_at": delivered_at, "status_code": status_code});
        lock(&self.state).deliveries.insert(0, delivery);
    }

    /// The deliveries mek asked GitHub to send again, in order.
    pub fn redelivered(&self) -> Vec<u64> {
        lock(&self.state).redelivered.clone()
    }

    /// Opens pull request `number`, or moves it: to the commit `head`, for the default branch, which is at
    /// `base` and which it left at `merge_base`.
    pub fn pull(&self, number: u64, head: &str, base: &str, merge_base: &str) {
        self.pull_into(DEFAULT_BRANCH, number, head, base, merge_base);
    }

    /// Says more of pull request `number`: any field of GitHub's pull request, such as `title`, `body` or `user`.
    pub fn about(&self, number: u64, fields: Value) {
        lock(&self.state).about.insert(number, fields);
    }

    /// Another App posted `check`, a check run as GitHub lists them, with its `head_sha`.
    pub fn other_check(&self, check: Value) {
        lock(&self.state).others.push(check);
    }

    /// GitHub answers `GET` of exactly `path`, after `/repos/OWNER/NAME` and with its query, with `answer`.
    pub fn says(&self, path: &str, answer: Value) {
        lock(&self.state).says.insert(path.to_owned(), answer);
    }

    /// The default branch's ruleset requires the check `name`, of the App `app` when it names one.
    pub fn require(&self, name: &str, app: Option<u64>) {
        lock(&self.state).required.push((name.to_owned(), app));
    }

    /// The default branch's ruleset requires this many approvals.
    pub fn require_approvals(&self, approvals: u64) {
        lock(&self.state).approvals = approvals;
    }

    /// A rule of the default branch blocks pull request `number`, which GitHub says only once it is on that branch.
    pub fn blocked(&self, number: u64) {
        lock(&self.state).blocked.push(number);
    }

    /// A check suite as GitHub lists them, with its `head_sha`.
    pub fn suite(&self, suite: Value) {
        lock(&self.state).suites.push(suite);
    }

    /// A commit status as GitHub lists them, with its `head_sha`.
    pub fn status(&self, status: Value) {
        lock(&self.state).statuses.push(status);
    }

    /// After a pull request is moved onto another branch, GitHub answers this many merges of it with 405.
    pub fn settles_after(&self, merges: u32) {
        lock(&self.state).settles_after = merges;
    }

    /// Pull request `number`'s files, as GitHub lists them.
    pub fn pull_files(&self, number: u64, files: Vec<Value>) {
        lock(&self.state).listed.insert((number, "files"), files);
    }

    /// Someone commented under pull request `number`.
    pub fn commented(&self, number: u64, comment: Value) {
        lock(&self.state).listed.entry((number, "issue")).or_default().push(comment);
    }

    /// Someone reviewed pull request `number`.
    pub fn reviewed(&self, number: u64, review: Value) {
        lock(&self.state).listed.entry((number, "reviews")).or_default().push(review);
    }

    /// Someone commented on pull request `number`'s diff.
    pub fn commented_on_diff(&self, number: u64, comment: Value) {
        lock(&self.state).listed.entry((number, "comments")).or_default().push(comment);
    }

    /// From now on every answer says `remaining` calls are left until `reset` (Unix seconds).
    pub fn remaining(&self, remaining: u64, reset: u64) {
        lock(&self.state).remaining = Some((remaining, reset));
    }

    /// Names the branch pull request `number`'s commits are on, so that another can be stacked on it.
    pub fn branch_of(&self, number: u64, branch: &str) {
        if let Some(pull) = lock(&self.state).pulls.get_mut(&number) {
            pull.branch = Some(branch.to_owned());
        }
    }

    /// [`FakeGithub::pull`] for another branch.
    pub fn pull_into(&self, target: &str, number: u64, head: &str, base: &str, merge_base: &str) {
        let [target, head, base, merge_base] = [target, head, base, merge_base].map(str::to_owned);
        let mut state = lock(&self.state);
        state.branches.insert(target.clone(), base.clone());
        let pull = Pull {
            open: true,
            target,
            head,
            base,
            merge_base,
            merge: Merge::Pending,
            fork: false,
            labels: Vec::new(),
            changed: Vec::new(),
            branch: None,
        };
        state.pulls.insert(number, pull);
    }

    /// `branch` now points at `sha`, as when main moves after a pull request was opened: the pull's
    /// remembered `base` is left as it was, as GitHub can leave its `base.sha` behind.
    pub fn move_branch(&self, branch: &str, sha: &str) {
        lock(&self.state).branches.insert(branch.to_owned(), sha.to_owned());
    }

    /// GitHub merges pull request `number` into its target as the commit `merge`, which has the files of `files`:
    /// a test gives it only those it reads. The merge is made on the branch's current tip, which can be
    /// newer than the pull's remembered base.
    pub fn merge(&self, number: u64, merge: &str) {
        let mut state = lock(&self.state);
        let Some(pull) = state.pulls.get(&number) else { return };
        let base = state.branches.get(&pull.target).cloned().unwrap_or_else(|| pull.base.clone());
        let parents = vec![base, pull.head.clone()];
        if let Some(pull) = state.pulls.get_mut(&number) {
            pull.merge = Merge::Made(merge.to_owned());
        }
        state.parents.insert(merge.to_owned(), parents);
    }

    /// Commit `commit` has these parents, as GitHub's merge of a pull request does.
    pub fn parents_of(&self, commit: &str, parents: &[String]) {
        lock(&self.state).parents.insert(commit.to_owned(), parents.to_vec());
    }

    /// Commit `other` holds the same files as `of`: they have one tree, as a group and the merge it was tested as do.
    pub fn same_tree(&self, of: &str, other: &str) {
        let mut state = lock(&self.state);
        let tree = state.trees.get(of).cloned().unwrap_or_else(|| of.to_owned());
        state.trees.insert(other.to_owned(), tree);
    }

    /// The pull request can't be merged into its target.
    pub fn conflict(&self, number: u64) {
        if let Some(pull) = lock(&self.state).pulls.get_mut(&number) {
            pull.merge = Merge::Conflict;
        }
    }

    /// The pull request's commits come from another repository.
    pub fn fork(&self, number: u64) {
        if let Some(pull) = lock(&self.state).pulls.get_mut(&number) {
            pull.fork = true;
        }
    }

    /// The repository has the tag `name`.
    pub fn tag(&self, name: &str) {
        lock(&self.state).tags.insert(name.to_owned());
    }

    /// Gives a commit this file.
    pub fn file_at(&self, at: &str, path: &str, text: &str) {
        self.file_bytes_at(at, path, text.as_bytes());
    }

    /// Gives a commit a symbolic link at `path`.
    pub fn link_at(&self, at: &str, path: &str, target: &str) {
        self.file_at(at, path, target);
        lock(&self.state).links.insert((at.to_owned(), path.to_owned()));
    }

    /// Gives a commit this file, byte for byte: also what isn't text.
    pub fn file_bytes_at(&self, at: &str, path: &str, bytes: &[u8]) {
        lock(&self.state).files.insert((at.to_owned(), path.to_owned()), bytes.to_vec());
    }

    pub fn close(&self, number: u64) {
        if let Some(pull) = lock(&self.state).pulls.get_mut(&number) {
            pull.open = false;
        }
    }

    /// Gives a commit this `Cargo.lock`.
    pub fn lock_at(&self, at: &str, text: &str) {
        self.file_at(at, "Cargo.lock", text);
    }

    pub fn remove_lock(&self, at: &str) {
        lock(&self.state).files.remove(&(at.to_owned(), "Cargo.lock".to_owned()));
    }

    pub fn forget_checks(&self) {
        lock(&self.state).checks.clear();
    }

    /// `user` is a member of the organization `org`, with this role and state (`admin`, `active`: an owner).
    pub fn member(&self, org: &str, user: &str, role: &str, state: &str) {
        lock(&self.state).members.insert((org.to_ascii_lowercase(), user.to_ascii_lowercase()), (role.to_owned(), state.to_owned()));
    }

    /// An account: a `User`'s or an `Organization`'s (`kind`).
    pub fn account(&self, login: &str, id: u64, kind: &str) {
        lock(&self.state).accounts.insert(login.to_ascii_lowercase(), json!({"login": login, "id": id, "type": kind}));
    }

    /// The account `login`, which [`FakeGithub::account`] made, has `role` in the repository.
    pub fn role(&self, login: &str, role: &str) {
        lock(&self.state).roles.insert(login.to_ascii_lowercase(), role.to_owned());
    }

    /// The App is installed on the account `login`, which [`FakeGithub::account`] made.
    pub fn installed(&self, login: &str) {
        lock(&self.state).installed.push(login.to_ascii_lowercase());
    }

    /// The installation hasn't accepted the "Members: read" permission: the token that asks for it is refused,
    /// and every other token goes on.
    pub fn refuse_members_token(&self) {
        lock(&self.state).members_refused = true;
    }

    /// The installation hasn't accepted "Issues".
    pub fn refuse_issues_token(&self) {
        lock(&self.state).issues_refused = true;
    }

    /// An issue as GitHub lists it, in place of the one with its number.
    ///
    /// # Panics
    /// Without a `number`.
    pub fn listed_issue(&self, issue: Value) {
        let number = issue["number"].as_u64().expect("an issue has a number");
        lock(&self.state).listed_issues.insert(number, issue);
    }

    /// A milestone as GitHub lists it, in place of the one with its number.
    ///
    /// # Panics
    /// Without a `number`.
    pub fn milestone(&self, milestone: Value) {
        let number = milestone["number"].as_u64().expect("a milestone has a number");
        lock(&self.state).milestones.insert(number, milestone);
    }

    /// The membership answers go wrong like this.
    pub fn membership_goes_wrong(&self, how: MembershipTrouble) {
        lock(&self.state).membership_trouble = Some(how);
    }

    /// The memberships asked for, as `org/person`.
    pub fn memberships_asked(&self) -> Vec<String> {
        lock(&self.state).memberships_asked.clone()
    }

    pub fn trouble(&self, trouble: Trouble) {
        let mut state = lock(&self.state);
        match trouble {
            Trouble::Broken(path) => state.broken.push(path),
            Trouble::BrokenRequest(request) => state.broken_requests.push(request),
            Trouble::Forbidden(path) => state.forbidden.push(path),
            trouble => state.trouble.push_back(trouble),
        }
    }

    /// Lets `after` more requests work, then fails `times`: all requests, or only the checks that are posted.
    pub fn refuse(&self, only_posted_checks: bool, after: usize, times: usize) {
        lock(&self.state).refuse = Some((only_posted_checks, after, times));
    }

    /// Refuses every check that has a link, as GitHub does one whose link it can't read.
    pub fn refuse_links(&self) {
        lock(&self.state).no_links = true;
    }

    /// Every path works again.
    pub fn unbreak(&self) {
        let mut state = lock(&self.state);
        state.broken.clear();
        state.forbidden.clear();
        state.broken_requests.clear();
        state.refuse = None;
    }

    /// Every check posted, oldest first, as it was sent.
    pub fn checks(&self) -> Vec<Value> {
        lock(&self.state).checks.clone()
    }

    /// Gives the pull request this label.
    pub fn label(&self, number: u64, name: &str) {
        if let Some(pull) = lock(&self.state).pulls.get_mut(&number) {
            pull.labels.push(name.to_owned());
        }
    }

    /// What a compare of pull request `number` lists, placed over the target's newest commit to
    /// GitHub's merge of it: each entry is a file and, for a rename, its earlier name.
    pub fn changed(&self, number: u64, files: &[(&str, Option<&str>)]) {
        if let Some(pull) = lock(&self.state).pulls.get_mut(&number) {
            pull.changed = files.iter().map(|(name, previous)| ((*name).to_owned(), previous.map(str::to_owned))).collect();
        }
    }

    /// From now on every recursive tree is cut off.
    pub fn truncate_trees(&self) {
        lock(&self.state).truncated = true;
    }

    /// What a compare of `base...head`, two commits on one line, lists as changed: for a merge group.
    pub fn changed_between(&self, base: &str, head: &str, files: &[&str]) {
        lock(&self.state).compared.insert(format!("{base}...{head}"), files.iter().map(|f| (*f).to_owned()).collect());
    }

    /// Main's line of commits, oldest first: each is the first parent of the one after it.
    pub fn main_line(&self, commits: &[String]) {
        let mut state = lock(&self.state);
        for pair in commits.windows(2) {
            if let [parent, child] = pair {
                state.parents.insert(child.clone(), vec![parent.clone()]);
            }
        }
    }

    /// The jobs of Actions run `run`, as name and conclusion.
    pub fn jobs(&self, run: u64, jobs: &[(&str, &str)]) {
        let jobs = jobs.iter().map(|(name, conclusion)| ((*name).to_owned(), (*conclusion).to_owned())).collect();
        lock(&self.state).jobs.insert(run, jobs);
    }

    /// The log of each failed job of Actions run `run`, whose jobs are set already, as GitHub keeps it.
    pub fn failed_logs(&self, run: u64, log: &str) {
        let mut state = lock(&self.state);
        let failed = |(at, (_, conclusion)): (u64, &(String, String))| (conclusion == "failure").then(|| job_id(run, at));
        let ids: Vec<u64> = (0..).zip(state.jobs.get(&run).into_iter().flatten()).filter_map(failed).collect();
        state.job_logs.extend(ids.into_iter().map(|id| (id, log.as_bytes().to_vec())));
    }

    /// What GitHub's storage host answers for a job's log, a part of it with `Range`. A token sent there is refused.
    fn stored_log(&self, id: &str, headers: &HeaderMap) -> Answered {
        let state = lock(&self.state);
        let Some(log) = id.parse().ok().and_then(|id: u64| state.job_logs.get(&id)) else { return refused(StatusCode::NOT_FOUND) };
        if headers.contains_key(header::AUTHORIZATION) {
            return refused(StatusCode::BAD_REQUEST);
        }
        let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("bytes="));
        let Some((from, to)) = range.and_then(|range| range.split_once('-')) else {
            return (StatusCode::OK, HeaderMap::new(), log.clone());
        };
        // As GitHub's storage: a range from the end alone is ignored.
        let Ok(from) = from.parse::<usize>() else { return (StatusCode::OK, HeaderMap::new(), log.clone()) };
        let to = to.parse::<usize>().map_or(log.len(), |to| to.saturating_add(1)).min(log.len());
        let Some(part) = log.get(from..to).filter(|part| !part.is_empty()) else { return refused(StatusCode::RANGE_NOT_SATISFIABLE) };
        let said = format!("bytes {from}-{}/{}", to.saturating_sub(1), log.len());
        let headers = HeaderMap::from_iter([(header::CONTENT_RANGE, HeaderValue::from_str(&said).expect("a header"))]);
        (StatusCode::PARTIAL_CONTENT, headers, part.to_vec())
    }

    /// Someone closes issue `number`.
    pub fn close_issue(&self, number: u64) {
        if let Some(issue) = lock(&self.state).issue(number) {
            issue.closed = true;
        }
    }

    /// The runs of the bisect's tests, oldest first.
    pub fn tests(&self) -> Vec<Value> {
        lock(&self.state).tests.clone()
    }

    /// The newest run of the bisect's tests ends with `conclusion`: the run.
    pub fn end_test(&self, conclusion: &str) -> Value {
        let mut state = lock(&self.state);
        let run = state.tests.last_mut().expect("a test was started");
        run["conclusion"] = json!(conclusion);
        run.clone()
    }

    /// Someone starts `ci.yml` by hand with the bisect's inputs, and it ended with `conclusion`: the run.
    pub fn test_by(&self, login: &str, inputs: &Value, conclusion: &str) -> Value {
        lock(&self.state).started_test(login, inputs);
        self.end_test(conclusion)
    }

    /// How the runs workflows start from now on end, as GitHub's conclusion.
    pub fn conclude_dispatched(&self, conclusion: &str) {
        conclusion.clone_into(&mut lock(&self.state).dispatched_conclusion);
    }

    /// Every workflow started, oldest first, as `{workflow, ref, inputs}`.
    pub fn dispatches(&self) -> Vec<Value> {
        lock(&self.state).dispatches.clone()
    }

    /// The commit `merge` is pull request `number`'s merge.
    pub fn merged_as(&self, merge: &str, number: u64) {
        lock(&self.state).merged.insert(merge.to_owned(), number);
    }

    /// Someone other than the App opens an issue with this body; its number. Without triage they can't
    /// label it.
    pub fn stranger_issue(&self, body: &str) -> u64 {
        lock(&self.state).open_issue("a stranger's", body, Author::Stranger, Vec::new())
    }

    /// A person opens an issue through the App, with a token of their own, and with triage labels it
    /// `label`; its number.
    pub fn person_issue_through_app(&self, body: &str, label: &str) -> u64 {
        lock(&self.state).open_issue("a person's", body, Author::PersonThroughApp, vec![label.to_owned()])
    }

    /// Someone other than the App comments on issue `number`.
    pub fn stranger_comment(&self, number: u64, body: &str) {
        if let Some(issue) = lock(&self.state).issue(number) {
            issue.comments.push((body.to_owned(), Author::Stranger));
        }
    }

    /// Every issue, oldest first, as `{number, title, body, labels, comments}`, each comment as its text.
    pub fn issues(&self) -> Vec<Value> {
        let state = lock(&self.state);
        let numbers = (FIRST_ISSUE..).zip(&state.issues);
        numbers
            .map(|(number, issue)| {
                let comments: Vec<&String> = issue.comments.iter().map(|(body, _)| body).collect();
                json!({"number": number, "title": issue.title, "body": issue.body, "labels": issue.labels, "comments": comments})
            })
            .collect()
    }

    /// The repository's labels.
    pub fn labels(&self) -> Vec<String> {
        lock(&self.state).labels.clone()
    }

    /// The commits whose `Cargo.lock` was read, in order.
    pub fn files_read(&self) -> Vec<String> {
        lock(&self.state).files_read.clone()
    }

    /// Every read of a file, tree or compare, in order: `path@commit` for a file.
    pub fn reads(&self) -> Vec<String> {
        lock(&self.state).reads.clone()
    }

    /// How often a commit's checks were listed for the App itself: what its own record saves (#447).
    pub fn checks_listed(&self) -> usize {
        lock(&self.state).checks_listed
    }

    /// How many installation tokens the fake gave out.
    pub fn tokens_issued(&self) -> usize {
        lock(&self.state).tokens.len()
    }

    /// How many requests the fake has answered, or refused.
    pub fn requests(&self) -> usize {
        lock(&self.state).credentials.len()
    }

    /// Every token the fake gave out or was shown: what must not be in a log.
    pub fn credentials(&self) -> Vec<String> {
        let state = lock(&self.state);
        state.tokens.iter().chain(&state.credentials).cloned().collect()
    }

    /// Whether `token` is one this App signed, is valid now, and lasts as briefly as GitHub demands.
    fn is_app(&self, token: &str) -> bool {
        let Some((signed, tag)) = token.rsplit_once('.') else { return false };
        let Ok(tag) = URL_SAFE_NO_PAD.decode(tag) else { return false };
        let key = signature::UnparsedPublicKey::new(&signature::RSA_PKCS1_2048_8192_SHA256, &self.public_key);
        let claims = signed.split_once('.').and_then(|(_, claims)| URL_SAFE_NO_PAD.decode(claims).ok()).unwrap_or_default();
        let claims: Value = serde_json::from_slice(&claims).unwrap_or_default();
        let time = |name: &str| claims[name].as_u64().unwrap_or_default();
        let now = self.clock.unix().as_secs();
        key.verify(signed.as_bytes(), &tag).is_ok()
            && claims["iss"].as_str().and_then(|id| id.parse().ok()) == Some(APP_ID)
            && time("iat") <= now
            && now < time("exp")
            && time("exp").saturating_sub(time("iat")) <= 600
    }

    /// A check that would start after GitHub's now, which GitHub refuses.
    fn starts_after_now(&self, check: &Value) -> bool {
        let now = i64::try_from(self.clock.unix().as_millis()).unwrap_or(i64::MAX);
        check["started_at"].as_str().is_some_and(|at| crate::time::rfc3339_ms(at).is_none_or(|ms| ms > now))
    }

    /// Answers a request, or doesn't. `path` has the query.
    pub fn answer(&self, method: &Method, path: &str, headers: &HeaderMap, body: &[u8]) -> Option<Answered> {
        let bearer = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
        let bearer = bearer.unwrap_or_default().to_owned();
        let mut state = lock(&self.state);
        state.credentials.push(bearer.clone());
        if state.broken.iter().any(|start| path.starts_with(start))
            || state.broken_requests.iter().any(|request| *request == format!("{method} {path}"))
        {
            return Some(refused(StatusCode::INTERNAL_SERVER_ERROR));
        }
        if state.forbidden.iter().any(|start| path.starts_with(start)) {
            return Some(refused(StatusCode::FORBIDDEN));
        }
        let posts = *method == Method::POST && path.ends_with("/check-runs");
        if let Some((only_posts, after, times)) = &mut state.refuse
            && (posts || !*only_posts)
        {
            if *after > 0 {
                *after = after.saturating_sub(1);
            } else if *times > 0 {
                *times = times.saturating_sub(1);
                return Some(refused(StatusCode::INTERNAL_SERVER_ERROR));
            }
        }
        let refusal = match state.trouble.front() {
            Some(Trouble::Status(status)) => Some((*status, HeaderMap::new())),
            Some(Trouble::Limited(status, headers)) => {
                Some((*status, headers.iter().map(|(n, v)| (HeaderName::from_static(n), HeaderValue::from(*v))).collect()))
            }
            _ => None,
        };
        if let Some((status, headers)) = refusal {
            state.trouble.pop_front();
            return Some((StatusCode::from_u16(status).unwrap_or_default(), headers, b"{}".to_vec()));
        }
        let body: Value = serde_json::from_slice(body).unwrap_or_default();
        let answer = if let Some(answer) = state.person(method, path, headers, &body) {
            answer
        } else if path == format!("/app/installations/{INSTALLATION}/access_tokens") && *method == Method::POST {
            if self.is_app(&bearer) { state.token(&body) } else { refused(StatusCode::UNAUTHORIZED) }
        } else if let Some(answer) = state.installations(method, path) {
            if self.is_app(&bearer) { answer } else { refused(StatusCode::UNAUTHORIZED) }
        } else if let Some(login) = path.strip_prefix("/users/").filter(|_| *method == Method::GET) {
            match state.accounts.get(&login.to_ascii_lowercase()) {
                _ if !state.tokens.contains(&bearer) => refused(StatusCode::UNAUTHORIZED),
                Some(account) => ok(account),
                None => refused(StatusCode::NOT_FOUND),
            }
        } else if let Some(rest) = path.strip_prefix("/orgs/").filter(|_| *method == Method::GET) {
            state.membership(rest, &bearer)
        } else if path == format!("/repos/{REPOSITORY}/installation") && *method == Method::GET {
            if self.is_app(&bearer) { ok(&json!({"id": INSTALLATION})) } else { refused(StatusCode::UNAUTHORIZED) }
        } else if path == "/app/hook/deliveries?per_page=100" && *method == Method::GET {
            if self.is_app(&bearer) { ok(&Value::Array(state.deliveries.clone())) } else { refused(StatusCode::UNAUTHORIZED) }
        } else if let Some(id) = path.strip_prefix("/app/hook/deliveries/").and_then(|rest| rest.strip_suffix("/attempts"))
            && *method == Method::POST
        {
            match id.parse() {
                Ok(id) if self.is_app(&bearer) => {
                    state.redelivered.push(id);
                    (StatusCode::ACCEPTED, HeaderMap::new(), b"{}".to_vec())
                }
                Ok(_) => refused(StatusCode::UNAUTHORIZED),
                Err(_) => refused(StatusCode::NOT_FOUND),
            }
        } else if path == "/app" && *method == Method::GET {
            if self.is_app(&bearer) { ok(&json!({"id": APP_ID, "slug": APP_SLUG})) } else { refused(StatusCode::UNAUTHORIZED) }
        } else if !state.tokens.contains(&bearer) {
            refused(StatusCode::UNAUTHORIZED)
        } else if *method == Method::POST
            && path == format!("/repos/{REPOSITORY}/check-runs")
            && (self.starts_after_now(&body) || (state.no_links && body["details_url"].is_string()))
        {
            refused(StatusCode::UNPROCESSABLE_ENTITY)
        } else if let Some(rest) = path.strip_prefix(&format!("/repos/{REPOSITORY}")) {
            state.repository(method, rest, headers, body)
        } else {
            refused(StatusCode::NOT_FOUND)
        };
        if let Some(Trouble::LostAfter(request)) = state.trouble.front()
            && *request == format!("{method} {path}")
        {
            state.trouble.pop_front();
            return None;
        }
        let mut answer = answer;
        if let Some((remaining, reset)) = state.remaining {
            answer.1.insert("x-ratelimit-remaining", HeaderValue::from(remaining));
            answer.1.insert("x-ratelimit-reset", HeaderValue::from(reset));
        }
        Some(answer)
    }
}

impl State {
    /// `GET /app/installations` by pages, and `GET /orgs/{org}/installation` or `/users/{username}/installation`,
    /// each for its own kind of account; `None` for any other path.
    fn installations(&self, method: &Method, path: &str) -> Option<Answered> {
        let shown = |login: &String| Some(json!({"id": INSTALLATION, "app_id": APP_ID, "account": self.accounts.get(login)?}));
        if *method != Method::GET {
            return None;
        }
        if let Some(query) = path.strip_prefix("/app/installations?") {
            let (size, page) = per_page_and_page(query)?;
            let skip = page.saturating_sub(1).saturating_mul(size);
            return Some(ok(&self.installed.iter().filter_map(shown).skip(skip).take(size).collect()));
        }
        let (kind, rest) =
            path.strip_prefix("/orgs/").map(|r| ("Organization", r)).or(path.strip_prefix("/users/").map(|r| ("User", r)))?;
        let login = rest.strip_suffix("/installation")?.to_ascii_lowercase();
        let found = self.installed.iter().find(|l| **l == login).and_then(shown).filter(|i| i["account"]["type"] == kind);
        Some(found.map_or_else(|| refused(StatusCode::NOT_FOUND), |i| ok(&i)))
    }

    /// `GET /orgs/{org}/memberships/{username}`: only a token with the members permission may ask; the names
    /// are compared without regard to letter case, as GitHub does.
    fn membership(&mut self, rest: &str, bearer: &str) -> Answered {
        let Some((org, user)) = rest.split_once("/memberships/") else { return refused(StatusCode::NOT_FOUND) };
        self.memberships_asked.push(format!("{org}/{user}"));
        if !self.members_tokens.iter().any(|t| t == bearer) {
            return refused(StatusCode::FORBIDDEN);
        }
        let shown = match self.membership_trouble {
            Some(MembershipTrouble::Forbidden) => return refused(StatusCode::FORBIDDEN),
            Some(MembershipTrouble::Unreadable) => return ok(&json!("a membership")),
            Some(MembershipTrouble::Another) => "someone-else".to_owned(),
            Some(MembershipTrouble::OtherCase) => user.to_ascii_uppercase(),
            None => user.to_owned(),
        };
        match self.members.get(&(org.to_ascii_lowercase(), user.to_ascii_lowercase())) {
            Some((role, state)) => ok(&json!({
                "role": role,
                "state": state,
                "user": {"login": shown},
                "organization": {"login": org},
            })),
            None => refused(StatusCode::NOT_FOUND),
        }
    }

    fn token(&mut self, body: &Value) -> Answered {
        // The pull requests' tokens, or the bisect's, which alone may write to Actions.
        let asked = |permissions: &[(&str, &str)]| body["permissions"] == json!(permissions.iter().copied().collect::<BTreeMap<_, _>>());
        let name = REPOSITORY.split_once('/').map(|(_, name)| name);
        let actions = asked(crate::bisect::PERMISSIONS);
        let issues = asked(crate::red_main::PERMISSIONS);
        // The members token: that permission alone, no repository. An installation that hasn't accepted it
        // refuses it, as it refuses every token that asks for more than it has.
        let reads_issues = asked(crate::pulls::ISSUE_PERMISSIONS);
        if (reads_issues || issues) && self.issues_refused {
            return refused(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let members = asked(crate::api::Github::MEMBERS) && body.get("repositories").is_none();
        if members && self.members_refused {
            return refused(StatusCode::UNPROCESSABLE_ENTITY);
        }
        // The token that reads accounts: metadata alone, no repository.
        let metadata = asked(crate::api::METADATA) && body.get("repositories").is_none();
        if !members
            && !metadata
            && (body["repositories"] != json!([name])
                || !(asked(PERMISSIONS) || asked(READ_PERMISSIONS) || actions || issues || reads_issues))
        {
            return refused(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let token = format!("ghs_FakeInstallationToken{:04}", self.tokens.len());
        self.tokens.push(token.clone());
        if members {
            self.members_tokens.push(token.clone());
        }
        if actions {
            self.actions_tokens.push(token.clone());
        }
        if issues {
            self.issues_tokens.push(token.clone());
        }
        if reads_issues {
            self.issue_readers.push(token.clone());
        }
        if matches!(self.trouble.front(), Some(Trouble::TokenAsText)) {
            self.trouble.pop_front();
            return ok(&json!(token));
        }
        ok(&json!({"token": token, "expires_at": "2099-01-01T00:00:00Z"}))
    }

    /// `GET /pulls/{number}`: the pull request as GitHub shows it, including its (possibly stale) base.
    fn pull_answer(&self, number: &str) -> Answered {
        let missing = || refused(StatusCode::NOT_FOUND);
        let Some(pull) = number.parse().ok().and_then(|n: u64| self.pulls.get(&n)) else { return missing() };
        let state = if pull.open { "open" } else { "closed" };
        let repo = json!({"default_branch": DEFAULT_BRANCH, "full_name": REPOSITORY, "id": REPOSITORY_ID});
        let base = json!({"ref": pull.target, "sha": pull.base, "repo": repo});
        let from = if pull.fork { "someone/repo" } else { REPOSITORY };
        let branch = pull.branch.clone().unwrap_or_else(|| format!("pr-{number}"));
        let head = json!({"ref": branch, "sha": pull.head, "repo": {"full_name": from}});
        let labels: Vec<Value> = pull.labels.iter().map(|name| json!({"name": name})).collect();
        let (merge, mergeable) = match &pull.merge {
            Merge::Pending => (Value::Null, Value::Null),
            Merge::Conflict => (Value::Null, json!(false)),
            Merge::Made(merge) => (json!(merge), json!(true)),
        };
        let mut answer = json!({
            "state": state,
            "head": head,
            "base": base,
            "merge_commit_sha": merge,
            "mergeable": mergeable,
            "mergeable_state": match &pull.merge {
                Merge::Conflict => "dirty",
                _ if pull.target == DEFAULT_BRANCH && number.parse().is_ok_and(|n| self.blocked.contains(&n)) => "blocked",
                _ => "clean",
            },
            "labels": labels,
        });
        self.describe(number.parse().unwrap_or_default(), &mut answer);
        ok(&answer)
    }

    /// The fields of a pull request that the app shows, with what [`FakeGithub::about`] said in place of them.
    fn describe(&self, number: u64, pull: &mut Value) {
        let shown = json!({
            "number": number,
            "title": format!("pull {number}"),
            "body": null,
            "user": {"login": "octocat", "type": "User"},
            "draft": false,
            "created_at": "2026-12-01T00:00:00Z",
            "updated_at": "2026-12-02T00:00:00Z",
            "merged_at": null,
            "closed_at": null,
            "commits": 1,
            "changed_files": 2,
            "additions": 3,
            "deletions": 4,
            "comments": 0,
            "review_comments": 0,
        });
        for fields in [Some(&shown), self.about.get(&number)].into_iter().flatten() {
            for (name, value) in fields.as_object().into_iter().flatten() {
                pull[name] = value.clone();
            }
        }
    }

    /// `/pulls?state=…`: a page of the open or the closed pull requests, newest first.
    fn list(&self, open: bool, per_page: usize, page: usize) -> Answered {
        let listed = self.pulls.iter().rev().filter(|(_, pull)| pull.open == open);
        let listed: Vec<Value> = listed
            .skip(page.saturating_sub(1).saturating_mul(per_page))
            .take(per_page)
            .map(|(number, pull)| {
                let from = if pull.fork { "someone/repo" } else { REPOSITORY };
                let branch = pull.branch.clone().unwrap_or_else(|| format!("pr-{number}"));
                let mut row = json!({
                    "state": if pull.open { "open" } else { "closed" },
                    "head": {"ref": branch, "sha": pull.head, "repo": {"full_name": from}},
                    "base": {"ref": pull.target, "sha": pull.base, "repo": {"full_name": REPOSITORY}},
                });
                self.describe(*number, &mut row);
                row
            })
            .collect();
        ok(&json!(listed))
    }

    /// `/commits/{sha}/check-runs?filter=latest` of every App, a page of them.
    fn all_checks(&self, at: &str, per_page: usize, page: usize) -> Answered {
        let mut own: Vec<Value> = Vec::new();
        for (number, check) in self.checks.iter().enumerate().rev().filter(|(_, c)| c["head_sha"] == at) {
            if own.iter().all(|c| c["name"] != check["name"]) {
                let mut check = check.clone();
                check["id"] = json!(number.saturating_add(1));
                check["app"] = json!({"id": APP_ID, "name": APP_SLUG});
                own.push(check);
            }
        }
        own.extend(self.others.iter().filter(|c| c["head_sha"] == at).cloned());
        let total = own.len();
        let runs: Vec<Value> = own.into_iter().skip(page.saturating_sub(1).saturating_mul(per_page)).take(per_page).collect();
        ok(&json!({"total_count": total, "check_runs": runs}))
    }

    /// `/pulls/<n>/files`, `/reviews`, `/comments` and `/issues/<n>/comments` of a pull request, a page of them;
    /// first, what [`FakeGithub::says`] said.
    fn pull_list(&self, path: &str) -> Option<Answered> {
        if let Some(answer) = self.says.get(path) {
            return Some(ok(answer));
        }
        let (path, query) = path.split_once('?')?;
        let (number, list) = if let Some(rest) = path.strip_prefix("/pulls/") {
            let (number, list) = rest.split_once('/')?;
            (number, ["files", "reviews", "comments"].into_iter().find(|l| *l == list)?)
        } else {
            (path.strip_prefix("/issues/")?.strip_suffix("/comments")?, "issue")
        };
        let number: u64 = number.parse().ok()?;
        self.pulls.get(&number)?;
        let (per_page, page) = per_page_and_page(query)?;
        let listed = self.listed.get(&(number, list)).map_or(&[][..], Vec::as_slice);
        let listed: Vec<&Value> = listed.iter().skip(page.saturating_sub(1).saturating_mul(per_page)).take(per_page).collect();
        Some(ok(&json!(listed)))
    }

    /// `/pulls/<number>`, or the open pull requests from a branch, `owner:branch` percent-encoded, as GitHub lists them.
    fn pulls(&self, rest: &str) -> Answered {
        if let Some(number) = rest.strip_prefix('/') {
            return self.pull_answer(number);
        }
        if let Some((state, query)) = rest.strip_prefix("?state=").and_then(|q| q.split_once("&sort=created&direction=desc&"))
            && let Some((per_page, page)) = per_page_and_page(query)
        {
            return self.list(state == "open", per_page, page);
        }
        if let Some(base) = rest.strip_prefix("?state=open&base=").and_then(|q| q.strip_suffix("&per_page=100")) {
            let base = decoded(base);
            return self.open_pulls(|_, p| p.target == base);
        }
        let Some(head) = rest.strip_prefix("?state=open&head=").and_then(|q| q.strip_suffix("&per_page=10")) else {
            return refused(StatusCode::NOT_FOUND);
        };
        let owner = REPOSITORY.split('/').next().unwrap_or_default();
        let branch = decoded(head).split_once(':').filter(|(of, _)| *of == owner).map_or_else(String::new, |(_, b)| b.to_owned());
        self.open_pulls(|n, p| p.branch.clone().unwrap_or_else(|| format!("pr-{n}")) == branch)
    }

    fn open_pulls(&self, which: impl Fn(u64, &Pull) -> bool) -> Answered {
        let listed = self.pulls.iter().filter(|(n, p)| p.open && which(**n, p)).map(|(n, p)| {
            let from = if p.fork { "someone/repo" } else { REPOSITORY };
            let branch = p.branch.clone().unwrap_or_else(|| format!("pr-{n}"));
            json!({"number": n, "head": {"ref": branch, "sha": p.head, "repo": {"full_name": from}}, "base": {"ref": p.target}})
        });
        ok(&listed.collect())
    }

    /// What a stack's layers are judged by: the default branch's rules, and a commit's suites and statuses.
    fn judging(&self, path: &str) -> Option<Answered> {
        if let Some(branch) = path.strip_prefix("/rules/branches/").and_then(|p| p.strip_suffix("?per_page=100")) {
            let checks: Vec<Value> = self.required.iter().map(|(name, app)| json!({"context": name, "integration_id": app})).collect();
            let rule = json!({"type": "required_status_checks", "parameters": {"required_status_checks": checks}});
            let reviews = json!({"type": "pull_request", "parameters": {"required_approving_review_count": self.approvals}});
            let rules = if decoded(branch) == DEFAULT_BRANCH { vec![rule, reviews] } else { Vec::new() };
            return Some(ok(&json!(rules)));
        }
        let (at, list) = path.strip_prefix("/commits/")?.strip_suffix("?per_page=100")?.split_once('/')?;
        let (name, all) = match list {
            "check-suites" => ("check_suites", &self.suites),
            "status" => ("statuses", &self.statuses),
            _ => return None,
        };
        let listed: Vec<&Value> = all.iter().filter(|one| one["head_sha"] == at).collect();
        Some(ok(&json!({"total_count": listed.len(), name: listed})))
    }

    /// `/contents/<file>?ref=<at>`: a file's bytes, for who asks for them raw.
    fn contents(&mut self, file: &str, at: &str, headers: &HeaderMap) -> Answered {
        let file = decoded(file);
        if file == "Cargo.lock" {
            self.files_read.push(at.to_owned());
        }
        self.reads.push(format!("{file}@{at}"));
        let raw = headers.get(header::ACCEPT).is_some_and(|v| v == "application/vnd.github.raw+json");
        let bytes = self.files.get(&(at.to_owned(), file)).filter(|_| raw);
        bytes.map_or_else(|| refused(StatusCode::NOT_FOUND), |bytes| (StatusCode::OK, HeaderMap::new(), bytes.clone()))
    }

    /// `GET /collaborators/{login}/permission`: the login's account and its role in the repository.
    fn role_answer(&self, path: &str) -> Option<Answered> {
        let login = path.strip_prefix("/collaborators/")?.strip_suffix("/permission")?.to_ascii_lowercase();
        Some(match (self.accounts.get(&login), self.roles.get(&login)) {
            (Some(account), Some(role)) => ok(&json!({"role_name": role, "user": account})),
            _ => refused(StatusCode::NOT_FOUND),
        })
    }

    fn repository(&mut self, method: &Method, path: &str, headers: &HeaderMap, body: Value) -> Answered {
        let missing = || refused(StatusCode::NOT_FOUND);
        if *method == Method::GET
            && let Some(listed) = self.pull_list(path).or_else(|| self.judging(path)).or_else(|| self.role_answer(path))
        {
            return listed;
        }
        if *method == Method::GET && path.is_empty() {
            return ok(&json!({"default_branch": DEFAULT_BRANCH, "id": REPOSITORY_ID}));
        }
        if *method == Method::POST && path == "/check-runs" {
            // GitHub refuses a check whose summary or text is over 65,535 bytes, as it does a title over 255.
            let too_long = |field: &str| body["output"][field].as_str().is_some_and(|text| text.len() > crate::summary::MAX);
            if too_long("summary") || too_long("text") {
                return refused(StatusCode::UNPROCESSABLE_ENTITY);
            }
            if matches!(self.trouble.front(), Some(Trouble::Overtaken(_)))
                && let Some(Trouble::Overtaken(first)) = self.trouble.pop_front()
            {
                self.checks.push(first);
            }
            self.checks.push(body);
            return (StatusCode::CREATED, HeaderMap::new(), b"{}".to_vec());
        }
        if let Some(rest) = path.strip_prefix("/pulls") {
            return self.pulls(rest);
        }
        if *method == Method::GET
            && let Some(branch) = path.strip_prefix("/branches/")
        {
            let branch = decoded(branch);
            return self.branches.get(&branch).map_or_else(missing, |sha| ok(&json!({"commit": {"sha": sha}})));
        }
        if let Some(answered) = self.git_object(path) {
            return answered;
        }
        if let Some(id) = path.strip_prefix("/git/blobs/") {
            self.reads.push(format!("blob@{id}"));
            let found = self.files.values().find(|bytes| blob_id(bytes) == id);
            return found.map_or_else(missing, |bytes| (StatusCode::OK, HeaderMap::new(), bytes.clone()));
        }
        if let Some(tree) = path.strip_prefix("/git/trees/").and_then(|p| p.strip_suffix("?recursive=1")) {
            self.reads.push(format!("tree@{tree}"));
            // A commit that has the tree of another lists its files.
            let held = self.trees.get(tree).map_or(tree, String::as_str);
            let mut entries: Vec<(&String, &Vec<u8>)> =
                self.files.iter().filter(|((at, _), _)| at == held).map(|((_, file), bytes)| (file, bytes)).collect();
            entries.sort();
            // The blob id is a digest of the contents, as Git's is: the same contents, the same id.
            let listed: Vec<Value> = entries
                .iter()
                .map(|(file, bytes)| {
                    let link = self.links.contains(&(held.to_owned(), (*file).clone()));
                    json!({"path": *file, "type": "blob", "mode": if link { "120000" } else { "100644" }, "sha": blob_id(bytes)})
                })
                .collect();
            return ok(&json!({"sha": tree, "tree": listed, "truncated": self.truncated}));
        }
        if let Some((range, query)) = path.strip_prefix("/compare/").and_then(|p| p.split_once('?')) {
            self.reads.push(format!("compare {range}"));
            if query == "per_page=1&page=2" {
                return self.compared_alone(range);
            }
            let page: usize = query.split('&').find_map(|part| part.strip_prefix("page=")).and_then(|n| n.parse().ok()).unwrap_or(1);
            // A compare of the target's newest commit with GitHub's merge of the pull request into it, or
            // of two commits on main's line.
            let pull = self.pulls.values().find(|p| matches!(&p.merge, Merge::Made(merge) if range == format!("{}...{merge}", p.base)));
            let Some(pull) = pull else { return self.line(range, page).map_or_else(missing, |answer| ok(&answer)) };
            // As GitHub: the files are on the first page only, and at most 300 of them.
            let files: Vec<Value> = pull
                .changed
                .iter()
                .take(if page == 1 { 300 } else { 0 })
                .map(|(name, previous)| match previous {
                    Some(previous) => json!({"filename": name, "previous_filename": previous, "status": "renamed"}),
                    None => json!({"filename": name, "status": "modified"}),
                })
                .collect();
            return ok(&json!({"files": files}));
        }
        if let Some((file, at)) = path.strip_prefix("/contents/").and_then(|p| p.split_once("?ref=")) {
            return self.contents(file, at, headers);
        }
        if let Some(actions) = path.strip_prefix("/actions/") {
            return self.actions(method, actions, headers, &body);
        }
        if let Some(rest) = path.strip_prefix("/milestones").filter(|_| *method == Method::GET) {
            return self.milestones(rest, headers);
        }
        if let Some(issues) = path.strip_prefix("/issues") {
            return self.issues(method, issues, headers, &body);
        }
        if path == "/labels" && *method == Method::POST {
            return self.label(headers, &body);
        }
        if let Some(at) = path.strip_prefix("/commits/").and_then(|p| p.strip_suffix("/pulls?per_page=10")) {
            let open = self.pulls.iter().filter(|(_, p)| p.open && p.head == at);
            let open = open.map(|(n, p)| json!({"number": n, "state": "open", "head": {"sha": p.head}, "merged_at": null}));
            let merged: Vec<Value> = self.merged.get(at).into_iter().map(|n| json!({"number": n, "html_url": format!("https://github.com/{REPOSITORY}/pull/{n}"), "state": "closed", "head": {"sha": ""}, "merged_at": "2026-12-01T00:00:00Z"})).collect();
            return ok(&json!(open.chain(merged).collect::<Vec<_>>()));
        }
        if let Some((at, query)) = path.strip_prefix("/commits/").and_then(|p| p.split_once("/check-runs?filter=latest&"))
            && let Some((per_page, page)) = per_page_and_page(query)
        {
            return self.all_checks(at, per_page, page);
        }
        if path.contains("/check-runs?app_id=") {
            self.checks_listed = self.checks_listed.saturating_add(1);
        }
        self.check_runs(path)
    }

    /// `/git/ref/tags/{tag}` and `/git/commits/{sha}`.
    fn git_object(&self, path: &str) -> Option<Answered> {
        let missing = || refused(StatusCode::NOT_FOUND);
        if let Some(tag) = path.strip_prefix("/git/ref/tags/") {
            let tag = decoded(tag);
            return Some(if self.tags.contains(&tag) { ok(&json!({"ref": format!("refs/tags/{tag}")})) } else { missing() });
        }
        let at = path.strip_prefix("/git/commits/")?;
        Some(self.parents.get(at).map_or_else(missing, |parents| {
            let parents: Vec<Value> = parents.iter().map(|sha| json!({"sha": sha})).collect();
            let tree = self.trees.get(at).map_or(at, String::as_str);
            ok(&json!({"sha": at, "parents": parents, "tree": {"sha": tree}}))
        }))
    }

    /// `/commits/{sha}/check-runs`: the App's checks on a commit, newest first.
    fn check_runs(&self, path: &str) -> Answered {
        let listed = path.strip_prefix("/commits/").and_then(|p| p.strip_suffix("&per_page=100"));
        let listed = listed.and_then(|p| p.split_once(&format!("/check-runs?app_id={APP_ID}&filter=")));
        // `latest` is the latest check of each name.
        let Some((at, latest)) =
            listed.and_then(|(at, filter)| Some((at, *[("latest", true), ("all", false)].iter().find(|f| f.0 == filter)?)))
        else {
            return refused(StatusCode::NOT_FOUND);
        };
        let mut names = Vec::new();
        let mut newest = |c: &&Value| {
            !latest.1
                || (!names.contains(&c["name"]) && {
                    names.push(c["name"].clone());
                    true
                })
        };
        let runs = self.checks.iter().enumerate().rev().filter(|(_, c)| c["head_sha"] == at).filter(|(_, c)| newest(c)).take(100);
        // Each check's number is its place among all that were posted, from 1.
        let runs: Vec<Value> = runs
            .map(|(at, check)| {
                let mut check = check.clone();
                check["id"] = json!(at.saturating_add(1));
                check
            })
            .collect();
        ok(&json!({"total_count": runs.len(), "check_runs": runs}))
    }
}

impl State {
    /// `/actions/…`: a run's jobs, 100 to a page, and starting a workflow, which only a token that may
    /// write to Actions can.
    fn actions(&mut self, method: &Method, path: &str, headers: &HeaderMap, body: &Value) -> Answered {
        if let Some((run, page)) = path.strip_prefix("runs/").and_then(|p| p.split_once("/jobs?filter=latest&per_page=100&page=")) {
            let page: Option<usize> = page.parse().ok();
            let jobs = run.parse().ok().and_then(|run: u64| self.jobs.get(&run)).zip(page);
            return jobs.map_or_else(
                || refused(StatusCode::NOT_FOUND),
                |(jobs, page)| {
                    let first = page.saturating_sub(1).saturating_mul(100);
                    let listed = jobs.iter().enumerate().skip(first).take(100);
                    let page = |i: usize| format!("https://github.com/{REPOSITORY}/actions/runs/{run}/job/{i}");
                    let listed: Vec<Value> = listed
                        .map(|(i, (name, conclusion))| {
                            let id = job_id(run.parse().unwrap_or_default(), u64::try_from(i).unwrap_or(u64::MAX));
                            json!({"id": id, "name": name, "conclusion": conclusion, "html_url": page(i)})
                        })
                        .collect();
                    ok(&json!({"total_count": jobs.len(), "jobs": listed}))
                },
            );
        }
        if let Some(id) = path.strip_prefix("jobs/").and_then(|p| p.strip_suffix("/logs")) {
            if !id.parse().is_ok_and(|id: u64| self.job_logs.contains_key(&id)) {
                return refused(StatusCode::NOT_FOUND);
            }
            let to = HeaderValue::from_str(&format!("{STORED_LOGS}{id}")).expect("a header");
            return (StatusCode::FOUND, HeaderMap::from_iter([(header::LOCATION, to)]), Vec::new());
        }
        if let Some(query) = path.strip_prefix("workflows/ci.yml/runs?") {
            let actor = APP_LOGIN.replace('[', "%5B").replace(']', "%5D");
            if query != format!("event=workflow_dispatch&actor={actor}&per_page=100") {
                return refused(StatusCode::NOT_FOUND);
            }
            let newest: Vec<&Value> = self.tests.iter().rev().filter(|run| run["actor"]["login"] == APP_LOGIN).take(100).collect();
            return ok(&json!({"total_count": newest.len(), "workflow_runs": newest}));
        }
        if let Some(run) = path.strip_prefix("runs/").and_then(|run| run.parse::<u64>().ok())
            && let Some(test) = self.tests.iter().find(|test| test["id"] == run)
        {
            return ok(test);
        }
        if let Some(run) = path.strip_prefix("runs/").and_then(|run| run.parse::<u64>().ok())
            && let Some(reads) = self.dispatched_reads.get_mut(&run)
        {
            // In progress for one read, then ended.
            *reads = reads.saturating_add(1);
            let ended = if self.dispatched_conclusion.is_empty() { "success" } else { self.dispatched_conclusion.as_str() };
            let (status, conclusion) = if *reads < 2 { ("in_progress", Value::Null) } else { ("completed", json!(ended)) };
            return ok(&json!({"id": run, "status": status, "conclusion": conclusion}));
        }
        if let Some(run) = path.strip_prefix("runs/").and_then(|run| run.parse::<u64>().ok()).filter(|run| self.jobs.contains_key(run)) {
            return ok(&json!({"id": run, "html_url": format!("https://github.com/{REPOSITORY}/actions/runs/{run}")}));
        }
        let Some(workflow) =
            path.strip_prefix("workflows/").and_then(|p| p.strip_suffix("/dispatches")).filter(|_| *method == Method::POST)
        else {
            return refused(StatusCode::NOT_FOUND);
        };
        let bearer = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
        if !bearer.is_some_and(|bearer| self.actions_tokens.iter().any(|token| token == bearer)) {
            return refused(StatusCode::FORBIDDEN);
        }
        self.dispatches.push(json!({"workflow": decoded(workflow), "ref": body["ref"], "inputs": body["inputs"]}));
        if body["inputs"].get("bisect").is_some() {
            self.started_test(APP_LOGIN, &body["inputs"]);
        }
        if body["return_run_details"] == json!(true) {
            let run = DISPATCHED_RUNS.saturating_add(u64::try_from(self.dispatched_reads.len()).unwrap_or(u64::MAX));
            self.dispatched_reads.insert(run, 0);
            let page = format!("https://github.com/{REPOSITORY}/actions/runs/{run}");
            return ok(
                &json!({"workflow_run_id": run, "run_url": format!("https://api.github.com/repos/{REPOSITORY}/actions/runs/{run}"), "html_url": page}),
            );
        }
        (StatusCode::NO_CONTENT, HeaderMap::new(), Vec::new())
    }

    /// A run of `ci.yml` named as its `run-name` names one with these inputs.
    fn started_test(&mut self, login: &str, inputs: &Value) {
        let run = TESTS.saturating_add(u64::try_from(self.tests.len()).unwrap_or(u64::MAX));
        let text = |name: &str| inputs[name].as_str().unwrap_or_default().to_owned();
        self.tests.push(json!({
            "id": run,
            "event": "workflow_dispatch",
            "display_title": format!("mek bisect {}: {} at {}", text("bisect"), text("job"), text("ref")),
            "html_url": format!("https://github.com/{REPOSITORY}/actions/runs/{run}"),
            "conclusion": null,
            "actor": {"login": login},
        }));
    }

    fn open_issue(&mut self, title: &str, body: &str, by: Author, labels: Vec<String>) -> u64 {
        self.issues.push(Issue { title: title.to_owned(), body: body.to_owned(), by, labels, closed: false, comments: Vec::new() });
        FIRST_ISSUE.saturating_add(u64::try_from(self.issues.len()).unwrap_or(u64::MAX)).saturating_sub(1)
    }

    fn issue(&mut self, number: u64) -> Option<&mut Issue> {
        let at = usize::try_from(number.checked_sub(FIRST_ISSUE)?).ok()?;
        self.issues.get_mut(at)
    }

    fn may_write_issues(&self, headers: &HeaderMap) -> bool {
        let bearer = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
        bearer.is_some_and(|bearer| self.issues_tokens.iter().any(|token| token == bearer))
    }

    fn may_read_issues(&self, headers: &HeaderMap) -> bool {
        let bearer = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
        bearer.is_some_and(|bearer| self.issue_readers.iter().any(|token| token == bearer))
    }

    /// `/milestones?state=&sort=completeness&direction=asc`, a page of them, and `/milestones/<n>`.
    fn milestones(&self, path: &str, headers: &HeaderMap) -> Answered {
        if !self.may_read_issues(headers) {
            return refused(StatusCode::FORBIDDEN);
        }
        if let Some(number) = path.strip_prefix('/') {
            let found = number.parse().ok().and_then(|n: u64| self.milestones.get(&n));
            return found.map_or_else(|| refused(StatusCode::NOT_FOUND), ok);
        }
        let query: BTreeMap<&str, &str> = path.trim_start_matches('?').split('&').filter_map(|part| part.split_once('=')).collect();
        let number = |name: &str| query.get(name).and_then(|n| n.parse::<usize>().ok());
        let (Some(per_page), Some(page), Some(state)) = (number("per_page"), number("page"), query.get("state")) else {
            return refused(StatusCode::UNPROCESSABLE_ENTITY);
        };
        if query.get("sort") != Some(&"completeness") || query.get("direction") != Some(&"asc") {
            return refused(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let count = |m: &Value, name: &str| m[name].as_u64().unwrap_or(0);
        let done = |m: &Value| {
            let (open, closed) = (count(m, "open_issues"), count(m, "closed_issues"));
            closed.saturating_mul(1000).checked_div(open.saturating_add(closed)).unwrap_or(0)
        };
        let mut listed: Vec<&Value> = self.milestones.values().filter(|m| m["state"] == *state).collect();
        listed.sort_by_key(|m| done(m));
        let listed: Vec<&Value> = listed.into_iter().skip(page.saturating_sub(1).saturating_mul(per_page)).take(per_page).collect();
        ok(&json!(listed))
    }

    /// `/issues?milestone=<n>&state=`: a milestone's issues, newest first, pull requests among them.
    fn issues_of(&self, query: &BTreeMap<&str, String>, headers: &HeaderMap, per_page: usize, page: usize) -> Answered {
        if !self.may_read_issues(headers) {
            return refused(StatusCode::FORBIDDEN);
        }
        let of = query.get("milestone").and_then(|n| n.parse::<u64>().ok());
        let state = query.get("state").map(String::as_str);
        let wanted = |issue: &&Value| of.is_some() && issue["milestone"]["number"].as_u64() == of && issue["state"].as_str() == state;
        let listed = self.listed_issues.values().rev().filter(wanted);
        let listed: Vec<&Value> = listed.skip(page.saturating_sub(1).saturating_mul(per_page)).take(per_page).collect();
        ok(&json!(listed))
    }

    /// `POST /labels`: 422 for a label the repository has, as on GitHub.
    fn label(&mut self, headers: &HeaderMap, body: &Value) -> Answered {
        if !self.may_write_issues(headers) {
            return refused(StatusCode::FORBIDDEN);
        }
        let name = body["name"].as_str().unwrap_or_default().to_owned();
        if name.is_empty() || self.labels.contains(&name) {
            return refused(StatusCode::UNPROCESSABLE_ENTITY);
        }
        self.labels.push(name);
        (StatusCode::CREATED, HeaderMap::new(), b"{}".to_vec())
    }

    /// `/issues?state=all&sort=updated&direction=asc`: what changed at `since` or later, oldest change first.
    fn changed_issues(&self, query: &BTreeMap<&str, String>, headers: &HeaderMap, per_page: usize, page: usize) -> Answered {
        if !self.may_read_issues(headers) {
            return refused(StatusCode::FORBIDDEN);
        }
        let is = |name: &str, value: &str| query.get(name).map(String::as_str) == Some(value);
        if !is("state", "all") || !is("direction", "asc") {
            return refused(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let at = |issue: &Value| issue["updated_at"].as_str().and_then(crate::time::rfc3339_ms);
        let since = query.get("since").and_then(|text| crate::time::rfc3339_ms(text));
        let mut changed: Vec<&Value> = self.listed_issues.values().filter(|issue| since.is_none() || at(issue) >= since).collect();
        changed.sort_by_key(|issue| at(issue));
        let listed: Vec<&Value> = changed.into_iter().skip(page.saturating_sub(1).saturating_mul(per_page)).take(per_page).collect();
        ok(&json!(listed))
    }

    /// `/issues…`: the issues, newest first, `per_page` to a page, filtered by `labels` and `creator`
    /// as on GitHub; opening one (only with labels the repository has), editing its body and commenting,
    /// which only a token that may write to Issues can. What the App wrote says so in
    /// `performed_via_github_app` and `user`, as on GitHub.
    fn issues(&mut self, method: &Method, path: &str, headers: &HeaderMap, body: &Value) -> Answered {
        if *method == Method::GET {
            let Some(query) = path.strip_prefix('?') else { return refused(StatusCode::NOT_FOUND) };
            let query: BTreeMap<&str, String> =
                query.split('&').filter_map(|part| part.split_once('=')).map(|(k, v)| (k, decoded(v))).collect();
            let number = |name: &str| query.get(name).and_then(|n| n.parse::<usize>().ok());
            let (Some(per_page), Some(page)) = (number("per_page").filter(|n| (1..=100).contains(n)), number("page")) else {
                return refused(StatusCode::UNPROCESSABLE_ENTITY);
            };
            if query.get("sort").map(String::as_str) == Some("updated") {
                return self.changed_issues(&query, headers, per_page, page);
            }
            if query.contains_key("milestone") {
                return self.issues_of(&query, headers, per_page, page);
            }
            let state = query.get("state").map_or("open", String::as_str);
            if !["open", "closed", "all"].contains(&state) {
                return refused(StatusCode::UNPROCESSABLE_ENTITY);
            }
            let wanted = |issue: &Issue| {
                if state != "all" && issue.closed != (state == "closed") {
                    return false;
                }
                let labeled =
                    query.get("labels").is_none_or(|labels| labels.split(',').all(|label| issue.labels.iter().any(|l| l == label)));
                let creator = issue.by.json().0["login"].as_str().unwrap_or_default().to_owned();
                labeled && query.get("creator").is_none_or(|wanted| *wanted == creator)
            };
            let numbers: Vec<(u64, &Issue)> = (FIRST_ISSUE..).zip(&self.issues).filter(|(_, issue)| wanted(issue)).collect();
            let numbers = numbers.into_iter().rev().skip(page.saturating_sub(1).saturating_mul(per_page)).take(per_page);
            let listed: Vec<Value> = numbers
                .map(|(number, issue)| {
                    let (user, app) = issue.by.json();
                    let labels: Vec<Value> = issue.labels.iter().map(|name| json!({"name": name})).collect();
                    json!({"number": number, "body": issue.body, "user": user, "labels": labels, "performed_via_github_app": app})
                })
                .collect();
            return ok(&json!(listed));
        }
        if !self.may_write_issues(headers) {
            return refused(StatusCode::FORBIDDEN);
        }
        let text = |field: &str| body[field].as_str().unwrap_or_default().to_owned();
        if path.is_empty() && *method == Method::POST {
            let labels: Vec<String> =
                body["labels"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
            if !labels.iter().all(|label| self.labels.contains(label)) {
                return refused(StatusCode::UNPROCESSABLE_ENTITY);
            }
            let number = self.open_issue(&text("title"), &text("body"), Author::App, labels);
            return (StatusCode::CREATED, HeaderMap::new(), json!({"number": number}).to_string().into_bytes());
        }
        let new_body = text("body");
        let Some(rest) = path.strip_prefix('/') else { return refused(StatusCode::NOT_FOUND) };
        if *method == Method::PATCH {
            return match rest.parse().ok().and_then(|n| self.issue(n)) {
                Some(issue) => {
                    issue.body = new_body;
                    ok(&json!({}))
                }
                None => refused(StatusCode::NOT_FOUND),
            };
        }
        let commented = rest.strip_suffix("/comments").and_then(|n| n.parse().ok()).filter(|_| *method == Method::POST);
        match commented.and_then(|n| self.issue(n)) {
            Some(issue) => {
                issue.comments.push((new_body, Author::App));
                (StatusCode::CREATED, HeaderMap::new(), b"{}".to_vec())
            }
            None => refused(StatusCode::NOT_FOUND),
        }
    }

    /// A compare of `base...head` on main's line ([`FakeGithub::main_line`]): the commits after `base`
    /// through `head`, oldest first, 100 to a page. `None` when `base` isn't on `head`'s line.
    /// A compare's second page of one: a pull request's merge base, or two commits of a branch's status.
    fn compared_alone(&self, range: &str) -> Answered {
        if let Some(p) = self.pulls.values().find(|p| range == format!("{}...{}", p.base, p.head)) {
            return ok(&json!({"merge_base_commit": {"sha": p.merge_base}}));
        }
        self.on_line(range).map_or_else(|| refused(StatusCode::NOT_FOUND), |status| ok(&json!({"status": status})))
    }

    /// A compare's status for two commits of a branch: whether the second is the first or after it on its line.
    fn on_line(&self, range: &str) -> Option<&'static str> {
        let (older, newer) = range.split_once("...")?;
        Some(if older == newer {
            "identical"
        } else if self.line(range, 1).is_some() {
            "ahead"
        } else {
            "diverged"
        })
    }

    fn line(&self, range: &str, page: usize) -> Option<Value> {
        let (base, head) = range.split_once("...")?;
        let mut commits = Vec::new();
        let mut at = head.to_owned();
        while at != base {
            let parents = self.parents.get(&at)?;
            let listed: Vec<Value> = parents.iter().map(|sha| json!({"sha": sha})).collect();
            commits.push(json!({"sha": at, "parents": listed}));
            at = parents.first()?.clone();
        }
        commits.reverse();
        let total = commits.len();
        let commits: Vec<Value> = commits.into_iter().skip(page.saturating_sub(1).saturating_mul(100)).take(100).collect();
        let files: Vec<Value> = self
            .compared
            .get(range)
            .into_iter()
            .flatten()
            .take(if page == 1 { 300 } else { 0 })
            .map(|name| json!({"filename": name, "status": "modified"}))
            .collect();
        Some(json!({"total_commits": total, "commits": commits, "files": files}))
    }
}

impl Http for FakeGithub {
    fn send<'a>(
        &'a self,
        method: Method,
        url: &'a str,
        headers: &'a [(HeaderName, HeaderValue)],
        body: Option<Bytes>,
    ) -> Pin<Box<dyn Future<Output = Result<Response, mek_client::Error>> + Send + 'a>> {
        let headers: HeaderMap = headers.iter().cloned().collect();
        let web = url.strip_prefix("https://github.com").filter(|path| path.starts_with("/login/"));
        let path = url.strip_prefix("https://api.github.com").or(web).unwrap_or_default();
        let answer = match url.strip_prefix(STORED_LOGS) {
            Some(id) => Some(self.stored_log(id, &headers)),
            None => self.answer(&method, path, &headers, &body.unwrap_or_default()),
        };
        Box::pin(std::future::ready(match answer {
            None => Err(mek_client::Error::Timeout(std::time::Duration::from_secs(20))),
            Some((_, _, body)) if body.len() > MAX_TREE => Err(mek_client::Error::TooLarge(MAX_TREE)),
            Some((status, headers, body)) => Ok(Response { status, version: http::Version::HTTP_11, headers, body: Bytes::from(body) }),
        }))
    }
}
