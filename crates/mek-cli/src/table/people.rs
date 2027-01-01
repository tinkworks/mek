//! `mek trust`, `mek transfer` and `mek vouch`: the trust ladder and the vouches and reports people make about each other
//! (docs/platform.md, docs/vouching.md; the owner's decisions of 2026-12-20, issue #476). They ask mek's
//! own server as `mek settings` does: `--server`, else `MEK_URL`, with `MEK_TOKEN`. What each may do is
//! the server's to decide, on the asker's level: these commands check nothing of their own but the shape
//! of what is typed.
//!
//! Everything that changes a level or makes a vouch is a person's: an agent is refused here before any
//! request, as it is by the server. So is reading a reason or the queue, since a stranger may have
//! written it. An agent may report someone other than its own person (owner, mek#482), and its report is
//! queued; it may not change a level, not even its own. Nor may it start, withdraw or accept a transfer of
//! the org's ownership, nor read one (docs/platform.md, mek#492).
#![deny(clippy::arithmetic_side_effects)]

use super::settings::{SERVER, call, utc};
use super::{Context, Kind, Need, Operation, Param, Params, Safety};
use crate::answer::Answer;
use crate::backend::BoxFut;
use crate::error::Error;
use http::Method;
use serde::Serialize;
use serde_json::{Map, Value, json};

const WHO: Param = Param { name: "who", kind: Kind::Text, need: Need::Always, help: "The person, by their login." };
const ABOUT: Param = Param { name: "about", kind: Kind::Text, need: Need::Always, help: "The person it is about, by their login." };
const AGENT: Param = Param { name: "agent", kind: Kind::Text, need: Need::Always, help: "The agent, by the name it acts under." };
const LEVEL: Param = Param {
    name: "level",
    kind: Kind::Text,
    need: Need::Always,
    help: "stranger, vetted, contributor, collaborator, maintainer or owner. Up one step at a time; down any number.",
};
const ACTION: Param = Param { name: "action", kind: Kind::Number, need: Need::Always, help: "The action's id, from `trust log`." };
const ID: Param = Param { name: "id", kind: Kind::Number, need: Need::Always, help: "The statement's id, from `vouch list`." };
const OWNER: Param =
    Param { name: "owner", kind: Kind::Text, need: Need::Never, help: "The tenant: a GitHub owner. Default: the repository's." };
/// [`OWNER`] where it isn't filled in: [`named_tenant`].
const ORG: Param = Param { help: "The org to hand over, a GitHub owner. Required: the repository's owner isn't assumed.", ..OWNER };
const CURSOR: Param = Param {
    name: "cursor",
    kind: Kind::Text,
    need: Need::Never,
    help: "The next page: the `next` of the page before. Without it, the newest.",
};
const LIMIT: Param = Param { name: "limit", kind: Kind::Number, need: Need::Never, help: "How many entries, at most 100. Default: 30." };
const REASON: Param =
    Param { name: "reason", kind: Kind::Text, need: Need::Never, help: "Why, in your own words, up to 2,048 bytes of plain text." };
const REPORT_REASON: Param = Param {
    name: "reason",
    kind: Kind::Text,
    need: Need::Always,
    help: "Why, in your own words, up to 2,048 bytes of plain text. A report says why.",
};

