//! `mek session`: the app's windows mek's server keeps for you, so you pick up where you left off on
//! the web, the desktop or here (owner, 2026-12-18). Shaped like `gh`'s `list` and `view`. They ask
//! mek's own server as `mek settings` does: `--server`, else `MEK_URL`, with `MEK_TOKEN` or
//! what `mek auth login` kept. A session is the person's own: no agent's token reads one.
#![deny(clippy::arithmetic_side_effects)]

use super::settings::{SERVER, call_signed_in, server_of, utc};
use super::{Context, Kind, Need, Operation, Param, Params, Safety};
use crate::answer::Answer;
use crate::backend::BoxFut;
use crate::error::Error;
use http::Method;
use mek_ux::session::plain_id;
use serde::Serialize;
use serde_json::{Map, Value};

const ID: Param = Param { name: "id", kind: Kind::Text, need: Need::Always, help: "The session, by the id `session list` gives." };

pub(super) const SESSION_LIST: Operation = Operation {
    command: ("session", "list"),
    help: "Your app sessions, newest first: where each window was, to pick up where you left off.",
    safety: Safety::ReadOnly,
    params: &[SERVER],
    fields: &["sessions"],
    built: true,
    handler: list,
};
pub(super) const SESSION_VIEW: Operation = Operation {
    command: ("session", "view"),
    help: "One session: its panes, the focused one, and the address that opens it in the app.",
    safety: Safety::ReadOnly,
    params: &[ID, SERVER],
    fields: &["client", "focus", "id", "maximized", "panes", "tabs", "theme", "updatedAt", "url"],
    built: true,
    handler: view,
};

/// What the server answered, and how to show it to a person.
#[derive(Clone, Debug, Serialize)]
pub struct SessionView {
    #[serde(flatten)]
    pub answer: Map<String, Value>,
    #[serde(skip)]
    one: bool,
}

impl SessionView {
    pub(crate) fn text(&self) -> String {
        if self.one { viewed(&Value::Object(self.answer.clone())) } else { listed(&Value::Object(self.answer.clone())) }
    }
}

fn list(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let server = server_of(ctx, p.text(SERVER.name))?;
        let mut answer = call_signed_in(ctx, Some(server.clone()), Method::GET, "/api/sessions", None, "sessions").await?;
        if let Some(Value::Array(all)) = answer.get_mut("sessions") {
            for one in all.iter_mut().filter_map(Value::as_object_mut) {
                linked(one, &server);
            }
        }
        Ok(Answer::Session(SessionView { answer, one: false }))
    })
}

fn view(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let id = p.text(ID.name).unwrap_or_default();
        if !plain_id(&id) {
            return Err(Error::Usage(format!("`{id}` isn't a session's id: see `mek session list`")));
        }
        let server = server_of(ctx, p.text(SERVER.name))?;
        let mut answer = call_signed_in(ctx, Some(server.clone()), Method::GET, &format!("/api/sessions/{id}"), None, "sessions").await?;
        linked(&mut answer, &server);
        Ok(Answer::Session(SessionView { answer, one: true }))
    })
}

/// Adds `url`: the app at the focused pane, on `server`.
fn linked(session: &mut Map<String, Value>, server: &str) {
    let focus = session.get("focus").and_then(Value::as_u64).and_then(|f| usize::try_from(f).ok());
    let path = focus.and_then(|f| session.get("panes")?.as_array()?.get(f)?.get("path")?.as_str().map(str::to_owned));
    if let Some(path) = path.filter(|p| mek_ux::session::plain_path(p)) {
        let path = if path == "/" { String::new() } else { path };
        session.insert("url".into(), Value::from(format!("{}/app{path}", server.trim_end_matches('/'))));
    }
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("-")
}

fn when(v: &Value) -> String {
    v.as_u64().map_or_else(|| "-".to_owned(), |ms| utc(ms.checked_div(1000).unwrap_or(0)))
}

fn focused(s: &Value) -> &str {
    s["focus"].as_u64().and_then(|f| usize::try_from(f).ok()).and_then(|f| s["panes"].get(f)).map_or("-", |p| text(&p["path"]))
}

