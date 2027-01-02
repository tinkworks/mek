//! Everything mek can be asked about CI: one [`Operation`] each, in [`OPERATIONS`]. The command line
//! (`lib.rs`) and the MCP server (`mcp.rs`) are both made from this table, so an operation added here
//! is a command and a tool at once, with the same name, help and parameters.

use crate::answer::{Answer, ChecksView, LogView, RunView, RunsView, Waiting, WhyView};
use crate::backend::{Backend, BoxFut};
use crate::budget::Budget;
use crate::change::{Wish, Writes, change};
use crate::error::Error;
use crate::github::is_commit;
use crate::host::Repository;
use crate::log::{FirstError, first_error};
use crate::model::{Checks, Filter, Job, Run, State, Verdict};
use crate::text::Text;
use crate::wait::{Sleep, finished};
use mek_core::clock::SharedClock;
use mek_ux::wire::github_number;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::Duration;

/// Whether an operation changes anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Safety {
    ReadOnly,
    /// Changes something, and the owner lets agents do it too, within [`Writes`]. Ask the owner before
    /// another operation becomes one of these (docs/cli.md).
    Limited {
        /// Whether asking twice does no more than asking once.
        idempotent: bool,
    },
    /// Changes something only a person may do, such as approving or raising a limit. It is a tool as
    /// well: the caller's credential decides, and an agent is refused with `instead`, the operation it
    /// may call, such as a request that reaches a person's inbox (owner, 2026-12-17).
    Person {
        instead: Option<(&'static str, &'static str)>,
    },
}

/// What a parameter takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A number from 1.
    Number,
    /// The number of GitHub's issue or pull request: `gh-12`, or `12` (docs/issues.md, "Numbers").
    GitHub,
    Text,
    /// A full commit id. GitHub answers a short one with an empty list.
    Commit,
    /// A time: `90s` or `30m` as a flag, seconds in JSON.
    Seconds,
    /// `owner/name`.
    Repository,
    /// Yes or no: as a flag, without a value.
    Switch,
}

impl Kind {
    /// Reads a flag's value.
    pub(crate) fn read(self, text: &str) -> Result<Value, String> {
        let value = match self {
            Kind::Number => text.parse::<u64>().map(Value::from).map_err(|_| self.expects().to_owned())?,
            Kind::GitHub => github_number(text).map(Value::from).ok_or_else(|| self.expects().to_owned())?,
            Kind::Seconds => mek_core::stats::parse_duration(text).map(|d| d.as_secs().into()).ok_or("not a time: try 90s, 30m or 2h")?,
            Kind::Text | Kind::Commit | Kind::Repository => Value::from(text),
            Kind::Switch => Value::from(text == "true"),
        };
        self.check(&value).map(|()| value)
    }

    fn check(self, value: &Value) -> Result<(), String> {
        let ok = match self {
            Kind::Number => value.as_u64().is_some_and(|n| n > 0),
            Kind::GitHub => value.as_u64().map_or_else(|| value.as_str().and_then(github_number).is_some(), |n| n > 0),
            Kind::Seconds => value.is_u64(),
            Kind::Text => value.as_str().is_some_and(|s| !s.is_empty()),
            Kind::Commit => value.as_str().is_some_and(is_commit),
            Kind::Repository => value.as_str().is_some_and(|s| Repository::parse(s).is_some()),
            Kind::Switch => value.is_boolean(),
        };
        if ok { Ok(()) } else { Err(self.expects().to_owned()) }
    }

    fn expects(self) -> &'static str {
        match self {
            Kind::Number => "not a number from 1",
            Kind::GitHub => "not a number of GitHub's, as gh-12",
            Kind::Seconds => "not a number of seconds",
            Kind::Text => "not a text",
            Kind::Commit => "not a full commit id, of 40 hex digits",
            Kind::Repository => "not a repository, as OWNER/NAME",
            Kind::Switch => "not true or false",
        }
    }

    fn schema(self) -> Value {
        match self {
            Kind::Number => json!({"type": "integer", "minimum": 1}),
            // `minimum` is for an integer and `pattern` for a string.
            Kind::GitHub => json!({"type": ["integer", "string"], "minimum": 1, "pattern": "^(gh-)?[1-9][0-9]*$"}),
            Kind::Seconds => json!({"type": "integer", "minimum": 0}),
            Kind::Commit => json!({"type": "string", "pattern": "^([0-9a-fA-F]{40}|[0-9a-fA-F]{64})$"}),
            Kind::Text | Kind::Repository => json!({"type": "string"}),
            Kind::Switch => json!({"type": "boolean"}),
        }
    }
}

