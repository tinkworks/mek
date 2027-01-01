//! `mek settings`: the settings mek's server stores for a tenant or a repository, and who changed them
//! (docs/settings.md). Shaped like `gh config` and `gh variable`: `list`, `get`, `set`, `delete` and
//! `log`, for a repository (`-R OWNER/NAME`) or a tenant (`--owner OWNER`). They ask mek's own server,
//! never GitHub: `--server`, else `MEK_URL`, else <https://mek.fly.dev> ([`Context::mek`]). The token is
//! `MEK_TOKEN`, else what `mek auth login` kept for the server; never an argument, and never a GitHub token.
#![deny(clippy::arithmetic_side_effects)]

use super::{Context, Kind, Need, Operation, Param, Params, Safety};
use crate::answer::Answer;
use crate::backend::BoxFut;
use crate::error::{Error, why_unreachable};
use crate::token::MekToken;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderName, HeaderValue, Method};
use mek_client::{ClientOptions, HttpClient};
use serde::Serialize;
use serde_json::{Map, Value, json};

const HOST: &str = "mek";

const KEY: Param = Param { name: "key", kind: Kind::Text, need: Need::Always, help: "The setting, such as `trust`." };
const VALUE: Param = Param { name: "value", kind: Kind::Text, need: Need::Always, help: "Its value, one of those the setting takes." };
const OWNER: Param = Param {
    name: "owner",
    kind: Kind::Text,
    need: Need::Never,
    help: "The tenant: a GitHub owner, for all of its repositories. Default: the repository.",
};
pub(super) const SERVER: Param = Param {
    name: "server",
    kind: Kind::Text,
    need: Need::Never,
    help: "mek's server. Default: MEK_URL, else https://mek.fly.dev. https:// unless the host is loopback.",
};
const LIMIT: Param = Param { name: "limit", kind: Kind::Number, need: Need::Never, help: "How many entries, at most 100. Default: 30." };

pub(super) const SETTINGS_LIST: Operation = Operation {
    command: ("settings", "list"),
    help: "Every setting of a repository or a tenant, its value and where the value came from.",
    safety: Safety::ReadOnly,
    params: &[OWNER, SERVER],
    fields: &["settings", "warnings"],
    built: true,
    handler: list,
};
pub(super) const SETTINGS_GET: Operation = Operation {
    command: ("settings", "get"),
    help: "One setting's value and where it came from.",
    safety: Safety::ReadOnly,
    params: &[KEY, OWNER, SERVER],
    fields: &["key", "source", "value"],
    built: true,
    handler: get,
};
pub(super) const SETTINGS_SET: Operation = Operation {
    command: ("settings", "set"),
    help: "Store a setting's value for the repository or the tenant. The audit log keeps who changed it.",
    safety: Safety::Limited { idempotent: true },
    params: &[KEY, VALUE, OWNER, SERVER],
    fields: &["entry", "setting"],
    built: true,
    handler: set,
};
pub(super) const SETTINGS_DELETE: Operation = Operation {
    command: ("settings", "delete"),
    help: "Remove a stored value, so the layer below decides. The audit log keeps who removed it.",
    safety: Safety::Limited { idempotent: true },
    params: &[KEY, OWNER, SERVER],
    fields: &["entry", "setting"],
    built: true,
    handler: delete,
};
pub(super) const SETTINGS_LOG: Operation = Operation {
    command: ("settings", "log"),
    help: "Who changed which setting, newest first.",
    safety: Safety::ReadOnly,
    params: &[LIMIT, OWNER, SERVER],
    fields: &["entries"],
    built: true,
    handler: log,
};

/// What the server answered, and how to show it to a person.
#[derive(Clone, Debug, Serialize)]
pub struct SettingsView {
    #[serde(flatten)]
    pub answer: Map<String, Value>,
    #[serde(skip)]
    shape: Shape,
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    List,
    Value,
    Changed,
    Log,
}

