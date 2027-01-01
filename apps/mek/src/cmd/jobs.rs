//! `mek jobs`: enqueue, inspect and work background jobs.

use crate::backend::DbArgs;
use anyhow::Context as _;
use mek_core::clock::SharedClock;
use mek_jobs::{Periodic, PingArgs, Runner, RunnerConfig, Store, Worker};
use std::sync::Arc;
use std::time::Duration;

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Enqueue a `ping` job (deduped per message per minute) on a running `mek serve --jobs`,
    /// through its internal listener, so its runner wakes at once.
    Ping {
        message: String,
        /// The server's internal address, as `mek serve` takes it (`--internal-addr`). An address
        /// it listens on for every interface, such as `[::]:9091`, is reached on this machine.
        #[arg(long, env = "MEK_INTERNAL_ADDR")]
        server: Option<String>,
    },
    /// Show a database's job counts by state.
    Counts {
        #[command(flatten)]
        db: DbArgs,
    },
    /// Work a database's jobs until Ctrl-C. Without a database, only with --heartbeat.
    Work {
        /// Also enqueue a `ping` every interval (a periodic job).
        #[arg(long, value_parser = super::duration)]
        heartbeat: Option<Duration>,
        #[command(flatten)]
        db: DbArgs,
    },
}

/// The workers every `mek` process knows.
pub(crate) fn runner(store: Arc<dyn Store>, clock: SharedClock) -> Runner {
    Runner::new(store, clock, RunnerConfig::default()).worker(Worker::new(|args: PingArgs| async move {
        tracing::info!(message = %args.message, "jobs.ping");
        Ok(())
    }))
}

pub(crate) async fn run(c: Command) -> anyhow::Result<()> {
    let clock: SharedClock = Arc::new(mek_core::clock::System);
    match c {
        Command::Ping { message, server } => {
            let Some(server) = server else {
                anyhow::bail!("set --server or MEK_INTERNAL_ADDR to the internal address of a `mek serve --jobs`");
            };
            let url = format!("{}/jobs/ping", internal_url(&server));
            let http = mek_client::HttpClient::new(mek_client::ClientOptions::default())?;
            let body = bytes::Bytes::from(serde_json::to_vec(&serde_json::json!({ "message": message }))?);
            let json = [(http::header::CONTENT_TYPE, http::HeaderValue::from_static("application/json"))];
            let resp = http.send(http::Method::POST, &url, &json, Some(body)).await.with_context(|| format!("asking {url}"))?;
            if resp.status == http::StatusCode::NOT_FOUND {
                anyhow::bail!("{url}: 404, so that server doesn't run jobs (`mek serve --jobs`, MEK_JOBS)");
            }
            let answer: serde_json::Value = resp.error_for_status()?.json()?;
            match answer["id"].as_i64() {
                Some(id) => println!("enqueued job {id}"),
                None => println!("duplicate: an identical ping is already queued this minute"),
            }
        }
        Command::Counts { db } => {
            need_database(&db, "counts the jobs in")?;
            let counts = crate::backend::job_store(&db, clock)?.counts().await?;
            println!("{}", serde_json::to_string_pretty(&counts)?);
        }
        Command::Work { heartbeat, db } => {
            // Without one it can only work its own heartbeat, as a demonstration.
            if heartbeat.is_none() {
                need_database(&db, "works the jobs of")?;
            }
            let store = crate::backend::job_store(&db, clock.clone())?;
            let mut r = runner(store, clock);
            if let Some(every) = heartbeat {
                r = r.periodic(Periodic::new("heartbeat", every, || PingArgs { message: "heartbeat".into() }));
            }
            tracing::info!("job workers running; Ctrl-C to drain and stop");
            r.run(mek_server::shutdown_signal()).await;
        }
    }
    Ok(())
}

/// Refuses without a database, where the store would be a new and empty one that no other process sees.
fn need_database(db: &DbArgs, does: &str) -> anyhow::Result<()> {
    anyhow::ensure!(db.database_url.is_some(), "this {does} a database: set --database-url or DATABASE_URL to the server's");
    Ok(())
}

/// `http://host:port` for an internal address as `mek serve --internal-addr` takes it: one that
/// listens on every interface (`0.0.0.0`, `[::]`) is reached on loopback.
fn internal_url(addr: &str) -> String {
    if addr.starts_with("http://") || addr.starts_with("https://") {
        return addr.trim_end_matches('/').to_owned();
    }
    let Ok(mut sock) = addr.parse::<std::net::SocketAddr>() else {
        return format!("http://{addr}");
    };
    if sock.ip().is_unspecified() {
        sock.set_ip(if sock.is_ipv4() { std::net::Ipv4Addr::LOCALHOST.into() } else { std::net::Ipv6Addr::LOCALHOST.into() });
    }
    format!("http://{sock}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_internal_address_becomes_a_url_on_this_machine() {
        for (addr, url) in [
            ("[::]:9091", "http://[::1]:9091"),
            ("0.0.0.0:9091", "http://127.0.0.1:9091"),
            ("127.0.0.1:9091", "http://127.0.0.1:9091"),
            ("mek.internal:9091", "http://mek.internal:9091"),
            ("http://localhost:9091/", "http://localhost:9091"),
        ] {
            assert_eq!(super::internal_url(addr), url, "{addr}");
        }
    }
}
