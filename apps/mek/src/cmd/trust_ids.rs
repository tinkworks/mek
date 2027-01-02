//! `mek trust-ids`: for mek's operator, GitHub's ids of the tenants and owners recorded before the trust ladder
//! kept ids (mek#540, docs/platform.md). It needs the server's own `DATABASE_URL` and GitHub App, so it runs where
//! the server does.

use crate::backend::DbArgs;
use anyhow::{Context as _, bail};
use std::sync::Arc;

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Store the ids of each tenant and its owner, where GitHub confirms them, and list every level left without one.
    Backfill(Backfill),
}

#[derive(clap::Args)]
pub(crate) struct Backfill {
    /// Ask GitHub and say what would be stored, and store nothing.
    #[arg(long)]
    dry_run: bool,
    #[command(flatten)]
    db: DbArgs,
}

pub(crate) async fn run(c: Command) -> anyhow::Result<()> {
    let Command::Backfill(a) = c;
    if a.db.database_url.is_none() {
        bail!("set --database-url / DATABASE_URL: the levels are in the server's database");
    }
    let settings = mek_github::Settings::from_env(|name| std::env::var(name).ok())?
        .context("set the GitHub App's MEK_GITHUB_* variables, as the server has them (docs/hosting.md)")?;
    let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::System);
    let (trust, _, _, _) = crate::backend::people_stores(&a.db, clock.clone())?;
    let accounts = mek_github::accounts::Accounts::new(settings, Arc::new(mek_github::http_client()?), clock);
    let report = accounts.backfill(trust.as_ref(), a.dry_run).await?;
    let verb = if a.dry_run { "would bind" } else { "bound" };
    for (tenant, owner) in &report.bound {
        println!("{verb}: {} ({}), owner {} ({})", tenant.login, tenant.id, owner.login, owner.id);
    }
    for left in &report.left {
        println!("no id: {}, {} {}: {}", left.tenant, left.level, left.who, left.why);
    }
    println!("{verb} {}, already bound {}, left without an id {}", report.bound.len(), report.already, report.left.len());
    let failed = report.left.iter().filter(|l| l.failed).count();
    if failed > 0 {
        bail!("{failed} of them because GitHub or the database failed: run it again");
    }
    Ok(())
}