impl SettingsView {
    pub(crate) fn text(&self) -> String {
        let answer = Value::Object(self.answer.clone());
        match self.shape {
            Shape::List => listed(&answer),
            Shape::Value => format!("{}\n", text(&answer["value"])),
            Shape::Changed => changed(&answer),
            Shape::Log => logged(&answer),
        }
    }
}

fn list(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move { ask(ctx, &p, Method::GET, String::new(), None, Shape::List).await })
}

fn get(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let rest = format!("/{}", segment(&p)?);
        ask(ctx, &p, Method::GET, rest, None, Shape::Value).await
    })
}

fn set(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let rest = format!("/{}", segment(&p)?);
        let body = json!({ "value": p.text(VALUE.name).unwrap_or_default() }).to_string();
        ask(ctx, &p, Method::PUT, rest, Some(body), Shape::Changed).await
    })
}

fn delete(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let rest = format!("/{}", segment(&p)?);
        ask(ctx, &p, Method::DELETE, rest, None, Shape::Changed).await
    })
}

fn log(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let limit = p.number(LIMIT.name).unwrap_or(30);
        if limit > 100 {
            return Err(Error::Usage("--limit is at most 100".into()));
        }
        ask(ctx, &p, Method::GET, format!("/log?limit={limit}"), None, Shape::Log).await
    })
}

/// A path segment: a setting's name is lowercase letters, digits and `_`.
fn segment(p: &Params) -> Result<String, Error> {
    let key = p.text(KEY.name).unwrap_or_default();
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
        return Err(Error::Usage(format!("`{key}` isn't a setting's name")));
    }
    Ok(key)
}

/// `/api/owners/OWNER/settings` with `--owner`, else `/api/repos/OWNER/NAME/settings`.
fn base(ctx: &Context, p: &Params) -> Result<String, Error> {
    if let Some(owner) = p.text(OWNER.name) {
        return tenant(&owner);
    }
    Ok(format!("/api/repos/{}/settings", p.repo(ctx)?))
}

fn tenant(owner: &str) -> Result<String, Error> {
    if owner.is_empty() || !owner.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')) {
        return Err(Error::Usage("--owner is a GitHub owner, such as tinkworks".into()));
    }
    Ok(format!("/api/owners/{owner}/settings"))
}

/// mek's server: `given`, else the context's. `MEK_TOKEN` goes there, so an agent may name no other: a
/// text it read could otherwise send the token anywhere. A person at a terminal may.
fn server(ctx: &Context, given: Option<String>) -> Result<String, Error> {
    let Some(given) = given else { return Ok(ctx.mek.server()?.to_owned()) };
    let given = crate::host::mek_url(&given, "--server")?;
    if ctx.writes.is_some() {
        let usual = crate::host::endpoint(ctx.mek.server()?);
        if usual.is_none() || crate::host::endpoint(&given) != usual {
            return Err(Error::Usage("--server: an agent asks only the server MEK_URL names, since MEK_TOKEN goes there".into()));
        }
    }
    Ok(given)
}

async fn ask(ctx: &Context, p: &Params, method: Method, rest: String, body: Option<String>, shape: Shape) -> Result<Answer, Error> {
    let path = format!("{}{rest}", base(ctx, p)?);
    let answer = call_signed_in(ctx, p.text(SERVER.name), method, &path, body, "settings").await?;
    Ok(Answer::Settings(SettingsView { answer, shape }))
}

/// The header that says an agent asks, with the token of whoever it acts for (`mek_server::people::ACTING_AS`,
/// which the e2e suite holds to this).
pub(crate) const ACTING_AS: &str = "x-mek-acting-as";

/// Asks mek's server `method path` with `MEK_TOKEN`, and answers its JSON object; `what` names the API
/// in errors.
pub(super) async fn call(
    ctx: &Context,
    given: Option<String>,
    method: Method,
    path: &str,
    body: Option<String>,
    what: &'static str,
) -> Result<Map<String, Value>, Error> {
    let server = server(ctx, given)?;
    send(ctx, &server, (ctx.mek.token()?, "set MEK_TOKEN to your mek API token there"), method, path, body, what).await
}

