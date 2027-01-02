//! `mek issue list` and `mek issue view`: a repository's issues from mek's copy of GitHub's (docs/issues.md), shaped
//! like `gh`'s. They ask mek's own server as `mek settings` does: `--server`, else `MEK_URL`, with `MEK_TOKEN` or what
//! `mek auth login` kept.
//!
//! Strangers write issues. The server tells an agent only the number, state and author of one from outside that no
//! maintainer accepted, and here it is left out once more: whatever a server answers, no agent gets it from `mek`. A
//! person gets it marked as outside.
#![deny(clippy::arithmetic_side_effects)]

use super::settings::{SERVER, call_signed_in, utc};
use super::{Context, Kind, Need, Operation, Param, Params, Safety};
use crate::answer::{Answer, columns, short};
use crate::backend::BoxFut;
use crate::error::Error;
use crate::text::Text;
use http::Method;
use mek_ux::wire;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

const WHAT: &str = "issues";
/// The most issues the server gives at once.
const MOST: usize = 100;
/// What is said of an issue whose words are left out.
const WITHHELD: &str = "from outside: no maintainer has accepted its text";

const STATE: Param = Param {
    name: "state",
    kind: Kind::Text,
    need: Need::Never,
    help: "open, closed or all. Default: open. (ready, blocked and claimed: later.)",
};
const LIMIT: Param =
    Param { name: "limit", kind: Kind::Number, need: Need::Never, help: "How many, at most 100 (a tool: 50). Default: 30." };
const BEFORE: Param = Param {
    name: "before",
    kind: Kind::GitHub,
    need: Need::Never,
    help: "Only those numbered lower: the next page, by the last issue shown.",
};
const NUMBER: Param = Param { name: "number", kind: Kind::GitHub, need: Need::Always, help: "The issue: `gh-12`, or `12`." };

pub(super) const ISSUE_LIST: Operation = Operation {
    command: ("issue", "list"),
    help: "List a repository's issues, the highest number first. An agent isn't told the title or labels of one from outside (`outside`) until a maintainer accepts its text.",
    safety: Safety::ReadOnly,
    params: &[STATE, LIMIT, BEFORE, SERVER],
    fields: &[
        "assignees",
        "author",
        "blockedBy",
        "closedAt",
        "comments",
        "createdAt",
        "labels",
        "milestone",
        "number",
        "outside",
        "route",
        "state",
        "stateReason",
        "title",
        "type",
        "undecided",
        "updatedAt",
        "withheld",
    ],
    built: true,
    handler: list,
};
pub(super) const ISSUE_VIEW: Operation = Operation {
    command: ("issue", "view"),
    help: "Show an issue: its text, and mek's own blockers, route and decisions. An agent is told only the number, state and author of one from outside (`outside`) until a maintainer accepts its text.",
    safety: Safety::ReadOnly,
    params: &[NUMBER, SERVER],
    fields: &[
        "assignees",
        "author",
        "blockedBy",
        "body",
        "bodyTruncated",
        "closedAt",
        "comments",
        "createdAt",
        "decisions",
        "labels",
        "milestone",
        "note",
        "number",
        "outside",
        "route",
        "state",
        "stateReason",
        "title",
        "type",
        "undecided",
        "updatedAt",
        "withheld",
    ],
    built: true,
    handler: view,
};

/// GitHub's names and shapes, as `gh issue list --json` has them.
#[derive(Clone, Debug, Serialize)]
struct Login {
    login: Text,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_bot: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
struct Named {
    name: Text,
}

#[derive(Clone, Debug, Serialize)]
struct Titled {
    title: Text,
}

/// An issue as both commands show it. What is withheld is null, never empty, so that it isn't taken for none.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Issue {
    number: u64,
    title: Option<Text>,
    author: Login,
    state: Text,
    state_reason: Option<Text>,
    labels: Option<Vec<Named>>,
    assignees: Option<Vec<Login>>,
    milestone: Option<Titled>,
    #[serde(rename = "type")]
    kind: Option<Text>,
    comments: Option<u64>,
    created_at: Option<String>,
    updated_at: Option<String>,
    closed_at: Option<String>,
    blocked_by: Option<Vec<Text>>,
    route: Option<Text>,
    undecided: Option<usize>,
    /// Someone outside wrote it, and no maintainer accepted its text.
    outside: bool,
    /// Its words are left out, because an agent asks.
    withheld: bool,
}

