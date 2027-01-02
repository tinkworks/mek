//! github.com, GitHub with data residency and GitHub Enterprise Server: one API at three addresses.
//!
//! The token goes to the API's own origin and nowhere else. GitHub answers a request for a log with a
//! redirect to a storage host; mek follows it without the token.

use crate::backend::{Backend, BoxFut};
use crate::budget::Budget;
use crate::error::{Error, why_unreachable};
use crate::host::{Host, Repository};
use crate::model::{Check, Checks, Filter, Job, Layer, Quota, Run, Runs, Stack, State, Verdict};
use crate::text::Text;
use crate::token::Token;
use http::uri::{Authority, Scheme};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use mek_client::{ClientOptions, HttpClient, Response};
use mek_core::clock::{SharedClock, lock};
use mek_ux::landing::{self, Ready};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The longest answer of the API, and the longest log.
const MAX_ANSWER: usize = 16 << 20;
const MAX_LOG: usize = 64 << 20;

/// Kinds of rules about what has to pass that aren't a list of checks.
const NOT_JUDGED: &[&str] = &["code_scanning", "required_deployments", "workflows"];

const SECOND_LIMIT: &[u8] = b"secondary rate limit";

/// The most entries one request gets, and the most requests for one list.
const PAGE: usize = 100;
const MAX_PAGES: usize = 10;

const MAX_REDIRECTS: usize = 3;

/// The most pull requests in one stack.
const MAX_LAYERS: usize = 16;

/// How many logs are read at once. One of [`MAX_LOG`] needs some 200 MB until it is clean.
const LOGS_AT_ONCE: usize = 2;

/// A server with GitHub's API.
pub struct GitHub {
    host: String,
    api: String,
    origin: (Scheme, Authority),
    token: Token,
    /// For the API, and for where it sends mek: that has longer answers and never gets the token.
    http: HttpClient,
    elsewhere: HttpClient,
    clock: SharedClock,
    quota: Mutex<Option<Quota>>,
    /// The last run read, with its URL and `ETag`: asking again costs nothing if it hasn't changed.
    last_run: Mutex<Option<(String, HeaderValue, Run)>>,
    logs: tokio::sync::Semaphore,
    budget: Option<Arc<Budget>>,
}

impl GitHub {
    /// `host`, with its own `token`. `trust` says which certificates it may have.
    pub fn new(host: &Host, token: Token, trust: mek_tls::Trust, clock: SharedClock) -> Result<GitHub, Error> {
        GitHub::at(&host.to_string(), host.api(), token, trust, clock)
    }

    /// As [`GitHub::new`], with the API at another address, as the tests need for github.com.
    pub fn at(host: &str, api: String, token: Token, trust: mek_tls::Trust, clock: SharedClock) -> Result<GitHub, Error> {
        let failed = |why: String| Error::Unreachable { what: "connecting", host: host.to_owned(), why };
        let client = |max_body, seconds| {
            let tls = mek_tls::ClientOptions { trust: trust.clone(), ..Default::default() };
            HttpClient::new(ClientOptions { tls, timeout: Duration::from_secs(seconds), max_body: Some(max_body), ..Default::default() })
                .map_err(|e| failed(e.to_string()))
        };
        Ok(GitHub {
            origin: origin(&api).ok_or_else(|| failed("its address isn't a URL".to_owned()))?,
            http: client(MAX_ANSWER, 30)?,
            elsewhere: client(MAX_LOG, 120)?,
            host: host.to_owned(),
            api,
            token,
            clock,
            quota: Mutex::default(),
            last_run: Mutex::default(),
            logs: tokio::sync::Semaphore::new(LOGS_AT_ONCE),
            budget: None,
        })
    }

    /// Counts each request in `budget`.
    #[must_use]
    pub fn counted_in(self, budget: Option<Arc<Budget>>) -> GitHub {
        GitHub { budget, ..self }
    }

    fn spend(&self) {
        if let Some(budget) = &self.budget {
            budget.spend();
        }
    }

    /// Reads `path`, following redirects, and gives the answer if it is a good one.
    async fn get(&self, what: &'static str, path: &str, etag: Option<&HeaderValue>) -> Result<Response, Error> {
        let mut url = format!("{}{path}", self.api);
        for _ in 0..=MAX_REDIRECTS {
            let ours = origin(&url).is_some_and(|o| o == self.origin);
            let client = if ours { &self.http } else { &self.elsewhere };
            if ours {
                self.spend();
            }
            let answer = client.send(Method::GET, &url, &self.headers(ours, etag), None).await.map_err(|e| self.unreachable(what, &e))?;
            if ours && let Some(quota) = quota(&answer.headers) {
                *lock(&self.quota) = Some(quota);
            }
            if !answer.status.is_redirection() || answer.status == StatusCode::NOT_MODIFIED {
                return self.judge(what, ours, answer);
            }
            url = next(&url, &answer.headers).ok_or_else(|| Error::Answer { what, host: self.host.clone() })?;
        }
        Err(Error::Answer { what, host: self.host.clone() })
    }

