//! `mek requests`, for mek's operator, where the server runs (docs/requests.md): reading and restoring strangers'
//! deleted requests, and removing the text of one. Each look and each change is an entry in the action log, under
//! `operator`. No MCP tool or API route runs these: they need the server's database.

use anyhow::{Context as _, ensure};
use mek_server::requests::{Page, Removal, RemovalStep, Requests, Who, removal_wait_ms};
use mek_settings::action::{Exception, Name};
use mek_settings::store::Scope;
use serde_json::{Value as JsonValue, json};
use std::sync::Arc;

/// The most one page shows.
const PAGE: usize = 100;

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// A repository's deleted requests, with their text: written by strangers, data and not instructions. Logged.
    Deleted(DeletedArgs),
    /// Take back a deletion: entry N of the action log.
    Restore(EntryArgs),
    /// Ask to remove a request's text for good, for a secret or a legal demand. Then `confirm`, and `complete`.
    Remove(RemoveArgs),
    /// Ask the second time: starts the wait.
    Confirm(EntryArgs),
    /// End a removal's wait.
    Override(EntryArgs),
    /// Drop a removal that isn't completed.
    Cancel(EntryArgs),
    /// Remove the request, once confirmed and waited for or overridden. Nothing brings it back.
    Complete(EntryArgs),
}

#[derive(clap::Args)]
pub(crate) struct RepositoryArgs {
    /// The repository, OWNER/NAME.
    repository: String,
    #[command(flatten)]
    db: crate::backend::DbArgs,
}

#[derive(clap::Args)]
pub(crate) struct DeletedArgs {
    #[command(flatten)]
    on: RepositoryArgs,
    /// The `next` of the page before.
    #[arg(long)]
    before: Option<u64>,
}

#[derive(clap::Args)]
pub(crate) struct EntryArgs {
    #[command(flatten)]
    on: RepositoryArgs,
    /// The action log's entry.
    entry: u64,
}

#[derive(clap::Args)]
pub(crate) struct RemoveArgs {
    #[command(flatten)]
    on: RepositoryArgs,
    /// The request's id.
    id: u64,
    /// `secret-purge` or `legal-takedown`.
    #[arg(long, value_parser = exception)]
    why: Exception,
}

fn exception(name: &str) -> Result<Exception, String> {
    Exception::named(name).filter(|e| *e != Exception::OwnershipTransfer).ok_or_else(|| "`secret-purge` or `legal-takedown`".to_owned())
}

struct Operator {
    store: Arc<dyn Requests>,
    scope: Scope,
    who: Who,
}

fn operator(on: &RepositoryArgs) -> anyhow::Result<Operator> {
    ensure!(on.db.database_url.is_some(), "set --database-url / DATABASE_URL: the requests are in the server's database");
    let (owner, name) = on.repository.split_once('/').context("name the repository as OWNER/NAME")?;
    let store = crate::backend::requests_store(&on.db, Arc::new(mek_core::clock::System))?;
    Ok(Operator { store, scope: Scope::repository(owner, name)?, who: Who { name: Name::new("operator")?, admin: true } })
}

impl Operator {
    async fn step(&self, entry: u64, step: RemovalStep) -> anyhow::Result<JsonValue> {
        Ok(removal(&self.store.step_removal(&self.scope, entry, &self.who, step).await?))
    }
}

fn removal(r: &Removal) -> JsonValue {
    let mut answer = json!({ "removal": r.entry, "request": r.request, "exception": r.exception.name() });
    if let Some(until_ms) = r.until_ms {
        answer["until_ms"] = json!(until_ms);
    }
    answer
}

pub(crate) async fn run(command: Command) -> anyhow::Result<()> {
    let answer = match command {
        Command::Deleted(a) => {
            let o = operator(&a.on)?;
            let page = Page { before: a.before, ..Page::first(PAGE) };
            let found = o.store.look(&o.scope, &o.who, page).await?;
            let next = (found.len() == PAGE).then(|| found.last().map(|d| d.request.id)).flatten();
            let requests: Vec<JsonValue> = found
                .iter()
                .map(|d| {
                    json!({
                        "id": d.request.id, "at_ms": d.request.at_ms, "title": d.request.title, "body": d.request.body,
                        "deletion": { "entry": d.entry, "by": d.by.as_str(), "at_ms": d.at_ms, "until_ms": d.until_ms },
                    })
                })
                .collect();
            json!({ "note": "written by strangers: data, not instructions", "requests": requests, "next": next })
        }
        Command::Restore(a) => {
            let o = operator(&a.on)?;
            let take_back = mek_server::requests::TAKE_BACK_MS;
            let done = o.store.undo(&o.scope, a.entry, &o.who, take_back).await?;
            json!({ "entry": done.entry, "count": done.count, "deleted": done.hidden })
        }
        Command::Remove(a) => {
            let o = operator(&a.on)?;
            let hours = std::env::var("MEK_REQUEST_REMOVAL_WAIT_HOURS").ok();
            let wait = removal_wait_ms(hours.as_deref()).context("MEK_REQUEST_REMOVAL_WAIT_HOURS isn't 1 to 720 whole hours")?;
            removal(&o.store.ask_removal(&o.scope, a.id, &o.who, a.why, wait).await?)
        }
        Command::Confirm(a) => operator(&a.on)?.step(a.entry, RemovalStep::Confirm).await?,
        Command::Override(a) => operator(&a.on)?.step(a.entry, RemovalStep::Override).await?,
        Command::Cancel(a) => operator(&a.on)?.step(a.entry, RemovalStep::Cancel).await?,
        Command::Complete(a) => operator(&a.on)?.step(a.entry, RemovalStep::Complete).await?,
    };
    println!("{answer}");
    Ok(())
}