pub(super) const TRUST_LIST: Operation = Operation {
    command: ("trust", "list"),
    help: "Everyone at a level in a tenant, or one person's level and their agents'.",
    safety: Safety::ReadOnly,
    params: &[Param { need: Need::Never, ..WHO }, OWNER, SERVER],
    fields: &["agents", "people", "person", "tenant"],
    built: true,
    handler: trust_list,
};
pub(super) const TRUST_SET: Operation = Operation {
    command: ("trust", "set"),
    help: "Change a person's level. Only a maintainer or the owner does, above both the old and the new level, never for themselves; nobody is made the owner this way: `mek transfer` moves ownership. The action log keeps who.",
    safety: Safety::Person { instead: None },
    params: &[WHO, LEVEL, OWNER, SERVER],
    fields: &["entry", "person"],
    built: true,
    handler: trust_set,
};
pub(super) const TRUST_AGENT: Operation = Operation {
    command: ("trust", "agent"),
    help: "Change an agent's own level, never above its person's. A person sets their own agent's up to their own level; anyone else's agent follows the rules of a person's level. Lowering a person lowers their agents with them, and raising them raises nobody's.",
    safety: Safety::Person { instead: None },
    params: &[WHO, AGENT, LEVEL, OWNER, SERVER],
    fields: &["entry", "person"],
    built: true,
    handler: trust_agent,
};
pub(super) const TRUST_UNDO: Operation = Operation {
    command: ("trust", "undo"),
    help: "Reverse a change of level, from its action id. Only while nothing has changed that level since, by someone above both levels and never for themselves.",
    safety: Safety::Person { instead: None },
    params: &[ACTION, OWNER, SERVER],
    fields: &["entry"],
    built: true,
    handler: trust_undo,
};
pub(super) const TRUST_LOG: Operation = Operation {
    command: ("trust", "log"),
    help: "The changes of one person's level, or of one of their agents', newest first, and who made them.",
    safety: Safety::ReadOnly,
    params: &[WHO, Param { need: Need::Never, help: "Read this agent's level instead.", ..AGENT }, LIMIT, OWNER, SERVER],
    fields: &["entries"],
    built: true,
    handler: trust_log,
};
const TO: Param = Param {
    name: "to",
    kind: Kind::Text,
    need: Need::Always,
    help: "The person to hand the org to, by their login, as the trust ladder keys them. They must be a maintainer already.",
};

pub(super) const TRANSFER_SHOW: Operation = Operation {
    command: ("transfer", "show"),
    help: "The open transfer of an org's ownership: who started it and who may accept it. The owner and the person named are told; anyone else is refused.",
    safety: Safety::Person { instead: None },
    params: &[OWNER, SERVER],
    fields: &["transfer"],
    built: true,
    handler: transfer_show,
};
pub(super) const TRANSFER_START: Operation = Operation {
    command: ("transfer", "start"),
    help: "Start handing the org to another person: only the owner does, and only to a maintainer. It takes effect when they accept, and then you become a maintainer. A second start replaces the first. Shows the login as the trust ladder keys it, which is who may accept. An agent never starts one, not even the owner's.",
    safety: Safety::Person { instead: None },
    params: &[TO, ORG, SERVER],
    fields: &["entry", "transfer"],
    built: true,
    handler: transfer_start,
};
pub(super) const TRANSFER_WITHDRAW: Operation = Operation {
    command: ("transfer", "withdraw"),
    help: "Withdraw the open transfer, as the owner, until it is accepted.",
    safety: Safety::Person { instead: None },
    params: &[OWNER, SERVER],
    fields: &["entry", "transfer"],
    built: true,
    handler: transfer_withdraw,
};
pub(super) const TRANSFER_ACCEPT: Operation = Operation {
    command: ("transfer", "accept"),
    help: "Accept the transfer of an org to you, as the person named: you become the owner and the old owner a maintainer, at once. An agent never accepts one.",
    safety: Safety::Person { instead: None },
    params: &[ORG, SERVER],
    fields: &["entry", "levels", "owner", "previous"],
    built: true,
    handler: transfer_accept,
};
pub(super) const VOUCH_ADD: Operation = Operation {
    command: ("vouch", "add"),
    help: "Vouch for a person in this repository, if you are vetted or above. One standing statement per person you speak about, a vouch or a report; at most 100 standing vouches by you in a repository and 1,000 ever in a tenant. An agent never vouches.",
    safety: Safety::Person { instead: None },
    params: &[ABOUT, REASON, SERVER],
    fields: &["received", "statement"],
    built: true,
    handler: vouch_add,
};
pub(super) const VOUCH_REPORT: Operation = Operation {
    command: ("vouch", "report"),
    help: "Report a person in this repository, saying why: anyone who can sign in may. You are told it was received, not where it goes: a vouched reporter's is read by maintainers, any other, an agent's always, waits in a queue. One standing statement per person you speak about; at most 50 reports by you in a repository and 100 in a tenant. An agent never reports its own person.",
    safety: Safety::Limited { idempotent: false },
    params: &[ABOUT, REPORT_REASON, SERVER],
    fields: &["received", "statement"],
    built: true,
    handler: vouch_report,
};
pub(super) const VOUCH_QUEUE: Operation = Operation {
    command: ("vouch", "queue"),
    help: "The reports that wait in the queue of this repository, newest first, for a maintainer or the owner. Nothing surfaces them by itself. The reasons are other people's text, so an agent never reads them.",
    safety: Safety::Person { instead: None },
    params: &[LIMIT, CURSOR, SERVER],
    fields: &["next", "note", "project", "queue"],
    built: true,
    handler: vouch_queue,
};
pub(super) const VOUCH_RETRACT: Operation = Operation {
    command: ("vouch", "retract"),
    help: "Retract your own vouch or report. It stays, marked retracted, and you may then say something new.",
    safety: Safety::Person { instead: None },
    params: &[ID, SERVER],
    fields: &["statement"],
    built: true,
    handler: vouch_retract,
};
pub(super) const VOUCH_LIST: Operation = Operation {
    command: ("vouch", "list"),
    help: "What was said about a person in this repository, newest first, for maintainers. The reasons are other people's text, so an agent never reads them.",
    safety: Safety::Person { instead: None },
    params: &[
        ABOUT,
        Param { name: "hidden", kind: Kind::Switch, need: Need::Never, help: "Include the reports a maintainer hid." },
        LIMIT,
        CURSOR,
        SERVER,
    ],
    fields: &["about", "next", "note", "project", "statements"],
    built: true,
    handler: vouch_list,
};
pub(super) const VOUCH_HIDE: Operation = Operation {
    command: ("vouch", "hide"),
    help: "Hide a report from the usual list, as a maintainer. It stays stored and the action log keeps who hid it. Never a report about yourself.",
    safety: Safety::Person { instead: None },
    params: &[ID, SERVER],
    fields: &["statement"],
    built: true,
    handler: vouch_hide,
};
pub(super) const VOUCH_UNHIDE: Operation = Operation {
    command: ("vouch", "unhide"),
    help: "Show a hidden report again, as a maintainer. The action log keeps who did.",
    safety: Safety::Person { instead: None },
    params: &[ID, SERVER],
    fields: &["statement"],
    built: true,
    handler: vouch_unhide,
};
pub(super) const VOUCH_LIMIT: Operation = Operation {
    command: ("vouch", "limit"),
    help: "Whether the rate limit of a vetted person's report runs on a person, and until when: your own to read, and a maintainer's. You are never told who reported you. It ends by itself after 24 hours.",
    safety: Safety::Person { instead: None },
    params: &[ABOUT, OWNER, SERVER],
    fields: &["limited", "person", "report", "strictness", "until", "until_ms"],
    built: true,
    handler: vouch_limit,
};
pub(super) const VOUCH_LIFT: Operation = Operation {
    command: ("vouch", "lift"),
    help: "Lift the rate limit that runs on a person, as a maintainer or the owner. The report stays and the action log keeps who lifted it. For a stronger step, change their level.",
    safety: Safety::Person { instead: None },
    params: &[ABOUT, OWNER, SERVER],
    fields: &["lifted"],
    built: true,
    handler: vouch_lift,
};
pub(super) const VOUCH_LOG: Operation = Operation {
    command: ("vouch", "log"),
    help: "Who hid or showed a statement, newest first.",
    safety: Safety::ReadOnly,
    params: &[ID, LIMIT, SERVER],
    fields: &["entries"],
    built: true,
    handler: vouch_log,
};

