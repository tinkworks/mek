//! What GitHub sends, and who may send it. The endpoint is public, so a stranger's request gets no
//! further than [`Receiver::receive`]'s first line.

use crate::group::queues::{Candidate, Event, MergeQueue};
use crate::queue::{GroupJob, Job, Kind, PullJob, Queue, RunEvent};
use crate::rerun::{self, Remembered, RerunJob};
use crate::settings::Repository;
use crate::time;
use mek_core::clock::SharedClock;
use mek_github_app::WebhookSecret;
use mek_runs::{Commit, RunConclusion, RunStatus};
use mek_settings::trust::Account;
use serde::Deserialize;
use std::sync::Arc;

/// The longest body mek reads. GitHub sends up to 25 MB, but a pull request's event is some 30 KB and
/// its description at most 64 Ki characters.
pub const MAX_DELIVERY: usize = 1 << 20;

/// Actions after which the pull request's commit or its target can be another one.
const ACTIONS: &[&str] = &["edited", "opened", "reopened", "synchronize"];

/// The signature a request claims to have. It proves nothing until [`Receiver::receive`] checks it.
pub use mek_github_app::Signature;

/// What became of a delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// mek will look at the pull request.
    Queued,
    /// Signed, but nothing mek acts on.
    Ignored,
    /// Not signed with the webhook secret.
    Unsigned,
    /// Signed, but not what GitHub documents.
    Malformed,
    /// Too many pull requests wait, or mek is stopping.
    Busy,
}

/// The part of the event mek uses: which pull request, and as which installation to ask about it.
#[derive(Deserialize)]
struct PullRequest {
    action: String,
    number: u64,
    /// The pull request's own fields, of which mek uses `updated_at`, GitHub's timestamp for the update
    /// that fired the event (the push, open, reopen or edit), and what tells a merge queue's candidate.
    /// `None` when the delivery has no `pull_request` object: the event still works, just with no push time.
    #[serde(default, rename = "pull_request")]
    update: Option<PullRequestUpdate>,
    repository: EventRepository,
    installation: Installation,
}

#[derive(Deserialize)]
struct PullRequestUpdate {
    #[serde(default)]
    updated_at: Option<String>,
    /// Who opened it.
    #[serde(default)]
    user: Option<Actor>,
    #[serde(default)]
    head: Option<End>,
    #[serde(default)]
    base: Option<End>,
}

/// Who did something, as GitHub shows an account in an event.
#[derive(Deserialize)]
struct Actor {
    #[serde(default)]
    login: String,
    /// `User`, `Bot` or `Organization`.
    #[serde(default, rename = "type")]
    kind: String,
}

/// The branch a pull request is from or for.
#[derive(Deserialize)]
struct End {
    #[serde(default)]
    sha: String,
    /// Its name, without `refs/heads/`.
    #[serde(default, rename = "ref")]
    branch: String,
    /// `None` when the repository is gone.
    #[serde(default)]
    repo: Option<EventRepository>,
}

/// The part of a `workflow_run` event mek uses: the run, and as which installation to record it.
#[derive(Deserialize)]
struct WorkflowRunEvent {
    action: String,
    workflow_run: WorkflowRun,
    repository: EventRepository,
    installation: Installation,
}

#[derive(Deserialize)]
struct WorkflowRun {
    id: u64,
    /// What started the run: only a `push` run is one of main's.
    event: String,
    /// The workflow's file: only [`CI_WORKFLOW`]'s runs are main's verdicts.
    path: String,
    /// The run's name: one the bisect started says so (`bisect::title`).
    #[serde(default)]
    display_title: String,
    head_branch: String,
    head_sha: String,
    #[serde(default)]
    conclusion: Option<String>,
    run_attempt: i32,
}

/// The workflow whose runs on main are main's verdicts. Others (bazel.yml, deploy.yml) also run on a
/// push to main; recorded, a green one would pass for the commit where CI failed.
pub(crate) const CI_WORKFLOW: &str = ".github/workflows/ci.yml";

/// The part of a `merge_group` event mek uses: the group's commit and the queue's base, and as which
/// installation to ask about them.
#[derive(Deserialize)]
struct MergeGroupEvent {
    action: String,
    merge_group: MergeGroup,
    repository: EventRepository,
    installation: Installation,
}

#[derive(Deserialize)]
struct MergeGroup {
    head_sha: String,
    /// The queue's branch: a name, which anyone with push access can also give a branch. Only a hint.
    #[serde(default)]
    head_ref: String,
    base_sha: String,
    base_ref: String,
    #[serde(default)]
    head_commit: Option<HeadCommit>,
}

/// The group's commit as the event shows it: only its time, when the queue made it.
#[derive(Deserialize)]
struct HeadCommit {
    #[serde(default)]
    timestamp: Option<String>,
}

/// The `merge_group` action that asks for checks. The other, `destroyed`, needs nothing: a group's checks
/// sit on its own commit, which nothing else has.
const CHECKS_REQUESTED: &str = "checks_requested";

/// The part of a `push` event mek uses: which repository, and as which installation to fetch it.
#[derive(Deserialize)]
struct PushEvent {
    /// The ref that moved, `refs/heads/<branch>` for a branch.
    #[serde(rename = "ref", default)]
    pushed: Option<String>,
    /// The commit it moved to.
    #[serde(default)]
    after: Option<String>,
    #[serde(default)]
    sender: Option<Actor>,
    /// The commit it moved to; `None` when the ref was deleted.
    #[serde(default)]
    head_commit: Option<HeadCommit>,
    repository: EventRepository,
    installation: Installation,
}

#[derive(Deserialize)]
pub(crate) struct EventRepository {
    full_name: String,
    /// What the event says is the default branch: a hint, which the worker checks with GitHub.
    #[serde(default)]
    default_branch: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Installation {
    id: u64,
}

/// What an operator can do for a tenant that has no owner: mek#510, not built yet.
const OPERATOR: &str = "mek#510 adds an operator command to found the owner by hand; it is not built yet";

/// How an installation's first owner came out.
enum Settled {
    Recorded(crate::founding::Recorded),
    /// GitHub says the installer is not an active owner.
    NotOwner,
    /// GitHub won't say, or says what can't be read.
    Unknowable(&'static str),
    GitHubFailed,
    TimedOut,
}

/// Logs, when dropped before the store answered, that an installation's first owner may not be recorded: GitHub
/// hung up first. GitHub delivers again only by hand.
struct Unanswered<'a> {
    delivery: &'a str,
    done: bool,
}

impl Drop for Unanswered<'_> {
    fn drop(&mut self) {
        if !self.done {
            tracing::error!(
                delivery = self.delivery,
                "an installation's first owner was not recorded before the delivery ended: deliver it again"
            );
        }
    }
}