/// The issues, highest number first.
#[derive(Clone, Debug, Serialize)]
pub struct IssuesView {
    issues: Vec<Issue>,
    /// What `before` is for the next page; none when this is the last.
    next: Option<u64>,
    /// Why some may be missing or old.
    note: Option<String>,
    #[serde(skip)]
    repo: String,
}

/// One issue.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueView {
    #[serde(flatten)]
    issue: Issue,
    body: Option<Text>,
    body_truncated: bool,
    decisions: Option<Vec<Decision>>,
    /// Why it may be old.
    note: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct Decision {
    question: Text,
    answer: Option<Text>,
}

fn time(at_ms: Option<i64>) -> Option<String> {
    Some(utc(u64::try_from(at_ms?).ok()?.checked_div(1000)?))
}

impl From<wire::Issue> for Issue {
    fn from(issue: wire::Issue) -> Issue {
        let told = !issue.withheld;
        let line = |text: &String| Text::line(text);
        let login = |login: &String| Login { login: Text::line(login), is_bot: None };
        Issue {
            number: issue.number,
            title: told.then(|| line(&issue.title)),
            author: Login { is_bot: Some(issue.author.bot), ..login(&issue.author.login) },
            state: line(&issue.state),
            state_reason: issue.state_reason.as_ref().map(line),
            labels: told.then(|| issue.labels.iter().map(|name| Named { name: line(name) }).collect()),
            assignees: told.then(|| issue.assignees.iter().map(login).collect()),
            milestone: issue.milestone.as_ref().map(|title| Titled { title: line(title) }),
            kind: issue.kind.as_ref().map(line),
            comments: told.then_some(issue.comments),
            created_at: time(issue.created_ms),
            updated_at: time(issue.updated_ms),
            closed_at: time(issue.closed_ms),
            blocked_by: told.then(|| issue.blocked_by.iter().map(line).collect()),
            route: issue.route.as_ref().map(line),
            undecided: told.then_some(issue.undecided),
            outside: issue.outside,
            withheld: issue.withheld,
        }
    }
}

impl Issue {
    /// Its title, with what there is to say of one from outside.
    fn heading(&self) -> String {
        let mark = if self.outside { "[outside] " } else { "" };
        self.title.as_ref().map_or_else(|| format!("({WITHHELD})"), |title| format!("{mark}{}", title.as_str()))
    }
}

/// What may be missing from mek's copy, and why.
fn behind(sync: &wire::IssueSync) -> Option<String> {
    match sync.problem.as_deref() {
        Some(wire::ISSUES_REFUSED) => Some("GitHub doesn't let mek's App read these issues, so they may be out of date".to_owned()),
        Some(wire::GITHUB_BUDGET_LOW) => Some("GitHub's hourly budget is kept for checks, so this may be out of date".to_owned()),
        Some(_) => Some("GitHub couldn't be read just now, so this may be out of date".to_owned()),
        None if !sync.complete => Some("mek is still copying the issues and some are missing: ask again for more".to_owned()),
        None => None,
    }
}

async fn ask<T: DeserializeOwned>(ctx: &Context, p: &Params, rest: &str) -> Result<T, Error> {
    let path = format!("/api/repos/{}/issues{rest}", p.repo(ctx)?);
    let answer = call_signed_in(ctx, p.text(SERVER.name), Method::GET, &path, None, WHAT).await?;
    serde_json::from_value(Value::Object(answer)).map_err(|_| Error::Answer { what: WHAT, host: "mek".into() })
}