/// What the server answered, and how to show it to a person.
#[derive(Clone, Debug, Serialize)]
pub struct PeopleView {
    #[serde(flatten)]
    pub answer: Map<String, Value>,
    #[serde(skip)]
    shape: Shape,
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    Levels,
    Transfer,
    Person,
    Changed,
    Log,
    Statements,
    Statement,
    /// What was said, as told to its author: that it was received.
    Said,
    Queue,
    Limit,
    Lifted,
}

impl PeopleView {
    pub(crate) fn text(&self) -> String {
        let answer = Value::Object(self.answer.clone());
        match self.shape {
            Shape::Levels => levels(&answer),
            Shape::Transfer => transfer(&answer),
            Shape::Person => person(&answer),
            Shape::Changed => changed(&answer),
            Shape::Log => logged(&answer),
            Shape::Statements => statements(&answer),
            Shape::Statement => statement(&answer["statement"]),
            Shape::Said => format!("received\n{}", statement(&answer["statement"])),
            Shape::Queue => queue(&answer),
            Shape::Limit => limit_line(&answer),
            Shape::Lifted => lifted_line(&answer),
        }
    }
}

/// A login or an agent's name in a path: what GitHub allows, and no more.
fn name(text: Option<String>, what: &str) -> Result<String, Error> {
    let text = text.unwrap_or_default();
    let ok = !text.is_empty() && text.len() <= 64 && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    if ok { Ok(text) } else { Err(Error::Usage(format!("`{text}` isn't {what}"))) }
}