/// Who has to give a parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// Everybody. On the command line it is an argument, not a flag.
    Always,
    /// Who is limited by [`Writes`]: an agent, and a program without a terminal.
    Agent,
    Never,
}

/// A parameter.
#[derive(Clone, Copy, Debug)]
pub struct Param {
    pub name: &'static str,
    pub kind: Kind,
    pub need: Need,
    pub help: &'static str,
}

/// Every tool has this one. On the command line it is the flag `--repo`, which can name a host too.
const REPO: Param = Param {
    name: "repo",
    kind: Kind::Repository,
    need: Need::Never,
    help: "The repository, as OWNER/NAME. Default: the one the server was started for.",
};

pub struct Operation {
    /// The command's two words. The tool's name has `_` between them.
    pub command: (&'static str, &'static str),
    pub help: &'static str,
    pub safety: Safety,
    pub params: &'static [Param],
    /// The names `--json` takes.
    pub fields: &'static [&'static str],
    /// Whether mek answers it. One that it doesn't is listed as designed, and says so before it asks for a token.
    pub(crate) built: bool,
    pub(crate) handler: for<'a> fn(&'a Context, Params) -> BoxFut<'a, Result<Answer, Error>>,
}

/// Marks what mek doesn't answer yet in `--help` and in the tools of `mek mcp`.
pub(crate) const NOT_BUILT: &str = "Not built yet.";

/// What a group of commands is for; one without a command that mek answers says so.
pub(crate) fn group_about(name: &str, about: &str) -> String {
    let built = OPERATIONS.iter().any(|o| o.command.0 == name && o.built);
    if built { about.to_owned() } else { format!("{about} (not built yet)") }
}

/// The first words of the commands.
pub(crate) const GROUPS: &[(&str, &str)] = &[
    ("access", "Who and which agents may do what"),
    ("advisory", "Private vulnerability reports and advisories"),
    ("alert", "Security alerts"),
    ("billing", "Spend, limits and the bill"),
    ("code", "Files and symbols"),
    ("flaky", "Tests that fail by chance, with the evidence"),
    ("inbox", "What needs you"),
    ("issue", "Issues"),
    ("milestone", "Milestones and how far along their issues are"),
    ("pipeline", "A repository's pipeline"),
    ("pr", "Changes and their checks"),
    ("queue", "Main's health, the queue and machines"),
    ("repo", "Repositories"),
    ("review", "Reviewing a change"),
    ("run", "Runs of a repository's CI"),
    ("search", "Code and repositories"),
    ("session", "Your app sessions, to pick up where you left off"),
    ("settings", "Settings mek's server stores for a repository or a tenant, and who changed them"),
    ("transfer", "Handing an org's ownership to another person"),
    ("trust", "The trust ladder: who is at which level, and who changed it"),
    ("vouch", "Vouches and reports about people, per repository"),
];

const RUN_FIELDS: &[&str] = &[
    "attempt",
    "branch",
    "commit",
    "createdAt",
    "detail",
    "event",
    "firstError",
    "id",
    "jobs",
    "note",
    "omitted",
    "state",
    "title",
    "updatedAt",
    "url",
    "workflow",
];

const RUN: Param = Param { name: "run", kind: Kind::Number, need: Need::Always, help: "The run's id, from `run list`." };

/// A run's number stays when somebody starts it again, so it alone doesn't say which one is meant.
const ATTEMPT: Param = Param {
    name: "attempt",
    kind: Kind::Number,
    need: Need::Agent,
    help: "The attempt you looked at, from `run view`. If the run has another one by now, mek leaves it alone. Only a person at a terminal may leave this out.",
};

const CHANGE_FIELDS: &[&str] = &["attempt", "branch", "event", "note", "repository", "run", "state", "url", "workflow"];

