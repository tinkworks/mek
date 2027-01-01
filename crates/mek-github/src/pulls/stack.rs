//! The stack a pull request is in, judged for the app by the rules of `mek pr stack` (docs/stacks.md;
//! `crates/mek-cli/src/github.rs` and `table/land.rs`): a layer may land when its checks are green with those the
//! default branch requires, its head has the layer below's in it, and GitHub has nothing against it.
//!
//! A commit whose statuses the App's token may not read is held: one could be red. The branch's rules are
//! counted for an upper layer as far as they can be read, and the landing asks GitHub again once it is there.

use super::{Checks, KEPT_FOR, Key, MAX_ANSWER, MAX_LINE, MAX_LIST, Name, PullReads, Refused, User, Value, cut, refused};
use crate::api::{Error, InstallationApi};
use crate::settings::Repository;
use futures_util::future::{try_join, try_join_all, try_join3};
use http::StatusCode;
use mek_ux::{landing, wire};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::sync::Arc;

/// The most pull requests in one stack.
const MAX_LAYERS: usize = 16;
/// The most entries read of a list: more, and it can't be judged.
const LISTED: usize = 100;

/// A stack, and what landing it needs beside what the app shows.
#[derive(Clone, Debug)]
pub struct Stack {
    pub shown: wire::PullStack,
    /// Each layer's description, in the layers' order: its commit's text.
    pub bodies: Vec<String>,
}

#[derive(Deserialize)]
struct Repo {
    full_name: String,
    default_branch: String,
}

#[derive(Deserialize)]
struct Base {
    #[serde(rename = "ref")]
    branch: String,
    repo: Repo,
}

#[derive(Deserialize)]
struct Head {
    #[serde(rename = "ref")]
    branch: String,
    sha: String,
    /// `null` when a fork is gone.
    repo: Option<Name>,
}

#[derive(Deserialize)]
struct Layer {
    number: u64,
    state: String,
    #[serde(default)]
    title: String,
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    mergeable_state: Option<String>,
    head: Head,
    base: Base,
}

impl Layer {
    /// An open pull request from a branch of the repository itself: a fork's is never a layer.
    fn is_one(&self) -> bool {
        self.state == "open" && self.head.repo.as_ref().is_some_and(|r| r.full_name.eq_ignore_ascii_case(&self.base.repo.full_name))
    }

    /// What GitHub has against merging it now, whatever its checks say.
    fn stuck(&self) -> Option<&'static str> {
        match self.mergeable_state.as_deref() {
            _ if self.draft => Some("it is a draft"),
            Some("dirty") => Some("it conflicts with the branch it is on"),
            Some("blocked") => Some("a rule of the branch it is on blocks it"),
            _ => None,
        }
    }
}

/// A pull request as a list has it.
#[derive(Deserialize)]
struct Found {
    number: u64,
    head: Head,
    base: Target,
}

#[derive(Deserialize)]
struct Target {
    #[serde(rename = "ref")]
    branch: String,
}

/// A check the branch requires; `app` when only that App's counts.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct Required {
    context: String,
    #[serde(rename = "integration_id")]
    app: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Green,
    Red,
    Pending,
    /// Nothing ran, or all of it was skipped.
    None,
}

impl Verdict {
    /// GitHub's word for a check's conclusion or a status's state.
    fn of(word: &str) -> Verdict {
        match word {
            "success" | "neutral" => Verdict::Green,
            "skipped" => Verdict::None,
            "running" | "pending" | "action_required" => Verdict::Pending,
            _ => Verdict::Red,
        }
    }

    /// Of both: red if one is red, even while the other runs.
    fn and(self, other: Verdict) -> Verdict {
        match (self, other) {
            (Verdict::Red, _) | (_, Verdict::Red) => Verdict::Red,
            (Verdict::Pending, _) | (_, Verdict::Pending) => Verdict::Pending,
            (all, Verdict::None) => all,
            (_, one) => one,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Verdict::Green => "green",
            Verdict::Red => "red",
            Verdict::Pending => "pending",
            Verdict::None => "none",
        }
    }
}

/// What is posted on a layer's head.
struct Seen {
    checks: Arc<Checks>,
    /// Whether a suite of checks goes on, which may still post more.
    going: bool,
    /// Commit statuses, by context and state.
    statuses: Vec<(String, String)>,
    /// Whether the statuses could be read.
    readable: bool,
}

