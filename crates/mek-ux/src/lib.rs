//! What mek's app shows and lets a person do, as data: its surfaces and every action on them
//! (PRODUCT.md). The app (`app/`, built with Rune) draws its buttons, keys, menus and command palette
//! from [`ACTIONS`], and loads each surface as its own WebAssembly chunk.
//!
//! The owner's rules, held by this crate's tests (2026-12-17):
//! - every action, and every surface's first view, is an operation of `mek-cli`, so the same thing
//!   is a `mek` command and an MCP tool by the same name;
//! - every operation is reachable from the app, so nothing is only a command;
//! - every surface is a split chunk from the start (`app/src/surfaces.rs`).

pub mod access;
pub mod agent;
mod author;
pub mod change;
pub mod code;
pub mod graph;
pub mod inbox;
pub mod insight;
pub mod issue;
pub mod landing;
pub mod nav;
pub mod queue;
pub mod repo;
pub mod rules;
pub mod security;
pub mod session;
pub mod spend;
pub mod term;
pub mod text;
pub mod verdict;
pub mod when;
pub mod wire;
pub use author::Author;

/// A surface of the app: one screen, and one WebAssembly chunk on the web.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Surface {
    /// Its name, and the name of its chunk: `#[rune::split("<chunk>")]`.
    pub chunk: &'static str,
    pub title: &'static str,
    /// Its path, with `{owner}`, `{repo}` and `{number}` where they go.
    pub route: &'static str,
    /// The operation that answers what the surface first shows.
    pub reads: (&'static str, &'static str),
}

/// Something a person can do on a surface, by button, key, menu or command palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Action {
    /// Rune's action id: `<surface>.<name>`, the same in keymaps, menus and the palette.
    pub id: &'static str,
    pub label: &'static str,
    /// The default key, in Rune's keymap syntax. `None`: the palette and a button only.
    pub key: Option<&'static str>,
    /// The `mek-cli` operation: `mek <group> <verb>`, and the MCP tool `<group>_<verb>`.
    pub command: (&'static str, &'static str),
}

impl Action {
    /// The surface it is on.
    pub fn surface(&self) -> &'static str {
        self.id.split_once('.').map_or(self.id, |(surface, _)| surface)
    }

    /// What a person types instead: `mek <group> <verb>`.
    pub fn cli(&self) -> String {
        format!("mek {} {}", self.command.0, self.command.1)
    }

    /// What an agent calls instead.
    pub fn tool(&self) -> String {
        format!("{}_{}", self.command.0, self.command.1)
    }
}

const fn surface(chunk: &'static str, title: &'static str, route: &'static str, reads: (&'static str, &'static str)) -> Surface {
    Surface { chunk, title, route, reads }
}

const fn action(id: &'static str, label: &'static str, key: Option<&'static str>, command: (&'static str, &'static str)) -> Action {
    Action { id, label, key, command }
}

/// Every surface. A surface may be a tab at more than one scope ([`TABS`]); its route here is
/// the one it opens on when no scope says otherwise.
pub static SURFACES: &[Surface] = &[
    surface("inbox", "Inbox", "/", ("inbox", "list")),
    surface("changes", "Changes", "/changes", ("pr", "list")),
    surface("repos", "Repositories", "/repos", ("search", "repos")),
    surface("agents", "Agents", "/agents", ("access", "agents")),
    surface("search", "Search", "/search", ("search", "code")),
    surface("org", "Overview", "/{owner}", ("repo", "org")),
    surface("people", "People", "/{owner}/-/people", ("access", "list")),
    surface("insights", "Insights", "/{owner}/-/insights", ("queue", "trends")),
    surface("billing", "Billing", "/{owner}/-/billing", ("billing", "view")),
    surface("dir", "Directory", "/{owner}/{dir}", ("repo", "dir")),
    surface("repo", "Overview", "/{owner}/{repo}", ("repo", "view")),
    surface("code", "Code", "/{owner}/{repo}/code", ("code", "view")),
    surface("issues", "Issues", "/{owner}/{repo}/issues", ("issue", "list")),
    surface("milestones", "Milestones", "/milestones", ("milestone", "list")),
    surface("queue", "Checks", "/{owner}/{repo}/checks", ("queue", "list")),
    surface("pipeline", "Pipeline", "/{owner}/{repo}/checks/pipeline", ("pipeline", "view")),
    surface("security", "Security", "/{owner}/{repo}/security", ("alert", "list")),
    surface("settings", "Settings", "/{owner}/{repo}/settings", ("settings", "list")),
    surface("change", "Overview", "/{owner}/{repo}/changes/{number}", ("pr", "view")),
    surface("review", "Review", "/{owner}/{repo}/changes/{number}/review", ("review", "view")),
    surface("ci", "Checks", "/{owner}/{repo}/changes/{number}/checks", ("pr", "checks")),
    surface("files", "Files", "/{owner}/{repo}/changes/{number}/files", ("pr", "diff")),
];