pub static OPERATIONS: &[Operation] = &[
    Operation {
        command: ("run", "list"),
        help: "List the newest runs, of one branch or commit if asked.",
        safety: Safety::ReadOnly,
        params: &[
            Param { name: "branch", kind: Kind::Text, need: Need::Never, help: "Only runs for this branch." },
            Param { name: "commit", kind: Kind::Commit, need: Need::Never, help: "Only runs for this commit, by its full id." },
            Param { name: "limit", kind: Kind::Number, need: Need::Never, help: "How many, at most 200 (a tool: 50). Default: 20." },
        ],
        fields: &["attempt", "branch", "commit", "createdAt", "detail", "event", "id", "state", "title", "updatedAt", "url", "workflow"],
        built: true,
        handler: run_list,
    },
    Operation {
        command: ("run", "view"),
        help: "Show a run, its jobs and, if it failed, the first error.",
        safety: Safety::ReadOnly,
        params: &[RUN],
        fields: RUN_FIELDS,
        built: true,
        handler: run_view,
    },
    Operation {
        command: ("run", "why"),
        help: "Say why a run is red, in at most 10 KB: the first job and step that failed, and its first error.",
        safety: Safety::ReadOnly,
        params: &[RUN],
        fields: &["failedJobs", "firstError", "note", "run", "state", "url"],
        built: true,
        handler: run_why,
    },
    Operation {
        command: ("run", "wait"),
        help: "Wait until a run has finished, then show it as `run view` does.",
        safety: Safety::ReadOnly,
        params: &[
            RUN,
            Param {
                name: "timeout",
                kind: Kind::Seconds,
                need: Need::Never,
                help: "Give up after this time and show the run as it is. Default: 30m (a tool: 50 seconds, at most 600; then ask again).",
            },
        ],
        fields: RUN_FIELDS,
        built: true,
        handler: run_wait,
    },
    Operation {
        command: ("run", "log"),
        help: "Print the log of one finished job, without its timestamps.",
        safety: Safety::ReadOnly,
        params: &[
            Param { name: "job", kind: Kind::Number, need: Need::Always, help: "The job's id, from `run view`." },
            Param {
                name: "tail",
                kind: Kind::Number,
                need: Need::Never,
                help: "Only the last lines, this many. Default: all (a tool: at most the last 32 KB).",
            },
        ],
        fields: &["cut", "job", "log"],
        built: true,
        handler: run_log,
    },
    Operation {
        command: ("run", "rerun"),
        help: "Start a finished run again, on the same commit: all of it, or only its failed jobs. A run can be a deploy, also on main: look at its workflow, event and branch first (run view).",
        safety: Safety::Limited { idempotent: false },
        params: &[
            RUN,
            ATTEMPT,
            Param { name: "failed", kind: Kind::Switch, need: Need::Never, help: "Only the jobs that failed, and those that need them." },
        ],
        fields: CHANGE_FIELDS,
        built: true,
        handler: run_rerun,
    },
    Operation {
        command: ("run", "cancel"),
        help: "Cancel a run that isn't finished. A run can be a deploy, also on main, and would stop halfway: look at its workflow, event and branch first (run view).",
        // The second time the run has ended, or has another attempt, and mek leaves it alone.
        safety: Safety::Limited { idempotent: true },
        params: &[RUN, ATTEMPT],
        fields: CHANGE_FIELDS,
        built: true,
        handler: run_cancel,
    },
    Operation {
        command: ("pr", "checks"),
        help: "List the checks on a pull request's newest commit, and whether all that have to come are there and green.",
        safety: Safety::ReadOnly,
        params: &[Param { name: "number", kind: Kind::GitHub, need: Need::Always, help: "The pull request: `gh-12`, or `12`." }],
        fields: &[
            "blocked",
            "checks",
            "commit",
            "held",
            "missing",
            "note",
            "number",
            "omitted",
            "skipped",
            "title",
            "unfinished",
            "verdict",
            "waiting",
        ],
        built: true,
        handler: pr_checks,
    },
    land::PR_STACK,
    land::PR_LAND,
    forge::ACCESS_AGENTS,
    forge::ACCESS_GRANT,
    forge::ACCESS_LIST,
    forge::ACCESS_REVOKE,
    forge::ADVISORY_LIST,
    forge::ADVISORY_PUBLISH,
    forge::ADVISORY_REPORT,
    forge::ADVISORY_VIEW,
    forge::ALERT_DELEGATE,
    forge::ALERT_DISMISS,
    forge::ALERT_LIST,
    forge::ALERT_VIEW,
    forge::BILLING_LIMIT,
    forge::BILLING_REQUEST,
    forge::BILLING_VIEW,
    forge::CODE_REFS,
    forge::CODE_VIEW,
    forge::FLAKY_LIST,
    forge::INBOX_DELEGATE,
    forge::INBOX_DONE,
    forge::INBOX_LIST,
    forge::INBOX_SNOOZE,
    forge::ISSUE_CLAIM,
    forge::ISSUE_CLOSE,
    forge::ISSUE_CREATE,
    forge::ISSUE_IMPORT,
    issue::ISSUE_LIST,
    issue::ISSUE_VIEW,
    forge::MILESTONE_LIST,
    forge::PIPELINE_VIEW,
    forge::PR_CLOSE,
    forge::PR_CREATE,
    forge::PR_DIFF,
    forge::PR_LIST,
    forge::PR_MERGE,
    forge::PR_VIEW,
    forge::QUEUE_LIST,
    forge::QUEUE_TRENDS,
    forge::REPO_ADD,
    forge::REPO_ARCHIVE,
    forge::REPO_DIR,
    forge::REPO_EXPORT,
    forge::REPO_ORG,
    forge::REPO_RESTORE,
    repo::REPO_VIEW,
    forge::REVIEW_APPROVE,
    forge::REVIEW_CLAIM,
    forge::REVIEW_COMMENT,
    forge::REVIEW_HANDOFF,
    forge::REVIEW_RESOLVE,
    forge::REVIEW_VIEW,
    forge::SEARCH_CODE,
    forge::SEARCH_REPOS,
    session::SESSION_LIST,
    session::SESSION_VIEW,
    settings::SETTINGS_DELETE,
    settings::SETTINGS_GET,
    settings::SETTINGS_LIST,
    settings::SETTINGS_LOG,
    settings::SETTINGS_SET,
    people::TRANSFER_ACCEPT,
    people::TRANSFER_SHOW,
    people::TRANSFER_START,
    people::TRANSFER_WITHDRAW,
    people::TRUST_AGENT,
    people::TRUST_LIST,
    people::TRUST_LOG,
    people::TRUST_SET,
    people::TRUST_UNDO,
    people::VOUCH_ADD,
    people::VOUCH_HIDE,
    people::VOUCH_LIFT,
    people::VOUCH_LIMIT,
    people::VOUCH_LIST,
    people::VOUCH_LOG,
    people::VOUCH_QUEUE,
    people::VOUCH_REPORT,
    people::VOUCH_RETRACT,
    people::VOUCH_UNHIDE,
];