/// `ID  CLIENT  UPDATED  PANES  FOCUSED` columns, newest first.
fn listed(answer: &Value) -> String {
    let rows: Vec<[String; 5]> = answer["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            let panes = s["panes"].as_array().map_or(0, Vec::len);
            [text(&s["id"]).to_owned(), text(&s["client"]).to_owned(), when(&s["updatedAt"]), panes.to_string(), focused(s).to_owned()]
        })
        .collect();
    if rows.is_empty() {
        return "no sessions yet\n".into();
    }
    let width = |i: usize| rows.iter().map(|r| r[i].len()).max().unwrap_or(0);
    let (id, client, at, panes) = (width(0), width(1), width(2), width(3));
    rows.iter().map(|[a, b, c, d, e]| format!("{a:id$}  {b:client$}  {c:at$}  {d:>panes$}  {e}\n")).collect()
}

/// The panes, the focused one marked, then the address that opens it.
fn viewed(s: &Value) -> String {
    let mut out = format!("{} on {}, {}\n", text(&s["id"]), text(&s["client"]), when(&s["updatedAt"]));
    let focus = s["focus"].as_u64();
    let max = s["maximized"].as_u64();
    for (i, p) in s["panes"].as_array().into_iter().flatten().enumerate() {
        let i = u64::try_from(i).ok();
        let mark = if i == focus { "*" } else { " " };
        let alone = if i.is_some() && i == max { "  (maximized)" } else { "" };
        out.push_str(&format!("{mark} {}{alone}\n", text(&p["path"])));
    }
    if let Some(url) = s["url"].as_str() {
        out.push_str(&format!("open: {url}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn one() -> Value {
        json!({
            "id": "w-3f2a", "client": "web", "updatedAt": 1_797_516_309_000_u64, "focus": 1, "maximized": null,
            "panes": [{"path": "/northwind/ledger/changes/412/review"}, {"path": "/northwind/ledger/checks"}],
        })
    }

    #[test]
    fn ids_are_plain() {
        assert!(plain_id("w-3f2a"));
        for bad in ["", "W", "a/b", "../x", "a b", &"a".repeat(41)] {
            assert!(!plain_id(bad), "{bad}");
        }
    }

    #[test]
    fn a_session_links_its_focused_pane() {
        let Value::Object(mut s) = one() else { unreachable!() };
        linked(&mut s, "https://mek.example/");
        assert_eq!(s["url"], "https://mek.example/app/northwind/ledger/checks");
        let Value::Object(mut root) = json!({"focus": 0, "panes": [{"path": "/"}]}) else { unreachable!() };
        linked(&mut root, "https://mek.example");
        assert_eq!(root["url"], "https://mek.example/app");
        let Value::Object(mut odd) = json!({"focus": 0, "panes": [{"path": "/../x"}]}) else { unreachable!() };
        linked(&mut odd, "https://mek.example");
        assert!(odd.get("url").is_none(), "only a plain path becomes a link");
    }

    #[test]
    fn answers_read_as_lines() {
        let Value::Object(mut s) = one() else { unreachable!() };
        linked(&mut s, "https://mek.example");
        assert_eq!(
            viewed(&Value::Object(s.clone())),
            "w-3f2a on web, 2026-12-17T14:05:09Z\n  /northwind/ledger/changes/412/review\n* /northwind/ledger/checks\nopen: https://mek.example/app/northwind/ledger/checks\n"
        );
        let all = json!({"sessions": [Value::Object(s), {"id": "d-1", "client": "desktop", "updatedAt": 0, "focus": 0, "panes": [{"path": "/"}]}]});
        assert_eq!(
            listed(&all),
            "w-3f2a  web      2026-12-17T14:05:09Z  2  /northwind/ledger/checks\nd-1     desktop  1970-01-01T00:00:00Z  1  /\n"
        );
        assert_eq!(listed(&json!({"sessions": []})), "no sessions yet\n");
    }
}
