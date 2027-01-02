//! Builds storage backends from flags/env. Postgres needs its cargo feature; asking for it in a
//! binary built without is an error that says which feature to enable.

#[cfg_attr(not(feature = "postgres"), expect(unused_imports, reason = "used by the `postgres` feature"))]
use anyhow::{Context as _, bail};
use mek_core::clock::SharedClock;
use mek_db::migrate::{FakeMigrator, MIGRATIONS, Migrator};
use mek_jobs::{MemStore, Store};
use std::sync::Arc;

#[derive(clap::Args, Clone, Debug, Default)]
pub(crate) struct DbArgs {
    /// Postgres URL, e.g. <postgres://user:pass@localhost:5432/app?sslmode=disable> (feature `postgres`).
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,
    /// Postgres URL that bypasses a connection pooler, for migrations (a session lock) and the job
    /// queue's LISTEN, which a transaction pooler such as Neon's breaks. Default: the database URL.
    #[arg(long, env = "DATABASE_URL_DIRECT", hide_env_values = true)]
    pub database_url_direct: Option<String>,
    /// Postgres pool size.
    #[arg(long, default_value_t = 16)]
    pub db_pool_size: usize,
}

impl DbArgs {
    /// The URL for work that needs its own Postgres session: the direct one, else the app's.
    pub(crate) fn session_url(&self) -> Option<&str> {
        self.database_url_direct.as_deref().or(self.database_url.as_deref())
    }
}

#[cfg(feature = "postgres")]
fn pool(a: &DbArgs) -> anyhow::Result<Option<mek_db::pg::Pool>> {
    a.database_url.as_deref().map(|url| mek_db::pg::pool(url, a.db_pool_size).context("postgres pool")).transpose()
}

fn require_postgres(a: &DbArgs) -> anyhow::Result<()> {
    if a.session_url().is_some() && !cfg!(feature = "postgres") {
        bail!("DATABASE_URL is set but this build lacks the `postgres` feature (cargo build -p mek --features postgres)");
    }
    Ok(())
}

/// What the server depends on: the database, when there is one.
pub(crate) fn probes(a: &DbArgs) -> anyhow::Result<Vec<Arc<dyn mek_server::Probe>>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(vec![Arc::new(mek_server::PgProbe(p))]);
    }
    Ok(Vec::new())
}

/// The job store: Postgres when `DATABASE_URL` is set, otherwise in-memory. It connects only when
/// asked something; its `LISTEN`, on the direct URL, only while the runner has work.
pub(crate) fn job_store(a: &DbArgs, clock: SharedClock) -> anyhow::Result<Arc<dyn Store>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let (Some(p), Some(url)) = (pool(a)?, a.session_url()) {
        return Ok(Arc::new(mek_jobs::PgStore::new(p, Some(url))));
    }
    Ok(Arc::new(MemStore::new(clock)))
}

/// Where pipelines' runs are kept: Postgres when `DATABASE_URL` is set, otherwise in memory, and lost at a restart.
/// It connects only when a pull request is looked at.
pub(crate) fn run_store(a: &DbArgs) -> anyhow::Result<Option<Arc<dyn mek_runs::Store>>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Some(Arc::new(mek_runs::PgStore::new(p))));
    }
    Ok(None)
}

/// Which mek acts while two run (`mek_runs::handover`): the database's row, or `None` without one, where only one
/// mek can share anything.
pub(crate) fn holder(a: &DbArgs) -> anyhow::Result<Option<Arc<dyn mek_runs::handover::Holder>>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Some(Arc::new(mek_runs::PgHolder::new(p))));
    }
    Ok(None)
}

/// Which packs and refs each repository has in object storage, or `None` without a database, where nothing
/// would outlive the machine to say what is there.
pub(crate) fn git_manifest(a: &DbArgs) -> anyhow::Result<Option<Arc<dyn mek_git::manifest::Manifest>>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Some(Arc::new(mek_git::manifest::PgManifest::new(p))));
    }
    Ok(None)
}

/// Where main's Actions runs and their coverage are kept: Postgres when `DATABASE_URL` is set,
/// otherwise in memory, and lost at a restart. It connects only when a `workflow_run` delivery arrives.
pub(crate) fn main_run_store(a: &DbArgs) -> anyhow::Result<Option<Arc<dyn mek_runs::MainRuns>>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Some(Arc::new(mek_runs::PgMainRuns::new(p))));
    }
    Ok(None)
}