impl Operation {
    /// The MCP tool's name.
    pub fn tool(&self) -> String {
        format!("{}_{}", self.command.0, self.command.1)
    }

    /// JSON Schema of the tool's parameters.
    pub(crate) fn schema(&self) -> Value {
        let properties: Map<String, Value> = self
            .all_params()
            .map(|p| {
                let mut schema = p.kind.schema();
                schema["description"] = p.help.into();
                (p.name.to_owned(), schema)
            })
            .collect();
        let required: Vec<&str> = self.params.iter().filter(|p| p.need != Need::Never).map(|p| p.name).collect();
        json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false})
    }

    /// Its help, which says first when mek doesn't answer it yet.
    pub(crate) fn about(&self) -> String {
        if self.built { self.help.to_owned() } else { format!("{NOT_BUILT} {}", self.help) }
    }

    /// Refuses an agent what only a person may do.
    fn persons_only(&self, agent: bool) -> Result<(), Error> {
        let Safety::Person { instead } = self.safety else { return Ok(()) };
        if !agent {
            return Ok(());
        }
        let needs = instead.map_or("a person's credential".to_owned(), |(group, verb)| {
            format!("a person's credential; an agent may call `{group} {verb}`")
        });
        Err(Error::Forbidden { host: "mek".to_owned(), needs: Some(needs) })
    }

    /// What signing in wouldn't change, for whoever asks before they have a token: that mek doesn't answer this yet. An
    /// agent still hears first that a person has to do it, and not how to do it elsewhere.
    pub(crate) fn before_sign_in(&self, agent: bool) -> Result<(), Error> {
        if self.built {
            return Ok(());
        }
        self.persons_only(agent)?;
        Err(self.not_built())
    }

    /// What is said of an operation that mek doesn't answer yet, with what does the same on GitHub.
    pub(crate) fn not_built(&self) -> Error {
        let (group, verb) = self.command;
        Error::NotBuilt { command: format!("mek {group} {verb}"), instead: forge::on_github(self.command) }
    }

    fn all_params(&self) -> impl Iterator<Item = &Param> {
        self.params.iter().chain(std::iter::once(&REPO))
    }

    /// Runs the operation. Wrong parameters are an error here, before any request.
    pub async fn call(&self, ctx: &Context, params: Map<String, Value>) -> Result<Answer, Error> {
        for (name, value) in &params {
            let known = self.all_params().find(|p| p.name == name);
            let problem = known.map_or(Err("unknown".to_owned()), |p| p.kind.check(value));
            problem.map_err(|why| Error::Usage(format!("parameter `{}`: {why}", crate::Text::line(name).as_str())))?;
        }
        for missing in self.params.iter().filter(|p| !params.contains_key(p.name)) {
            match missing.need {
                Need::Always => return Err(Error::Usage(format!("parameter `{}`: missing", missing.name))),
                Need::Agent if ctx.writes.is_some() => {
                    return Err(Error::Usage(format!(
                        "parameter `{}`: missing. Look at the run first: it says which one it has",
                        missing.name
                    )));
                }
                Need::Agent | Need::Never => {}
            }
        }
        self.persons_only(ctx.writes.is_some())?;
        // A change has limits of its own, see `change`.
        if !matches!(self.safety, Safety::Limited { .. }) {
            ctx.admit()?;
        }
        if !self.built {
            return Err(self.not_built());
        }
        (self.handler)(ctx, Params(params)).await
    }
}

