//! mek's GitHub App. A webhook says that a pull request changed; mek looks at it, runs the repository's
//! pipeline if it has one, and posts a check for each job and its verdict, `mek` (docs/design.md, steps 1 and
//! 2). A repository without a pipeline gets one check, about its `Cargo.lock`.
//!
//! - [`Receiver`] takes a delivery. It checks the signature before it parses anything, ignores all but
//!   pull requests, pushes, main's runs, merge-queue groups and re-runs of mek's checks in the allowed repositories.
//! - [`Worker`] takes them from the queue, one at a time.
//! - `pipeline.rs` runs a pipeline: each call of a function is a job in `mek_runs`.
//! - `lock.rs` decides, with lock-rules, within limits of size and time, on what Cargo could have written.
//!
//! **A delivery is only a hint.** The worker uses its repository, number and installation, and asks
//! GitHub for everything else as it is now. So a delivery that comes twice, late or out of order can't
//! bring an old answer back, and a check that is already there isn't posted again.
//!
//! **Credentials stay here.** The webhook secret, the App's key and the tokens made with it are
//! `mek_github_app`'s types, the headers that carry them are sensitive, none has a readable `Debug`, and no
//! error quotes what GitHub answered.
#![deny(clippy::arithmetic_side_effects)]

pub mod accounts;
mod actions;
mod amounts;
mod api;
mod archive;
mod bisect;
pub mod boxes;
pub(crate) mod built_deps;
mod commands;
pub mod crate_cache;
mod dispatch_key;
#[cfg(any(test, feature = "fake"))]
pub mod fake;
mod founding;
pub mod grotz;
mod group;
#[cfg(test)]
mod installer_tests;
mod job_log;
mod lock;
pub mod logs;
mod machines;
mod mirrored;
mod missed;
mod nagz;
pub mod nagz_cache;
pub mod packages;
pub mod parser;
pub mod person;
pub mod pgmig_lint;
mod pipeline;
mod provenance;
pub mod pulls;
mod queue;
mod red_main;
mod release;
pub mod release_check;
mod repo_toml;
mod rerun;
pub mod rules;
mod rune_lint;
mod scrub;
mod settings;
mod shown;
pub mod sources;
mod split;
mod stages;
mod summary;
mod sweep;
mod time;
mod together;
mod trees;
pub mod trust;
mod turns;
pub mod unpushed;
mod webhook;
mod worker;

pub use api::{Error, Http, http_client, is_login};
pub use bisect::{Bisected, Progress};
pub use lock::{Conclusion, Verdict};
pub use machines::{Machines, Resumed, Running, RunsOf, Stoppable, booking_id};
/// A pipeline's neutral jobs, as `mek check` runs them on a developer's machine.
pub use pipeline::local;
pub use pipeline::{PLACES, VERDICT, check_name, excluded_from_workspace, external_id, job_time_line, job_title, job_verdict, run_verdict};
pub use provenance::{Logged, ProvenanceLog};
pub use rerun::{KEPT as KEPT_NOTE, with_round};
pub use scrub::{Masking, masked_text, may_hold_secret};
pub use settings::{Repository, Settings, SettingsError};
pub use shown::{job_name, job_names};
pub use stages::MIRROR_FALLBACK;
pub use webhook::{Answer, MAX_DELIVERY, Receiver, Signature};
pub use worker::{Worker, start};

/// What mek may do in a repository, as GitHub names it. Each token is asked for with exactly these.
pub const PERMISSIONS: &[(&str, &str)] = &[
    ("checks", "write"),
    ("contents", "read"),
    // To be told about pull requests, and to read whether one is open and where it is.
    ("pull_requests", "read"),
];

/// What a token for the app's reads may do: a part of [`PERMISSIONS`], so nothing new is asked of the App.
pub(crate) const READ_PERMISSIONS: &[(&str, &str)] = &[("checks", "read"), ("contents", "read"), ("pull_requests", "read")];

/// The events the App subscribes to. `check_run` and `check_suite`, for "Re-run", aren't here: GitHub sends them to every
/// App that may write to Checks (docs/design.md, "When someone presses Re-run").
pub const EVENTS: &[&str] = &["pull_request", "push"];

/// The commands of a partitioned `test()` call: what builds its archive and what runs its share. For the e2e suite's
/// proof that the shares cover every test once, with real nextest; not an interface.
#[doc(hidden)]
#[must_use]
pub fn archive_commands(options: &serde_json::Map<String, serde_json::Value>) -> Option<[Vec<String>; 3]> {
    let archived = commands::archived("test", Some(options)).ok().flatten()?;
    Some([archived.build.argv, archived.run.argv, archived.list])
}