/// What a branch requires, as far as it could be read.
struct Rules {
    checks: Vec<Required>,
    approvals: u64,
    read: bool,
}

/// Green only if everything seen passed, nothing goes on, and every required check is there and wasn't skipped.
fn judge(required: &[Required], seen: &Seen) -> Verdict {
    let checks = &seen.checks.checks;
    let words = checks.iter().map(|c| c.check.conclusion.as_str()).chain(seen.statuses.iter().map(|(_, state)| state.as_str()));
    let all = words.map(Verdict::of).fold(Verdict::None, Verdict::and);
    let there = |one: &Required| {
        let same = checks.iter().filter(|c| c.check.name == one.context && one.app.is_none_or(|app| c.app == Some(app)));
        // A status doesn't say which App posted it.
        same.into_iter().any(|c| c.check.conclusion != "skipped") || seen.statuses.iter().any(|(context, _)| *context == one.context)
    };
    let short = seen.going || !seen.readable || seen.checks.truncated || !required.iter().all(there);
    if short { all.and(Verdict::Pending) } else { all }
}

/// Why a layer may not land.
fn hold(verdict: Verdict, on_below: bool, stuck: Option<&'static str>) -> Option<&'static str> {
    match verdict {
        _ if !on_below => Some("its head doesn't have the layer below's head in it: push it on that one first"),
        _ if stuck.is_some() => stuck,
        Verdict::Green => None,
        Verdict::Red => Some("a check is red"),
        Verdict::Pending => Some("a check goes on or a required one isn't there"),
        Verdict::None => Some("no check has run"),
    }
}

fn held(into: &str, why: String) -> Stack {
    let shown = wire::PullStack { into: cut(into, MAX_LINE), hold: Some(why), ..wire::PullStack::default() };
    Stack { shown, bodies: Vec::new() }
}

/// What the token may read, or `None` where GitHub says it may not.
fn readable<T>(answer: Result<T, Error>) -> Result<Option<T>, Refused> {
    match answer {
        Ok(answer) => Ok(Some(answer)),
        Err(Error::Status { status: StatusCode::FORBIDDEN | StatusCode::NOT_FOUND, .. }) => Ok(None),
        Err(error) => Err(refused(error)),
    }
}

/// A commit's id, as it goes in a URL.
fn is_commit(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// GitHub for one repository, asked only while its budget allows.
struct Ask<'a> {
    reads: &'a PullReads,
    repository: &'a Repository,
    api: InstallationApi<'a>,
}

impl Ask<'_> {
    async fn raw<T: DeserializeOwned>(&self, what: &'static str, path: &str, most: usize) -> Result<Result<T, Error>, Refused> {
        // Each is a call: the budget may have run low since the last.
        self.reads.spare(self.repository)?;
        Ok(self.api.get_keeping(&self.reads.etags, what, path, most).await)
    }

    async fn layer(&self, number: u64) -> Result<Layer, Refused> {
        let layer: Layer = self.raw("reading the pull request", &format!("/pulls/{number}"), MAX_ANSWER).await?.map_err(refused)?;
        if is_commit(&layer.head.sha) { Ok(layer) } else { Err(Refused::Github(Error::Answer { what: "reading the pull request" })) }
    }

    /// The open pull requests of the repository's own branches that `query` finds; `None` when there may be more.
    async fn open(&self, query: &str, most: usize, own: &str) -> Result<Option<Vec<Found>>, Refused> {
        let path = format!("/pulls?state=open&{query}&per_page={most}");
        let found: Vec<Found> = self.raw("finding a stack's pull requests", &path, MAX_LIST).await?.map_err(refused)?;
        let whole = found.len() < most;
        let of_own = |f: &Found| f.head.repo.as_ref().is_some_and(|r| r.full_name.eq_ignore_ascii_case(own));
        Ok(whole.then(|| found.into_iter().filter(of_own).collect()))
    }

    /// Why the reviews of pull request `number` hold it back from a branch that requires `needed` approvals.
    async fn unreviewed(&self, needed: u64, number: u64) -> Result<Option<&'static str>, Refused> {
        #[derive(Deserialize)]
        struct Review {
            user: Option<User>,
            #[serde(default)]
            author_association: String,
            state: String,
        }
        if needed == 0 {
            return Ok(None);
        }
        let path = format!("/pulls/{number}/reviews?per_page={LISTED}&page=1");
        let reviews: Vec<Review> = self.raw("listing the reviews", &path, MAX_LIST).await?.map_err(refused)?;
        if reviews.len() >= LISTED {
            return Ok(Some("it has more reviews than mek reads"));
        }
        let said = reviews.iter().map(|r| {
            let who = r.user.as_ref().map_or("", |user| user.login.as_str());
            (who, r.author_association.as_str(), r.state.as_str())
        });
        Ok(landing::unreviewed(needed, said))
    }

    /// What `branch` requires, by its rulesets and by the older protection.
    async fn rules(&self, branch: &str) -> Result<Rules, Refused> {
        #[derive(Default, Deserialize)]
        struct Parameters {
            #[serde(default)]
            required_status_checks: Vec<Required>,
            #[serde(default)]
            required_approving_review_count: u64,
        }
        #[derive(Deserialize)]
        struct Rule {
            #[serde(rename = "type")]
            kind: String,
            parameters: Option<serde_json::Value>,
        }
        #[derive(Deserialize)]
        struct Contexts {
            #[serde(default)]
            contexts: Vec<String>,
        }
        #[derive(Deserialize)]
        struct Protection {
            required_status_checks: Option<Contexts>,
        }
        #[derive(Deserialize)]
        struct Branch {
            #[serde(default)]
            protected: bool,
            protection: Option<Protection>,
        }
        let branch = wire::encoded(branch);
        let (rules, old) = (format!("/rules/branches/{branch}?per_page={LISTED}"), format!("/branches/{branch}"));
        let rules = self.raw::<Vec<Rule>>("reading the branch's rulesets", &rules, MAX_LIST);
        let (rules, old) = try_join(rules, self.raw::<Branch>("reading the branch", &old, MAX_ANSWER)).await?;
        let (rules, old) = (readable(rules)?, readable(old)?);
        let mut read = rules.as_ref().is_some_and(|rules| rules.len() < LISTED);
        let (mut required, mut approvals) = (Vec::new(), 0);
        let judged = |rule: &Rule| matches!(rule.kind.as_str(), "required_status_checks" | "pull_request");
        for rule in rules.into_iter().flatten().filter(judged) {
            match serde_json::from_value::<Parameters>(rule.parameters.unwrap_or_default()) {
                Ok(parameters) => {
                    required.extend(parameters.required_status_checks);
                    approvals = approvals.max(parameters.required_approving_review_count);
                }
                Err(_) => read = false,
            }
        }
        match old {
            Some(Branch { protection: Some(protection), .. }) => {
                let contexts = protection.required_status_checks.map_or_default(|r| r.contexts);
                required.extend(contexts.into_iter().map(|context| Required { context, app: None }));
            }
            Some(Branch { protected: false, .. }) => {}
            _ => read = false,
        }
        Ok(Rules { checks: required, approvals, read })
    }

    /// What is posted on the commit `head`.
    async fn seen(&self, head: &str) -> Result<Seen, Refused> {
        #[derive(Deserialize)]
        struct App {
            slug: Option<String>,
        }
        #[derive(Deserialize)]
        struct Suite {
            status: Option<String>,
            #[serde(default)]
            latest_check_runs_count: u64,
            app: Option<App>,
        }
        #[derive(Deserialize)]
        struct Suites {
            total_count: usize,
            check_suites: Vec<Suite>,
        }
        #[derive(Deserialize)]
        struct Status {
            context: String,
            state: String,
        }
        #[derive(Deserialize)]
        struct Statuses {
            total_count: usize,
            statuses: Vec<Status>,
        }
        let suites = format!("/commits/{head}/check-suites?per_page={LISTED}");
        let statuses = format!("/commits/{head}/status?per_page={LISTED}");
        // The suites first: what one posts before it ends is there when it has ended.
        let suites: Suites = self.raw("listing the commit's check suites", &suites, MAX_LIST).await?.map_err(refused)?;
        let (checks, statuses) = try_join(
            self.reads.checks_at(self.repository, head.to_owned()),
            self.raw::<Statuses>("listing the commit's statuses", &statuses, MAX_LIST),
        )
        .await?;
        let statuses = readable(statuses)?;
        // GitHub opens a suite for every App that may post checks: one that posted none waits for nothing. But a
        // workflow's run is a suite before its first job is a check.
        let counts =
            |s: &Suite| s.latest_check_runs_count > 0 || s.app.as_ref().is_some_and(|a| a.slug.as_deref() == Some("github-actions"));
        let going = suites.total_count > suites.check_suites.len()
            || statuses.as_ref().is_some_and(|s| s.total_count > s.statuses.len())
            || suites.check_suites.iter().any(|s| counts(s) && s.status.as_deref() != Some("completed"));
        let readable = statuses.is_some();
        let statuses = statuses.map_or_default(|s| s.statuses).into_iter().map(|s| (s.context, s.state)).collect();
        Ok(Seen { checks, going, statuses, readable })
    }

    /// Whether `head` has the commit `below` in it.
    async fn on(&self, below: Option<&str>, head: &str) -> Result<bool, Refused> {
        #[derive(Deserialize)]
        struct Compared {
            status: String,
        }
        let Some(below) = below else { return Ok(true) };
        // The second page of one: the status without the first page's files and diffs.
        let path = format!("/compare/{below}...{head}?per_page=1&page=2");
        let compared: Compared = self.raw("comparing a layer with the one below", &path, MAX_LIST).await?.map_err(refused)?;
        Ok(matches!(compared.status.as_str(), "ahead" | "identical"))
    }

    /// The numbers of the stack `first` is in, bottom first, and whether more than one pull request is on its top;
    /// or why it is in none.
    async fn numbers(&self, first: &Layer) -> Result<Result<(Vec<u64>, bool), String>, Refused> {
        let (own, into) = (&first.base.repo.full_name, &first.base.repo.default_branch);
        let owner = own.split('/').next().unwrap_or_default();
        let mut numbers = vec![first.number];
        let mut at = first.base.branch.clone();
        while at != *into {
            if numbers.len() >= MAX_LAYERS {
                return Ok(Err(format!("mek lands at most {MAX_LAYERS} layers at once")));
            }
            let query = format!("head={}", wire::encoded(&format!("{owner}:{at}")));
            let found = self.open(&query, 10, own).await?.unwrap_or_default();
            let [below] = found.as_slice() else {
                let at = cut(&at, MAX_LINE);
                return Ok(Err(format!("it is on {at}, which isn't the branch of exactly one open pull request")));
            };
            if numbers.contains(&below.number) {
                return Ok(Err("its branches go round in a circle".to_owned()));
            }
            numbers.insert(0, below.number);
            at.clone_from(&below.base.branch);
        }
        let mut top = first.head.branch.clone();
        loop {
            let Some(found) = self.open(&format!("base={}", wire::encoded(&top)), LISTED, own).await? else {
                return Ok(Ok((numbers, true)));
            };
            match found.as_slice() {
                [above] if numbers.contains(&above.number) => return Ok(Ok((numbers, false))),
                [_] if numbers.len() >= MAX_LAYERS => return Ok(Err(format!("mek lands at most {MAX_LAYERS} layers at once"))),
                [above] => {
                    numbers.push(above.number);
                    top.clone_from(&above.head.branch);
                }
                more => return Ok(Ok((numbers, !more.is_empty()))),
            }
        }
    }
}