    /// Asks for a change, once. It follows no redirect: `get` has no body to repeat and changes nothing
    /// when it is sent twice, this does.
    async fn post(&self, what: &'static str, path: &str) -> Result<(), Error> {
        let unsure = || Error::Unsure { what, host: self.host.clone() };
        let mut headers = self.headers(true, None);
        // hyper leaves it out, and a server may refuse a POST that doesn't say it is empty.
        headers.push((header::CONTENT_LENGTH, HeaderValue::from_static("0")));
        self.spend();
        let sent = self.http.send(Method::POST, &format!("{}{path}", self.api), &headers, None).await;
        let answer = sent.map_err(|_| unsure())?;
        if let Some(quota) = quota(&answer.headers) {
            *lock(&self.quota) = Some(quota);
        }
        match answer.status {
            s if s.is_server_error() => Err(unsure()),
            s if s.is_redirection() => Err(Error::Usage("the repository has another name now: use that one".to_owned())),
            StatusCode::CONFLICT => {
                Err(Error::WrongState { only: "a run as mek saw it a moment ago can do that", state: "has changed since" })
            }
            _ => self.judge(what, true, answer).map(drop),
        }
    }

    /// As [`GitHub::post`], with a JSON body and any method, and the answer: `what` names the change.
    async fn send(&self, what: &'static str, method: Method, path: &str, body: &serde_json::Value) -> Result<Response, Error> {
        let unsure = || Error::Unsure { what, host: self.host.clone() };
        let mut headers = self.headers(true, None);
        headers.push((header::CONTENT_TYPE, HeaderValue::from_static("application/json")));
        self.spend();
        let body = bytes::Bytes::from(body.to_string());
        let answer = self.http.send(method, &format!("{}{path}", self.api), &headers, Some(body)).await.map_err(|_| unsure())?;
        if let Some(quota) = quota(&answer.headers) {
            *lock(&self.quota) = Some(quota);
        }
        match answer.status {
            s if s.is_server_error() => Err(unsure()),
            s if s.is_redirection() => Err(Error::Usage("the repository has another name now: use that one".to_owned())),
            _ => self.judge(what, true, answer),
        }
    }

    /// `ours`: the request goes to the API's own origin. Only then does it carry the token.
    fn headers(&self, ours: bool, etag: Option<&HeaderValue>) -> Vec<(HeaderName, HeaderValue)> {
        let mut headers = vec![(header::USER_AGENT, HeaderValue::from_static("mek"))];
        if ours {
            headers.push((header::ACCEPT, HeaderValue::from_static("application/vnd.github+json")));
            headers.push((HeaderName::from_static("x-github-api-version"), HeaderValue::from_static("2022-11-28")));
            if let Ok(mut token) = HeaderValue::try_from(format!("Bearer {}", self.token.0)) {
                // Keeps it out of every `Debug`, so out of hyper's and h2's logs too.
                token.set_sensitive(true);
                headers.push((header::AUTHORIZATION, token));
            }
            headers.extend(etag.map(|etag| (header::IF_NONE_MATCH, etag.clone())));
        }
        headers
    }

    fn unreachable(&self, what: &'static str, error: &mek_client::Error) -> Error {
        if let mek_client::Error::TooLarge(bytes) = error {
            return Error::TooMuch { what, limit: format!("{} MB", bytes >> 20) };
        }
        Error::Unreachable { what, host: self.host.clone(), why: why_unreachable(error) }
    }

    fn judge(&self, what: &'static str, ours: bool, answer: Response) -> Result<Response, Error> {
        let host = self.host.clone();
        let header = |name: &str| answer.headers.get(name).and_then(|v| v.to_str().ok());
        let status = answer.status;
        Err(match status {
            s if s.is_success() || s == StatusCode::NOT_MODIFIED => return Ok(answer),
            StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS if ours => {
                let now = self.clock.unix().as_secs();
                let spent = quota(&answer.headers).filter(|q| q.remaining == 0).map(|q| q.resets);
                // The second limit, on many requests at once, only says how long to wait.
                let pause = header("retry-after").and_then(|s| s.parse::<u64>().ok()).map(|s| now.saturating_add(s));
                // Which can come as a 403 that says so only in its text.
                let second = || answer.body.windows(SECOND_LIMIT.len()).any(|text| text == SECOND_LIMIT);
                match pause.or(spent) {
                    Some(at) => Error::RateLimited { host, resets: Some((at, now)) },
                    None if status == StatusCode::TOO_MANY_REQUESTS || second() => Error::RateLimited { host, resets: None },
                    None if header("x-github-sso").is_some_and(|v| v.starts_with("required")) => {
                        Error::Forbidden { host, needs: Some("to be authorized for the organization's single sign-on".to_owned()) }
                    }
                    None => Error::Forbidden {
                        host,
                        needs: header("x-accepted-github-permissions")
                            .filter(|v| !v.is_empty())
                            .map(|v| format!("the permission {}", Text::line(v).as_str())),
                    },
                }
            }
            StatusCode::UNAUTHORIZED if ours => Error::BadToken { host },
            StatusCode::NOT_FOUND => Error::NotFound { what, host },
            StatusCode::GONE => Error::Gone { what, host },
            s => Error::Status { what, host, status: s.as_u16() },
        })
    }

    fn read<T: DeserializeOwned>(&self, what: &'static str, answer: &Response) -> Result<T, Error> {
        // serde's own message is dropped: it can quote the value it didn't expect.
        serde_json::from_slice(&answer.body).map_err(|_| Error::Answer { what, host: self.host.clone() })
    }

