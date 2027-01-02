//! The app on mek's server: repositories, a repository's runs, a run's jobs and a job's log, its code
//! ([`code`]), its issues and milestones ([`issues`]), its pull requests ([`pulls`]) and their diffs and conversations ([`diff`]), read from `/api/app/` (`mek_ux::wire`), where a pull request can also be acted on ([`act`]).
//! The web build shows this; the sample screens of the other surfaces are at
//! `/app/?sample`, and on the desktop, which can't sign in through Cloudflare Access yet.
//!
//! mek is read only when a person opens a screen or presses a button: never on a timer, never because a window
//! was left open or came back. Nothing read here is kept in the browser.

use std::sync::{Arc, Mutex};

use mek_ux::wire;
use rune::{Cx, El, ScrollSpec, Tx, Waker, col, el, row, text};

use crate::activity::Status;
use crate::marks::{self, Kind};
use crate::ui::{self, Btn, Pal, t};
use crate::{BASE, State};

pub mod act;
pub mod code;
pub mod diff;
mod issues;
mod pulls;
mod stack;
pub use act::Act;
pub use code::{Code, Shown};
pub use diff::{Files, Rows, Talk};

/// The most lines of a log drawn as one text, so no text is too long to lay out.
const LINES: usize = 100;

/// A screen, and its address under [`BASE`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Page {
    Repositories,
    Runs {
        repo: String,
    },
    Run {
        repo: String,
        run: i64,
    },
    Log {
        repo: String,
        run: i64,
        job: i64,
    },
    /// The repository's open pull requests, or the closed and merged ones.
    Pulls {
        repo: String,
        closed: bool,
    },
    Pull {
        repo: String,
        number: u64,
    },
    /// The checks on a pull request's head.
    Checks {
        repo: String,
        number: u64,
    },
    /// The stack a pull request is in.
    Stack {
        repo: String,
        number: u64,
    },
    /// The files a pull request changes.
    Files {
        repo: String,
        number: u64,
    },
    /// One changed file's diff; `page` is the page of the files that listed it.
    Diff {
        repo: String,
        number: u64,
        path: String,
        page: u32,
    },
    /// A pull request's comments and reviews.
    Conversation {
        repo: String,
        number: u64,
    },
    /// The repository's open issues, or the closed ones.
    Issues {
        repo: String,
        closed: bool,
    },
    Issue {
        repo: String,
        number: u64,
    },
    /// The repository's open milestones, or the closed ones.
    Milestones {
        repo: String,
        closed: bool,
    },
    /// A milestone with its open issues, or the closed ones.
    Milestone {
        repo: String,
        number: u64,
        closed: bool,
    },
    /// A screen of the repository's code, at a branch or tag; `None` for the default.
    Code {
        repo: String,
        at: Option<String>,
        view: Code,
    },
}

impl Page {
    /// The screen an address names, absolute or a path; the repositories for any other.
    pub fn parse(url: &str) -> Page {
        let path = match url.split_once("://") {
            Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
            None => url,
        };
        let path = path.split('#').next().unwrap_or("/");
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let Some(rest) = path.strip_prefix(BASE) else { return Page::Repositories };
        // As GitHub spells names, so nothing else reaches the address of a request.
        let name = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
        let [owner, repo, rest @ ..] = parts.as_slice() else { return Page::Repositories };
        if !name(owner) || !name(repo) {
            return Page::Repositories;
        }
        let repo = format!("{owner}/{repo}");
        // As the server reads one: digits alone, from 1.
        let pull = |text: &str| text.bytes().all(|b| b.is_ascii_digit()).then(|| text.parse::<u64>().ok()).flatten().filter(|n| *n > 0);
        let closed = query.split('&').any(|p| p == "state=closed");
        match rest {
            ["issues"] => Page::Issues { repo, closed },
            ["issues", number] => pull(number).map_or(Page::Repositories, |number| Page::Issue { repo, number }),
            ["milestones"] => Page::Milestones { repo, closed },
            ["milestones", number] => pull(number).map_or(Page::Repositories, |number| Page::Milestone { repo, number, closed }),
            ["pulls"] => Page::Pulls { repo, closed },
            ["pulls", number] => pull(number).map_or(Page::Repositories, |number| Page::Pull { repo, number }),
            ["pulls", number, "checks"] => pull(number).map_or(Page::Repositories, |number| Page::Checks { repo, number }),
            ["pulls", number, "stack"] => pull(number).map_or(Page::Repositories, |number| Page::Stack { repo, number }),
            ["pulls", number, "files"] => pull(number).map_or(Page::Repositories, |number| Page::Files { repo, number }),
            ["pulls", number, "conversation"] => pull(number).map_or(Page::Repositories, |number| Page::Conversation { repo, number }),
            ["pulls", number, "diff"] => pull(number).map_or(Page::Repositories, |number| {
                let value = |key: &str| query.split('&').filter_map(|pair| pair.split_once('=')).find(|(k, _)| *k == key).map(|p| p.1);
                let page = value("page").and_then(|v| v.parse().ok()).filter(|p| *p > 0).unwrap_or(1);
                match value("path").and_then(code::decoded).filter(|path| !path.is_empty()) {
                    Some(path) => Page::Diff { repo, number, path, page },
                    None => Page::Files { repo, number },
                }
            }),
            [] | ["runs"] => Page::Runs { repo },
            ["runs", run] => run.parse().map_or(Page::Repositories, |run| Page::Run { repo, run }),
            ["runs", run, "jobs", job] => match (run.parse(), job.parse()) {
                (Ok(run), Ok(job)) => Page::Log { repo, run, job },
                _ => Page::Repositories,
            },
            [what] => code::parse(repo, what, query).unwrap_or(Page::Repositories),
            _ => Page::Repositories,
        }
    }

    pub fn url(&self) -> String {
        let state = |closed: &bool| if *closed { "?state=closed" } else { "" };
        match self {
            Page::Issues { repo, closed } => format!("{BASE}/{repo}/issues{}", state(closed)),
            Page::Issue { repo, number } => format!("{BASE}/{repo}/issues/{number}"),
            Page::Milestones { repo, closed } => format!("{BASE}/{repo}/milestones{}", state(closed)),
            Page::Milestone { repo, number, closed } => format!("{BASE}/{repo}/milestones/{number}{}", state(closed)),
            Page::Repositories => format!("{BASE}/"),
            // Ends in a word of ours: the server takes a last segment with a dot for a file's name.
            Page::Runs { repo } => format!("{BASE}/{repo}/runs"),
            Page::Run { repo, run } => format!("{BASE}/{repo}/runs/{run}"),
            Page::Log { repo, run, job } => format!("{BASE}/{repo}/runs/{run}/jobs/{job}"),
            Page::Pulls { repo, closed: false } => format!("{BASE}/{repo}/pulls"),
            Page::Pulls { repo, closed: true } => format!("{BASE}/{repo}/pulls?state=closed"),
            Page::Pull { repo, number } => format!("{BASE}/{repo}/pulls/{number}"),
            Page::Checks { repo, number } => format!("{BASE}/{repo}/pulls/{number}/checks"),
            Page::Stack { repo, number } => format!("{BASE}/{repo}/pulls/{number}/stack"),
            Page::Files { repo, number } => format!("{BASE}/{repo}/pulls/{number}/files"),
            Page::Diff { repo, number, path, page } => {
                format!("{BASE}/{repo}/pulls/{number}/diff?path={}&page={page}", wire::encoded(path))
            }
            Page::Conversation { repo, number } => format!("{BASE}/{repo}/pulls/{number}/conversation"),
            Page::Code { repo, at, view } => code::url(BASE, repo, at.as_deref(), view),
        }
    }