impl PullReads {
    /// The stack pull request `number` is in.
    pub async fn stack(&self, repository: &str, number: u64) -> Result<Arc<Stack>, Refused> {
        let repository = self.repository(repository)?;
        let key = Key::Stack(repository.to_string(), number);
        if let Some(Value::Stack(stack)) = self.kept(&key) {
            return Ok(stack);
        }
        let ask = Ask { reads: self, repository, api: self.api(repository).await? };
        let stack = Arc::new(judged(&ask, number).await?);
        self.keep(key, Value::Stack(stack.clone()), KEPT_FOR);
        Ok(stack)
    }
}

async fn judged(ask: &Ask<'_>, number: u64) -> Result<Stack, Refused> {
    let first = ask.layer(number).await?;
    let into = first.base.repo.default_branch.clone();
    if !first.is_one() {
        return Ok(held(&into, format!("gh-{number} isn't an open pull request from a branch of this repository")));
    }
    let (numbers, forks_above) = match ask.numbers(&first).await? {
        Ok(found) => found,
        Err(why) => return Ok(held(&into, format!("gh-{number} is in no stack that can land: {why}"))),
    };
    // A list doesn't say whether GitHub would merge one: each is read on its own.
    let layers = try_join_all(numbers.iter().map(|number| ask.layer(*number))).await?;
    let mut on = into.as_str();
    for layer in &layers {
        if !layer.is_one() || layer.base.branch != on {
            return Ok(held(&into, "the stack changed while mek read it: refresh to read it again".to_owned()));
        }
        on = &layer.head.branch;
    }
    let below = std::iter::once(None).chain(layers.iter().map(|layer| Some(layer.head.sha.as_str())));
    let rules = ask.rules(&into).await?;
    let each = layers.iter().zip(below).map(|(layer, below)| {
        // GitHub says it of the bottom layer itself (`blocked`), and of the others only once they are on the branch.
        let needed = if below.is_some() { rules.approvals } else { 0 };
        try_join3(ask.on(below, &layer.head.sha), ask.seen(&layer.head.sha), ask.unreviewed(needed, layer.number))
    });
    let each = try_join_all(each).await?;
    let mut unknown = Vec::new();
    if !rules.read {
        unknown.push(format!("every check {} requires", cut(&into, MAX_LINE)));
    }
    let bodies = layers.iter().map(|layer| layer.body.clone().unwrap_or_default()).collect();
    let layers = layers.iter().zip(&each).map(|(layer, (on_below, seen, unreviewed))| {
        let verdict = judge(&rules.checks, seen);
        let unseen = (!seen.readable).then_some("mek may not read its commit statuses, and one could be red");
        let stuck = layer.stuck().or(*unreviewed).or(unseen);
        wire::StackLayer {
            number: layer.number,
            title: cut(&layer.title, MAX_LINE),
            head: layer.head.sha.clone(),
            base: layer.base.branch.clone(),
            verdict: verdict.word().to_owned(),
            hold: hold(verdict, *on_below, stuck).map(str::to_owned),
            jobs: 0,
            reused: 0,
        }
    });
    let shown = wire::PullStack { layers: layers.collect(), into, forks_above, hold: None, unknown };
    Ok(Stack { shown, bodies })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeGithub, REPOSITORY, Trouble, sha};
    use mek_core::clock::Fake;
    use serde_json::json;

    /// #1 on the default branch, #2 on it and #3 on that one, each with a passed `ci`, which the default branch requires.
    fn stacked() -> (Arc<PullReads>, Arc<FakeGithub>) {
        let clock = Arc::new(Fake::at_unix(1_800_000_000));
        let pem = mek_testkit::rsa_key();
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        github.pull(1, &sha(1), &sha(100), &sha(99));
        github.pull_into("pr-1", 2, &sha(2), &sha(90), &sha(90));
        github.pull_into("pr-2", 3, &sha(3), &sha(91), &sha(91));
        github.parents_of(&sha(2), &[sha(1)]);
        github.parents_of(&sha(3), &[sha(2)]);
        github.require("ci", Some(5));
        for n in 1..=3 {
            passed(&github, n);
        }
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (receiver, _) = crate::start(settings, github.clone(), clock, mek_client::TokioSleeper);
        (receiver.pulls(), github)
    }

    fn passed(github: &FakeGithub, n: u8) {
        github.other_check(json!({"head_sha": sha(n), "name": "ci", "app": {"id": 5, "name": "GitHub Actions"}, "status": "completed", "conclusion": "success"}));
    }

    async fn read(reads: &PullReads, number: u64) -> wire::PullStack {
        reads.forget(&reads.served(REPOSITORY).expect("served"));
        reads.stack(REPOSITORY, number).await.expect("a stack").shown.clone()
    }

    fn holds(stack: &wire::PullStack) -> Vec<(u64, &str, Option<&str>)> {
        stack.layers.iter().map(|l| (l.number, l.verdict.as_str(), l.hold.as_deref())).collect()
    }

    #[tokio::test]
    async fn every_layer_finds_the_same_green_stack() {
        let (reads, github) = stacked();
        for number in 1..=3 {
            let stack = read(&reads, number).await;
            assert_eq!(holds(&stack), [(1, "green", None), (2, "green", None), (3, "green", None)]);
            assert_eq!((stack.into.as_str(), stack.forks_above, stack.hold, stack.unknown), ("trunk", false, None, vec![]));
            assert_eq!(stack.layers[1].base, "pr-1");
        }
        let asked = github.requests();
        reads.stack(REPOSITORY, 3).await.expect("kept");
        assert_eq!(github.requests(), asked);
    }

    #[tokio::test]
    async fn a_layer_is_held_by_its_checks_its_place_and_github() {
        let (reads, github) = stacked();
        // #1 waits for a workflow whose first job isn't a check yet; an App that posts nothing holds nothing.
        github.suite(json!({"head_sha": sha(1), "status": "queued", "latest_check_runs_count": 0, "app": {"slug": "github-actions"}}));
        github.suite(json!({"head_sha": sha(3), "status": "queued", "latest_check_runs_count": 0, "app": {"slug": "idle"}}));
        github.status(json!({"head_sha": sha(2), "context": "review", "state": "failure"}));
        github.about(3, json!({"draft": true}));
        let stack = read(&reads, 2).await;
        let waits = Some("a check goes on or a required one isn't there");
        assert_eq!(holds(&stack), [(1, "pending", waits), (2, "red", Some("a check is red")), (3, "green", Some("it is a draft"))]);

        // A push to #1 that #2 doesn't have, with no check yet.
        github.pull(1, &sha(4), &sha(100), &sha(99));
        github.about(3, json!({}));
        github.conflict(3);
        let stack = read(&reads, 2).await;
        assert!(stack.layers[1].hold.as_deref().is_some_and(|why| why.contains("push it on that one first")), "{stack:?}");
        assert_eq!(
            (stack.layers[0].verdict.as_str(), stack.layers[2].hold.as_deref()),
            ("pending", Some("it conflicts with the branch it is on"))
        );
    }

    #[tokio::test]
    async fn a_required_check_of_another_app_or_a_skipped_one_is_not_there() {
        let (reads, github) = stacked();
        github.require("ci", Some(6));
        assert!(read(&reads, 1).await.layers.iter().all(|l| l.verdict == "pending"));
        let (reads, github) = stacked();
        github.require("gate", None);
        for n in 1..=3 {
            github.other_check(json!({"head_sha": sha(n), "name": "gate", "status": "completed", "conclusion": if n == 2 { "skipped" } else { "success" }}));
        }
        assert_eq!(read(&reads, 1).await.layers.iter().map(|l| l.verdict.clone()).collect::<Vec<_>>(), ["green", "pending", "green"]);
    }

    #[tokio::test]
    async fn what_cant_be_read_is_said_and_a_failure_is_no_stack() {
        let (reads, github) = stacked();
        let (rules, two) = ("/repos/octo/repo/rules", format!("/repos/octo/repo/commits/{}/status", sha(2)));
        github.trouble(Trouble::Forbidden(rules));
        github.trouble(Trouble::Forbidden(Box::leak(two.into_boxed_str())));
        let stack = read(&reads, 1).await;
        assert_eq!(stack.unknown, ["every check trunk requires"]);
        assert_eq!(stack.layers[1].verdict, "pending", "a status could be red");
        assert!(stack.layers[1].hold.as_deref().is_some_and(|why| why.contains("commit statuses")), "{stack:?}");
        assert!(stack.layers[0].hold.is_none());
        github.unbreak();
        github.trouble(Trouble::Broken(rules));
        reads.forget(&reads.served(REPOSITORY).expect("served"));
        assert!(matches!(reads.stack(REPOSITORY, 1).await, Err(Refused::Github(_))));
    }

    /// GitHub says nothing of it while the layer is on the branch below.
    #[tokio::test]
    async fn an_upper_layer_needs_the_reviews_the_default_branch_requires() {
        let (reads, github) = stacked();
        github.require_approvals(1);
        let approved = |who: &str| json!({"user": {"login": who}, "author_association": "MEMBER", "state": "APPROVED"});
        github.reviewed(3, approved("ana"));
        let stack = read(&reads, 3).await;
        let held: Vec<bool> = stack.layers.iter().map(|l| l.hold.is_some()).collect();
        assert_eq!(held, [false, true, false], "{stack:?}");
        github.reviewed(2, approved("bo"));
        assert!(read(&reads, 3).await.layers.iter().all(|l| l.hold.is_none()));
    }

    #[tokio::test]
    async fn a_branch_that_two_share_ends_the_stack_and_a_fork_is_no_layer() {
        let (reads, github) = stacked();
        github.pull_into("pr-2", 4, &sha(4), &sha(91), &sha(91));
        let stack = read(&reads, 1).await;
        assert_eq!((stack.layers.len(), stack.forks_above), (2, true));
        github.fork(4);
        let stack = read(&reads, 1).await;
        assert_eq!((stack.layers.len(), stack.forks_above), (3, false));
        let stack = read(&reads, 4).await;
        assert!(stack.layers.is_empty() && stack.hold.is_some());
        // #2's branch is nobody's: #3 is in no stack.
        github.close(2);
        let stack = read(&reads, 3).await;
        assert!(stack.hold.is_some_and(|why| why.contains("it is on pr-2")), "{:?}", stack.layers);
    }
}