/// Where a person is: their own view across everything, an organization, one of its directories,
/// a repository, or one change. Each scope has a row of tabs under the breadcrumb.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    You,
    Org,
    Dir,
    Repo,
    Change,
}

/// A tab of a scope: its title, the surface it shows, and its route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tab {
    pub scope: Scope,
    pub title: &'static str,
    pub chunk: &'static str,
    pub route: &'static str,
}

const fn tab(scope: Scope, title: &'static str, chunk: &'static str, route: &'static str) -> Tab {
    Tab { scope, title, chunk, route }
}

/// Every scope's tabs, in the order they show. Search is the top bar's, not a tab; the pipeline
/// opens from Checks.
pub static TABS: &[Tab] = &[
    tab(Scope::You, "Inbox", "inbox", "/"),
    tab(Scope::You, "Changes", "changes", "/changes"),
    tab(Scope::You, "Issues", "issues", "/issues"),
    tab(Scope::You, "Milestones", "milestones", "/milestones"),
    tab(Scope::You, "Repositories", "repos", "/repos"),
    tab(Scope::You, "Agents", "agents", "/agents"),
    tab(Scope::Org, "Overview", "org", "/{owner}"),
    tab(Scope::Org, "Repositories", "repos", "/{owner}/-/repos"),
    tab(Scope::Org, "Milestones", "milestones", "/{owner}/-/milestones"),
    tab(Scope::Org, "Agents", "agents", "/{owner}/-/agents"),
    tab(Scope::Org, "People", "people", "/{owner}/-/people"),
    tab(Scope::Org, "Security", "security", "/{owner}/-/security"),
    tab(Scope::Org, "Insights", "insights", "/{owner}/-/insights"),
    tab(Scope::Org, "Billing", "billing", "/{owner}/-/billing"),
    tab(Scope::Org, "Settings", "settings", "/{owner}/-/settings"),
    tab(Scope::Dir, "Overview", "dir", "/{owner}/{dir}"),
    tab(Scope::Dir, "Repositories", "repos", "/{owner}/{dir}/-/repos"),
    tab(Scope::Dir, "Settings", "settings", "/{owner}/{dir}/-/settings"),
    tab(Scope::Repo, "Overview", "repo", "/{owner}/{repo}"),
    tab(Scope::Repo, "Code", "code", "/{owner}/{repo}/code"),
    tab(Scope::Repo, "Changes", "changes", "/{owner}/{repo}/changes"),
    tab(Scope::Repo, "Issues", "issues", "/{owner}/{repo}/issues"),
    tab(Scope::Repo, "Milestones", "milestones", "/{owner}/{repo}/milestones"),
    tab(Scope::Repo, "Checks", "queue", "/{owner}/{repo}/checks"),
    tab(Scope::Repo, "Agents", "agents", "/{owner}/{repo}/agents"),
    tab(Scope::Repo, "Security", "security", "/{owner}/{repo}/security"),
    tab(Scope::Repo, "Insights", "insights", "/{owner}/{repo}/insights"),
    tab(Scope::Repo, "Settings", "settings", "/{owner}/{repo}/settings"),
    tab(Scope::Change, "Overview", "change", "/{owner}/{repo}/changes/{number}"),
    tab(Scope::Change, "Review", "review", "/{owner}/{repo}/changes/{number}/review"),
    tab(Scope::Change, "Checks", "ci", "/{owner}/{repo}/changes/{number}/checks"),
    tab(Scope::Change, "Files", "files", "/{owner}/{repo}/changes/{number}/files"),
];

/// The tabs of `scope`, in order.
pub fn tabs(scope: Scope) -> impl Iterator<Item = &'static Tab> {
    TABS.iter().filter(move |t| t.scope == scope)
}