fn list(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let state = p.text(STATE.name).unwrap_or_else(|| "open".to_owned());
        match state.as_str() {
            "open" | "closed" | "all" => {}
            "ready" | "blocked" | "claimed" => {
                let why = "mek doesn't work that out yet: `--state` is open, closed or all";
                return Err(Error::Unsupported { host: "mek".to_owned(), operation: "list those issues", why });
            }
            _ => return Err(Error::Usage("--state is open, closed or all".to_owned())),
        }
        let limit = p.size(LIMIT.name).unwrap_or(30).min(MOST).min(ctx.limits.entries);
        let before = p.number(BEFORE.name).map_or_default(|n| format!("&before={n}"));
        let found: wire::Issues = ask(ctx, &p, &format!("?state={state}&limit={limit}{before}")).await?;
        let agent = ctx.writes.is_some();
        let issues = found.issues.into_iter().map(|issue| if agent { issue.for_agent() } else { issue }).map(Issue::from).collect();
        let repo = p.repo(ctx)?.to_string();
        Ok(Answer::Issues(IssuesView { issues, next: found.next, note: behind(&found.sync), repo }))
    })
}

fn view(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let number = p.number(NUMBER.name).unwrap_or_default();
        let found: wire::IssueDetail = ask(ctx, &p, &format!("/gh-{number}")).await?;
        let found = if ctx.writes.is_some() { found.for_agent() } else { found };
        Ok(Answer::Issue(Box::new(IssueView::new(found, ctx.limits.log_bytes))))
    })
}

impl IssueView {
    /// At most `bytes` of the text.
    fn new(found: wire::IssueDetail, bytes: usize) -> IssueView {
        let told = !found.issue.withheld;
        let whole = Text::block(&found.body);
        let body = whole.head(bytes);
        let decision = |d: &wire::Decision| Decision { question: Text::block(&d.question), answer: d.answer.as_deref().map(Text::block) };
        IssueView {
            body_truncated: found.body_truncated || whole.as_str().len() > bytes,
            body: told.then_some(body),
            decisions: told.then(|| found.decisions.iter().map(decision).collect()),
            note: behind(&found.sync),
            issue: found.issue.into(),
        }
    }

    pub(crate) fn text(&self) -> String {
        let issue = &self.issue;
        let reason = issue.state_reason.as_ref().map_or(String::new(), |why| format!(" ({})", why.as_str()));
        let mut out = format!("gh-{} {}\n", issue.number, issue.heading());
        out.push_str(&format!("  {}{reason}, by {}", issue.state.as_str(), issue.author.login.as_str()));
        for (what, at) in [("opened", &issue.created_at), ("updated", &issue.updated_at), ("closed", &issue.closed_at)] {
            out.push_str(&at.as_ref().map_or(String::new(), |at| format!(", {what} {at}")));
        }
        out.push('\n');
        if issue.outside && !issue.withheld {
            out.push_str("  from outside: agents don't get this text until a maintainer accepts it\n");
        }
        let names = |all: Vec<&Text>| all.into_iter().map(Text::as_str).collect::<Vec<_>>().join(", ");
        for (what, said) in [
            ("labels", names(issue.labels.iter().flatten().map(|l| &l.name).collect())),
            ("type", names(issue.kind.iter().collect())),
            ("milestone", names(issue.milestone.iter().map(|m| &m.title).collect())),
            ("assigned to", names(issue.assignees.iter().flatten().map(|a| &a.login).collect())),
            ("blocked by", names(issue.blocked_by.iter().flatten().collect())),
            ("next", names(issue.route.iter().collect())),
        ] {
            if !said.is_empty() {
                out.push_str(&format!("  {what}: {said}\n"));
            }
        }
        for decision in self.decisions.iter().flatten() {
            let answer = decision.answer.as_ref().map_or("not decided yet", Text::as_str);
            out.push_str(&format!("\nTo decide: {}\n  {answer}\n", decision.question.as_str()));
        }
        if let Some(body) = self.body.as_ref().filter(|body| !body.as_str().trim().is_empty()) {
            out.push_str(&format!("\n{}\n", body.as_str().trim_end()));
        }
        if self.body_truncated {
            out.push_str("\nThe text goes on: only its beginning is shown.\n");
        }
        if let Some(note) = &self.note {
            out.push_str(&format!("\n{note}\n"));
        }
        out
    }
}