    /// Reads a list that comes in pages, up to `limit` entries, and says whether there are more. The
    /// next page's number is mek's own: a URL from an answer is never followed with the token.
    async fn list<P: DeserializeOwned, T>(
        &self,
        what: &'static str,
        path: &str,
        limit: usize,
        entries: impl Fn(P) -> Vec<T>,
    ) -> Result<(Vec<T>, bool), Error> {
        let size = limit.clamp(1, PAGE);
        let and = if path.contains('?') { '&' } else { '?' };
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let answer = self.get(what, &format!("{path}{and}per_page={size}&page={page}"), None).await?;
            all.extend(entries(self.read(what, &answer)?));
            let more = has_next(&answer.headers);
            if all.len() >= limit || !more {
                let more = more || all.len() > limit;
                all.truncate(limit);
                return Ok((all, more));
            }
        }
        Ok((all, true))
    }

    /// As [`GitHub::list`], for a list that is only worth something whole.
    async fn whole<P: DeserializeOwned, T>(&self, what: &'static str, path: &str, entries: impl Fn(P) -> Vec<T>) -> Result<Vec<T>, Error> {
        let limit = PAGE * MAX_PAGES;
        match self.list(what, path, limit, entries).await? {
            (all, false) => Ok(all),
            (_, true) => Err(Error::TooMuch { what, limit: limit.to_string() }),
        }
    }
}

impl GitHub {
    /// The checks on `pull`'s newest commit, with those required on `into`, or on the branch it is on.
    async fn checks_on(&self, repo: &Repository, pull: u64, into: Option<&str>) -> Result<Checks, Error> {
        {
            let what = "reading the pull request";
            let pull: PullAnswer = self.read(what, &self.get(what, &format!("/repos/{repo}/pulls/{pull}"), None).await?)?;
            let (commit, base) = (pull.head.sha, into.map_or(pull.base.name, str::to_owned));
            if !is_commit(&commit) {
                return Err(Error::Answer { what, host: self.host.clone() });
            }
            // First the runs, then the checks: what a run posts before it ends is there when it has ended.
            let path = format!("/repos/{repo}/actions/runs?head_sha={commit}");
            let going = self.whole("listing the commit's runs", &path, |page: RunPage| page.workflow_runs).await;
            let mut unknown = Vec::new();
            let going = or_unknown("whether a run has yet to post a check", going, &mut unknown)?;
            let going = going.into_iter().map(Run::from).filter(|run| run.state.verdict() == Verdict::Pending);
            let (blocked, unfinished): (Vec<Run>, Vec<Run>) = going.partition(|run| run.state == State::Blocked);
            let (held, blocked): (Vec<Run>, Vec<Run>) = blocked.into_iter().partition(|run| run.state.held(run.detail.as_ref()));
            let mut required = Vec::new();
            for (what, found) in self.required(repo, &base, &mut unknown).await {
                required.extend(or_unknown(what, found, &mut unknown)?);
            }
            required.sort();
            required.dedup();
            let at = format!("/repos/{repo}/commits/{commit}");
            let runs = self.whole("listing the checks", &format!("{at}/check-runs"), |page: CheckPage| page.check_runs).await?;
            // What CI services posted before there were checks, and some still do.
            let statuses = self.whole("listing the commit's statuses", &format!("{at}/status"), |page: StatusPage| page.statuses).await?;
            let (mut missing, mut skipped) = (Vec::new(), Vec::new());
            for required in required {
                let same = |r: &&CheckAnswer| {
                    r.name == required.context && required.app.is_none_or(|of| r.app.as_ref().and_then(|app| app.id) == Some(of))
                };
                let mut posted = runs.iter().filter(same).peekable();
                // A status doesn't say which app posted it.
                let status = statuses.iter().any(|s| s.context == required.context);
                if posted.peek().is_none() && !status {
                    missing.push(Text::line(&required.context));
                } else if !status && posted.all(|r| r.conclusion.as_deref() == Some("skipped")) {
                    skipped.push(Text::line(&required.context));
                }
            }
            let names = |runs: Vec<Run>| runs.into_iter().map(|run| run.workflow).collect();
            Ok(Checks {
                commit: Text::line(&commit),
                title: Text::line(&pull.title),
                unfinished: names(unfinished),
                blocked: names(blocked),
                held: names(held),
                missing,
                skipped,
                unknown,
                checks: runs.into_iter().map(Check::from).chain(statuses.into_iter().map(Check::from)).collect(),
            })
        }
    }

    /// The one open pull request on `branch`, which is the repository's own: mek takes no local answer for a fork's.
    pub(crate) async fn pull_of(&self, repo: &Repository, branch: &str) -> Result<crate::BranchPull, Error> {
        let found = self.pulls_from(repo, branch).await?;
        let [pull] = found.as_slice() else {
            let count = if found.is_empty() { "no" } else { "more than one" };
            let branch = Text::line(branch);
            return Err(Error::Usage(format!("{} has {count} open pull request in {repo}: name one with --pr gh-N", branch.as_str())));
        };
        let (main, mut on) = (&pull.base.repo.default_branch, pull.base.name.clone());
        // The rule of mek's worker (`layer_below`), with its limit.
        for _ in 0..MAX_BELOW {
            if on == *main {
                break;
            }
            let Ok([below]) = <[StackPull; 1]>::try_from(self.pulls_from(repo, &on).await?) else { break };
            on = below.base.name;
        }
        let (title, base) = (Text::line(&pull.title), Text::line(&pull.base.name));
        Ok(crate::BranchPull { number: pull.number, title, base, tested: on == *main })
    }