/// The tenant: `--owner`, else the repository's owner.
fn tenant(ctx: &Context, p: &Params) -> Result<String, Error> {
    let owner = match p.text(OWNER.name) {
        Some(owner) => owner,
        None => p.repo(ctx)?.to_string().split_once('/').map_or_default(|(owner, _)| owner.to_owned()),
    };
    name(Some(owner), "a GitHub owner, such as tinkworks")
}

/// The tenant of a step that hands an org over: `--owner`, typed. The repository the command happens to run in
/// doesn't choose which org changes hands.
fn named_tenant(p: &Params) -> Result<String, Error> {
    match p.text(OWNER.name) {
        Some(owner) => name(Some(owner), "a GitHub owner, such as tinkworks"),
        None => Err(Error::Usage("say which org changes hands: --owner OWNER".into())),
    }
}

/// `&cursor=...` for the page asked for, which is what the server gave as `next`: base64url, nothing else.
fn cursor(p: &Params) -> Result<String, Error> {
    let Some(cursor) = p.text(CURSOR.name) else { return Ok(String::new()) };
    let ok = !cursor.is_empty() && cursor.len() <= 128 && cursor.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if ok { Ok(format!("&cursor={cursor}")) } else { Err(Error::Usage("--cursor is the `next` of a page".into())) }
}

fn limit(p: &Params) -> Result<u64, Error> {
    let limit = p.number(LIMIT.name).unwrap_or(30);
    if limit > 100 {
        return Err(Error::Usage("--limit is at most 100".into()));
    }
    Ok(limit)
}

async fn ask(ctx: &Context, p: &Params, method: Method, path: String, body: Option<Value>, shape: Shape) -> Result<Answer, Error> {
    let answer = call(ctx, p.text(SERVER.name), method, &path, body.map(|b| b.to_string()), "people").await?;
    Ok(Answer::People(PeopleView { answer, shape }))
}

fn level(p: &Params) -> Result<Value, Error> {
    let level = p.text(LEVEL.name).unwrap_or_default();
    let known = ["stranger", "vetted", "contributor", "collaborator", "maintainer", "owner"];
    if !known.contains(&level.as_str()) {
        return Err(Error::Usage(format!("`{level}` isn't a level: {}", known.join(", "))));
    }
    Ok(json!({ "level": level }))
}

fn trust_list(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let base = format!("/api/owners/{}/people", tenant(ctx, &p)?);
        match p.text(WHO.name) {
            Some(who) => {
                let who = name(Some(who), "a person's login")?;
                ask(ctx, &p, Method::GET, format!("{base}/{who}"), None, Shape::Person).await
            }
            None => ask(ctx, &p, Method::GET, base, None, Shape::Levels).await,
        }
    })
}

fn trust_set(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let who = name(p.text(WHO.name), "a person's login")?;
        let path = format!("/api/owners/{}/people/{who}", tenant(ctx, &p)?);
        ask(ctx, &p, Method::PUT, path, Some(level(&p)?), Shape::Changed).await
    })
}

fn trust_agent(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let who = name(p.text(WHO.name), "a person's login")?;
        let agent = name(p.text(AGENT.name), "an agent's name")?;
        let path = format!("/api/owners/{}/people/{who}/agents/{agent}", tenant(ctx, &p)?);
        ask(ctx, &p, Method::PUT, path, Some(level(&p)?), Shape::Changed).await
    })
}

fn trust_undo(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let id = p.number(ACTION.name).unwrap_or_default();
        let path = format!("/api/owners/{}/actions/{id}/undo", tenant(ctx, &p)?);
        ask(ctx, &p, Method::POST, path, None, Shape::Changed).await
    })
}

fn trust_log(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let who = name(p.text(WHO.name), "a person's login")?;
        let mut path = format!("/api/owners/{}/people/{who}/log?limit={}", tenant(ctx, &p)?, limit(&p)?);
        if let Some(agent) = p.text(AGENT.name) {
            path.push_str(&format!("&agent={}", name(Some(agent), "an agent's name")?));
        }
        ask(ctx, &p, Method::GET, path, None, Shape::Log).await
    })
}