/// Takes deliveries. Made by [`start`](crate::start).
pub struct Receiver {
    /// The app's reads of pull requests, over the same client.
    pub(crate) pulls: Arc<crate::pulls::PullReads>,
    pub(crate) secret: WebhookSecret,
    pub(crate) repositories: Vec<Repository>,
    pub(crate) queue: Arc<Queue>,
    /// The merge queues whose candidates mek judges.
    pub(crate) queues: Vec<Arc<dyn MergeQueue>>,
    pub(crate) clock: SharedClock,
    /// The App's own number: another App's checks aren't mek's to run again.
    pub(crate) app_id: u64,
    /// The worker forgets one that it could do nothing with.
    pub(crate) suites: Arc<Remembered>,
    /// Where the pushes are recorded, to tell which mirrors are behind.
    pub(crate) mirrors: mek_git::status::Watch,
    /// Where an installation's first owner is recorded. Without one, installations are ignored.
    pub(crate) founding: Option<Founding>,
    /// For asking who owns an organization before its first owner is recorded.
    pub(crate) github: Arc<crate::api::Github>,
}

/// How long finding out who installed the App and recording them may take, all of it (a token, the membership and
/// the store), before the delivery is answered [`Answer::Busy`]: GitHub waits ten
/// seconds for an answer, and gives up on a delivery that has none. The commit may still land afterwards,
/// which is harmless: a delivery again finds the owner and is kept.
pub(crate) const FOUNDING_LIMIT: std::time::Duration = std::time::Duration::from_secs(4);

/// The trust store that records first owners, and a way to wait that tests can make instant.
pub(crate) struct Founding {
    pub(crate) store: Arc<dyn mek_settings::trust::Store>,
    pub(crate) pause: Box<dyn Fn(std::time::Duration) -> mek_core::cache::BoxFut<'static, ()> + Send + Sync>,
}

impl Receiver {
    /// What the app reads of pull requests, over this App's client and budget.
    #[must_use]
    pub fn pulls(&self) -> Arc<crate::pulls::PullReads> {
        self.pulls.clone()
    }

    /// Who the logins of the trust ladder are on GitHub, asked over this App's client and budget.
    #[must_use]
    pub fn accounts(&self) -> crate::accounts::Accounts {
        crate::accounts::Accounts::of(self.github.clone())
    }

    /// Records each push in `mirrors`, the worker's store's ([`mek_git::Store::watch`]).
    #[must_use]
    pub fn with_mirrors(mut self, mirrors: mek_git::status::Watch) -> Self {
        self.mirrors = mirrors;
        self
    }