    /// The open pull requests from `branch` of the repository itself.
    async fn pulls_from(&self, repo: &Repository, branch: &str) -> Result<Vec<StackPull>, Error> {
        let owner = repo.to_string().split('/').next().unwrap_or_default().to_owned();
        let path = format!("/repos/{repo}/pulls?state=open&head={}", encode(&format!("{owner}:{branch}")));
        let mut found: Vec<StackPull> = self.whole("finding the branch's pull request", &path, |page: Vec<StackPull>| page).await?;
        found.retain(|pull| {
            pull.head.name == branch && pull.head.repo.as_ref().is_some_and(|r| r.full_name.eq_ignore_ascii_case(&pull.base.repo.full_name))
        });
        Ok(found)
    }

    /// See [`Backend::stack`]. The stack ends where no single open pull request of the same repository is on a
    /// branch: a fork's branch is never a layer, since a stack of a fork's isn't the repository's to land.
    async fn stack_of(&self, repo: &Repository, number: u64) -> Result<Stack, Error> {
        let what = "reading the pull request";
        let first: StackPull = self.read(what, &self.get(what, &format!("/repos/{repo}/pulls/{number}"), None).await?)?;
        let into = first.base.repo.default_branch.clone();
        let full = first.base.repo.full_name.clone();
        let own = |pull: &StackPull| pull.head.repo.as_ref().is_some_and(|r| r.full_name.eq_ignore_ascii_case(&full));
        if first.state != "open" || !own(&first) {
            return Err(Error::Usage(format!("gh-{number} isn't an open pull request from a branch of {repo}")));
        }
        let mut below = Vec::new();
        let mut at = first.base.name.clone();
        while at != into {
            if below.len() >= MAX_LAYERS {
                return Err(Error::TooMuch { what: "layers in a stack", limit: MAX_LAYERS.to_string() });
            }
            let owner = repo.to_string().split('/').next().unwrap_or_default().to_owned();
            let path = format!("/repos/{repo}/pulls?state=open&head={}", encode(&format!("{owner}:{at}")));
            let found: Vec<StackPull> = self.whole("finding the pull request below", &path, |page: Vec<StackPull>| page).await?;
            let mut found = found.into_iter().filter(own);
            let (Some(pull), None) = (found.next(), found.next()) else {
                let text = Text::line(&at);
                return Err(Error::Usage(format!(
                    "gh-{number} is in a stack on {}, which no one open pull request has as its branch",
                    text.as_str()
                )));
            };
            if pull.number == first.number || below.iter().any(|p: &StackPull| p.number == pull.number) {
                return Err(Error::Usage(format!("gh-{number}'s branches go round in a circle")));
            }
            at.clone_from(&pull.base.name);
            below.push(pull);
        }
        below.reverse();
        let mut pulls = below;
        pulls.push(first);
        let mut forks_above = false;
        loop {
            let top = pulls.last().map_or_else(String::new, |p| p.head.name.clone());
            let path = format!("/repos/{repo}/pulls?state=open&base={}", encode(&top));
            let found: Vec<StackPull> = self.whole("finding the pull requests above", &path, |page: Vec<StackPull>| page).await?;
            let mut found = found.into_iter().filter(own);
            match (found.next(), found.next()) {
                // Branches that go round: the stack ends before the one it has already.
                (Some(pull), None) if pulls.iter().any(|p| p.number == pull.number) => break,
                (Some(_), None) if pulls.len() >= MAX_LAYERS => {
                    return Err(Error::TooMuch { what: "layers in a stack", limit: MAX_LAYERS.to_string() });
                }
                (Some(pull), None) => pulls.push(pull),
                (Some(_), Some(_)) => {
                    forks_above = true;
                    break;
                }
                _ => break,
            }
        }
        let approvals = if pulls.len() > 1 { self.approvals(repo, &into).await? } else { 0 };
        let mut layers: Vec<Layer> = Vec::new();
        for pull in pulls {
            if !is_commit(&pull.head.sha) {
                return Err(Error::Answer { what, host: self.host.clone() });
            }
            let on_below = match layers.last() {
                None => true,
                Some(below) => {
                    let path = format!("/repos/{repo}/compare/{}...{}", below.head.as_str(), pull.head.sha);
                    let what = "comparing a layer with the one below";
                    let compared: CompareAnswer = self.read(what, &self.get(what, &path, None).await?)?;
                    matches!(compared.status.as_str(), "ahead" | "identical")
                }
            };
            // A list has no `mergeable_state`: each pull request is read on its own for it.
            let one: StackPull = self.read(what, &self.get(what, &format!("/repos/{repo}/pulls/{}", pull.number), None).await?)?;
            let stuck = match one.mergeable_state.as_deref() {
                _ if one.draft => Some("it is a draft"),
                Some("dirty") => Some("it conflicts with the branch it is on"),
                Some("blocked") => Some("a rule of the branch it is on blocks it"),
                // GitHub asks for reviews only once it is on the branch it lands on.
                _ if approvals > 0 && pull.base.name != into => {
                    let path = format!("/repos/{repo}/pulls/{}/reviews", pull.number);
                    let reviews = self.whole("listing the reviews", &path, |page: Vec<ReviewAnswer>| page).await?;
                    let who = |r: &'_ ReviewAnswer| r.user.as_ref().map_or_else(String::new, |user| user.login.clone());
                    let named: Vec<(String, ReviewAnswer)> = reviews.into_iter().map(|r| (who(&r), r)).collect();
                    let said = named.iter().map(|(who, r)| (who.as_str(), r.author_association.as_str(), r.state.as_str()));
                    landing::unreviewed(approvals, said)
                }
                _ => None,
            };
            let (title, head, base) = (Text::line(&pull.title), Text::line(&pull.head.sha), Text::line(&pull.base.name));
            layers.push(Layer { number: pull.number, title, head, base, on_below, stuck });
        }
        Ok(Stack { into: Text::line(&into), layers, forks_above })
    }