/// How much an answer may hold and how long it may take: an agent reads less than a terminal, and its
/// client gives up sooner.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub log_bytes: usize,
    /// Runs, jobs or checks.
    pub entries: usize,
    /// How long `run wait` waits, by default and at most.
    pub wait: Duration,
    pub longest_wait: Duration,
}

impl Limits {
    pub const TERMINAL: Limits =
        Limits { log_bytes: usize::MAX, entries: usize::MAX, wait: Duration::from_mins(30), longest_wait: Duration::from_hours(24) };
    /// Clients of MCP commonly give up on a call after a minute.
    pub const TOOL: Limits =
        Limits { log_bytes: 32 << 10, entries: 50, wait: Duration::from_secs(50), longest_wait: Duration::from_mins(10) };
}

/// What an operation runs with.
#[derive(Clone)]
pub struct Context {
    pub backend: Arc<dyn Backend>,
    /// mek's own server, for what only mek has. Its token never goes to `backend` unless that is mek.
    pub mek: Arc<crate::backend::Mek>,
    pub repo: Option<Repository>,
    pub clock: SharedClock,
    pub sleeper: Arc<dyn Sleep>,
    pub limits: Limits,
    /// Told what a wait is doing, in mek's own words: nothing in them comes from strangers.
    pub progress: Arc<dyn Fn(&str) + Send + Sync>,
    /// What agents changed so far, which limits what they may change. `None`: a person at a terminal asks.
    pub writes: Option<Arc<Writes>>,
    /// What an MCP server may spend. `None`: no limit but the host's.
    pub budget: Option<Arc<Budget>>,
}

impl Context {
    /// Whether the host may be asked something now.
    pub(crate) fn admit(&self) -> Result<(), Error> {
        self.budget.as_ref().map_or(Ok(()), |budget| budget.admit(self.backend.host(), self.backend.quota()))
    }

    /// Whether a run may be looked at now to change it. That counts.
    pub(crate) fn admit_change(&self) -> Result<(), Error> {
        self.budget.as_ref().map_or(Ok(()), |budget| budget.admit_change(self.backend.host(), self.backend.quota()))
    }

    /// Whether the host answers anything at all.
    pub(crate) fn any_left(&self) -> Result<(), Error> {
        self.budget.as_ref().map_or(Ok(()), |budget| budget.any_left(self.backend.host(), self.backend.quota()))
    }
}

/// Parameters that [`Operation::call`] has checked.
pub(crate) struct Params(Map<String, Value>);

impl Params {
    fn number(&self, name: &str) -> Option<u64> {
        let value = self.0.get(name)?;
        value.as_u64().or_else(|| value.as_str().and_then(github_number))
    }

