//! Schema migrations, compatible with golang-migrate.
//!
//! Files live in `crates/mek-db/migrations/NNNNNN_name.{up,down}.sql` and are embedded at compile
//! time (a unit test fails if the list and the directory drift). State is golang-migrate's
//! `schema_migrations(version bigint, dirty bool)`: a version is marked dirty before its file runs
//! and clean after, and a dirty database refuses to migrate until [`Migrator::force`].

use crate::BoxFut;
use std::sync::Mutex;

/// One migration's embedded SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub up: &'static str,
    pub down: &'static str,
}

macro_rules! migration {
    ($version:literal, $name:literal, $file:literal) => {
        Migration {
            version: $version,
            name: $name,
            up: include_str!(concat!("../migrations/", $file, ".up.sql")),
            down: include_str!(concat!("../migrations/", $file, ".down.sql")),
        }
    };
}

/// Every migration, ascending by version. Add new files here as well as on disk.
pub static MIGRATIONS: &[Migration] = &[
    migration!(1, "jobs", "000001_jobs"),
    migration!(2, "runs", "000002_runs"),
    migration!(3, "main_runs", "000003_main_runs"),
    migration!(4, "run_timing", "000004_run_timing"),
    migration!(6, "unpushed", "000006_unpushed"),
    migration!(7, "quarantine", "000007_quarantine"),
    migration!(8, "provenance", "000008_provenance"),
    migration!(9, "settings", "000009_settings"),
    migration!(10, "run_head", "000010_run_head"),
    migration!(11, "actions", "000011_actions"),
    migration!(12, "stranger_requests", "000012_stranger_requests"),
    migration!(13, "app_sessions", "000013_app_sessions"),
    migration!(14, "accounts", "000014_accounts"),
    migration!(15, "two_factor", "000015_two_factor"),
    migration!(16, "account_mail", "000016_account_mail"),
    migration!(17, "machine_bookings", "000017_machine_bookings"),
    migration!(18, "account_term", "000018_account_term"),
    migration!(19, "passkeys", "000019_passkeys"),
    migration!(20, "account_security", "000020_account_security"),
    migration!(21, "local_answers", "000021_local_answers"),
    migration!(22, "account_device", "000022_account_device"),
    migration!(23, "trust_ladder", "000023_trust_ladder"),
    migration!(24, "vouches", "000024_vouches"),
    migration!(25, "run_job_started", "000025_run_job_started"),
    migration!(26, "budget_warns", "000026_budget_warns"),
    migration!(27, "grotz_app", "000027_grotz_app"),
    migration!(28, "vouch_hidden", "000028_vouch_hidden"),
    migration!(29, "trust_one_owner", "000029_trust_one_owner"),
    migration!(30, "trust_transfer", "000030_trust_transfer"),
    migration!(31, "report_limit", "000031_report_limit"),
    migration!(32, "trust_github_ids", "000032_trust_github_ids"),
    migration!(33, "limit_log", "000033_limit_log"),
    migration!(34, "holder", "000034_holder"),
    migration!(35, "git_manifests", "000035_git_manifests"),
    migration!(36, "account_grants", "000036_account_grants"),
    migration!(37, "local_pull_signature", "000037_local_pull_signature"),
    migration!(38, "agents", "000038_agents"),
    migration!(39, "box_runs", "000039_box_runs"),
    migration!(40, "run_trace", "000040_run_trace"),
    migration!(41, "issues", "000041_issues"),
    migration!(42, "log_keys", "000042_log_keys"),
    migration!(43, "account_event_count", "000043_account_event_count"),
    migration!(44, "posted_check", "000044_posted_check"),
    migration!(45, "setting_claim", "000045_setting_claim"),
    migration!(46, "box_run_who_id", "000046_box_run_who_id"),
    migration!(47, "first_value", "000047_first_value"),
    migration!(48, "job_log", "000048_job_log"),
    migration!(49, "booked_at", "000049_booked_at"),
    migration!(50, "requests_kept", "000050_requests_kept"),
    migration!(51, "git_pack_indexes", "000051_git_pack_indexes"),
    migration!(52, "requests_deleted", "000052_requests_deleted"),
    migration!(53, "requests_removed", "000053_requests_removed"),
    migration!(54, "local_contradicted", "000054_local_contradicted"),
    migration!(55, "issue_home", "000055_issue_home"),
    migration!(56, "issue_own", "000056_issue_own"),
    migration!(57, "issue_accepted", "000057_issue_accepted"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The applied version; `None` before the first migration.
    pub current: Option<i64>,
    pub dirty: bool,
    /// `(version, name)` of every known migration.
    pub migrations: Vec<(i64, &'static str)>,
}

impl Status {
    pub fn pending(&self) -> Vec<(i64, &'static str)> {
        self.migrations.iter().copied().filter(|(v, _)| self.current.is_none_or(|c| *v > c)).collect()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MigrateError {
    #[error("database is dirty at version {0}; fix it by hand, then `force` a version")]
    Dirty(i64),
    #[error("version {0} has no migration file")]
    UnknownVersion(i64),
    #[error("migration {version} ({name}) failed: {message}")]
    Failed { version: i64, name: &'static str, message: String },
    #[error("database: {0}")]
    Db(String),
}

/// Runs migrations. `mek migrate` and server boot take this, so tests use [`FakeMigrator`].
pub trait Migrator: Send + Sync {
    fn status(&self) -> BoxFut<'_, Result<Status, MigrateError>>;
    /// Applies every pending migration; returns the versions applied.
    fn up_all(&self) -> BoxFut<'_, Result<Vec<i64>, MigrateError>>;
    /// Applies the next migration, if any.
    fn up_one(&self) -> BoxFut<'_, Result<Option<i64>, MigrateError>>;
    /// Reverts the current migration; returns the version now current.
    fn down_one(&self) -> BoxFut<'_, Result<Option<i64>, MigrateError>>;
    /// Sets the version (or none) and clears `dirty` without running SQL.
    fn force(&self, version: Option<i64>) -> BoxFut<'_, Result<(), MigrateError>>;
}

/// Plans for the state machine shared by every implementation.
pub(crate) fn next_up(migrations: &[Migration], current: Option<i64>) -> Option<Migration> {
    migrations.iter().copied().find(|m| current.is_none_or(|c| m.version > c))
}

/// The migration to revert and the version that becomes current after it.
pub(crate) fn next_down(migrations: &[Migration], current: Option<i64>) -> Result<Option<(Migration, Option<i64>)>, MigrateError> {
    let Some(c) = current else { return Ok(None) };
    let idx = migrations.iter().position(|m| m.version == c).ok_or(MigrateError::UnknownVersion(c))?;
    let prev = idx.checked_sub(1).map(|i| migrations[i].version);
    Ok(Some((migrations[idx], prev)))
}

fn status_of(migrations: &[Migration], current: Option<i64>, dirty: bool) -> Status {
    Status { current, dirty, migrations: migrations.iter().map(|m| (m.version, m.name)).collect() }
}

/// In-memory migrator: tracks version and dirty state, runs no SQL. `fail_on` makes a version fail
/// (leaving the state dirty, like a real failure).
pub struct FakeMigrator {
    migrations: Vec<Migration>,
    state: Mutex<(Option<i64>, bool)>,
    pub fail_on: Option<i64>,
}

impl FakeMigrator {
    pub fn new(migrations: &[Migration]) -> Self {
        FakeMigrator { migrations: migrations.to_vec(), state: Mutex::new((None, false)), fail_on: None }
    }

    fn apply(&self, m: Migration, target: Option<i64>) -> Result<(), MigrateError> {
        let mut st = mek_core::clock::lock(&self.state);
        *st = (target, true);
        if self.fail_on == Some(m.version) {
            return Err(MigrateError::Failed { version: m.version, name: m.name, message: "injected failure".into() });
        }
        st.1 = false;
        Ok(())
    }

    fn current(&self) -> Result<Option<i64>, MigrateError> {
        let (v, dirty) = *mek_core::clock::lock(&self.state);
        if dirty {
            return Err(MigrateError::Dirty(v.unwrap_or(-1)));
        }
        Ok(v)
    }
}

impl Migrator for FakeMigrator {
    fn status(&self) -> BoxFut<'_, Result<Status, MigrateError>> {
        let (v, dirty) = *mek_core::clock::lock(&self.state);
        Box::pin(std::future::ready(Ok(status_of(&self.migrations, v, dirty))))
    }

    fn up_all(&self) -> BoxFut<'_, Result<Vec<i64>, MigrateError>> {
        let r = (|| {
            let mut applied = Vec::new();
            while let Some(m) = next_up(&self.migrations, self.current()?) {
                self.apply(m, Some(m.version))?;
                applied.push(m.version);
            }
            Ok(applied)
        })();
        Box::pin(std::future::ready(r))
    }

    fn up_one(&self) -> BoxFut<'_, Result<Option<i64>, MigrateError>> {
        let r = (|| match next_up(&self.migrations, self.current()?) {
            Some(m) => self.apply(m, Some(m.version)).map(|()| Some(m.version)),
            None => Ok(None),
        })();
        Box::pin(std::future::ready(r))
    }

    fn down_one(&self) -> BoxFut<'_, Result<Option<i64>, MigrateError>> {
        let r = (|| match next_down(&self.migrations, self.current()?)? {
            Some((m, prev)) => self.apply(m, prev).map(|()| prev),
            None => Ok(None),
        })();
        Box::pin(std::future::ready(r))
    }

    fn force(&self, version: Option<i64>) -> BoxFut<'_, Result<(), MigrateError>> {
        *mek_core::clock::lock(&self.state) = (version, false);
        Box::pin(std::future::ready(Ok(())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Poll, Waker};

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        let mut f = std::pin::pin!(f);
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    #[test]
    fn embedded_list_matches_the_directory() {
        // Run time, not `env!`: a reused worktree's fresh binary would point at the old checkout.
        let manifest = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
        let dir = std::path::Path::new(&manifest).join("migrations");
        let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
            .expect("crates/mek-db/migrations exists")
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter_map(|n| n.strip_suffix(".up.sql").map(str::to_string))
            .collect();
        on_disk.sort();
        let embedded: Vec<String> = MIGRATIONS.iter().map(|m| format!("{:06}_{}", m.version, m.name)).collect();
        assert_eq!(embedded, on_disk, "add new migration files to MIGRATIONS (and vice versa)");
        assert!(MIGRATIONS.windows(2).all(|w| w[0].version < w[1].version), "ascending versions");
        for name in &on_disk {
            assert!(dir.join(format!("{name}.down.sql")).exists(), "{name} has a down file");
        }
    }

    /// A version is only ever applied above the database's current one, so a gap left by a pull
    /// request that merged out of order is skipped forever on a database already past it.
    #[test]
    fn migration_versions_have_no_new_gap() {
        // 5 was skipped before this test existed; no database ever ran a 5. Never add to this list.
        const KNOWN_GAPS: &[i64] = &[5];
        let first = MIGRATIONS.first().map(|m| m.version).expect("at least one migration");
        let last = MIGRATIONS.last().map(|m| m.version).expect("at least one migration");
        let missing: Vec<i64> = (first..=last).filter(|v| !MIGRATIONS.iter().any(|m| m.version == *v) && !KNOWN_GAPS.contains(v)).collect();
        assert_eq!(missing, Vec::<i64>::new(), "migration versions must be contiguous: take the next free number");
    }

    #[test]
    fn fake_walks_up_down_and_refuses_when_dirty() {
        let two = [1, 2].map(|version| Migration { version, name: "m", up: "", down: "" });
        let m = FakeMigrator::new(&two);
        assert_eq!(block_on(m.status()).map(|s| s.pending().len()), Ok(2));
        assert_eq!(block_on(m.up_one()), Ok(Some(1)));
        assert_eq!(block_on(m.up_all()), Ok(vec![2]));
        assert_eq!(block_on(m.up_one()), Ok(None));
        assert_eq!(block_on(m.status()).map(|s| (s.current, s.pending().len())), Ok((Some(2), 0)));
        assert_eq!(block_on(m.down_one()), Ok(Some(1)));
        assert_eq!(block_on(m.down_one()), Ok(None));
        assert_eq!(block_on(m.down_one()), Ok(None));

        let failing = FakeMigrator { fail_on: Some(2), ..FakeMigrator::new(&two) };
        assert!(matches!(block_on(failing.up_all()), Err(MigrateError::Failed { version: 2, .. })));
        assert_eq!(block_on(failing.up_one()), Err(MigrateError::Dirty(2)));
        assert_eq!(block_on(failing.force(Some(1))), Ok(()));
        assert_eq!(block_on(failing.status()).map(|s| (s.current, s.dirty)), Ok((Some(1), false)));
    }
}