    /// How many approvals `branch`'s rulesets require. What an older server or this token can't say, GitHub does once a
    /// layer is on the branch ([`Backend::ready`]).
    async fn approvals(&self, repo: &Repository, branch: &str) -> Result<u64, Error> {
        let path = format!("/repos/{repo}/rules/branches/{}", encode(branch));
        let rules = self.whole("reading the branch's rulesets", &path, |rules: Vec<RuleAnswer>| rules).await;
        let rules = or_unknown("which reviews the branch requires", rules, &mut Vec::new())?;
        let asked = rules.into_iter().filter(|rule| rule.kind == "pull_request").filter_map(|rule| rule.parameters);
        Ok(asked.map(|parameters| parameters.required_approving_review_count).max().unwrap_or(0))
    }

    /// The checks that `branch` requires by its rulesets, and those by the older branch protection. A token
    /// that can read the repository can read both. Where one can't be read, the other still holds.
    async fn required(
        &self,
        repo: &Repository,
        branch: &str,
        unknown: &mut Vec<String>,
    ) -> [(&'static str, Result<Vec<Required>, Error>); 2] {
        let branch = encode(branch);
        let what = "reading the branch's rulesets";
        let rules = self.whole(what, &format!("/repos/{repo}/rules/branches/{branch}"), |rules: Vec<RuleAnswer>| rules).await;
        for kind in NOT_JUDGED {
            if rules.as_ref().is_ok_and(|rules| rules.iter().any(|rule| rule.kind == *kind)) {
                unknown.push(format!("whether the branch's rule `{kind}` is met: it doesn't judge rules of that kind"));
            }
        }
        let rules = rules.map(|rules| {
            let rules = rules.into_iter().filter(|rule| rule.kind == "required_status_checks").filter_map(|rule| rule.parameters);
            rules.flat_map(|parameters| parameters.required_status_checks).collect()
        });
        let old = self.protected(&format!("/repos/{repo}/branches/{branch}")).await;
        [("which checks the branch's rulesets require", rules), ("which checks the branch's protection requires", old)]
    }

    async fn protected(&self, path: &str) -> Result<Vec<Required>, Error> {
        let what = "reading the branch's protection";
        let branch: BranchAnswer = self.read(what, &self.get(what, path, None).await?)?;
        let contexts = match branch.protection {
            Some(protection) => protection.required_status_checks.map_or_default(|r| r.contexts),
            None if branch.protected => return Err(Error::Answer { what, host: self.host.clone() }),
            None => Vec::new(),
        };
        Ok(contexts.into_iter().map(|context| Required { context, app: None }).collect())
    }
}

/// What was found. What this token may not see, or this server doesn't have, goes to `unknown` under the
/// name `what`. Any other failure is one of the whole question: it goes away.
fn or_unknown<T>(what: &'static str, found: Result<Vec<T>, Error>, unknown: &mut Vec<String>) -> Result<Vec<T>, Error> {
    match found {
        Err(e @ (Error::Forbidden { .. } | Error::NotFound { .. } | Error::Gone { .. } | Error::Answer { .. } | Error::TooMuch { .. })) => {
            unknown.push(format!("{what}: {e}"));
            Ok(Vec::new())
        }
        other => other,
    }
}

impl Backend for GitHub {
    fn host(&self) -> &str {
        &self.host
    }

    fn lacks(&self) -> &'static str {
        "GitHub's API has no such request"
    }