/// Every action, by surface.
pub static ACTIONS: &[Action] = &[
    action("inbox.delegate", "Hand to an agent", Some("shift-d"), ("inbox", "delegate")),
    action("inbox.done", "Done", Some("e"), ("inbox", "done")),
    action("inbox.resume", "Resume where you left off", None, ("session", "view")),
    action("inbox.sessions", "Your sessions", None, ("session", "list")),
    action("inbox.snooze", "Snooze", Some("s"), ("inbox", "snooze")),
    action("repo.add", "Add a repository", None, ("repo", "add")),
    action("repo.search", "Find a repository", Some("cmd-shift-o"), ("search", "repos")),
    action("code.refs", "Definition and references", Some("f12"), ("code", "refs")),
    action("code.search", "Search code", Some("cmd-shift-f"), ("search", "code")),
    action("change.close", "Close", None, ("pr", "close")),
    action("change.create", "New change", None, ("pr", "create")),
    action("change.diff", "Diff", Some("d"), ("pr", "diff")),
    action("change.land", "Land the stack", None, ("pr", "land")),
    action("change.list", "Open changes", Some("g c"), ("pr", "list")),
    action("change.merge", "Merge when green", Some("cmd-enter"), ("pr", "merge")),
    action("change.stack", "Stack", None, ("pr", "stack")),
    action("review.approve", "Approve this scope", Some("a"), ("review", "approve")),
    action("review.claim", "Claim this part", Some("c"), ("review", "claim")),
    action("review.comment", "Comment", Some("r"), ("review", "comment")),
    action("review.handoff", "Hand the rest on", Some("shift-h"), ("review", "handoff")),
    action("review.resolve", "Resolve finding", Some("x"), ("review", "resolve")),
    action("ci.cancel", "Cancel run", None, ("run", "cancel")),
    action("ci.log", "Job log", Some("l"), ("run", "log")),
    action("ci.rerun", "Rerun", Some("shift-r"), ("run", "rerun")),
    action("ci.runs", "Runs", Some("g r"), ("run", "list")),
    action("ci.view", "Run", Some("enter"), ("run", "view")),
    action("ci.wait", "Wait for it", Some("w"), ("run", "wait")),
    action("ci.why", "Why is it red", Some("y"), ("run", "why")),
    action("queue.flaky", "Flaky tests", Some("f"), ("flaky", "list")),
    action("issues.claim", "Claim", Some("c"), ("issue", "claim")),
    action("issues.close", "Close", None, ("issue", "close")),
    action("issues.create", "New issue", Some("n"), ("issue", "create")),
    action("issues.import", "Import from GitHub", None, ("issue", "import")),
    action("issues.view", "Open issue", Some("enter"), ("issue", "view")),
    action("security.advisories", "Advisories", Some("g a"), ("advisory", "list")),
    action("security.advisory", "Open advisory", None, ("advisory", "view")),
    action("security.delegate", "Hand to an agent", Some("shift-d"), ("alert", "delegate")),
    action("security.dismiss", "Dismiss", None, ("alert", "dismiss")),
    action("security.publish", "Publish advisory", None, ("advisory", "publish")),
    action("security.report", "Report a vulnerability", None, ("advisory", "report")),
    action("security.view", "Open alert", Some("enter"), ("alert", "view")),
    action("billing.limit", "Set limit", None, ("billing", "limit")),
    action("billing.request", "Ask for a higher limit", None, ("billing", "request")),
    action("people.agent", "Set an agent's level", None, ("trust", "agent")),
    action("people.hide", "Hide report", None, ("vouch", "hide")),
    action("people.history", "Who set a level", None, ("trust", "log")),
    action("people.level", "Set level", None, ("trust", "set")),
    action("people.levels", "Trust levels", None, ("trust", "list")),
    action("people.lift", "Lift a limit", None, ("vouch", "lift")),
    action("people.limit", "Is someone limited", None, ("vouch", "limit")),
    action("people.queue", "Queued reports", None, ("vouch", "queue")),
    action("people.report", "Report a person", None, ("vouch", "report")),
    action("people.retract", "Retract what I said", None, ("vouch", "retract")),
    action("people.said", "What was said about them", None, ("vouch", "list")),
    action("people.shown", "Who hid or showed it", None, ("vouch", "log")),
    action("people.transfer", "Transfer of the org", None, ("transfer", "show")),
    action("people.transfer-accept", "Accept the org", None, ("transfer", "accept")),
    action("people.transfer-start", "Hand the org on", None, ("transfer", "start")),
    action("people.transfer-withdraw", "Withdraw the transfer", None, ("transfer", "withdraw")),
    action("people.undo", "Undo a level", None, ("trust", "undo")),
    action("people.unhide", "Unhide report", None, ("vouch", "unhide")),
    action("people.vouch", "Vouch for a person", None, ("vouch", "add")),
    action("settings.access", "Who can do what", Some("g p"), ("access", "list")),
    action("settings.archive", "Remove repository", None, ("repo", "archive")),
    action("settings.export", "Export", None, ("repo", "export")),
    action("settings.grant", "Grant access", None, ("access", "grant")),
    action("settings.restore", "Restore repository", None, ("repo", "restore")),
    action("settings.revoke", "Revoke access", None, ("access", "revoke")),
    action("settings.history", "Who changed it", None, ("settings", "log")),
    action("settings.reset", "Reset to default", None, ("settings", "delete")),
    action("settings.set", "Change setting", None, ("settings", "set")),
    action("settings.value", "Show value", None, ("settings", "get")),
];

#[cfg(test)]
mod tests;