/// Which checks mek posted, or `None` without a database: a record in memory would miss what another mek posts.
pub(crate) fn posted_store(a: &DbArgs) -> anyhow::Result<Option<Arc<dyn mek_runs::Posted>>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Some(Arc::new(mek_runs::PgPosted::new(p))));
    }
    Ok(None)
}

/// What is decided once for a commit (#407), or `None` without a database: the worker's own memory, as the runs then are.
pub(crate) fn firsts_store(a: &DbArgs) -> anyhow::Result<Option<Arc<dyn mek_runs::Firsts>>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Some(Arc::new(mek_runs::PgFirsts::new(p))));
    }
    Ok(None)
}

/// Where machine bookings are kept: Postgres when `DATABASE_URL` is set, otherwise in memory.
pub(crate) fn bookings_store(a: &DbArgs) -> anyhow::Result<Arc<dyn mek_machines::Bookings>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Arc::new(mek_machines::bookings::PgBookings::new(p)));
    }
    Ok(Arc::new(mek_machines::MemBookings::new()))
}

/// Where the logs of jobs that go on over a deploy wait for the next mek, or `None` without a database: then there is no
/// other mek to hand over to. It connects only when mek starts or stops.
pub(crate) fn job_logs(a: &DbArgs) -> anyhow::Result<Option<Arc<dyn mek_machines::handover::JobLogs>>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Some(Arc::new(mek_machines::handover::PgJobLogs::new(p))));
    }
    Ok(None)
}

/// Where the daemon's content-addressed blobs and change manifests are kept: Postgres when
/// `DATABASE_URL` is set, otherwise in memory. It connects only when a daemon request arrives.
pub(crate) fn unpushed_store(a: &DbArgs) -> anyhow::Result<Arc<dyn mek_server::unpushed::Unpushed>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Arc::new(mek_server::unpushed::PgUnpushed::new(p)));
    }
    Ok(Arc::new(mek_server::unpushed::MemUnpushed::new()))
}

/// Where the provenance log's rows are kept: Postgres when `DATABASE_URL` is set, otherwise in memory
/// (lost on a restart: fine for a test server, not for receipts anyone keeps).
pub(crate) fn provenance_records(a: &DbArgs) -> anyhow::Result<Arc<dyn mek_server::provenance::Records>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Arc::new(mek_server::provenance::PgRecords::new(p)));
    }
    Ok(Arc::new(mek_server::provenance::MemRecords::new()))
}

/// Where the settings stored on the server and their audit log are kept: Postgres when `DATABASE_URL`
/// is set, otherwise in memory (lost on a restart). It connects only when a settings request arrives.
pub(crate) fn settings_store(a: &DbArgs) -> anyhow::Result<Arc<dyn mek_settings::store::Store>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Arc::new(mek_settings::store::PgStore::new(p)));
    }
    Ok(Arc::new(mek_settings::store::MemStore::new()))
}

/// The trust ladder, the vouches, the action log both write to, and that log again where it is in memory, for
/// another store that writes to it.
pub(crate) type PeopleStores = (
    Arc<dyn mek_settings::trust::Store>,
    Arc<dyn mek_settings::vouch::Store>,
    Arc<dyn mek_settings::action::Store>,
    Option<Arc<mek_settings::action::MemStore>>,
);

/// The trust ladder, the vouches and the action log both write to, over one database: Postgres when
/// `DATABASE_URL` is set, otherwise in memory (lost on a restart).
pub(crate) fn people_stores(a: &DbArgs, clock: SharedClock) -> anyhow::Result<PeopleStores> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok((
            Arc::new(mek_settings::trust::PgStore::new(p.clone(), clock.clone())),
            Arc::new(mek_settings::vouch::PgStore::new(p.clone(), clock.clone())),
            Arc::new(mek_settings::action::PgStore::new(p, clock)),
            None,
        ));
    }
    let actions = Arc::new(mek_settings::action::MemStore::new(clock.clone()));
    let trust = Arc::new(mek_settings::trust::MemStore::new(actions.clone()));
    let vouches = Arc::new(mek_settings::vouch::MemStore::new(clock, actions.clone(), trust.clone()));
    Ok((trust, vouches, actions.clone(), Some(actions)))
}