    fn runs<'a>(&'a self, repo: &'a Repository, filter: &'a Filter) -> BoxFut<'a, Result<Runs, Error>> {
        Box::pin(async move {
            let mut path = format!("/repos/{repo}/actions/runs");
            let filters = [("branch", &filter.branch), ("head_sha", &filter.commit)];
            let mut and = '?';
            for (name, value) in filters.into_iter().filter_map(|(name, value)| Some((name, value.as_ref()?))) {
                path.push_str(&format!("{and}{name}={}", encode(value)));
                and = '&';
            }
            let (runs, more) = self.list("listing the runs", &path, filter.limit, |page: RunPage| page.workflow_runs).await?;
            Ok(Runs { runs: runs.into_iter().map(Run::from).collect(), more })
        })
    }

    fn run<'a>(&'a self, repo: &'a Repository, run: u64) -> BoxFut<'a, Result<Run, Error>> {
        Box::pin(async move {
            let path = format!("/repos/{repo}/actions/runs/{run}");
            let last = lock(&self.last_run).clone().filter(|(of, ..)| *of == path);
            let what = "reading the run";
            let answer = self.get(what, &path, last.as_ref().map(|(_, etag, _)| etag)).await?;
            match last {
                Some((.., run)) if answer.status == StatusCode::NOT_MODIFIED => Ok(run),
                _ => {
                    let run = Run::from(self.read::<RunAnswer>(what, &answer)?);
                    *lock(&self.last_run) = answer.headers.get(header::ETAG).map(|etag| (path, etag.clone(), run.clone()));
                    Ok(run)
                }
            }
        })
    }

    fn jobs<'a>(&'a self, repo: &'a Repository, run: u64) -> BoxFut<'a, Result<Vec<Job>, Error>> {
        Box::pin(async move {
            let path = format!("/repos/{repo}/actions/runs/{run}/jobs");
            let jobs = self.whole("listing the run's jobs", &path, |page: JobPage| page.jobs).await?;
            Ok(jobs.into_iter().map(Job::from).collect())
        })
    }

    fn log<'a>(&'a self, repo: &'a Repository, job: u64) -> BoxFut<'a, Result<Text, Error>> {
        Box::pin(async move {
            let what = "reading the job's log";
            // It is never closed, so this is never an error.
            let _turn = self.logs.acquire().await;
            let job = format!("/repos/{repo}/actions/jobs/{job}");
            let answer = match self.get(what, &format!("{job}/logs"), None).await {
                // Which can also mean that the job runs, or that its log was deleted.
                Err(Error::NotFound { .. }) => {
                    let job: JobAnswer = self.read("reading the job", &self.get("reading the job", &job, None).await?)?;
                    let host = self.host.clone();
                    let unfinished = Job::from(job).state.verdict() == Verdict::Pending;
                    return Err(if unfinished { Error::Unfinished { host } } else { Error::Gone { what, host } });
                }
                answer => answer?,
            };
            Ok(Text::block(&without_timestamps(&String::from_utf8_lossy(&answer.body))))
        })
    }

    fn checks<'a>(&'a self, repo: &'a Repository, pull: u64) -> BoxFut<'a, Result<Checks, Error>> {
        Box::pin(self.checks_on(repo, pull, None))
    }

    fn checks_into<'a>(&'a self, repo: &'a Repository, pull: u64, into: &'a str) -> BoxFut<'a, Result<Checks, Error>> {
        Box::pin(self.checks_on(repo, pull, Some(into)))
    }

    fn stack<'a>(&'a self, repo: &'a Repository, pull: u64) -> BoxFut<'a, Result<Stack, Error>> {
        Box::pin(self.stack_of(repo, pull))
    }

    fn retarget<'a>(&'a self, repo: &'a Repository, pull: u64, into: &'a str) -> BoxFut<'a, Result<(), Error>> {
        Box::pin(async move {
            let body = serde_json::json!({ "base": into });
            self.send("moving the pull request", Method::PATCH, &format!("/repos/{repo}/pulls/{pull}"), &body).await.map(drop)
        })
    }

    fn ready<'a>(&'a self, repo: &'a Repository, pull: u64, head: &'a str, into: &'a str) -> BoxFut<'a, Result<Ready, Error>> {
        Box::pin(async move {
            let what = "reading the pull request";
            let now: StackPull = self.read(what, &self.get(what, &format!("/repos/{repo}/pulls/{pull}"), None).await?)?;
            if now.state != "open" || now.head.sha != head || now.base.name != into {
                return Ok(Ready::No("it isn't the one that was judged: it has new commits, or is closed or on another branch"));
            }
            Ok(landing::ready(now.mergeable_state.as_deref(), now.draft))
        })
    }

    fn land<'a>(&'a self, repo: &'a Repository, pull: u64, head: &'a str, next: Option<u64>) -> BoxFut<'a, Result<Text, Error>> {
        Box::pin(async move {
            let what = "merging the pull request";
            // `sha`: GitHub merges nothing if a commit came after the one whose checks were looked at.
            let mut body = serde_json::json!({ "merge_method": "squash", "sha": head });
            if let Some(next) = next {
                // The pull request's text, as GitHub's default squash message has it, then the layer that lands
                // right after this one and `skip-checks: true`, GitHub's own trailer (it must come last) that starts
                // no `push` workflow: the top layer's push checks the whole stack once (docs/stacks.md).
                let what = "reading the pull request";
                let answer = self.get(what, &format!("/repos/{repo}/pulls/{pull}"), None).await?;
                let text: PullText = self.read(what, &answer)?;
                body["commit_message"] = serde_json::Value::String(landing::message(&text.body.unwrap_or_default(), next));
            }
            let answer = self.send(what, Method::PUT, &format!("/repos/{repo}/pulls/{pull}/merge"), &body).await?;
            let merged: MergeAnswer = self.read(what, &answer)?;
            if !merged.merged || !is_commit(&merged.sha) {
                return Err(Error::Answer { what, host: self.host.clone() });
            }
            Ok(Text::line(&merged.sha))
        })
    }

    fn rerun<'a>(&'a self, repo: &'a Repository, run: u64, only_failed: bool) -> BoxFut<'a, Result<(), Error>> {
        Box::pin(async move {
            let rerun = if only_failed { "rerun-failed-jobs" } else { "rerun" };
            self.post("starting the run again", &format!("/repos/{repo}/actions/runs/{run}/{rerun}")).await.map_err(|e| match e {
                // GitHub's word for all of these is 403.
                Error::Forbidden { host, needs } => {
                    let needs = needs.map_or(String::new(), |needs| format!("{needs}, or "));
                    Error::Forbidden { host, needs: Some(format!("{needs}a run of the last 30 days whose workflow isn't disabled")) }
                }
                e => e,
            })
        })
    }

    fn cancel<'a>(&'a self, repo: &'a Repository, run: u64) -> BoxFut<'a, Result<(), Error>> {
        Box::pin(async move { self.post("cancelling the run", &format!("/repos/{repo}/actions/runs/{run}/cancel")).await })
    }

    fn quota(&self) -> Option<Quota> {
        *lock(&self.quota)
    }
}