    fn text(&self, name: &str) -> Option<String> {
        self.0.get(name)?.as_str().map(str::to_owned)
    }

    fn size(&self, name: &str) -> Option<usize> {
        self.number(name).map(|n| usize::try_from(n).unwrap_or(usize::MAX))
    }

    /// The repository asked about.
    fn repo(&self, ctx: &Context) -> Result<Repository, Error> {
        self.text(REPO.name).and_then(|text| Repository::parse(&text)).or_else(|| ctx.repo.clone()).ok_or_else(|| {
            let host = ctx.backend.host();
            Error::Usage(format!("which repository? Name one, as OWNER/NAME, or start mek in a checkout with a remote on {host}"))
        })
    }
}

fn run_list(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let repo = p.repo(ctx)?;
        let limit = p.size("limit").unwrap_or(20).min(200).min(ctx.limits.entries);
        let filter = Filter { branch: p.text("branch"), commit: p.text("commit"), limit };
        let runs = ctx.backend.runs(&repo, &filter).await?;
        Ok(Answer::Runs(RunsView { runs, repo: repo.to_string(), filtered: filter.branch.is_some() || filter.commit.is_some() }))
    })
}

fn run_view(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let repo = p.repo(ctx)?;
        let run = ctx.backend.run(&repo, p.number("run").unwrap_or_default()).await?;
        Ok(Answer::Run { view: Box::new(view(ctx, &repo, run).await?), judged: false })
    })
}

fn run_why(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let repo = p.repo(ctx)?;
        let run = ctx.backend.run(&repo, p.number("run").unwrap_or_default()).await?;
        let (id, state, url) = (run.id, run.state, run.url.clone());
        let view = view(ctx, &repo, run).await?;
        let failed_jobs = view.jobs.iter().filter(|job| job.state.verdict() == Verdict::Red).count();
        let nothing = || format!("no job is red: the run is {}", state.word());
        let note = view.note.or_else(|| view.first_error.is_none().then(nothing));
        Ok(Answer::Why(WhyView { run: id, state, url, failed_jobs, first_error: view.first_error, note }))
    })
}

fn run_wait(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let repo = p.repo(ctx)?;
        let timeout = p.number("timeout").map_or(ctx.limits.wait, Duration::from_secs).min(ctx.limits.longest_wait);
        let run = finished(ctx, &repo, p.number("run").unwrap_or_default(), timeout).await?;
        Ok(Answer::Run { view: Box::new(view(ctx, &repo, run).await?), judged: true })
    })
}

/// A run with its jobs and, if it is red, what went wrong first. Where the first error can't be shown,
/// the view says why.
async fn view(ctx: &Context, repo: &Repository, run: Run) -> Result<RunView, Error> {
    let jobs = ctx.backend.jobs(repo, run.id).await?;
    let red = jobs.iter().filter(|job| job.state.verdict() == Verdict::Red);
    // A job that failed, rather than one cancelled because of it. GitHub's timestamps sort as text; a job
    // that never started has none.
    let first = red.min_by_key(|job| (job.state == State::Cancelled, job.completed_at.as_ref().map_or("~", |at| at.as_str()))).cloned();
    let (error, note) = match first {
        Some(job) => match explain(ctx, repo, &job).await {
            Ok(error) => (Some(error), None),
            // The run is there all the same.
            Err(e) if job.state == State::Cancelled => (None, Some(format!("no job failed, {} was cancelled; {e}", job.name.as_str()))),
            Err(e) => (None, Some(format!("no first error: {e}"))),
        },
        None if run.state.held(run.detail.as_ref()) => (None, Some("it waits for a deployment's approval, or for its timer".to_owned())),
        None if run.state == State::Blocked => {
            (None, Some("it waits for a person to approve it: waiting alone won't finish it".to_owned()))
        }
        None if run.state.verdict() == Verdict::Red => (
            None,
            Some("no job failed: the run itself did, as with a pipeline file that has a mistake. The page at `url` says more".to_owned()),
        ),
        None => (None, None),
    };
    let (jobs, omitted) = most_important(jobs, ctx.limits.entries, |job| job.state.verdict());
    Ok(RunView { run, jobs, omitted, first_error: error, note })
}