    /// What it reads.
    pub fn reads(&self) -> String {
        match self {
            Page::Repositories => wire::REPOSITORIES.to_owned(),
            Page::Runs { repo } => wire::runs(Some(repo), None),
            Page::Run { run, .. } => wire::run(*run),
            Page::Log { run, job, .. } => wire::log(*run, *job),
            Page::Pulls { repo, closed } => wire::pulls(repo, closed.then_some("closed"), None),
            Page::Pull { repo, number } => wire::pull(repo, *number),
            Page::Issues { repo, closed } => wire::issues(repo, closed.then_some("closed"), None),
            Page::Issue { repo, number } => wire::issue(repo, *number),
            Page::Milestones { repo, closed } => wire::milestones(repo, closed.then_some("closed"), None),
            Page::Milestone { repo, number, closed } => wire::milestone(repo, *number, closed.then_some("closed"), None),
            Page::Checks { repo, number } => wire::pull_checks(repo, *number),
            Page::Stack { repo, number } => wire::pull_stack(repo, *number),
            Page::Files { repo, number } => wire::pull_files(repo, *number, None),
            Page::Diff { repo, number, path, page } => wire::pull_patch(repo, *number, path, *page),
            Page::Conversation { repo, number } => wire::pull_conversation(repo, *number),
            Page::Code { repo, at, view } => code::reads(repo, at.as_deref(), view),
        }
    }

    /// The screens above this one, outermost first, each with its crumb's key and name.
    fn above(&self) -> Vec<(String, String, Page)> {
        let mut up = Vec::new();
        let repo = match self {
            Page::Repositories => return up,
            Page::Runs { repo }
            | Page::Run { repo, .. }
            | Page::Log { repo, .. }
            | Page::Pulls { repo, .. }
            | Page::Pull { repo, .. }
            | Page::Checks { repo, .. }
            | Page::Stack { repo, .. }
            | Page::Files { repo, .. }
            | Page::Diff { repo, .. }
            | Page::Conversation { repo, .. }
            | Page::Issues { repo, .. }
            | Page::Issue { repo, .. }
            | Page::Milestones { repo, .. }
            | Page::Milestone { repo, .. }
            | Page::Code { repo, .. } => repo,
        };
        let crumb = |name: String, page: Page| (format!("crumb-{name}"), name, page);
        up.push(crumb("Repositories".to_owned(), Page::Repositories));
        if !matches!(self, Page::Runs { .. }) {
            up.push(crumb(repo.clone(), Page::Runs { repo: repo.clone() }));
        }
        if let Page::Log { run, .. } = self {
            up.push(crumb(format!("Run {run}"), Page::Run { repo: repo.clone(), run: *run }));
        }
        if let Page::Pull { .. }
        | Page::Checks { .. }
        | Page::Stack { .. }
        | Page::Files { .. }
        | Page::Diff { .. }
        | Page::Conversation { .. } = self
        {
            up.push(crumb("Pull requests".to_owned(), Page::Pulls { repo: repo.clone(), closed: false }));
        }
        if let Page::Issue { .. } = self {
            up.push(crumb("Issues".to_owned(), Page::Issues { repo: repo.clone(), closed: false }));
        }
        if let Page::Milestone { .. } = self {
            up.push(crumb("Milestones".to_owned(), Page::Milestones { repo: repo.clone(), closed: false }));
        }
        if let Page::Checks { number, .. }
        | Page::Stack { number, .. }
        | Page::Files { number, .. }
        | Page::Diff { number, .. }
        | Page::Conversation { number, .. } = self
        {
            up.push(crumb(format!("gh-{number}"), Page::Pull { repo: repo.clone(), number: *number }));
        }
        if let Page::Diff { number, .. } = self {
            up.push(crumb("Files".to_owned(), Page::Files { repo: repo.clone(), number: *number }));
        }
        if let Page::Code { at, view, .. } = self {
            up.extend(code::above(repo, at.as_deref(), view));
        }
        up
    }
}

/// Whether an address asks for the sample surfaces: `?sample`.
pub fn is_sample(url: &str) -> bool {
    let url = url.split('#').next().unwrap_or(url);
    url.split_once('?').is_some_and(|(_, q)| q.split('&').any(|p| p == "sample" || p.starts_with("sample=")))
}

/// The line over every sample surface, so none is taken for the person's own repositories.
pub fn sample_banner(p: &Pal) -> El {
    let mut banner = row()
        .key("sample-banner")
        .role("note")
        .w_full()
        .px(ui::sp::X3)
        .py(ui::sp::X1)
        .gap(ui::sp::X3)
        .center_y()
        .fill(p.warn.alpha(0.14))
        .child(col().grow(1.0).shrink().min_w(0.0).child(ui::para("Sample data: none of this is from your repositories.", p.ink)));
    if cfg!(target_arch = "wasm32") {
        banner = banner.child(button("sample-leave", "Show my runs", Btn::Secondary, p, |_| leave_sample()));
    }
    banner
}

fn leave_sample() {
    #[cfg(target_arch = "wasm32")]
    if let Some(window) = web_sys::window() {
        let _ = window.location().set_href(&format!("{BASE}/"));
    }
}

/// A [`Reply::Failed`] of an address that the server doesn't serve.
const UNSERVED: &str = "This mek server doesn't have that.";

/// What a server needs that doesn't serve `page`: it leaves out the routes that would have nothing to answer with
/// (`repository_routes` in mek-server). An older one may not have them yet, as while a new one is deployed.
fn unserved(page: &Page) -> String {
    let (what, needs) = match page {
        Page::Repositories | Page::Runs { .. } | Page::Run { .. } | Page::Log { .. } => {
            ("answer the app", "a database and Cloudflare Access")
        }
        Page::Code { .. } => ("show code", "its own copies of the repositories (MEK_GIT_DIR), or a newer mek"),
        Page::Issues { .. } | Page::Issue { .. } | Page::Milestones { .. } | Page::Milestone { .. } => {
            ("show issues", "its GitHub App and a database, or a newer mek")
        }
        Page::Pulls { .. }
        | Page::Pull { .. }
        | Page::Checks { .. }
        | Page::Stack { .. }
        | Page::Files { .. }
        | Page::Diff { .. }
        | Page::Conversation { .. } => ("show pull requests", "its GitHub App, or a newer mek"),
    };
    format!("This mek server doesn't {what}. For that it needs {needs}: docs/hosting.md in mek's repository says how to set it up.")
}