/// Whether `text` is a full commit id: 40 hex digits, or 64 in a SHA-256 repository.
pub(crate) fn is_commit(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn quota(headers: &HeaderMap) -> Option<Quota> {
    let number = |name: &str| headers.get(name)?.to_str().ok()?.parse().ok();
    Some(Quota { remaining: number("x-ratelimit-remaining")?, limit: number("x-ratelimit-limit"), resets: number("x-ratelimit-reset")? })
}

fn has_next(headers: &HeaderMap) -> bool {
    headers.get_all(header::LINK).iter().filter_map(|v| v.to_str().ok()).any(|v| v.contains("rel=\"next\""))
}

/// A URL's scheme and authority, with the port it implies left out.
fn origin(url: &str) -> Option<(Scheme, Authority)> {
    let uri: Uri = url.parse().ok()?;
    let scheme = uri.scheme()?.clone();
    let authority = uri.authority()?.as_str().to_ascii_lowercase();
    let implied = if scheme == Scheme::HTTPS { ":443" } else { ":80" };
    Some((scheme, authority.strip_suffix(implied).unwrap_or(&authority).parse().ok()?))
}

/// Where a redirect from `url` leads: to another path, or to another host in plain sight. Never from
/// TLS to none, and never to an address with a user name in it, which can pass for another host.
fn next(url: &str, headers: &HeaderMap) -> Option<String> {
    let to = headers.get(header::LOCATION)?.to_str().ok()?;
    let (scheme, authority) = origin(url)?;
    if to.starts_with('/') && !to.starts_with("//") {
        return Some(format!("{scheme}://{authority}{to}"));
    }
    let (to_scheme, to_authority) = origin(to)?;
    let safe = to_scheme == Scheme::HTTPS || (to_scheme == Scheme::HTTP && scheme == Scheme::HTTP);
    (safe && !to_authority.as_str().contains('@')).then(|| to.to_owned())
}

/// Percent-encodes all but what is never special in a URL.
fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => char::from(b).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

/// GitHub puts `2026-12-13T14:05:09.1234567Z ` before each line.
fn without_timestamps(log: &str) -> String {
    const SHAPE: &[u8] = b"0000-00-00T00:00:00.0000000Z ";
    let stamped = |line: &str| {
        line.len() >= SHAPE.len() && line.bytes().zip(SHAPE).all(|(b, shape)| if *shape == b'0' { b.is_ascii_digit() } else { b == *shape })
    };
    let log = log.strip_prefix('\u{feff}').unwrap_or(log);
    log.split_inclusive('\n').map(|line| if stamped(line) { &line[SHAPE.len()..] } else { line }).collect()
}

/// GitHub's two words as one state, and the word that says more than it, if one does.
fn state(status: &str, conclusion: Option<&str>) -> (State, Option<Text>) {
    let word = conclusion.filter(|_| status == "completed").unwrap_or(status);
    let state = match word {
        "success" => State::Passed,
        "neutral" => State::Neutral,
        "skipped" => State::Skipped,
        "failure" | "timed_out" | "startup_failure" | "error" => State::Failed,
        "cancelled" | "stale" => State::Cancelled,
        "action_required" | "waiting" => State::Blocked,
        "in_progress" => State::Running,
        "queued" | "requested" | "pending" => State::Queued,
        _ => State::Unknown,
    };
    let plain = matches!(word, "success" | "neutral" | "skipped" | "failure" | "cancelled" | "in_progress" | "queued");
    (state, (!plain).then(|| Text::line(word)))
}

fn optional(text: Option<String>) -> Option<Text> {
    text.filter(|t| !t.is_empty()).map(|t| Text::line(&t))
}

#[derive(Deserialize)]
struct RunPage {
    workflow_runs: Vec<RunAnswer>,
}

#[derive(Deserialize)]
struct RunAnswer {
    id: u64,
    name: Option<String>,
    #[serde(default)]
    display_title: String,
    event: String,
    status: String,
    conclusion: Option<String>,
    head_branch: Option<String>,
    head_sha: String,
    run_attempt: Option<u64>,
    created_at: Option<String>,
    updated_at: Option<String>,
    html_url: String,
}

impl From<RunAnswer> for Run {
    fn from(a: RunAnswer) -> Run {
        let (state, detail) = state(&a.status, a.conclusion.as_deref());
        Run {
            id: a.id,
            state,
            detail,
            workflow: Text::line(a.name.as_deref().unwrap_or_default()),
            title: Text::line(&a.display_title),
            event: Text::line(&a.event),
            branch: optional(a.head_branch),
            commit: Some(Text::line(&a.head_sha)),
            attempt: a.run_attempt.unwrap_or(1),
            created_at: optional(a.created_at),
            updated_at: optional(a.updated_at),
            url: Text::line(&a.html_url),
        }
    }
}

#[derive(Deserialize)]
struct JobPage {
    jobs: Vec<JobAnswer>,
}

#[derive(Deserialize)]
struct JobAnswer {
    id: u64,
    name: String,
    status: String,
    conclusion: Option<String>,
    started_at: Option<String>,
    completed_at: Option<String>,
    html_url: Option<String>,
    #[serde(default)]
    steps: Vec<StepAnswer>,
}

#[derive(Deserialize)]
struct StepAnswer {
    name: String,
    conclusion: Option<String>,
}

impl From<JobAnswer> for Job {
    fn from(a: JobAnswer) -> Job {
        let (state, detail) = state(&a.status, a.conclusion.as_deref());
        Job {
            id: a.id,
            state,
            detail,
            name: Text::line(&a.name),
            failed_step: a.steps.iter().find(|s| s.conclusion.as_deref() == Some("failure")).map(|s| Text::line(&s.name)),
            started_at: optional(a.started_at),
            completed_at: optional(a.completed_at),
            url: Text::line(a.html_url.as_deref().unwrap_or_default()),
        }
    }
}

#[derive(Deserialize)]
struct PullAnswer {
    #[serde(default)]
    title: String,
    head: CommitAnswer,
    base: BaseAnswer,
}

/// The most pull requests below one in a stack.
const MAX_BELOW: usize = 16;

#[derive(Deserialize)]
struct StackPull {
    number: u64,
    #[serde(default)]
    title: String,
    state: String,
    #[serde(default)]
    draft: bool,
    /// Only in the answer for one pull request, and `unknown` while GitHub works it out.
    #[serde(default)]
    mergeable_state: Option<String>,
    head: StackRef,
    base: StackBase,
}

#[derive(Deserialize)]
struct StackRef {
    sha: String,
    #[serde(rename = "ref")]
    name: String,
    /// `null` when a fork is gone.
    repo: Option<StackRepo>,
}

#[derive(Deserialize)]
struct StackBase {
    #[serde(rename = "ref")]
    name: String,
    repo: StackRepo,
}

#[derive(Deserialize)]
struct StackRepo {
    full_name: String,
    #[serde(default)]
    default_branch: String,
}

#[derive(Deserialize)]
struct CompareAnswer {
    status: String,
}

#[derive(Deserialize)]
struct PullText {
    #[serde(default)]
    body: Option<String>,
}

#[derive(Deserialize)]
struct MergeAnswer {
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    sha: String,
}

#[derive(Deserialize)]
struct BaseAnswer {
    #[serde(rename = "ref")]
    name: String,
}

#[derive(Deserialize)]
struct RuleAnswer {
    #[serde(rename = "type")]
    kind: String,
    parameters: Option<RuleParameters>,
}

#[derive(Deserialize)]
struct RuleParameters {
    #[serde(default)]
    required_status_checks: Vec<Required>,
    #[serde(default)]
    required_approving_review_count: u64,
}

#[derive(Deserialize)]
struct ReviewAnswer {
    user: Option<ReviewerAnswer>,
    #[serde(default)]
    author_association: String,
    state: String,
}

#[derive(Deserialize)]
struct ReviewerAnswer {
    login: String,
}

/// A check that has to pass before a merge, and the app that has to post it, if that matters.
#[derive(Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct Required {
    context: String,
    #[serde(rename = "integration_id")]
    app: Option<u64>,
}