fn said(ctx: &Context, p: &Params, kind: &str, reason: Option<String>) -> Result<(String, Value), Error> {
    let about = name(p.text(ABOUT.name), "a person's login")?;
    let repo = p.repo(ctx)?;
    Ok((format!("/api/repos/{repo}/{kind}"), json!({ "about": about, "reason": reason })))
}

fn transfer_show(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let path = format!("/api/owners/{}/transfer", tenant(ctx, &p)?);
        ask(ctx, &p, Method::GET, path, None, Shape::Transfer).await
    })
}

fn transfer_start(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let to = name(p.text(TO.name), "a person's login")?;
        let path = format!("/api/owners/{}/transfer", named_tenant(&p)?);
        ask(ctx, &p, Method::PUT, path, Some(json!({ "to": to })), Shape::Transfer).await
    })
}

fn transfer_withdraw(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let path = format!("/api/owners/{}/transfer", tenant(ctx, &p)?);
        ask(ctx, &p, Method::DELETE, path, None, Shape::Transfer).await
    })
}

fn transfer_accept(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let path = format!("/api/owners/{}/transfer/accept", named_tenant(&p)?);
        ask(ctx, &p, Method::POST, path, None, Shape::Transfer).await
    })
}

fn vouch_add(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let (path, body) = said(ctx, &p, "vouches", p.text(REASON.name))?;
        ask(ctx, &p, Method::POST, path, Some(body), Shape::Said).await
    })
}

fn vouch_report(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let (path, body) = said(ctx, &p, "reports", p.text(REPORT_REASON.name))?;
        ask(ctx, &p, Method::POST, path, Some(body), Shape::Said).await
    })
}

/// `/api/repos/OWNER/NAME/statements/ID/WHAT`.
fn on_statement(ctx: &Context, p: &Params, what: &str) -> Result<String, Error> {
    let id = p.number(ID.name).unwrap_or_default();
    Ok(format!("/api/repos/{}/statements/{id}/{what}", p.repo(ctx)?))
}

fn vouch_retract(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let path = on_statement(ctx, &p, "retract")?;
        ask(ctx, &p, Method::POST, path, None, Shape::Statement).await
    })
}

fn vouch_hide(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let path = on_statement(ctx, &p, "hide")?;
        ask(ctx, &p, Method::POST, path, None, Shape::Statement).await
    })
}

fn vouch_unhide(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let path = on_statement(ctx, &p, "unhide")?;
        ask(ctx, &p, Method::POST, path, None, Shape::Statement).await
    })
}

fn vouch_list(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let about = name(p.text(ABOUT.name), "a person's login")?;
        let hidden = if p.0.get("hidden").and_then(Value::as_bool).unwrap_or(false) { "&hidden=true" } else { "" };
        let path = format!("/api/repos/{}/people/{about}/statements?limit={}{hidden}{}", p.repo(ctx)?, limit(&p)?, cursor(&p)?);
        ask(ctx, &p, Method::GET, path, None, Shape::Statements).await
    })
}

fn vouch_queue(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let path = format!("/api/repos/{}/queue?limit={}{}", p.repo(ctx)?, limit(&p)?, cursor(&p)?);
        ask(ctx, &p, Method::GET, path, None, Shape::Queue).await
    })
}

fn vouch_limit(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let about = name(p.text(ABOUT.name), "a person's login")?;
        let path = format!("/api/owners/{}/people/{about}/limit", tenant(ctx, &p)?);
        ask(ctx, &p, Method::GET, path, None, Shape::Limit).await
    })
}

fn vouch_lift(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let about = name(p.text(ABOUT.name), "a person's login")?;
        let path = format!("/api/owners/{}/people/{about}/limit", tenant(ctx, &p)?);
        ask(ctx, &p, Method::DELETE, path, None, Shape::Lifted).await
    })
}

fn vouch_log(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let path = format!("{}?limit={}", on_statement(ctx, &p, "log")?, limit(&p)?);
        ask(ctx, &p, Method::GET, path, None, Shape::Log).await
    })
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("-")
}

fn time(ms: &Value) -> String {
    ms.as_u64().map_or_else(|| "-".to_owned(), |ms| utc(ms.checked_div(1000).unwrap_or(0)))
}

/// `NAME  LEVEL`, an agent's marked.
fn level_line(p: &Value) -> String {
    let agent = if p["agent"].as_bool().unwrap_or(false) { "  (agent)" } else { "" };
    format!("{}  {}{agent}\n", text(&p["name"]), text(&p["level"]))
}