/// What came back for a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Body(String),
    /// Cloudflare Access wants a sign-in, or mek refused this one.
    SignedOut,
    /// mek's mirror of the repository is missing or still filling ([`wire::MIRROR_UNREADY`]).
    Unready,
    /// GitHub's budget is too low to read for the app ([`wire::GITHUB_BUDGET_LOW`]): the seconds its
    /// `Retry-After` says.
    Held(Option<u64>),
    Failed(String),
    /// What mek answered a `POST`, which [`act::came`] reads; `wait` is its `Retry-After`.
    Posted {
        status: u16,
        body: String,
        wait: Option<u64>,
    },
}

impl Reply {
    /// An answer by its status. A redirect, which is how Access asks for a sign-in, is told apart before this.
    pub fn answered(status: u16, body: String) -> Reply {
        match status {
            200 => return Reply::Body(body),
            401 | 403 => return Reply::SignedOut,
            _ => {}
        }
        // mek's error envelope: `{"error": {"code": ..., "message": ...}}`.
        let error: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        let said = |field: &str| error.get("error").and_then(|e| e.get(field)).and_then(serde_json::Value::as_str);
        if said("code") == Some(wire::MIRROR_UNREADY) {
            return Reply::Unready;
        }
        if said("code") == Some(wire::GITHUB_BUDGET_LOW) {
            return Reply::Held(None);
        }
        Reply::Failed(match said("message") {
            // What the server says of every address that it doesn't serve ([`unserved`]).
            Some("no route") => UNSERVED.to_owned(),
            Some(message) => format!("mek couldn't answer: {message} (status {status})."),
            None if status == 404 => "mek has nothing at this address.".to_owned(),
            None => format!("mek couldn't answer (status {status})."),
        })
    }
}

/// What a screen read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Data {
    Repositories(wire::Repositories),
    Runs(wire::Runs),
    Run(wire::RunDetail),
    Log(wire::Log),
    Tree(wire::Tree),
    File(Shown),
    Commits(wire::Commits),
    Refs(wire::Refs),
    Pulls(wire::Pulls),
    Pull(Box<wire::PullDetail>),
    Checks(wire::PullChecks),
    Stack(wire::PullStack),
    Files(Files),
    Patch(Box<wire::PullPatch>),
    Conversation(Box<wire::Conversation>),
    Issues(wire::Issues),
    Issue(Box<wire::IssueDetail>),
    Milestones(wire::Milestones),
    Milestone(Box<wire::MilestoneDetail>),
}

impl Data {
    fn read(page: &Page, body: &str) -> Option<Data> {
        Some(match page {
            Page::Repositories => Data::Repositories(serde_json::from_str(body).ok()?),
            Page::Runs { .. } => Data::Runs(serde_json::from_str(body).ok()?),
            Page::Run { .. } => Data::Run(serde_json::from_str(body).ok()?),
            Page::Log { .. } => Data::Log(serde_json::from_str(body).ok()?),
            Page::Pulls { .. } => Data::Pulls(serde_json::from_str(body).ok()?),
            Page::Pull { .. } => Data::Pull(serde_json::from_str(body).ok()?),
            Page::Checks { .. } => Data::Checks(serde_json::from_str(body).ok()?),
            Page::Stack { .. } => Data::Stack(serde_json::from_str(body).ok()?),
            Page::Files { .. } => Data::Files(Files::new(serde_json::from_str(body).ok()?)),
            Page::Diff { .. } => Data::Patch(serde_json::from_str(body).ok()?),
            Page::Conversation { .. } => Data::Conversation(serde_json::from_str(body).ok()?),
            Page::Issues { .. } => Data::Issues(serde_json::from_str(body).ok()?),
            Page::Issue { .. } => Data::Issue(serde_json::from_str(body).ok()?),
            Page::Milestones { .. } => Data::Milestones(serde_json::from_str(body).ok()?),
            Page::Milestone { .. } => Data::Milestone(serde_json::from_str(body).ok()?),
            Page::Code { view, .. } => return code::read(view, body),
        })
    }