async fn explain(ctx: &Context, repo: &Repository, job: &Job) -> Result<FirstError, Error> {
    let log = first_error(&ctx.backend.log(repo, job.id).await?);
    Ok(FirstError { job_id: job.id, job: job.name.clone(), step: job.failed_step.clone(), log })
}

/// At most `limit` of them, the red ones first if some are left out, and how many are.
fn most_important<T>(mut all: Vec<T>, limit: usize, verdict: impl Fn(&T) -> Verdict) -> (Vec<T>, usize) {
    let omitted = all.len().saturating_sub(limit);
    if omitted > 0 {
        all.sort_by_key(|one| match verdict(one) {
            Verdict::Red => 0,
            Verdict::Pending => 1,
            Verdict::Green | Verdict::None => 2,
        });
        all.truncate(limit);
    }
    (all, omitted)
}

fn run_log(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let job = p.number("job").unwrap_or_default();
        let log = ctx.backend.log(&p.repo(ctx)?, job).await?;
        let (log, cut) = log.tail(p.size("tail"), ctx.limits.log_bytes);
        Ok(Answer::Log(LogView { job, log, cut }))
    })
}

fn run_rerun(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let only_failed = p.0.get("failed").and_then(Value::as_bool).unwrap_or_default();
        change_run(ctx, &p, Wish::Rerun { only_failed }).await
    })
}

fn run_cancel(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move { change_run(ctx, &p, Wish::Cancel).await })
}

async fn change_run(ctx: &Context, p: &Params, wish: Wish) -> Result<Answer, Error> {
    change(ctx, &p.repo(ctx)?, p.number("run").unwrap_or_default(), p.number("attempt"), wish).await.map(Answer::Changed)
}

fn pr_checks(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let number = p.number("number").unwrap_or_default();
        let found = ctx.backend.checks(&p.repo(ctx)?, number).await?;
        Ok(Answer::Checks(judge(ctx.limits.entries, number, found)))
    })
}

/// One verdict of a commit's checks: green only if every check seen passed, nothing goes on, and every required
/// check is there. `entries`: how many checks the view keeps.
pub(crate) fn judge(entries: usize, number: u64, found: Checks) -> ChecksView {
    let seen = Verdict::of(found.checks.iter().map(|check| check.state));
    let going = found.checks.iter().any(|check| matches!(check.state, State::Queued | State::Running));
    let (mut blocked, mut held) = (found.blocked, found.held);
    for check in found.checks.iter().filter(|check| check.state == State::Blocked) {
        let names = if check.state.held(check.detail.as_ref()) { &mut held } else { &mut blocked };
        names.push(check.name.clone());
    }
    let (checks, omitted) = most_important(found.checks, entries, |check| check.state.verdict());
    let Checks { commit, title, unfinished, missing, skipped, .. } = found;
    let short = [&unfinished, &blocked, &held, &missing, &skipped].iter().any(|names| !names.is_empty());
    let verdict = if short && seen != Verdict::Red { Verdict::Pending } else { seen };
    let waiting = match verdict {
        Verdict::Green | Verdict::Red => None,
        // Also if a person has to act later: until then it can still turn red.
        _ if !unfinished.is_empty() || going => Some(Waiting::Helps),
        _ if !held.is_empty() || !found.unknown.is_empty() => Some(Waiting::Unclear),
        // What is missing can be a job of the run that is blocked. Without one, another service may post it.
        _ if !blocked.is_empty() || (!skipped.is_empty() && missing.is_empty()) => Some(Waiting::Useless),
        _ => Some(Waiting::Unclear),
    };
    let note = (!found.unknown.is_empty()).then(|| format!("mek can't tell {}", found.unknown.join("; nor ")));
    let cut = |names: Vec<Text>| names.into_iter().take(entries).collect();
    let (unfinished, blocked, held) = (cut(unfinished), cut(blocked), cut(held));
    let (missing, skipped) = (cut(missing), cut(skipped));
    ChecksView { number, title, commit, verdict, checks, omitted, unfinished, blocked, held, missing, skipped, waiting, note }
}

mod forge;
mod issue;
mod land;
mod people;
mod repo;
mod session;
mod settings;
pub(crate) use issue::{IssueView, IssuesView};
pub(crate) use land::StackView;
pub(crate) use people::PeopleView;
pub(crate) use repo::RepoView;
pub(crate) use session::SessionView;
pub(crate) use settings::SettingsView;

#[cfg(test)]
mod tests;