fn levels(answer: &Value) -> String {
    answer["people"].as_array().into_iter().flatten().map(level_line).collect()
}

fn person(answer: &Value) -> String {
    let mut out = level_line(&answer["person"]);
    out.extend(answer["agents"].as_array().into_iter().flatten().map(level_line));
    out
}

/// A transfer in any of its answers: the open one, a started one, a withdrawn one, an accepted one.
fn transfer(answer: &Value) -> String {
    let mut out = if answer["entry"].is_object() { action(&answer["entry"]) } else { String::new() };
    let open = &answer["transfer"];
    if open.is_object() {
        out.push_str(&format!(
            "{} hands the org to {} ({}, keyed as `{}`), who accepts it with `mek transfer accept --owner ORG`; action {}\n",
            text(&open["from"]),
            text(&open["to"]["name"]),
            text(&open["to"]["level"]),
            text(&open["to"]["name"]),
            open["entry"]
        ));
    } else if answer["owner"].is_object() {
        out.push_str(&format!("{} is the owner now", text(&answer["owner"]["name"])));
        out.push_str(&format!(", and {} a maintainer\n", answer["previous"]["name"].as_str().unwrap_or("the one before")));
    } else if answer.get("transfer").is_some() && out.is_empty() {
        out.push_str("no transfer is open\n");
    } else if answer.get("transfer").is_some() {
        out.push_str("withdrawn\n");
    }
    out
}

fn action(e: &Value) -> String {
    format!("action {}: {} {} {}\n", e["id"], text(&e["actor"]), text(&e["what"]), text(&e["target"]))
}

/// What a change did: its action, then the level now.
fn changed(answer: &Value) -> String {
    let mut out = action(&answer["entry"]);
    if answer["person"].is_object() {
        out.push_str(&level_line(&answer["person"]));
    }
    out
}

/// One line per entry: when, who, what, on what.
fn logged(answer: &Value) -> String {
    answer["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            format!("{}  {}  {}  {}  (action {})\n", time(&e["at_ms"]), text(&e["actor"]), text(&e["what"]), text(&e["target"]), e["id"])
        })
        .collect()
}

fn statement(s: &Value) -> String {
    let mut out = format!("{}  {}  {} about {}  {}", s["id"], text(&s["kind"]), text(&s["author"]), text(&s["about"]), time(&s["at_ms"]));
    if !s["retracted_at_ms"].is_null() {
        out.push_str(&format!("  retracted {}", time(&s["retracted_at_ms"])));
    }
    if s["queued"].as_bool() == Some(true) {
        out.push_str("  queued");
    }
    if let Some(hidden) = s["hidden"].as_object() {
        out.push_str(&format!("  hidden by {}", hidden.get("by").map_or("-", text)));
    }
    out.push('\n');
    if let Some(reason) = s["reason"].as_str() {
        out.push_str(&format!("    {}\n", reason.replace('\n', "\n    ")));
    }
    out
}

/// A page's lines, and where the next one is if there is one.
fn paged(list: &Value, answer: &Value) -> String {
    let mut out: String = list.as_array().into_iter().flatten().map(statement).collect();
    if let Some(next) = answer["next"].as_str() {
        out.push_str(&format!("more: --cursor {next}\n"));
    }
    out
}

/// `NAME is limited until TIME (strictness)`, and for a maintainer the report that did it; or `not limited`.
fn limit_line(answer: &Value) -> String {
    let who = text(&answer["person"]);
    if answer["limited"].as_bool() != Some(true) {
        return format!("{who} is not limited\n");
    }
    let mut out = format!("{who} is limited until {} ({})\n", time(&answer["until_ms"]), text(&answer["strictness"]));
    if let Some(report) = answer["report"].as_object() {
        let field = |k: &str| report.get(k).map_or_else(|| "-".to_owned(), |v| v.as_str().map_or_else(|| v.to_string(), str::to_owned));
        out.push_str(&format!("report {} in {} by {}\n", field("id"), field("project"), field("author")));
    }
    out
}

fn lifted_line(answer: &Value) -> String {
    let l = &answer["lifted"];
    format!("lifted the limit on {} (report {})\n", text(&l["person"]), l["report"])
}

fn queue(answer: &Value) -> String {
    paged(&answer["queue"], answer)
}