    /// The head of the pull request this is of.
    fn head(&self) -> Option<&str> {
        match self {
            Data::Pull(detail) => Some(&detail.pull.head.commit),
            Data::Files(files) => Some(&files.list.head),
            Data::Patch(patch) => Some(&patch.head),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Load {
    Loading,
    Ready(Data),
    SignedOut,
    Unready,
    Held(Option<u64>),
    Failed(String),
}

/// Replies that came in, each with the number of its request.
pub type Inbox = Arc<Mutex<Vec<(u64, Reply)>>>;

/// The screen shown and what it read.
pub struct Real {
    pub page: Page,
    pub load: Load,
    /// The number of the request whose reply counts: an earlier screen's reply is dropped.
    pub asked: u64,
    /// Whether the request out is for the next page (older runs or commits, more entries or refs), to go after
    /// what is shown.
    pub older: bool,
    /// Why the next page didn't come.
    pub older_failed: Option<String>,
    /// The head of the pull request last read: the repository, its number and the commit.
    pub seen: Option<(String, u64, String)>,
    /// Whether what was just read is of another head than [`Real::seen`].
    pub moved: bool,
    /// The conversation read beside a diff.
    pub talk: Talk,
    /// The rows of a diff or of the conversation, and a number that changes with them.
    pub rows: Rows,
    pub drawn: u64,
    /// The number of the last request sent.
    sent: u64,
    pub inbox: Inbox,
    pub waker: Option<Waker>,
    /// The GitHub sign-in and what is being written ([`act`]).
    pub act: Act,
    /// When the last reply came, in milliseconds since 1970: what "3 h ago" counts from.
    pub now_ms: i64,
    /// Every address asked for.
    #[cfg(test)]
    pub requests: Vec<String>,
}

impl Real {
    pub fn new(page: Page) -> Real {
        Real {
            page,
            load: Load::Loading,
            asked: 0,
            older: false,
            older_failed: None,
            seen: None,
            moved: false,
            talk: Talk::None,
            rows: Rows::default(),
            drawn: 0,
            sent: 0,
            inbox: Inbox::default(),
            waker: None,
            act: Act::default(),
            now_ms: 0,
            #[cfg(test)]
            requests: Vec::new(),
        }
    }

    fn send(&mut self, path: String) {
        self.asked = self.request(path);
    }

    /// Sends a request; its number.
    fn request(&mut self, path: String) -> u64 {
        self.sent += 1;
        #[cfg(test)]
        self.requests.push(path.clone());
        send(path, self.sent, self.inbox.clone(), self.waker.clone());
        self.sent
    }

    /// Reads the screen again, from nothing.
    pub fn read(&mut self) {
        self.load = Load::Loading;
        self.older = false;
        self.older_failed = None;
        self.moved = false;
        self.talk = Talk::None;
        self.rows = Rows::default();
        self.send(self.page.reads());
        if let Page::Diff { repo, number, .. } = &self.page {
            let path = wire::pull_conversation(repo, *number);
            self.talk = Talk::Asked(self.request(path));
        }
        self.act_read();
    }

    /// Reads the screen again as a person asks: whatever head it is of now is the one being read.
    pub fn refresh(&mut self) {
        self.seen = None;
        self.act.session = act::Session::Unread;
        self.act.session_note = None;
        self.read();
    }

    /// Compares what was read with the head last seen, or remembers it. The pull request's own screen is the
    /// one that says what the head is.
    fn see(&mut self, data: &Data) {
        let (Some(head), Page::Pull { repo, number } | Page::Files { repo, number } | Page::Diff { repo, number, .. }) =
            (data.head(), &self.page)
        else {
            return;
        };
        match &self.seen {
            Some((r, n, seen)) if r == repo && n == number => {
                self.moved |= seen != head;
                // The pull request's own screen shows the new head, which is then the one being read.
                if matches!(self.page, Page::Pull { .. }) {
                    self.seen = Some((repo.clone(), *number, head.to_owned()));
                }
            }
            _ => self.seen = Some((repo.clone(), *number, head.to_owned())),
        }
    }

    /// Reads the page after what is shown: older runs or commits, or more of a directory, of the refs, of the
    /// pull requests, of the issues or of the milestones.
    pub fn read_older(&mut self) {
        let Load::Ready(data) = &self.load else { return };
        let path = match (&self.page, data) {
            (Page::Runs { repo }, Data::Runs(runs)) => runs.next.map(|before| wire::runs(Some(repo), Some(before))),
            (Page::Pulls { repo, closed }, Data::Pulls(shown)) => {
                shown.next.as_deref().map(|after| wire::pulls(repo, closed.then_some("closed"), Some(after)))
            }
            (Page::Files { repo, number }, Data::Files(files)) => {
                files.list.next.as_deref().map(|after| wire::pull_files(repo, *number, Some(after)))
            }
            (Page::Issues { repo, closed }, Data::Issues(shown)) => {
                shown.next.map(|before| wire::issues(repo, closed.then_some("closed"), Some(before)))
            }
            (Page::Milestones { repo, closed }, Data::Milestones(shown)) => {
                shown.next.as_deref().map(|after| wire::milestones(repo, closed.then_some("closed"), Some(after)))
            }
            (Page::Milestone { repo, number, closed }, Data::Milestone(shown)) => {
                shown.next.as_deref().map(|after| wire::milestone(repo, *number, closed.then_some("closed"), Some(after)))
            }
            // At the ref that was read, should the address name none.
            (Page::Code { repo, at, .. }, data) => code::next(repo, at.as_deref(), data),
            _ => None,
        };
        let Some(path) = path.filter(|_| !self.older) else { return };
        self.older = true;
        self.older_failed = None;
        self.send(path);
    }

    /// Takes in what came back; whether the screen changed.
    pub fn take(&mut self) -> bool {
        let replies = std::mem::take(&mut *self.inbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        let mut changed = false;
        for (number, reply) in replies {
            if self.take_act(number, &reply) {
                changed = true;
                continue;
            }
            if self.talk == Talk::Asked(number) {
                changed = true;
                self.now_ms = now_ms();
                let unread = || "Reload for the newest app.".to_owned();
                match reply {
                    Reply::Body(body) => {
                        self.talk = serde_json::from_str(&body).map_or_else(|_| Talk::Failed(unread()), Talk::Read);
                        // A diff's comments are read: an unknown reply or line comment shows in them.
                        if matches!(self.talk, Talk::Read(_)) && matches!(self.load, Load::Ready(Data::Patch(_))) {
                            self.act_seen(number);
                        }
                    }
                    Reply::SignedOut => self.load = Load::SignedOut,
                    Reply::Held(wait) => self.talk = Talk::Failed(pulls::held(wait)),
                    Reply::Unready => self.talk = Talk::Failed("mek's copy of this repository isn't ready.".to_owned()),
                    Reply::Failed(why) => self.talk = Talk::Failed(why),
                    Reply::Posted { .. } => self.talk = Talk::Failed(unread()),
                }
                continue;
            }
            if number != self.asked {
                continue;
            }
            changed = true;
            self.now_ms = now_ms();
            let older = std::mem::take(&mut self.older);
            let data = match reply {
                Reply::Body(body) => Data::read(&self.page, &body)
                    .ok_or_else(|| Load::Failed("mek's answer couldn't be read. Reload for the newest app.".to_owned())),
                Reply::SignedOut => Err(Load::SignedOut),
                // A next page asked too early keeps what is shown.
                Reply::Unready if older => Err(Load::Failed("mek's copy of this repository isn't ready. Try again.".to_owned())),
                Reply::Unready => Err(Load::Unready),
                // So does one GitHub's budget has no room for.
                Reply::Held(wait) if older => Err(Load::Failed(pulls::held(wait))),
                Reply::Held(wait) => Err(Load::Held(wait)),
                Reply::Failed(why) if why == UNSERVED => Err(Load::Failed(unserved(&self.page))),
                Reply::Failed(why) => Err(Load::Failed(why)),
                Reply::Posted { .. } => Err(Load::Failed("mek's answer couldn't be read.".to_owned())),
            };
            if let Ok(data) = &data {
                self.see(data);
                // A diff is settled by its comments, so not by its patch while they are on their way.
                if !older && (!matches!(data, Data::Patch(_)) || matches!(self.talk, Talk::Read(_))) {
                    self.act_seen(number);
                }
            }
            match (older, data) {
                (false, Ok(data)) => self.load = Load::Ready(data),
                (false, Err(load)) => self.load = load,
                (true, Ok(Data::Runs(more))) => {
                    if let Load::Ready(Data::Runs(runs)) = &mut self.load {
                        runs.runs.extend(more.runs);
                        runs.next = more.next;
                    }
                }
                (true, Ok(Data::Pulls(more))) => {
                    if let Load::Ready(Data::Pulls(shown)) = &mut self.load {
                        pulls::extend(shown, more);
                    }
                }
                (true, Ok(Data::Issues(more))) => {
                    if let Load::Ready(Data::Issues(shown)) = &mut self.load {
                        issues::extend(shown, more);
                    }
                }
                (true, Ok(Data::Milestones(more))) => {
                    if let Load::Ready(Data::Milestones(shown)) = &mut self.load {
                        issues::extend_milestones(shown, more);
                    }
                }
                (true, Ok(Data::Milestone(more))) => {
                    if let Load::Ready(Data::Milestone(shown)) = &mut self.load {
                        issues::extend_milestone(shown, *more);
                    }
                }
                (true, Ok(Data::Files(more))) => {
                    if let Load::Ready(Data::Files(shown)) = &mut self.load
                        && more.list.head == shown.list.head
                    {
                        shown.extend(more.list);
                    } else {
                        self.moved = true;
                    }
                }
                (true, Ok(more)) => {
                    if let Load::Ready(shown) = &mut self.load {
                        self.older_failed = code::extend(shown, more);
                    }
                }
                (true, Err(Load::Failed(why))) => self.older_failed = Some(why),
                (true, Err(load)) => self.load = load,
            }
        }
        if changed {
            self.drawn += 1;
            diff::lay(self);
        }
        changed
    }
}

/// Shows `page`, reading it, and puts its address in the address bar.
pub fn open(s: &mut State, page: Page, tx: &mut Tx) {
    let url = page.url();
    show(s, page);
    keep_focus(tx);
    s.set_url(url, true, tx);
}

/// Moves the focus to Refresh, which writes nothing. For a press or an address change that takes the focused
/// element off the screen: the focus would go to whatever is next to it, such as "Sign out", where a Space acts.
/// No ring is drawn: most of these are pointer presses.
pub fn keep_focus(tx: &mut Tx) {
    tx.focus(act::REFRESH, false);
}

/// Shows `page`, reading it.
pub fn show(s: &mut State, page: Page) {
    if let Some(real) = &mut s.real {
        real.act.notices.retain(|_, notice| matches!(notice, act::Notice::Unknown { .. }));
        real.page = page;
        real.read();
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn now_ms() -> i64 {
    js_sys::Date::now() as i64
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis().try_into().unwrap_or(i64::MAX))
}

/// Asks mek for `path`, with the page's own cookie, and leaves the reply in `inbox`.
#[cfg(target_arch = "wasm32")]
pub(crate) fn send(path: String, number: u64, inbox: Inbox, waker: Option<Waker>) {
    js_sys::futures::spawn_local(async move {
        let reply = get(&path).await;
        inbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((number, reply));
        if let Some(wake) = waker {
            wake();
        }
    });
}

/// The desktop can't sign in through Cloudflare Access, so it asks nothing; tests put replies in the inbox.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn send(_path: String, _number: u64, _inbox: Inbox, _waker: Option<Waker>) {}

/// Posts `body` to mek at `path`, once, and leaves the reply in `inbox`.
#[cfg(target_arch = "wasm32")]
fn post(path: String, body: String, number: u64, inbox: Inbox, waker: Option<Waker>) {
    js_sys::futures::spawn_local(async move {
        let reply = fetch(&path, Some(&body), false).await;
        inbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((number, reply));
        if let Some(wake) = waker {
            wake();
        }
    });
}

/// [`post`], which the browser finishes even if the page is closed meanwhile.
#[cfg(target_arch = "wasm32")]
pub(crate) fn post_kept_alive(path: String, body: String, number: u64, inbox: Inbox, waker: Option<Waker>) {
    js_sys::futures::spawn_local(async move {
        let reply = fetch(&path, Some(&body), true).await;
        inbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((number, reply));
        if let Some(wake) = waker {
            wake();
        }
    });
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn post_kept_alive(_path: String, _body: String, _number: u64, _inbox: Inbox, _waker: Option<Waker>) {}

#[cfg(not(target_arch = "wasm32"))]
fn post(_path: String, _body: String, _number: u64, _inbox: Inbox, _waker: Option<Waker>) {}

#[cfg(target_arch = "wasm32")]
async fn get(path: &str) -> Reply {
    fetch(path, None, false).await
}

/// A `GET`, or with `post` the `POST` of that JSON; `keepalive` lets it outlive the page.
#[cfg(target_arch = "wasm32")]
async fn fetch(path: &str, post: Option<&str>, keepalive: bool) -> Reply {
    use js_sys::futures::JsFuture;
    use wasm_bindgen::{JsCast as _, JsValue};

    let unreached = || Reply::Failed("mek didn't answer. Check the network and try again.".to_owned());
    let Some(window) = web_sys::window() else { return unreached() };
    let init = web_sys::RequestInit::new();
    init.set_method("GET");
    if let Some(body) = post {
        init.set_method("POST");
        // With the `Origin` a browser adds, these are what mek asks of a write.
        let Ok(headers) = web_sys::Headers::new() else { return unreached() };
        let json = headers.set("content-type", "application/json");
        if json.and(headers.set(wire::ACTION_HEADER, wire::ACTION_HEADER_VALUE)).is_err() {
            return unreached();
        }
        init.set_headers(&headers);
        init.set_body(&JsValue::from_str(body));
    }
    // Access asks for a sign-in with a redirect to another origin: taken as it is, never followed.
    init.set_redirect(web_sys::RequestRedirect::Manual);
    init.set_cache(web_sys::RequestCache::NoStore);
    if keepalive {
        // web-sys has no setter for it.
        let _ = js_sys::Reflect::set(&init, &JsValue::from_str("keepalive"), &JsValue::TRUE);
    }
    let Ok(response) = JsFuture::from(window.fetch_with_str_and_init(path, &init)).await else { return unreached() };
    let Ok(response) = response.dyn_into::<web_sys::Response>() else { return unreached() };
    if response.type_() == web_sys::ResponseType::Opaqueredirect {
        return Reply::SignedOut;
    }
    let status = response.status();
    let wait = response.headers().get("retry-after").ok().flatten().and_then(|v| v.parse().ok());
    let Ok(body) = response.text() else { return unreached() };
    let Ok(body) = JsFuture::from(body).await else { return unreached() };
    let body = body.as_string().unwrap_or_default();
    if post.is_some() {
        return Reply::Posted { status, body, wait };
    }
    match Reply::answered(status, body) {
        Reply::Held(_) => Reply::Held(wait),
        reply => reply,
    }
}

/// Loads the page again, which is where Access asks for the sign-in.
fn sign_in() {
    #[cfg(target_arch = "wasm32")]
    if let Some(window) = web_sys::window() {
        let _ = window.location().reload();
    }
}

fn status_of(conclusion: &str) -> Status {
    match conclusion {
        "success" => Status::Done,
        "failure" => Status::Error,
        "running" => Status::Working,
        _ => Status::Idle,
    }
}

fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

fn took(started: Option<i64>, ended: Option<i64>) -> Option<String> {
    let ms = ended?.checked_sub(started?)?.max(0);
    Some(match ms {
        ..60_000 => format!("{}.{} s", ms / 1000, ms % 1000 / 100),
        _ => format!("{} min {:02} s", ms / 60_000, ms % 60_000 / 1000),
    })
}

fn joined(parts: impl IntoIterator<Item = Option<String>>) -> String {
    parts.into_iter().flatten().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ")
}

fn ago(now: i64, at: Option<i64>) -> Option<String> {
    at.map(|at| mek_ux::when::ago(now, at))
}

/// The width of a run's time beside its jobs.
const TIME_W: f32 = 160.0;

/// When a job ran within its run, from `span`'s start to its end in milliseconds: where the run's time went, and what ran
/// side by side. `None` without the times, or in a run too short for it to say anything.
fn when(job: &wire::Job, span: (Option<i64>, Option<i64>), now: i64) -> Option<(f32, f32)> {
    let (from, to) = (span.0?, span.1.unwrap_or(now));
    let whole = to.checked_sub(from).filter(|ms| *ms >= 1000)? as f32;
    let at = |ms: i64| (ms.clamp(from, to) - from) as f32 / whole;
    let (start, end) = (at(job.started_ms?), at(job.ended_ms.unwrap_or(to)));
    Some((start, (end - start).max(0.0)))
}

/// [`when`] as a bar on a track.
fn bar(id: i64, (start, length): (f32, f32), status: Status, p: &Pal) -> El {
    // Wide enough to see, and within the track.
    let w = (length * TIME_W).max(3.0);
    let color = if status == Status::Error { p.bad } else { p.accent.alpha(0.7) };
    row()
        .key(format!("time-{id}"))
        .w(TIME_W)
        .h(6.0)
        .radius(3.0)
        .fill(p.ink.alpha(0.06))
        .child(el().w((start * TIME_W).min(TIME_W - w)).h(6.0))
        .child(el().key(format!("ran-{id}")).w(w).h(6.0).radius(3.0).fill(color))
}

/// A row that leads to `page`: its state, a name and one line.
fn link(key: String, conclusion: &str, name: String, line: String, page: Page, p: &Pal) -> El {
    let status = status_of(conclusion);
    row()
        .key(key)
        .role("link")
        .label(format!("{name}, {conclusion}, {line}"))
        .focusable(true)
        .w_full()
        .min_h(ui::hit(44.0))
        .py(ui::sp::X1)
        .px(ui::sp::X2)
        .gap(ui::sp::X3)
        .center_y()
        .radius(ui::RADIUS)
        .hover(p.ink.alpha(0.05))
        .on_press(move |s: &mut State, tx: &mut Tx| open(s, page.clone(), tx))
        .child(row().w(16.0).justify_center().child(ui::status(status, p)))
        .child(col().grow(1.0).shrink().min_w(0.0).child(t(name, ui::strong(), p.ink)).child(t(
            line,
            ui::small(),
            if status == Status::Error { p.bad } else { p.muted },
        )))
}

fn button(key: &'static str, label: &str, kind: Btn, p: &Pal, press: fn(&mut State)) -> El {
    row().child(ui::btn(key.to_owned(), label, kind, p).on_press(press))
}

/// Reads the screen again, from a button that goes as it does.
fn retry(p: &Pal) -> El {
    row().child(ui::btn("real-retry".to_owned(), "Try again", Btn::Primary, p).on_press(|s: &mut State, tx: &mut Tx| {
        if let Some(real) = &mut s.real {
            real.read();
            keep_focus(tx);
        }
    }))
}

/// One line that says what there is, or why there is nothing.
fn note(key: &'static str, line: impl Into<String>, p: &Pal) -> El {
    col().key(key).w_full().py(ui::sp::X3).child(ui::para(line.into(), p.ink))
}

/// The rows' shapes while they are on their way: the app never says "Loading" (app/README.md).
fn placeholder(p: &Pal) -> El {
    let mut c = col().key("real-placeholder").role("status").label("Loading").w_full().gap(ui::sp::X3);
    for width in [240.0, 320.0, 200.0, 280.0] {
        c = c.child(
            col()
                .gap(ui::sp::X1)
                .py(ui::sp::X1)
                .child(el().w(width * 0.6).h(12.0).radius(ui::RADIUS).fill(p.ink.alpha(0.10)))
                .child(el().w(width).h(10.0).radius(ui::RADIUS).fill(p.ink.alpha(0.06))),
        );
    }
    c
}

fn repositories(real: &Real, all: &wire::Repositories, p: &Pal) -> El {
    if all.repositories.is_empty() {
        return note("real-empty", "No runs yet. A repository shows here once mek has run a pull request or a push of it.", p);
    }
    let mut c = col().key("real-repositories").w_full().gap(ui::sp::X1);
    for r in &all.repositories {
        let run = &r.latest;
        let line = joined([Some(run.what.clone()), Some(run.title.clone()), ago(real.now_ms, run.started_ms), r.mirror.as_ref().map(copy)]);
        c = c.child(link(format!("repo-{}", r.name), &run.conclusion, r.name.clone(), line, Page::Runs { repo: r.name.clone() }, p));
    }
    c
}

/// What the list of repositories says of mek's git mirror of one.
fn copy(mirror: &wire::Mirror) -> String {
    if mirror.failing {
        return format!("mek's copy failed to fetch {} times in a row", mirror.failed_in_a_row);
    }
    match mirror.state.as_str() {
        "current" => "mek's copy is current",
        "behind" => "mek's copy is behind",
        "missing" => "mek has no copy yet",
        _ => "mek hasn't checked its copy",
    }
    .to_owned()
}

fn runs(real: &Real, repo: &str, page: &wire::Runs, p: &Pal) -> El {
    if page.runs.is_empty() {
        return note("real-empty", "mek has no run of this repository.", p);
    }
    let mut c = col().key("real-runs").w_full().gap(ui::sp::X1);
    for run in &page.runs {
        let line = joined([
            Some(run.title.clone()),
            Some(short(&run.commit).to_owned()),
            ago(real.now_ms, run.started_ms),
            took(run.started_ms, run.ended_ms).map(|t| format!("took {t}")),
        ]);
        let to = Page::Run { repo: repo.to_owned(), run: run.id };
        c = c.child(link(format!("run-{}", run.id), &run.conclusion, format!("{} · run {}", run.what, run.id), line, to, p));
    }
    if let Some(why) = &real.older_failed {
        c = c.child(note("real-older-failed", why.clone(), p));
    }
    if real.older {
        c = c.child(placeholder(p));
    } else if page.next.is_some() {
        c = c.child(button("real-older", "Older runs", Btn::Secondary, p, |s: &mut State| {
            if let Some(real) = &mut s.real {
                real.read_older();
            }
        }));
    }
    c
}

fn run_page(real: &Real, repo: &str, detail: &wire::RunDetail, p: &Pal) -> El {
    let run = &detail.run;
    let line = joined([
        Some(run.what.clone()),
        Some(run.title.clone()),
        Some(short(&run.commit).to_owned()),
        ago(real.now_ms, run.started_ms),
        took(run.started_ms, run.ended_ms).map(|t| format!("took {t}")),
    ]);
    let mut c = col().key("real-run").w_full().gap(ui::sp::X1).child(
        row()
            .key("real-run-summary")
            .w_full()
            .gap(ui::sp::X2)
            .center_y()
            .child(ui::status(status_of(&run.conclusion), p))
            .child(col().grow(1.0).shrink().min_w(0.0).child(ui::para(line, p.ink))),
    );
    // The first job that failed leads: what a red run is opened for.
    let mut jobs: Vec<&wire::Job> = detail.jobs.iter().collect();
    jobs.sort_by_key(|j| j.conclusion != "failure");
    if jobs.is_empty() {
        c = c.child(note("real-empty", "This run has no jobs.", p));
    }
    let timed = jobs.len() > 1 && !ui::phone() && ui::content_w() >= 560.0;
    for job in jobs {
        let line = joined([Some(job.title.clone()), (job.source != "mek").then(|| job.source.clone()), took(job.started_ms, job.ended_ms)]);
        let to = Page::Log { repo: repo.to_owned(), run: run.id, job: job.id };
        let mut row = link(format!("job-{}", job.id), &job.conclusion, job.name.clone(), line, to, p);
        if timed && let Some(time) = when(job, (run.started_ms, run.ended_ms), real.now_ms) {
            row = row.child(bar(job.id, time, status_of(&job.conclusion), p));
        }
        c = c.child(row);
    }
    let said = besides_jobs(marks::blocks(&detail.summary), detail.jobs.len());
    if !said.is_empty() {
        c = c.child(laid_out("real-summary", said, p));
    }
    c
}

/// A run's summary without the list of its jobs that ends it, which the rows above say already. One
/// that was cut off ends with how many more there are, and stays.
fn besides_jobs(mut said: Vec<(Kind, String)>, jobs: usize) -> Vec<(Kind, String)> {
    if jobs > 0
        && let [.., (Kind::Heading, heading), (Kind::Code, _)] = said.as_slice()
        && heading == "Jobs"
    {
        said.truncate(said.len() - 2);
    }
    said
}

/// What a text says, without its marks ([`marks`]).
fn written(key: &'static str, what: &str, p: &Pal) -> El {
    laid_out(key, marks::blocks(what), p)
}

/// What [`marks::blocks`] found, in pieces small enough to lay out.
fn laid_out(key: &'static str, blocks: Vec<(Kind, String)>, p: &Pal) -> El {
    let mut c = col().key(key).w_full().gap(ui::sp::X3);
    for (kind, said) in blocks {
        let font = match kind {
            Kind::Heading => ui::strong(),
            Kind::Plain => ui::body(),
            Kind::Code => ui::mono(),
        };
        let mut block = col().w_full();
        let lines: Vec<&str> = said.split('\n').collect();
        for piece in lines.chunks(LINES) {
            block = block.child(text(piece.join("\n")).font(font).color(p.ink).wrap().selectable(true).w_full());
        }
        c = c.child(block);
    }
    c
}

fn log(detail: &wire::Log, p: &Pal) -> El {
    let job = &detail.job;
    let line = joined([Some(job.title.clone()), took(job.started_ms, job.ended_ms), Some(format!("answer: {}", job.source))]);
    let mut c = col().key("real-log").w_full().gap(ui::sp::X3).child(
        row()
            .w_full()
            .gap(ui::sp::X2)
            .center_y()
            .child(ui::status(status_of(&job.conclusion), p))
            .child(col().grow(1.0).shrink().min_w(0.0).child(ui::para(line, p.ink))),
    );
    c = match &detail.text {
        None => c.child(note("real-empty", "Still running. Refresh to see what it says.", p)),
        Some(said) if said.trim().is_empty() => c.child(note("real-empty", "This job said nothing.", p)),
        Some(said) => c.child(written("real-text", said, p)),
    };
    c
}

fn title(page: &Page, load: &Load) -> String {
    match (page, load) {
        (Page::Repositories, _) => "Repositories".to_owned(),
        (Page::Runs { repo }, _) => repo.clone(),
        (Page::Run { run, .. }, _) => format!("Run {run}"),
        (Page::Log { .. }, Load::Ready(Data::Log(log))) => log.job.name.clone(),
        (Page::Log { .. }, _) => "Job".to_owned(),
        (Page::Pulls { closed: false, .. }, _) => "Open pull requests".to_owned(),
        (Page::Pulls { closed: true, .. }, _) => "Closed pull requests".to_owned(),
        (Page::Pull { number, .. }, _) => format!("Pull request gh-{number}"),
        (Page::Checks { number, .. }, _) => format!("Checks of gh-{number}"),
        (Page::Stack { number, .. }, _) => format!("Stack of gh-{number}"),
        (Page::Files { number, .. }, _) => format!("Files of gh-{number}"),
        (Page::Diff { path, .. }, _) => path.rsplit('/').next().unwrap_or(path).to_owned(),
        (Page::Conversation { number, .. }, _) => format!("Conversation of gh-{number}"),
        (Page::Issues { closed: false, .. }, _) => "Open issues".to_owned(),
        (Page::Issues { closed: true, .. }, _) => "Closed issues".to_owned(),
        (Page::Issue { number, .. }, _) => format!("Issue gh-{number}"),
        (Page::Milestones { closed: false, .. }, _) => "Open milestones".to_owned(),
        (Page::Milestones { closed: true, .. }, _) => "Closed milestones".to_owned(),
        (Page::Milestone { .. }, _) => "Milestone".to_owned(),
        (Page::Code { view, .. }, _) => code::title(view),
    }
}

fn head(real: &Real, p: &Pal) -> El {
    let mut crumbs = row().key("real-crumbs").role("navigation").label("Breadcrumb").w_full().gap(ui::sp::X2).center_y().flex_wrap();
    for (key, name, page) in real.page.above() {
        crumbs = crumbs
            .child(
                row()
                    .key(key)
                    .role("link")
                    .label(name.clone())
                    .focusable(true)
                    .h(ui::hit(28.0))
                    .shrink()
                    .min_w(0.0)
                    .center_y()
                    .radius(ui::RADIUS)
                    .hover(p.ink.alpha(0.05))
                    .on_press(move |s: &mut State, tx: &mut Tx| open(s, page.clone(), tx))
                    .child(t(name, ui::body(), p.accent).shrink()),
            )
            .child(t("/", ui::body(), p.faint));
    }
    let refresh = button("real-refresh", "Refresh", Btn::Secondary, p, |s: &mut State| {
        if let Some(real) = &mut s.real {
            real.refresh();
        }
    });
    let bar = row().w_full().gap(ui::sp::X3).center_y().child(t(title(&real.page, &real.load), ui::title(), p.ink).grow(1.0).shrink());
    let mut head = col().w_full().gap(ui::sp::X1).child(crumbs).child(bar.child(refresh)).children(act::session_line(real, p));
    if let Page::Runs { repo } = &real.page {
        let code = Page::Code { repo: repo.clone(), at: None, view: Code::Tree(String::new()) };
        let ways = [
            ("real-code", "Code", code),
            ("real-pull-requests", "Pull requests", Page::Pulls { repo: repo.clone(), closed: false }),
            ("real-issues", "Issues", Page::Issues { repo: repo.clone(), closed: false }),
            ("real-milestones", "Milestones", Page::Milestones { repo: repo.clone(), closed: false }),
        ];
        let ways = ways.map(|(key, label, to)| pulls::go(key, label, to, p));
        head = head.child(row().key("real-repo-tools").w_full().gap(ui::sp::X2).center_y().flex_wrap().children(ways));
    }
    if let Some(tools) = pulls::tools(&real.page, p).or_else(|| issues::tools(&real.page, p)) {
        head = head.child(tools);
    }
    if let Page::Code { repo, at, view } = &real.page
        && let Some(tools) = code::tools(real, repo, at.as_deref(), view, p)
    {
        head = head.child(tools);
    }
    head
}

/// The whole window when the app is on mek's server.
pub fn view(s: &State, real: &Real, cx: &mut Cx<State>) -> El {
    let p = ui::pal(s.dark(cx));
    let body = match &real.load {
        Load::Loading => placeholder(&p),
        Load::SignedOut => col()
            .key("real-signed-out")
            .w_full()
            .gap(ui::sp::X3)
            .child(ui::para("You're signed out. Reload to sign in through Cloudflare Access.", p.ink))
            .child(button("real-sign-in", "Reload", Btn::Primary, &p, |_| sign_in())),
        Load::Failed(why) => {
            col().key("real-failed").role("alert").w_full().gap(ui::sp::X3).child(ui::para(why.clone(), p.ink)).child(retry(&p))
        }
        Load::Ready(Data::Repositories(all)) => repositories(real, all, &p),
        Load::Ready(Data::Runs(page)) => match &real.page {
            Page::Runs { repo } => runs(real, repo, page, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Run(detail)) => match &real.page {
            Page::Run { repo, .. } => run_page(real, repo, detail, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Log(detail)) => log(detail, &p),
        Load::Unready => col()
            .key("real-unready")
            .role("status")
            .w_full()
            .gap(ui::sp::X3)
            .child(ui::para("mek's copy of this repository isn't ready yet: it is missing or still filling.", p.ink))
            .child(retry(&p)),
        Load::Held(wait) => {
            col().key("real-held").role("status").w_full().gap(ui::sp::X3).child(ui::para(pulls::held(*wait), p.ink)).child(retry(&p))
        }
        Load::Ready(Data::Pulls(page)) => match &real.page {
            Page::Pulls { repo, closed } => pulls::list(real, repo, *closed, page, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Pull(detail)) => match &real.page {
            Page::Pull { repo, .. } => pulls::one(real, repo, detail, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Checks(checks)) => match &real.page {
            Page::Checks { repo, .. } => pulls::checks(real, repo, checks, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Stack(stack)) => match &real.page {
            Page::Stack { repo, number } => stack::one(real, repo, *number, stack, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Issues(page)) => match &real.page {
            Page::Issues { repo, closed } => issues::list(real, repo, *closed, page, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Issue(detail)) => match &real.page {
            Page::Issue { repo, .. } => issues::one(real, repo, detail, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Milestones(page)) => match &real.page {
            Page::Milestones { repo, closed } => issues::milestones(real, repo, *closed, page, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Milestone(detail)) => match &real.page {
            Page::Milestone { repo, closed, .. } => issues::milestone(real, repo, *closed, detail, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Tree(tree)) => match &real.page {
            Page::Code { repo, .. } => code::tree(real, repo, tree, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Refs(refs)) => match &real.page {
            Page::Code { repo, at, .. } => code::refs(real, repo, at.as_deref(), refs, &p),
            _ => placeholder(&p),
        },
        Load::Ready(Data::Commits(commits)) => code::commits(real, commits, &p),
        Load::Ready(Data::Files(files)) => match &real.page {
            Page::Files { repo, number } => diff::files(real, repo, *number, files, &p),
            _ => placeholder(&p),
        },
        // Drawn below: they scroll by themselves, so only what is in view is built.
        Load::Ready(Data::File(_) | Data::Patch(_) | Data::Conversation(_)) => col(),
    };
    // The head stays put; what was read scrolls under it, so a log opens at its end with its name in view.
    let width = if matches!(real.page, Page::Log { .. }) { 1100.0 } else { 720.0 };
    let pad = ui::pad();
    let column = move |key: &'static str, child: El| {
        row().w_full().justify_center().child(col().key(key).w_full().max_w(width).px(pad).py(ui::sp::X3).child(child))
    };
    // A scroll of its own for each screen, so each opens at its start, and a log at its end.
    let scroll = format!("real-scroll-{}", real.page.url());
    let under = match &real.load {
        Load::Ready(Data::File(shown)) => code::file(real, shown, scroll, &p),
        Load::Ready(Data::Patch(patch)) => diff::patch(real, patch, scroll, &p),
        Load::Ready(Data::Conversation(_)) => diff::conversation(real, scroll, &p),
        _ => col()
            .key(scroll)
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .scroll(ScrollSpec { stick_bottom: matches!(real.page, Page::Log { .. }) })
            .child(column("real-content", body)),
    };
    let [sa_top, sa_right, sa_bottom, sa_left] = cx.safe_area();
    col()
        .key("real")
        .role("main")
        .w_full()
        .h_full()
        .pt(sa_top)
        .pr(sa_right)
        .pb(sa_bottom)
        .pl(sa_left)
        .fill(p.bg)
        .motion(rune::Spring::NONE)
        .instant_changes()
        .instant_entrances()
        .child(column("real-head", head(real, &p)))
        .child(under)
        .children(act::dock(real, &p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_is_placed_within_its_run() {
        let job = |started_ms, ended_ms| wire::Job { started_ms, ended_ms, ..Default::default() };
        let run = (Some(1_000), Some(5_000));
        assert_eq!(when(&job(Some(2_000), Some(4_000)), run, 9_000), Some((0.25, 0.5)));
        // Still going, in a run that is too.
        assert_eq!(when(&job(Some(3_000), None), (Some(1_000), None), 5_000), Some((0.5, 0.5)));
        // A reused answer may be from before the run, and clocks differ.
        assert_eq!(when(&job(Some(0), Some(500)), run, 9_000), Some((0.0, 0.0)));
        assert_eq!(when(&job(Some(6_000), Some(4_000)), run, 9_000), Some((1.0, 0.0)));
        assert_eq!(when(&job(None, None), run, 9_000), None);
        assert_eq!(when(&job(Some(1_000), Some(1_200)), (Some(1_000), Some(1_200)), 9_000), None);
        assert_eq!(when(&job(Some(1_000), None), (None, None), 9_000), None);
    }
}