/// Where agents' claims and events are kept: Postgres when `DATABASE_URL` is set, otherwise in memory (lost
/// on a restart). It connects only when an agent posts, or reads what it hasn't been told is unchanged.
pub(crate) fn agents_store(a: &DbArgs) -> anyhow::Result<Arc<dyn mek_agents::Store>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Arc::new(mek_agents::PgStore::new(p)));
    }
    Ok(Arc::new(mek_agents::MemStore::new()))
}

/// Where repositories' issues are kept: Postgres when `DATABASE_URL` is set, otherwise in memory (lost on a
/// restart). It connects only when an admin reads or writes issues. Writes of mek's own fields go in the action log:
/// in memory, in `memory_log` where there is one.
pub(crate) fn issue_store(
    a: &DbArgs,
    clock: SharedClock,
    memory_log: Option<Arc<mek_settings::action::MemStore>>,
) -> anyhow::Result<Arc<dyn mek_issues::Store>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Arc::new(mek_issues::PgStore::new(p, clock)));
    }
    let log = memory_log.unwrap_or_else(|| Arc::new(mek_settings::action::MemStore::new(clock)));
    Ok(Arc::new(mek_issues::MemStore::new(log)))
}

/// Where the app's sessions are kept: Postgres when `DATABASE_URL` is set, otherwise in memory (lost on
/// a restart). It connects only when a session is kept or read.
pub(crate) fn sessions_store(a: &DbArgs) -> anyhow::Result<Arc<dyn mek_server::sessions::Sessions>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Arc::new(mek_server::sessions::PgSessions::new(p)));
    }
    Ok(Arc::new(mek_server::sessions::MemSessions::new()))
}

/// Where people's accounts are kept: Postgres when `DATABASE_URL` is set, otherwise in memory (lost on a
/// restart). It connects only when an account is asked for.
pub(crate) fn accounts_store(a: &DbArgs) -> anyhow::Result<Arc<dyn mek_accounts::Store>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Arc::new(mek_accounts::store::PgStore::new(p)));
    }
    Ok(Arc::new(mek_accounts::MemStore::new()))
}

/// Where box runs are kept for the next mek (`mek_server::boxes::runs`): Postgres, or `None` without a database, where
/// there is no other mek to hand over to. It connects only when a run starts or ends and when mek starts or stops.
pub(crate) fn box_runs(a: &DbArgs) -> anyhow::Result<Option<Arc<dyn mek_server::boxes::runs::BoxRuns>>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Some(Arc::new(mek_server::boxes::PgBoxRuns::new(p))));
    }
    Ok(None)
}

/// Where strangers' requests are kept: Postgres when `DATABASE_URL` is set, otherwise in memory (lost on a
/// restart). It connects only when a request is sent or read.
pub(crate) fn requests_store(a: &DbArgs, clock: SharedClock) -> anyhow::Result<Arc<dyn mek_server::requests::Requests>> {
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(p) = pool(a)? {
        return Ok(Arc::new(mek_server::requests::PgRequests::new(p, clock)));
    }
    Ok(Arc::new(mek_server::requests::MemRequests::new(clock)))
}

pub(crate) fn migrator(a: &DbArgs, fake: bool) -> anyhow::Result<Box<dyn Migrator>> {
    if fake {
        return Ok(Box::new(FakeMigrator::new(MIGRATIONS)));
    }
    require_postgres(a)?;
    #[cfg(feature = "postgres")]
    if let Some(url) = a.session_url() {
        // One connection at a time: the migrator holds its lock on it.
        return Ok(Box::new(mek_db::pg::PgMigrator::new(mek_db::pg::pool(url, 2).context("postgres pool")?)));
    }
    bail!("set --database-url / DATABASE_URL (or pass --fake)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_use_the_direct_url_when_there_is_one() {
        let url = |pooled: Option<&str>, direct: Option<&str>| {
            let a = DbArgs { database_url: pooled.map(str::to_owned), database_url_direct: direct.map(str::to_owned), ..DbArgs::default() };
            a.session_url().map(str::to_owned)
        };
        assert_eq!(url(None, None), None);
        assert_eq!(url(Some("pooled"), None).as_deref(), Some("pooled"));
        assert_eq!(url(Some("pooled"), Some("direct")).as_deref(), Some("direct"));
    }
}