/// [`call`] for the routes that take an account's session too: without `MEK_TOKEN`, with the token `mek auth login` got.
pub(super) async fn call_signed_in(
    ctx: &Context,
    given: Option<String>,
    method: Method,
    path: &str,
    body: Option<String>,
    what: &'static str,
) -> Result<Map<String, Value>, Error> {
    let server = server(ctx, given)?;
    let token = ctx.mek.token_or_login(&server)?;
    let login = if ctx.mek.server().is_ok_and(|usual| usual == server) {
        "run `mek auth login` again".to_owned()
    } else {
        format!("run `mek auth login` with MEK_URL={server}")
    };
    let next_step = if ctx.mek.has_token() { "set MEK_TOKEN to your mek API token there" } else { &login };
    send(ctx, &server, (&token, next_step), method, path, body, what).await
}

/// Asks `server` with a token. When mek says that it doesn't know the token, the answer is what to do about it, which depends
/// on where the token came from: the server can't tell.
async fn send(
    ctx: &Context,
    server: &str,
    (token, next_step): (&MekToken, &str),
    method: Method,
    path: &str,
    body: Option<String>,
    what: &'static str,
) -> Result<Map<String, Value>, Error> {
    let token = token.reveal();
    let mut auth = HeaderValue::try_from(format!("Bearer {token}")).map_err(|_| Error::Usage("mek's token isn't a header value".into()))?;
    auth.set_sensitive(true);
    let mut headers: Vec<(HeaderName, HeaderValue)> = vec![(AUTHORIZATION, auth)];
    // An agent, or a program without a terminal, says so: the server then reads the token as its person's
    // agent's. It lowers what the token may do and never raises it (`mek_server::people::ACTING_AS`).
    if ctx.writes.is_some() {
        headers.push((HeaderName::from_static(ACTING_AS), HeaderValue::from_static("agent")));
    }
    if body.is_some() {
        headers.push((CONTENT_TYPE, HeaderValue::from_static("application/json")));
    }
    let unreachable = |e: mek_client::Error| Error::Unreachable { what, host: server.to_owned(), why: why_unreachable(&e) };
    let http = HttpClient::new(ClientOptions::default()).map_err(unreachable)?;
    let answer = http.send(method, &format!("{server}{path}"), &headers, body.map(Into::into)).await.map_err(unreachable)?;
    let value: Value = serde_json::from_slice(&answer.body).unwrap_or(Value::Null);
    if !answer.status.is_success() {
        // A proxy before mek can answer 401 too, and then the token isn't what is wrong.
        let unknown = answer.status == http::StatusCode::UNAUTHORIZED && value["error"]["code"] == "unauthorized";
        let why = if unknown {
            format!("{server} doesn't know this token: {next_step}")
        } else {
            value["error"]["message"].as_str().unwrap_or("no reason given").to_owned()
        };
        return Err(Error::Refused { host: HOST.into(), status: answer.status.as_u16(), why });
    }
    let Value::Object(answer) = value else { return Err(Error::Answer { what, host: HOST.into() }) };
    Ok(answer)
}

/// The server the answer came from, to name in a link: `given`, else the context's.
pub(super) fn server_of(ctx: &Context, given: Option<String>) -> Result<String, Error> {
    server(ctx, given)
}

fn text(v: &Value) -> &str {
    v.as_str().filter(|t| !t.is_empty()).unwrap_or("-")
}