    /// Records installations' first owners in `store` (docs/platform.md, "Trust ladder"). `sleeper` times
    /// the limit on the store (4 seconds): the tokio timer in production, a fake in tests.
    #[must_use]
    pub fn with_founding(mut self, store: Arc<dyn mek_settings::trust::Store>, sleeper: impl mek_core::retry::Sleeper + 'static) -> Self {
        let sleeper = Arc::new(sleeper);
        let pause = move |d| -> mek_core::cache::BoxFut<'static, ()> {
            let sleeper = sleeper.clone();
            Box::pin(async move { sleeper.sleep(d).await })
        };
        self.founding = Some(Founding { store, pause: Box::new(pause) });
        self
    }

    /// [`receive`](Self::receive), and an `installation` delivery too: recording its first owner waits on
    /// the store, so this is async. A store that fails or takes over 4 seconds answers
    /// [`Answer::Busy`], and GitHub can deliver again. `delivery` is `X-GitHub-Delivery`, for the log only.
    pub async fn deliver(&self, signature: &Signature, event: Option<&[u8]>, delivery: Option<&[u8]>, body: &[u8]) -> Answer {
        if event != Some(b"installation") {
            return self.receive(signature, event, body);
        }
        if !self.secret.verify(signature, body) {
            return Answer::Unsigned;
        }
        self.receive_installation(delivery, body).await
    }

    async fn receive_installation(&self, delivery: Option<&[u8]>, body: &[u8]) -> Answer {
        use crate::founding::{Founder, Recorded};
        let Ok(event) = serde_json::from_slice::<crate::founding::InstallationEvent>(body) else { return Answer::Malformed };
        let Some(founding) = &self.founding else { return Answer::Ignored };
        // The header isn't signed: it is logged only if it looks like the id GitHub makes.
        let delivery = delivery
            .filter(|id| id.len() == 36 && id.iter().all(|b| b.is_ascii_hexdigit() || *b == b'-'))
            .map_or_else(String::new, |id| String::from_utf8_lossy(id).into_owned());
        let (tenant, owner, organization) = match event.founder(self.app_id) {
            Founder::NotCreated => return Answer::Ignored,
            Founder::Unknown(why) => {
                tracing::info!(why, delivery, "an installation's installer can't be told: no owner is recorded");
                return Answer::Ignored;
            }
            Founder::Owner { tenant, owner, organization } => (tenant, owner, organization),
        };
        if event.approved_for_another() {
            tracing::info!(delivery, "an installation was approved for a requester: its approver is the owner");
        }
        // GitHub hanging up drops this future: the guard writes the line then too.
        let mut waiting = Unanswered { delivery: &delivery, done: false };
        // One limit for all of it: GitHub's ten seconds are for the whole delivery.
        let settled = {
            use futures_util::future::{Either, select};
            let work = std::pin::pin!(self.settle(founding, &tenant, &owner, organization));
            let limit = (founding.pause)(FOUNDING_LIMIT);
            match select(work, limit).await {
                Either::Left((settled, _)) => settled,
                Either::Right(((), _)) => Settled::TimedOut,
            }
        };
        waiting.done = true;
        match settled {
            Settled::Recorded(Recorded::New) => {
                tracing::info!(delivery, "an installation made its tenant's first owner");
                Answer::Ignored
            }
            Settled::Recorded(Recorded::Kept) => Answer::Ignored,
            Settled::Recorded(Recorded::OtherAccount) => {
                // No names: the delivery id finds it in GitHub's "Recent deliveries".
                tracing::warn!(
                    delivery,
                    "an installation's account has the login of a tenant another GitHub account founded (a renamed or reused \
                     login, mek#509): no owner is recorded and none of that tenant's levels are its. {OPERATOR}"
                );
                Answer::Ignored
            }
            Settled::NotOwner => {
                tracing::info!(delivery, "the installer is not an active owner of the organization: no owner is recorded. {OPERATOR}");
                Answer::Ignored
            }
            Settled::Unknowable(why) => {
                tracing::warn!(why, delivery, "who installed the App on an organization can't be told: no owner is recorded. {OPERATOR}");
                Answer::Ignored
            }
            Settled::Recorded(Recorded::Failed) => {
                tracing::error!(delivery, "the trust store failed while recording an installation's first owner: deliver it again");
                Answer::Busy
            }
            Settled::GitHubFailed => {
                tracing::error!(delivery, "GitHub failed while asking who installed the App: deliver it again");
                Answer::Busy
            }
            Settled::TimedOut => {
                tracing::error!(
                    delivery,
                    "GitHub or the trust store did not answer in time to record an installation's first owner: deliver it again"
                );
                Answer::Busy
            }
        }
    }

    /// Asks GitHub, for an organization, and records the owner if GitHub says they are one. Nobody is recorded
    /// on any other answer.
    async fn settle(&self, founding: &Founding, tenant: &Account, owner: &Account, organization: Option<u64>) -> Settled {
        use crate::api::Installer;
        if let Some(installation) = organization {
            match self.github.installer(installation, tenant.login.as_str(), owner.login.as_str()).await {
                Ok(Installer::Owner) => {}
                Ok(Installer::NotOwner) => return Settled::NotOwner,
                Ok(Installer::Unknowable(why)) => return Settled::Unknowable(why),
                Err(_) => return Settled::GitHubFailed,
            }
        }
        Settled::Recorded(crate::founding::record(founding.store.as_ref(), tenant, owner).await)
    }

    /// Checks the signature over the exact bytes, then reads them. `event` is the `X-GitHub-Event`
    /// header, which the signature doesn't cover: it can only make mek ignore a delivery.
    pub fn receive(&self, signature: &Signature, event: Option<&[u8]>, body: &[u8]) -> Answer {
        if !self.secret.verify(signature, body) {
            return Answer::Unsigned;
        }
        match event {
            Some(b"pull_request") => self.receive_pull_request(body),
            Some(b"workflow_run") => self.receive_workflow_run(body),
            Some(b"merge_group") => self.receive_merge_group(body),
            Some(b"push") => self.receive_push(body),
            Some(b"check_run") => self.receive_rerun(None, body),
            Some(b"check_suite") => self.receive_rerun(Some(*signature.as_bytes()), body),
            _ => Answer::Ignored,
        }
    }

    fn receive_pull_request(&self, body: &[u8]) -> Answer {
        let Ok(event) = serde_json::from_slice::<PullRequest>(body) else { return Answer::Malformed };
        if !ACTIONS.contains(&event.action.as_str()) {
            return Answer::Ignored;
        }
        // From here on the name is the one in mek's settings, not the one that was sent.
        let Some(repository) = self.repositories.iter().find(|r| r.is(&event.repository.full_name)) else { return Answer::Ignored };
        let receipt = time::unix_ms(&*self.clock);
        let push_time = event.update.as_ref().and_then(|update| update.updated_at.as_deref()).and_then(time::rfc3339_ms);
        // A candidate is judged as one, not as a pull request too: both would answer on the one commit.
        let kind = event.update.as_ref().and_then(|update| self.bot_pull(repository, update, push_time)).unwrap_or(Kind::Pull(PullJob {
            number: event.number,
            push_time,
            receipt,
        }));
        let job = Job { repository: repository.clone(), kind, installation: event.installation.id };
        if self.queue.push(job) { Answer::Queued } else { Answer::Busy }
    }

    fn receive_workflow_run(&self, body: &[u8]) -> Answer {
        let Ok(event) = serde_json::from_slice::<WorkflowRunEvent>(body) else { return Answer::Malformed };
        // The action is mek's status: `requested`, `in_progress` or `completed`. The others are ignored.
        let Some(status) = RunStatus::parse(&event.action) else { return Answer::Ignored };
        // Only a run a push started covers main's merges. A run the bisect started (`workflow_dispatch`)
        // is also on the default branch, at its newest commit, but tests an older merge: recorded, it
        // would pass for main's newest commit, and its `requested` would replace a waiting push run.
        // The end of one the bisect started is its next step, never recorded; the name is a hint that the
        // worker checks with GitHub.
        let bisects = match event.workflow_run.event.as_str() {
            _ if event.workflow_run.path != CI_WORKFLOW => return Answer::Ignored,
            "push" => None,
            "workflow_dispatch" if status == RunStatus::Completed => match crate::bisect::title(&event.workflow_run.display_title) {
                Some(title) => Some(title.red),
                None => return Answer::Ignored,
            },
            _ => return Answer::Ignored,
        };
        let conclusion = match event.workflow_run.conclusion.as_deref() {
            None => None,
            Some(text) => match RunConclusion::parse(text) {
                Some(conclusion) => Some(conclusion),
                None => return Answer::Malformed,
            },
        };
        let Some(head_sha) = Commit::new(&event.workflow_run.head_sha) else { return Answer::Malformed };
        let Some(repository) = self.repositories.iter().find(|r| r.is(&event.repository.full_name)) else { return Answer::Ignored };
        let run = RunEvent {
            run: event.workflow_run.id,
            head_branch: event.workflow_run.head_branch,
            head_sha,
            status,
            conclusion,
            attempt: event.workflow_run.run_attempt,
            bisects,
        };
        let job = Job { repository: repository.clone(), kind: Kind::Run(run), installation: event.installation.id };
        if self.queue.push(job) { Answer::Queued } else { Answer::Busy }
    }

    fn receive_merge_group(&self, body: &[u8]) -> Answer {
        let Ok(event) = serde_json::from_slice::<MergeGroupEvent>(body) else { return Answer::Malformed };
        if event.action != CHECKS_REQUESTED {
            return Answer::Ignored;
        }
        let group = event.merge_group;
        let (Some(head), Some(base)) = (Commit::new(&group.head_sha), Commit::new(&group.base_sha)) else { return Answer::Malformed };
        let Some(repository) = self.repositories.iter().find(|r| r.is(&event.repository.full_name)) else { return Answer::Ignored };
        let made = group.head_commit.and_then(|commit| commit.timestamp).as_deref().and_then(time::rfc3339_ms);
        let asked = Event::Group(Candidate { head, head_ref: group.head_ref, base: Some(base), base_ref: group.base_ref, made });
        let Some(kind) = self.candidate(&asked) else { return Answer::Ignored };
        let job = Job { repository: repository.clone(), kind, installation: event.installation.id };
        if self.queue.push(job) { Answer::Queued } else { Answer::Busy }
    }

    /// The job for a delivery that is about a merge queue's candidate, if one of the queues says so.
    fn candidate(&self, event: &Event<'_>) -> Option<Kind> {
        self.queues.iter().find_map(|queue| {
            let candidate = queue.recognize(event)?;
            Some(Kind::Group(GroupJob { queue: queue.clone(), candidate, receipt: time::unix_ms(&*self.clock) }))
        })
    }

    /// [`Receiver::candidate`] for a pull request, if a bot opened it from a branch of `repository` itself.
    fn bot_pull(&self, repository: &Repository, update: &PullRequestUpdate, made: Option<i64>) -> Option<Kind> {
        let author = update.user.as_ref().filter(|user| user.kind == "Bot")?;
        let (head, base) = (update.head.as_ref()?, update.base.as_ref()?);
        if !head.repo.as_ref().is_some_and(|from| repository.is(&from.full_name)) {
            return None;
        }
        let (head_ref, base_ref) = (format!("refs/heads/{}", head.branch), format!("refs/heads/{}", base.branch));
        let head = Commit::new(&head.sha)?;
        self.candidate(&Event::BotPull { author: &author.login, head: &head, head_ref: &head_ref, base_ref: &base_ref, made })
    }

    /// [`Receiver::candidate`] for a push that moved a branch other than the `default` one (as `refs/heads/<name>`) to a
    /// commit. An event that doesn't say which is the default is no candidate's.
    fn pushed_candidate(&self, event: &PushEvent, default: Option<&str>) -> Option<Kind> {
        let branch = event.pushed.as_deref().filter(|name| name.starts_with("refs/heads/"))?;
        if default.is_none_or(|default| default == branch) {
            return None;
        }
        // A deleted branch moves to no commit: all zeros.
        let after = event.after.as_deref().filter(|after| after.bytes().any(|b| b != b'0')).and_then(Commit::new)?;
        let sender = event.sender.as_ref().map(|sender| sender.login.as_str());
        let made = event.head_commit.as_ref().and_then(|commit| commit.timestamp.as_deref()).and_then(time::rfc3339_ms);
        self.candidate(&Event::Push { branch, after: &after, sender, made })
    }

    /// A push to any ref: the mirror fetches every ref as it is then, so the event says only which repository. A push
    /// to the default branch, as the event names it, also asks for the run of the jobs that write what pull
    /// requests read ([`Kind::Push`]); the worker asks GitHub which branch is the default and what its newest
    /// commit is, so a delivery that lies makes mek look, never run something else. A push to another branch can be a
    /// merge queue's candidate.
    fn receive_push(&self, body: &[u8]) -> Answer {
        let Ok(event) = serde_json::from_slice::<PushEvent>(body) else { return Answer::Malformed };
        let Some(repository) = self.repositories.iter().find(|r| r.is(&event.repository.full_name)) else { return Answer::Ignored };
        let job = |kind| Job { repository: repository.clone(), kind, installation: event.installation.id };
        let default = event.repository.default_branch.as_deref().map(|branch| format!("refs/heads/{branch}"));
        let candidate = self.pushed_candidate(&event, default.as_deref());
        if let (Some(name), Some(reference), Some(after)) =
            (mek_git::Name::parse(&repository.to_string()), event.pushed.clone(), event.after)
        {
            let to_default = default.as_ref() == Some(&reference);
            let delivery = mek_git::status::Delivery { at_ms: time::unix_ms(&*self.clock), reference, after };
            self.mirrors.delivered(&name, delivery, to_default);
        }
        let mut queued = self.queue.push(job(Kind::Mirror));
        if default.is_some() && default == event.pushed {
            queued &= self.queue.push(job(Kind::Push));
        }
        if let Some(candidate) = candidate {
            queued &= self.queue.push(job(candidate));
        }
        if queued { Answer::Queued } else { Answer::Busy }
    }

    /// "Re-run" on one check, or on all of a commit's: then `suite` is the event's signature, as nothing else tells
    /// a copy of it from another click.
    fn receive_rerun(&self, suite: Option<[u8; 32]>, body: &[u8]) -> Answer {
        let (head, pressed, repository, installation) = match rerun::read(suite.is_some(), body, self.app_id) {
            rerun::Event::NotOurs => return Answer::Ignored,
            rerun::Event::Malformed => return Answer::Malformed,
            rerun::Event::Rerun { head, pressed, repository, installation } => (head, pressed, repository, installation),
        };
        let Some(repository) = self.repositories.iter().find(|r| r.is(&repository.full_name)) else { return Answer::Ignored };
        if suite.is_some_and(|signature| self.suites.has(&signature)) {
            return Answer::Ignored;
        }
        let kind = Kind::Rerun(RerunJob { head, pressed, receipt: time::unix_ms(&*self.clock), suite });
        if !self.queue.push(Job { repository: repository.clone(), kind, installation: installation.id }) {
            return Answer::Busy;
        }
        if let Some(signature) = suite {
            self.suites.add(signature);
        }
        Answer::Queued
    }

    /// How many deliveries wait for the worker.
    pub fn waiting(&self) -> usize {
        self.queue.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{self, REPOSITORY, delivery, group_delivery, run_delivery, sha, sign};
    use mek_core::cache::BoxFut;
    use mek_settings::action::Entry;
    use mek_settings::action::{Name, Principal};
    use mek_settings::trust::{Accepted, Account, Bind, ChangeError, Ladder, Level, StoreError, Transfer};
    use serde_json::json;

    fn receiver() -> Receiver {
        app().0
    }

    /// A receiver whose GitHub is the fake, which says `olive` owns `acme` (the installation event's).
    fn app() -> (Receiver, Arc<fake::FakeGithub>) {
        let pem = mek_testkit::rsa_key();
        let clock: SharedClock = Arc::new(mek_core::clock::Fake::default());
        let github = Arc::new(fake::FakeGithub::new(&pem, clock.clone()));
        github.member("acme", "olive", "admin", "active");
        let (receiver, _worker) = crate::start(
            fake::FakeGithub::settings(&pem, "https://api.github.com"),
            github.clone(),
            clock,
            mek_core::retry::Instant::default(),
        );
        (receiver, github)
    }

    fn send(receiver: &Receiver, event: &str, body: &[u8]) -> Answer {
        receiver.receive(&Signature::parse(sign(body).as_bytes()).expect("a signature"), Some(event.as_bytes()), body)
    }

    /// A trust store whose `found` fails, or never answers.
    struct Stuck {
        fails: bool,
    }

    impl mek_settings::trust::Store for Stuck {
        fn level<'a>(&'a self, _: &'a Name, _: &'a Name) -> BoxFut<'a, Result<Level, StoreError>> {
            unimplemented!("not used")
        }
        fn members<'a>(&'a self, _: &'a Name) -> BoxFut<'a, Result<Vec<(Name, Level)>, StoreError>> {
            unimplemented!("not used")
        }
        fn level_of_account<'a>(&'a self, _: &'a Account, _: &'a Account) -> BoxFut<'a, Result<Level, ChangeError>> {
            unimplemented!("not used")
        }
        fn found<'a>(&'a self, _: &'a Account, _: &'a Account) -> BoxFut<'a, Result<Entry, ChangeError>> {
            if self.fails { Box::pin(async { Err(ChangeError::Store("down".to_owned())) }) } else { Box::pin(std::future::pending()) }
        }
        fn change_as<'a>(
            &'a self,
            _: &'a Name,
            _: &'a Principal,
            _: &'a Name,
            _: Level,
            _: Option<Bind>,
        ) -> BoxFut<'a, Result<Entry, ChangeError>> {
            unimplemented!("not used")
        }
        fn ladders(&self) -> BoxFut<'_, Result<Vec<Ladder>, StoreError>> {
            unimplemented!("not used")
        }
        fn bind_owner<'a>(&'a self, _: &'a Account, _: &'a Account) -> BoxFut<'a, Result<(), ChangeError>> {
            unimplemented!("not used")
        }
        fn undo<'a>(&'a self, _: &'a Name, _: &'a Principal, _: u64) -> BoxFut<'a, Result<Entry, ChangeError>> {
            unimplemented!("not used")
        }
        fn transfer<'a>(&'a self, _: &'a Name) -> BoxFut<'a, Result<Option<Transfer>, StoreError>> {
            unimplemented!("not used")
        }
        fn start_transfer<'a>(&'a self, _: &'a Name, _: &'a Principal, _: &'a Name) -> BoxFut<'a, Result<Entry, ChangeError>> {
            unimplemented!("not used")
        }
        fn withdraw_transfer<'a>(&'a self, _: &'a Name, _: &'a Principal) -> BoxFut<'a, Result<Entry, ChangeError>> {
            unimplemented!("not used")
        }
        fn accept_transfer_as<'a>(&'a self, _: &'a Name, _: &'a Principal, _: Option<Bind>) -> BoxFut<'a, Result<Accepted, ChangeError>> {
            unimplemented!("not used")
        }
    }

    /// A timer that answers at once and keeps what it was asked for.
    struct Shared(Arc<mek_core::retry::Instant>);

    impl mek_core::retry::Sleeper for Shared {
        fn sleep(&self, d: std::time::Duration) -> impl std::future::Future<Output = ()> + Send {
            self.0.sleep(d)
        }
    }

    /// A timer that never fires.
    struct Never;

    impl mek_core::retry::Sleeper for Never {
        fn sleep(&self, _: std::time::Duration) -> impl std::future::Future<Output = ()> + Send {
            std::future::pending()
        }
    }

    const DELIVERY: &[u8] = b"0b5e6f10-0000-4000-8000-00000000abcd";

    fn installation(receiver: &Receiver) -> impl std::future::Future<Output = Answer> + '_ {
        let body = fake::installation_event("created").to_string().into_bytes();
        async move {
            let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
            receiver.deliver(&signature, Some(b"installation"), Some(DELIVERY), &body).await
        }
    }

    fn logged() -> String {
        String::from_utf8(crate::worker::tests::LOG.take()).expect("text")
    }

    /// A store that fails answers at once, so GitHub can deliver again; the line names the delivery, not people.
    #[tokio::test]
    async fn a_store_that_fails_is_busy_and_logged() {
        crate::worker::tests::keep_logs();
        let receiver = receiver().with_founding(Arc::new(Stuck { fails: true }), Never);
        assert_eq!(installation(&receiver).await, Answer::Busy);
        let log = logged();
        assert!(log.contains("the trust store failed") && log.contains("0b5e6f10-0000-4000-8000-00000000abcd"), "{log}");
        assert!(!log.contains("olive") && !log.contains("acme"), "{log}");
    }

    /// A store that never answers is given up on when the limit has passed, by the sleeper and not the wall.
    #[tokio::test]
    async fn a_store_that_stalls_is_busy_after_the_limit_and_logged() {
        crate::worker::tests::keep_logs();
        let sleeper = Arc::new(mek_core::retry::Instant::default());
        let receiver = receiver().with_founding(Arc::new(Stuck { fails: false }), Shared(sleeper.clone()));
        assert_eq!(installation(&receiver).await, Answer::Busy);
        assert_eq!(sleeper.recorded(), [FOUNDING_LIMIT]);
        assert!(FOUNDING_LIMIT < std::time::Duration::from_secs(10), "GitHub gives up at ten seconds");
        let log = logged();
        assert!(log.contains("did not answer in time") && log.contains("0b5e6f10-0000-4000-8000-00000000abcd"), "{log}");
    }

    /// GitHub hanging up drops the future while the store is still working: the log says so.
    #[test]
    fn a_delivery_dropped_while_the_store_works_is_logged() {
        use futures_util::FutureExt as _;
        crate::worker::tests::keep_logs();
        let receiver = receiver().with_founding(Arc::new(Stuck { fails: false }), Never);
        assert_eq!(installation(&receiver).now_or_never(), None);
        let log = logged();
        assert!(log.contains("not recorded before the delivery ended") && log.contains("0b5e6f10-0000-4000-8000-00000000abcd"), "{log}");
    }

    /// The header isn't signed: what isn't an id GitHub makes is not logged.
    #[tokio::test]
    async fn a_delivery_header_that_is_no_id_is_not_logged() {
        crate::worker::tests::keep_logs();
        let receiver = receiver().with_founding(Arc::new(Stuck { fails: true }), Never);
        let body = fake::installation_event("created").to_string().into_bytes();
        let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
        let answer = receiver.deliver(&signature, Some(b"installation"), Some(b"forged\nline"), &body).await;
        assert_eq!(answer, Answer::Busy);
        assert!(!logged().contains("forged"));
    }

    /// The example in GitHub's documentation ("Validating webhook deliveries").
    #[test]
    fn githubs_own_example_verifies() {
        let mut receiver = receiver();
        receiver.secret = WebhookSecret::new("It's a Secret to Everybody").expect("long enough");
        let signature = Signature::parse(b"sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17").expect("hex");
        assert_eq!(receiver.receive(&signature, Some(b"ping"), b"Hello, World!"), Answer::Ignored);
        assert_eq!(receiver.receive(&signature, Some(b"ping"), b"Hello, World?"), Answer::Unsigned);
    }

    #[test]
    fn a_delivery_for_an_allowed_pull_request_is_queued_once() {
        let receiver = receiver();
        let body = delivery("opened", 5);
        assert_eq!(send(&receiver, "pull_request", &body), Answer::Queued);
        assert_eq!(send(&receiver, "pull_request", &body), Answer::Queued, "a duplicate is fine");
        assert_eq!(send(&receiver, "pull_request", &delivery("synchronize", 5)), Answer::Queued);
        assert_eq!(receiver.waiting(), 1);
    }

    /// `serde_json` stops at 128 levels where mek reads, and skips the rest without recursion. This would end the
    /// process if that changed, as a feature of it that another crate turns on could do.
    #[test]
    fn deep_json_with_a_good_signature_doesnt_end_the_process() {
        let receiver = receiver();
        for open in ["[", r#"{"a":"#] {
            let deep = open.repeat((MAX_DELIVERY / open.len()).saturating_sub(100));
            for body in [format!(r#"{{"x":{deep}"#), format!(r#"{{"installation":{deep}"#), format!(r#"{{"action":{deep}"#), deep] {
                assert_eq!(send(&receiver, "pull_request", body.as_bytes()), Answer::Malformed);
            }
        }
    }

    /// The signature is checked first: without the right one, a body that isn't even JSON gets the
    /// same answer as a good one.
    #[test]
    fn a_wrong_signature_is_refused_before_the_body_is_read() {
        let receiver = receiver();
        let good = delivery("opened", 5);
        let other = Signature::parse(sign(b"something else").as_bytes()).expect("a signature");
        for body in [good.as_slice(), b"{", b"", &[0xff; 64]] {
            assert_eq!(receiver.receive(&other, Some(b"pull_request"), body), Answer::Unsigned);
        }
        for header in ["", "sha256=", "sha1=0123", &sign(&good)[1..], &sign(&good)[..70], &format!("{}0", sign(&good))] {
            assert!(Signature::parse(header.as_bytes()).is_none(), "{header}");
        }
        assert!(Signature::parse(format!("sha256={}", "g".repeat(64)).as_bytes()).is_none());
        assert_eq!(receiver.waiting(), 0);
    }

    #[test]
    fn everything_else_is_ignored() {
        let receiver = receiver();
        for event in ["ping", "status", "pull_request_review"] {
            assert_eq!(send(&receiver, event, &delivery("opened", 5)), Answer::Ignored, "{event}");
        }
        for action in ["closed", "labeled", "assigned", ""] {
            assert_eq!(send(&receiver, "pull_request", &delivery(action, 5)), Answer::Ignored, "{action}");
        }
        let in_repository = |name: &str| {
            json!({"action": "opened", "number": 5, "repository": {"full_name": name}, "installation": {"id": 1}}).to_string().into_bytes()
        };
        for other in ["octo/other", "octo/repo2", "evil/repo", "../../x", ""] {
            assert_eq!(send(&receiver, "pull_request", &in_repository(other)), Answer::Ignored, "{other}");
        }
        assert_eq!(receiver.waiting(), 0);
        assert_eq!(send(&receiver, "pull_request", &in_repository(&REPOSITORY.to_uppercase())), Answer::Queued, "names ignore case");
    }

    #[test]
    fn a_signed_body_that_is_no_pull_request_event_is_malformed() {
        let receiver = receiver();
        let deep = "[".repeat(100_000);
        let bodies =
            ["", "null", "{}", r#"{"action":"opened","number":-1}"#, r#"{"action":"opened","number":99999999999999999999}"#, &deep];
        for body in bodies {
            assert_eq!(send(&receiver, "pull_request", body.as_bytes()), Answer::Malformed, "{}", &body[..body.len().min(60)]);
        }
    }

    #[test]
    fn a_workflow_run_delivery_is_queued() {
        let receiver = receiver();
        assert_eq!(send(&receiver, "workflow_run", &run_delivery("requested", 1, "trunk", &sha(2), None)), Answer::Queued);
        assert_eq!(send(&receiver, "workflow_run", &run_delivery("in_progress", 1, "trunk", &sha(2), None)), Answer::Queued);
        assert_eq!(send(&receiver, "workflow_run", &run_delivery("completed", 1, "trunk", &sha(2), Some("success"))), Answer::Queued);
        assert_eq!(receiver.waiting(), 3);
    }

    #[test]
    fn a_workflow_run_action_mek_ignores_is_ignored() {
        let receiver = receiver();
        for action in ["rerequested", "requested2", ""] {
            assert_eq!(send(&receiver, "workflow_run", &run_delivery(action, 1, "trunk", &sha(2), None)), Answer::Ignored, "{action}");
        }
        assert_eq!(receiver.waiting(), 0);
    }

    #[test]
    fn a_workflow_run_that_is_not_what_github_documents_is_malformed() {
        let receiver = receiver();
        let bodies = [
            run_delivery("requested", 1, "trunk", "not a commit", None),
            run_delivery("completed", 1, "trunk", &sha(2), Some("green")),
            // `run_attempt` is missing.
            json!({"action": "requested", "workflow_run": {"id": 1, "event": "push", "head_branch": "trunk", "head_sha": sha(2), "conclusion": null},
                   "repository": {"full_name": REPOSITORY}, "installation": {"id": 1}})
            .to_string()
            .into_bytes(),
            // `event` is missing.
            json!({"action": "requested", "workflow_run": {"id": 1, "head_branch": "trunk", "head_sha": sha(2), "conclusion": null, "run_attempt": 1},
                   "repository": {"full_name": REPOSITORY}, "installation": {"id": 1}})
            .to_string()
            .into_bytes(),
        ];
        for body in bodies {
            assert_eq!(send(&receiver, "workflow_run", &body), Answer::Malformed);
        }
        assert_eq!(receiver.waiting(), 0);
    }

    /// Regression (review of #40): a run the bisect started on the default branch was recorded as one of
    /// main's, so its conclusion passed for main's newest commit and its `requested` replaced a waiting
    /// push run.
    #[test]
    fn a_run_not_started_by_a_push_is_not_one_of_mains() {
        let receiver = receiver();
        for event in ["workflow_dispatch", "schedule", "pull_request"] {
            for (action, conclusion) in [("requested", None), ("in_progress", None), ("completed", Some("success"))] {
                let mut body: serde_json::Value =
                    serde_json::from_slice(&run_delivery(action, 2, "trunk", &sha(3), conclusion)).expect("json");
                body["workflow_run"]["event"] = json!(event);
                assert_eq!(send(&receiver, "workflow_run", body.to_string().as_bytes()), Answer::Ignored, "{event} {action}");
            }
        }
        assert_eq!(receiver.waiting(), 0);
    }

    /// Regression (review of #40): bazel.yml also runs on a push to main, and its green run would pass
    /// for the commit where CI failed.
    #[test]
    fn a_run_of_another_workflow_is_not_one_of_mains() {
        let receiver = receiver();
        for path in [".github/workflows/bazel.yml", ".github/workflows/deploy.yml", ""] {
            let mut body: serde_json::Value =
                serde_json::from_slice(&run_delivery("completed", 2, "trunk", &sha(3), Some("success"))).expect("json");
            body["workflow_run"]["path"] = json!(path);
            assert_eq!(send(&receiver, "workflow_run", body.to_string().as_bytes()), Answer::Ignored, "{path}");
        }
        assert_eq!(receiver.waiting(), 0);
    }

    #[test]
    fn a_workflow_run_for_another_repository_is_ignored() {
        let receiver = receiver();
        let body = json!({
            "action": "requested",
            "workflow_run": {"id": 1, "event": "push", "path": CI_WORKFLOW, "head_branch": "trunk", "head_sha": sha(2), "conclusion": null, "run_attempt": 1},
            "repository": {"full_name": "octo/other"},
            "installation": {"id": 1},
        })
        .to_string()
        .into_bytes();
        assert_eq!(send(&receiver, "workflow_run", &body), Answer::Ignored);
    }

    #[test]
    fn a_merge_group_that_asks_for_checks_is_queued_once() {
        let receiver = receiver();
        let body = group_delivery("checks_requested", &sha(0x30), &sha(0x20), "refs/heads/trunk");
        assert_eq!(send(&receiver, "merge_group", &body), Answer::Queued);
        assert_eq!(send(&receiver, "merge_group", &body), Answer::Queued, "a duplicate is fine");
        assert_eq!(receiver.waiting(), 1);
        assert_eq!(
            send(&receiver, "merge_group", &group_delivery("checks_requested", &sha(0x31), &sha(0x20), "refs/heads/trunk")),
            Answer::Queued
        );
        assert_eq!(receiver.waiting(), 2, "another group is another job");
    }

    #[test]
    fn a_destroyed_merge_group_is_ignored() {
        let receiver = receiver();
        for action in ["destroyed", "checks_requested2", ""] {
            let body = group_delivery(action, &sha(0x30), &sha(0x20), "refs/heads/trunk");
            assert_eq!(send(&receiver, "merge_group", &body), Answer::Ignored, "{action}");
        }
        assert_eq!(receiver.waiting(), 0);
    }

    #[test]
    fn a_merge_group_that_is_not_what_github_documents_is_malformed() {
        let receiver = receiver();
        let bodies = [
            group_delivery("checks_requested", "not a commit", &sha(0x20), "refs/heads/trunk"),
            group_delivery("checks_requested", &sha(0x30), &sha(0xab).to_uppercase(), "refs/heads/trunk"),
            // `base_ref` is missing.
            json!({"action": "checks_requested", "merge_group": {"head_sha": sha(0x30), "base_sha": sha(0x20)},
                   "repository": {"full_name": REPOSITORY}, "installation": {"id": 1}})
            .to_string()
            .into_bytes(),
        ];
        for body in bodies {
            assert_eq!(send(&receiver, "merge_group", &body), Answer::Malformed);
        }
        assert_eq!(receiver.waiting(), 0);
    }

    #[test]
    fn a_merge_group_for_another_repository_is_ignored() {
        let receiver = receiver();
        let mut body: serde_json::Value =
            serde_json::from_slice(&group_delivery("checks_requested", &sha(0x30), &sha(0x20), "refs/heads/trunk")).expect("json");
        body["repository"]["full_name"] = json!("octo/other");
        assert_eq!(send(&receiver, "merge_group", body.to_string().as_bytes()), Answer::Ignored);
    }

    /// A push queues one mirror fetch per repository, however many pushes wait: the fetch takes every ref.
    #[test]
    fn a_push_queues_one_mirror_fetch_per_repository() {
        let receiver = receiver();
        let push = |full_name: &str| {
            json!({"ref": "refs/heads/trunk", "after": sha(1), "repository": {"full_name": full_name}, "installation": {"id": 1}})
                .to_string()
                .into_bytes()
        };
        assert_eq!(send(&receiver, "push", &push(REPOSITORY)), Answer::Queued);
        assert_eq!(send(&receiver, "push", &push(&REPOSITORY.to_uppercase())), Answer::Queued, "GitHub ignores case");
        assert_eq!(receiver.waiting(), 1);
        assert_eq!(send(&receiver, "push", &push("octo/other")), Answer::Ignored);
        assert_eq!(send(&receiver, "push", br#"{"repository": {}}"#), Answer::Malformed);
        assert_eq!(receiver.waiting(), 1);
    }

    /// A push to the default branch, as the event names it, also asks for main's run: once, however many pushes wait.
    /// The mirror is behind from the moment a push is taken, and says which push it was.
    #[test]
    fn a_push_is_recorded_for_the_mirrors_status() {
        let mirrors = mek_git::status::Watch::default();
        let receiver = receiver().with_mirrors(mirrors.clone());
        let name = mek_git::Name::parse(REPOSITORY).expect("a name");
        let body = json!({"ref": "refs/heads/trunk", "after": sha(1), "installation": {"id": 1},
                          "repository": {"full_name": REPOSITORY.to_uppercase(), "default_branch": "trunk"}});
        assert_eq!(mirrors.status(&name).current, None);
        assert_eq!(send(&receiver, "push", body.to_string().as_bytes()), Answer::Queued);
        let status = mirrors.status(&name);
        let delivered = status.delivered.expect("recorded");
        assert_eq!((delivered.reference.as_str(), delivered.after), ("refs/heads/trunk", sha(1)));
        assert_eq!(status.current, Some(false));
    }

    /// Another branch only brings the mirror up to date.
    #[test]
    fn a_push_to_the_default_branch_asks_for_main_s_run_once() {
        let receiver = receiver();
        assert_eq!(send(&receiver, "push", &fake::push_delivery("refs/heads/feature", &sha(1))), Answer::Queued);
        assert_eq!(receiver.waiting(), 1, "the mirror only");
        assert_eq!(send(&receiver, "push", &fake::push_delivery("refs/heads/trunk", &sha(2))), Answer::Queued);
        assert_eq!(send(&receiver, "push", &fake::push_delivery("refs/heads/trunk", &sha(3))), Answer::Queued);
        assert_eq!(receiver.waiting(), 2, "the mirror's fetch and main's run");
        assert_eq!(send(&receiver, "push", &fake::push_delivery("refs/tags/trunk", &sha(3))), Answer::Queued);
        assert_eq!(receiver.waiting(), 2, "a tag of that name isn't the branch");
    }

    #[test]
    fn a_rerun_of_meks_own_check_is_queued_once() {
        let receiver = receiver();
        for body in [fake::rerun_delivery(&sha(2), 1, "mek"), fake::rerun_delivery(&sha(2), 2, "mek / windows")] {
            assert_eq!(send(&receiver, "check_run", &body), Answer::Queued);
            assert_eq!(send(&receiver, "check_run", &body), Answer::Queued, "a duplicate is fine");
        }
        assert_eq!(receiver.waiting(), 2);
        let suite = fake::suite_delivery(&sha(2), "2026-12-20T10:00:00Z");
        assert_eq!(send(&receiver, "check_suite", &suite), Answer::Queued);
        while receiver.queue.take(false).is_some() {}
        assert_eq!(send(&receiver, "check_suite", &suite), Answer::Ignored, "the same delivery, also after it was looked at");
        assert_eq!(send(&receiver, "check_suite", &fake::suite_delivery(&sha(2), "2026-12-20T10:05:00Z")), Answer::Queued);
    }

    #[test]
    fn a_rerun_that_isnt_meks_is_ignored() {
        let receiver = receiver();
        let with = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut body: serde_json::Value = serde_json::from_slice(&fake::rerun_delivery(&sha(2), 1, "mek")).expect("json");
            change(&mut body);
            body.to_string().into_bytes()
        };
        let bodies = [
            with(&|b| b["check_run"]["app"]["id"] = json!(fake::APP_ID + 1)),
            with(&|b| b["check_run"]["name"] = json!("ci")),
            with(&|b| b["repository"]["full_name"] = json!("octo/other")),
            with(&|b| b["action"] = json!("completed")),
            json!({"action": "created"}).to_string().into_bytes(),
        ];
        for body in bodies {
            assert_eq!(send(&receiver, "check_run", &body), Answer::Ignored, "{}", String::from_utf8_lossy(&body));
        }
        let mut suite: serde_json::Value = serde_json::from_slice(&fake::suite_delivery(&sha(2), "x")).expect("json");
        suite["check_suite"]["app"]["id"] = json!(fake::APP_ID + 1);
        assert_eq!(send(&receiver, "check_suite", suite.to_string().as_bytes()), Answer::Ignored);
        assert_eq!(receiver.waiting(), 0);
    }

    #[test]
    fn a_rerun_is_read_only_with_the_right_signature_and_shape() {
        let receiver = receiver();
        let other = Signature::parse(sign(b"something else").as_bytes()).expect("a signature");
        for event in [b"check_run".as_slice(), b"check_suite"] {
            for body in [fake::rerun_delivery(&sha(2), 1, "mek"), b"{".to_vec()] {
                assert_eq!(receiver.receive(&other, Some(event), &body), Answer::Unsigned);
            }
        }
        for body in [b"{".to_vec(), json!({"action": "rerequested"}).to_string().into_bytes(), fake::rerun_delivery("x", 1, "mek")] {
            assert_eq!(send(&receiver, "check_run", &body), Answer::Malformed);
        }
        assert_eq!(send(&receiver, "check_suite", &fake::suite_delivery("x", "x")), Answer::Malformed);
        assert_eq!(receiver.waiting(), 0);
    }

    /// Property (tear-pbt): no bytes panic, and nothing but the right signature gets past the check.
    mod props {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        #[test]
        fn any_bytes_are_answered() {
            let receiver = receiver();
            let bytes = || gens::vec(gens::u8_range(0..=u8::MAX), 0..=200);
            property((bytes(), bytes()), move |_cx, (header, body): (Vec<u8>, Vec<u8>)| {
                if let Some(signature) = Signature::parse(&header) {
                    prop_assert_eq!(receiver.receive(&signature, Some(b"pull_request"), &body), Answer::Unsigned);
                }
                prop_assert_eq!(send(&receiver, "pull_request", &body), Answer::Malformed);
            })
            .check();
        }
    }
}
