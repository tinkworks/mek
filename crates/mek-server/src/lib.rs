//! The HTTP server, on axum + hyper.
//!
//! [`router`] is what the internet reaches and [`internal_router`] what only the operator does;
//! [`serve`] runs either on any listener over HTTP/1.1 and HTTP/2 (negotiated by ALPN under TLS, or
//! detected from the h2c preface in plaintext), with bounded graceful shutdown.

pub mod access;
pub mod account_pages;
pub mod accounts;
pub mod act;
pub mod agent_api;
mod api;
mod app;
mod bodies;
pub mod boxes;
pub mod breach;
pub mod checks;
pub mod code_api;
mod daemon;
mod error;
pub mod git_http;
mod github_api;
mod grants;
mod health;
pub mod issues_api;
pub mod limits;
pub mod local;
pub mod local_key;
pub mod machine_jobs;
pub mod mail;
mod milestones_api;
pub mod people;
pub mod provenance;
mod pulls_api;
mod read_api;
mod repo_api;
pub mod requests;
pub mod runners;
mod runs;
mod serve;
pub mod sessions;
pub mod settings;
mod state;
pub mod unpushed;

pub use api::{internal_router, router};
pub use daemon::{Daemon, DaemonToken};
pub use error::{ApiError, ErrorDetail, ErrorEnvelope};
#[cfg(feature = "postgres")]
pub use health::PgProbe;
pub use health::{Probe, ProbeFuture, ProbeResult};
pub use serve::{ServeOptions, serve, shutdown_signal};
pub use state::{AppState, Config};