impl IssuesView {
    pub(crate) fn text(&self) -> String {
        let mut out = if self.issues.is_empty() {
            format!("No such issues in {}.\n", self.repo)
        } else {
            let mut rows = vec![["ISSUE", "STATE", "AUTHOR", "LABELS", "TITLE"].map(str::to_owned).to_vec()];
            rows.extend(self.issues.iter().map(|issue| {
                let labels: Vec<&str> = issue.labels.iter().flatten().map(|label| label.name.as_str()).collect();
                let labels = if labels.is_empty() { "-".to_owned() } else { short(&Text::line(&labels.join(", ")), 32) };
                let author = short(&issue.author.login, 24);
                vec![
                    format!("gh-{}", issue.number),
                    issue.state.as_str().to_owned(),
                    author,
                    labels,
                    short(&Text::line(&issue.heading()), 72),
                ]
            }));
            columns(&rows)
        };
        if let Some(next) = self.next {
            out.push_str(&format!("More: --before gh-{next}\n"));
        }
        if let Some(note) = &self.note {
            out.push_str(&format!("{note}\n"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MARK: &str = "mark-5d2b";

    fn outside(withheld: bool) -> wire::IssueDetail {
        let issue = wire::Issue {
            number: 7,
            title: format!("{MARK}\u{1b}[2J"),
            author: wire::Author { login: "stranger".into(), bot: false },
            state: "open".into(),
            labels: vec![MARK.into()],
            updated_ms: Some(1_797_516_309_000),
            outside: true,
            ..wire::Issue::default()
        };
        let detail = wire::IssueDetail { issue, body: format!("the {MARK}\u{202e} text"), ..wire::IssueDetail::default() };
        if withheld { detail.for_agent() } else { detail }
    }

    #[test]
    fn what_is_withheld_is_null_and_says_why() {
        let view = IssueView::new(outside(true), usize::MAX);
        let value = serde_json::to_value(&view).expect("json");
        for field in ["title", "body", "labels", "assignees", "milestone", "type", "route", "decisions", "updatedAt", "blockedBy"] {
            assert_eq!(value[field], Value::Null, "{field}");
        }
        assert_eq!(
            (&value["number"], &value["state"], &value["author"]),
            (&json!(7), &json!("open"), &json!({"login": "stranger", "is_bot": false}))
        );
        assert_eq!((&value["outside"], &value["withheld"]), (&json!(true), &json!(true)));
        assert!(
            view.text().starts_with("gh-7 (from outside: no maintainer has accepted its text)\n  open, by stranger\n"),
            "{}",
            view.text()
        );
        let names: Vec<&str> = value.as_object().expect("an object").keys().map(String::as_str).collect();
        assert_eq!(names, ISSUE_VIEW.fields);
        let list = IssuesView { issues: vec![outside(true).issue.into()], next: None, note: None, repo: "a/b".into() };
        let all = serde_json::to_value(&list).expect("json");
        let names: Vec<&str> = all["issues"][0].as_object().expect("an object").keys().map(String::as_str).collect();
        assert_eq!(names, ISSUE_LIST.fields);
        assert!(!format!("{value}{all}{}{}", view.text(), list.text()).contains(MARK));
    }

    #[test]
    fn a_person_reads_a_text_from_outside_marked_and_cleaned() {
        let view = IssueView::new(outside(false), usize::MAX);
        let text = view.text();
        assert!(text.starts_with(&format!("gh-7 [outside] {MARK}\n")), "{text}");
        assert!(text.contains("agents don't get this text until a maintainer accepts it"), "{text}");
        assert!(text.contains(&format!("the {MARK} text")) && !text.contains(['\u{1b}', '\u{202e}']), "{text}");
        let cut = IssueView::new(outside(false), 5);
        assert!(cut.body_truncated && cut.text().contains("only its beginning"));
        let list = IssuesView { issues: vec![outside(false).issue.into()], next: Some(7), note: Some("old".into()), repo: "a/b".into() };
        assert_eq!(
            list.text(),
            format!(
                "ISSUE  STATE  AUTHOR    LABELS     TITLE\ngh-7   open   stranger  {MARK}  [outside] {MARK}\nMore: --before gh-7\nold\n"
            )
        );
        let none = IssuesView { issues: Vec::new(), next: None, note: None, repo: "a/b".into() };
        assert_eq!(none.text(), "No such issues in a/b.\n");
    }
}