fn statements(answer: &Value) -> String {
    paged(&answer["statements"], answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_read_as_lines() {
        let people = json!({"people": [
            {"name": "olive", "level": "owner", "agent": false},
            {"name": "waaagh@olive", "level": "maintainer", "agent": true},
        ]});
        assert_eq!(levels(&people), "olive  owner\nwaaagh@olive  maintainer  (agent)\n");
        let set = json!({
            "entry": {"id": 7, "actor": "user:max", "what": "trust.set", "target": "trust/acme/sam"},
            "person": {"name": "sam", "level": "vetted", "agent": false},
        });
        assert_eq!(changed(&set), "action 7: user:max trust.set trust/acme/sam\nsam  vetted\n");
        let hidden = json!({"statement": {
            "id": 3, "kind": "report", "author": "alice", "about": "bob", "at_ms": 1_797_516_309_000_u64,
            "reason": "spam\nagain", "retracted_at_ms": null, "hidden": {"by": "max", "at_ms": 1},
        }});
        assert_eq!(
            statement(&hidden["statement"]),
            "3  report  alice about bob  2026-12-17T14:05:09Z  hidden by max\n    spam\n    again\n"
        );
    }

    /// A transfer is told as it is: none, open with the login the ladder keys, withdrawn, accepted.
    #[test]
    fn a_transfer_is_told_with_the_login_it_is_keyed_by() {
        let entry = json!({"id": 9, "actor": "user:olive", "what": "trust.transfer.start", "target": "transfer/acme"});
        assert_eq!(transfer(&json!({"transfer": null})), "no transfer is open\n");
        let open = json!({"entry": entry, "transfer": {"from": "olive", "to": {"name": "max", "level": "maintainer"}, "entry": 9}});
        assert_eq!(
            transfer(&open),
            "action 9: user:olive trust.transfer.start transfer/acme\n\
             olive hands the org to max (maintainer, keyed as `max`), who accepts it with `mek transfer accept --owner ORG`; action 9\n"
        );
        assert_eq!(
            transfer(&json!({"entry": entry, "transfer": null})),
            "action 9: user:olive trust.transfer.start transfer/acme\nwithdrawn\n"
        );
        let accepted = json!({"entry": entry, "owner": {"name": "max"}, "previous": {"name": "olive"}});
        assert!(transfer(&accepted).ends_with("max is the owner now, and olive a maintainer\n"));
    }

    #[test]
    fn a_limit_reads_as_who_until_when_and_for_a_maintainer_which_report() {
        let own = json!({"person": "nick", "limited": true, "until_ms": 1_797_516_309_000_u64, "strictness": "stranger"});
        assert_eq!(limit_line(&own), "nick is limited until 2026-12-17T14:05:09Z (stranger)\n");
        let seen = json!({
            "person": "nick", "limited": true, "until_ms": 1_797_516_309_000_u64, "strictness": "quiet",
            "report": {"id": 3, "project": "acme/widgets", "author": "max"},
        });
        assert_eq!(limit_line(&seen), "nick is limited until 2026-12-17T14:05:09Z (quiet)\nreport 3 in acme/widgets by max\n");
        assert_eq!(limit_line(&json!({"person": "nick", "limited": false})), "nick is not limited\n");
        assert_eq!(lifted_line(&json!({"lifted": {"person": "nick", "report": 3}})), "lifted the limit on nick (report 3)\n");
    }

    /// mek#518: which org changes hands is typed, never taken from the repository.
    #[test]
    fn a_step_that_hands_an_org_over_names_the_org() {
        let with = |args: Value| named_tenant(&Params(args.as_object().cloned().expect("an object")));
        assert_eq!(with(json!({"owner": "acme"})).expect("ok"), "acme");
        assert!(matches!(with(json!({"to": "max"})), Err(Error::Usage(why)) if why.contains("--owner")));
        assert!(with(json!({"owner": "a/b"})).is_err());
    }

    #[test]
    fn what_is_typed_is_a_plain_name() {
        assert_eq!(name(Some("sam".into()), "x").expect("ok"), "sam");
        for bad in ["", "a/b", "../x", "a@b", "a b", &"x".repeat(65)] {
            assert!(name(Some(bad.to_owned()), "a login").is_err(), "{bad}");
        }
        assert!(name(None, "a login").is_err());
        let with = |l: &str| level(&Params([("level".to_owned(), Value::from(l))].into_iter().collect()));
        assert_eq!(with("owner").expect("ok"), json!({"level": "owner"}));
        assert!(with("king").is_err() && with("unknown").is_err());
    }
}
