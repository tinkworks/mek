//! `mek repo view`: what mek knows of a repository it serves, which today is its git mirror (#542). It asks mek's own
//! server as `mek settings` does: `--server`, else `MEK_URL`, with `MEK_TOKEN`. A person's token reads it; an agent's
//! doesn't yet, as with `git clone` from mek.
#![deny(clippy::arithmetic_side_effects)]

use super::settings::{SERVER, call, utc};
use super::{Context, Operation, Params, Safety};
use crate::answer::Answer;
use crate::backend::BoxFut;
use crate::error::Error;
use crate::text::Text;
use http::Method;
use mek_ux::wire::{Mirror, RepositoryView};
use serde::Serialize;
use serde_json::Value;
use std::time::Duration;

pub(super) const REPO_VIEW: Operation = Operation {
    command: ("repo", "view"),
    help: "A repository mek serves: whether mek's git mirror of it is there and current, its last push and its last fetch.",
    safety: Safety::ReadOnly,
    params: &[SERVER],
    fields: &["mirror", "name"],
    built: true,
    handler: view,
};

/// What the server answered.
#[derive(Clone, Debug, Serialize)]
pub struct RepoView(RepositoryView);

fn view(ctx: &Context, p: Params) -> BoxFut<'_, Result<Answer, Error>> {
    Box::pin(async move {
        let path = format!("/api/repos/{}", p.repo(ctx)?);
        let answer = call(ctx, p.text(SERVER.name), Method::GET, &path, None, "repository").await?;
        let view = serde_json::from_value(Value::Object(answer));
        let mut view: RepositoryView = view.map_err(|_| Error::Answer { what: "repository", host: "mek".into() })?;
        // Who pushes names the ref.
        if let Some(push) = &mut view.mirror.delivered {
            let shown = Text::line(&push.r#ref);
            shown.as_str().clone_into(&mut push.r#ref);
        }
        Ok(Answer::Repo(RepoView(view)))
    })
}

impl RepoView {
    pub(crate) fn text(&self) -> String {
        let RepositoryView { name, mirror } = &self.0;
        let mut out = format!("{name}\n  git mirror: {}\n", state(mirror));
        if let Some(push) = &mirror.delivered {
            let commit = if push.after.bytes().all(|b| b == b'0') { "deleted" } else { push.after.get(..7).unwrap_or(&push.after) };
            out.push_str(&format!("  last push:  {}  {} {commit}\n", when(push.at_ms), push.r#ref));
        }
        if let Some(fetch) = &mirror.fetched {
            let took = Duration::from_millis(fetch.total_ms).as_secs_f64();
            let how = fetch.error.as_ref().map_or_else(|| format!("took {took:.1}s"), Clone::clone);
            out.push_str(&format!("  last fetch: {}  {how}\n", when(fetch.at_ms)));
        }
        out
    }
}

/// The mirror in a few words.
fn state(mirror: &Mirror) -> String {
    let size = mirror.size.div_ceil(1024);
    let held = if mirror.state == "missing" { String::new() } else { format!(", {size} KiB") };
    let failing = match mirror.failed_in_a_row {
        0 => String::new(),
        1 => ", the last fetch failed".to_owned(),
        n if mirror.failing => format!(", failing: {n} fetches in a row"),
        n => format!(", {n} fetches in a row failed"),
    };
    format!("{}{held}{failing}", mirror.state)
}

fn when(at_ms: i64) -> String {
    u64::try_from(at_ms).map_or_else(|_| "-".to_owned(), |ms| utc(ms.checked_div(1000).unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_ux::wire::{MirrorFetch, MirrorPush};

    fn text(mirror: Mirror) -> String {
        RepoView(RepositoryView { name: "acme/widgets".to_owned(), mirror }).text()
    }

    #[test]
    fn a_mirror_reads_as_lines() {
        let mut mirror = Mirror { state: "missing".to_owned(), ..Mirror::default() };
        assert_eq!(text(mirror.clone()), "acme/widgets\n  git mirror: missing\n");
        mirror.state = "current".to_owned();
        mirror.size = 2049;
        mirror.delivered = Some(MirrorPush { at_ms: 1_797_516_309_000, r#ref: "refs/heads/main".to_owned(), after: "ab".repeat(20) });
        mirror.fetched = Some(MirrorFetch { at_ms: 1_797_516_310_999, total_ms: 1_240, error: None });
        assert_eq!(
            text(mirror.clone()),
            "acme/widgets\n  git mirror: current, 3 KiB\n  last push:  2026-12-17T14:05:09Z  refs/heads/main abababa\n  last fetch: 2026-12-17T14:05:10Z  took 1.2s\n"
        );
        mirror.state = "behind".to_owned();
        mirror.delivered = Some(MirrorPush { at_ms: 0, r#ref: "refs/heads/old".to_owned(), after: "0".repeat(40) });
        mirror.fetched = Some(MirrorFetch { at_ms: -1, total_ms: 0, error: Some("the fetch failed".to_owned()) });
        for (row, failing, said) in
            [(1, false, "the last fetch failed"), (2, false, "2 fetches in a row failed"), (3, true, "failing: 3 fetches in a row")]
        {
            (mirror.failed_in_a_row, mirror.failing) = (row, failing);
            let all = text(mirror.clone());
            assert!(all.contains(&format!("git mirror: behind, 3 KiB, {said}\n")), "{all}");
            assert!(all.ends_with("refs/heads/old deleted\n  last fetch: -  the fetch failed\n"), "{all}");
        }
    }
}