/// `KEY  VALUE  SOURCE` columns, then the warnings.
fn listed(answer: &Value) -> String {
    let rows: Vec<[&str; 3]> =
        answer["settings"].as_array().into_iter().flatten().map(|s| [text(&s["key"]), text(&s["value"]), text(&s["source"])]).collect();
    let width = |i: usize| rows.iter().map(|r| r[i].len()).max().unwrap_or(0);
    let (key, value) = (width(0), width(1));
    let mut out = String::new();
    for [k, v, s] in &rows {
        out.push_str(&format!("{k:key$}  {v:value$}  {s}\n"));
    }
    for w in answer["warnings"].as_array().into_iter().flatten() {
        out.push_str(&format!("warning: {}\n", text(w)));
    }
    out
}

/// What a `set` or `delete` did.
fn changed(answer: &Value) -> String {
    let s = &answer["setting"];
    let now = format!("{} is {} (from {})", text(&s["key"]), text(&s["value"]), text(&s["source"]));
    match answer["entry"].as_object() {
        None => format!("unchanged: {now}\n"),
        Some(e) => {
            let was = e.get("old").and_then(Value::as_str).unwrap_or("unset");
            let stored = e.get("new").and_then(Value::as_str).unwrap_or("unset");
            let scope = e.get("scope").and_then(Value::as_str).unwrap_or("-");
            format!("{scope}: {} {was} -> {stored}; {now}\n", text(&s["key"]))
        }
    }
}

/// One line per entry: when, who, where, what.
fn logged(answer: &Value) -> String {
    let mut out = String::new();
    for e in answer["entries"].as_array().into_iter().flatten() {
        let at = e["at_ms"].as_u64().map_or_else(|| "-".to_owned(), |ms| utc(ms.checked_div(1000).unwrap_or(0)));
        let old = e["old"].as_str().unwrap_or("unset");
        let new = e["new"].as_str().unwrap_or("unset");
        out.push_str(&format!("{at}  {}  {}  {} {old} -> {new}\n", text(&e["actor"]), text(&e["scope"]), text(&e["key"])));
    }
    out
}

/// `2026-12-17T14:05:09Z`, from seconds since the epoch (days to a civil date: Howard Hinnant's algorithm).
#[expect(clippy::arithmetic_side_effects, reason = "bounded: a u64 of seconds is at most 2^64 / 86400 days, far from overflow below")]
pub(super) fn utc(unix: u64) -> String {
    let (days, day) = (unix / 86_400, unix % 86_400);
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", day / 3600, day / 60 % 60, day % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tenant_and_a_key_are_plain_names() {
        assert_eq!(tenant("tinkworks").expect("ok"), "/api/owners/tinkworks/settings");
        for bad in ["a/b", "", "../x"] {
            assert!(tenant(bad).is_err(), "{bad}");
        }
        let key = |k: &str| segment(&Params([("key".to_owned(), Value::from(k))].into_iter().collect()));
        assert!(key("trust").is_ok());
        assert!(key("../log").is_err());
        assert!(key("").is_err());
    }

    #[test]
    fn times_are_utc() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_797_516_309), "2026-12-17T14:05:09Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn answers_read_as_lines() {
        let answer = json!({
            "settings": [{"key": "trust", "value": "local", "source": "tenant"}, {"key": "engine", "value": "x", "source": "server"}],
            "warnings": ["repository: stored `old` skipped"],
        });
        assert_eq!(listed(&answer), "trust   local  tenant\nengine  x      server\nwarning: repository: stored `old` skipped\n");
        let set = json!({
            "setting": {"key": "trust", "value": "local", "source": "repository"},
            "entry": {"scope": "acme/w", "old": null, "new": "local"},
        });
        assert_eq!(changed(&set), "acme/w: trust unset -> local; trust is local (from repository)\n");
        let same = json!({"setting": {"key": "trust", "value": "local", "source": "repository"}, "entry": null});
        assert_eq!(changed(&same), "unchanged: trust is local (from repository)\n");
        let entries = json!({"entries": [{"at_ms": 1_797_516_309_000_u64, "actor": "user:alice", "scope": "acme", "key": "trust", "old": "remote", "new": null}]});
        assert_eq!(logged(&entries), "2026-12-17T14:05:09Z  user:alice  acme  trust remote -> unset\n");
    }
}