#[derive(Deserialize)]
struct BranchAnswer {
    #[serde(default)]
    protected: bool,
    protection: Option<ProtectionAnswer>,
}

#[derive(Deserialize)]
struct ProtectionAnswer {
    required_status_checks: Option<ContextsAnswer>,
}

#[derive(Deserialize)]
struct ContextsAnswer {
    #[serde(default)]
    contexts: Vec<String>,
}

#[derive(Deserialize)]
struct CommitAnswer {
    sha: String,
}

#[derive(Deserialize)]
struct CheckPage {
    check_runs: Vec<CheckAnswer>,
}

#[derive(Deserialize)]
struct CheckAnswer {
    name: String,
    status: String,
    conclusion: Option<String>,
    app: Option<AppAnswer>,
    output: Option<OutputAnswer>,
    html_url: Option<String>,
}

#[derive(Deserialize)]
struct AppAnswer {
    id: Option<u64>,
    name: Option<String>,
}

#[derive(Deserialize)]
struct OutputAnswer {
    title: Option<String>,
}

impl From<CheckAnswer> for Check {
    fn from(a: CheckAnswer) -> Check {
        let (state, detail) = state(&a.status, a.conclusion.as_deref());
        Check {
            name: Text::line(&a.name),
            state,
            detail,
            app: optional(a.app.and_then(|app| app.name)),
            title: optional(a.output.and_then(|o| o.title)),
            url: optional(a.html_url),
        }
    }
}

#[derive(Deserialize)]
struct StatusPage {
    statuses: Vec<StatusAnswer>,
}

#[derive(Deserialize)]
struct StatusAnswer {
    context: String,
    state: String,
    description: Option<String>,
    target_url: Option<String>,
}

impl From<StatusAnswer> for Check {
    fn from(a: StatusAnswer) -> Check {
        let (state, _) = state("completed", Some(&a.state));
        Check { name: Text::line(&a.context), state, detail: None, app: None, title: optional(a.description), url: optional(a.target_url) }
    }
}

#[cfg(test)]
mod tests;
