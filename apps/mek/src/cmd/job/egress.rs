//! A box run's way out under a listed tier (#288): an HTTPS proxy on a unix socket that `mek job` serves from outside
//! the command's network namespace, and `mek tool bridge` relays to from `127.0.0.1` inside it.
//!
//! It answers `CONNECT host:443` only, for a host on the tier's list ([`mek_machines::net::allows`]), resolves the
//! name itself and connects only to a public address ([`mek_machines::net::public`]): Fly's private network, loopback
//! and the rest stay out of reach whatever a name resolves to. Anything else is answered 403 and counted. Each
//! connection's host, bytes and time are kept for the log's summary.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use mek_machines::net::{Tier, allows, connect_target, public};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// The most of a request's head read before it is refused.
const MAX_HEAD: usize = 8 << 10;

/// How long a request's head, a lookup and a connection may each take.
const STEP: Duration = Duration::from_secs(10);

/// The most tunnels open at once.
const MAX_OPEN: usize = 256;

/// What went through, by `host:port`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Use {
    pub(super) connections: u64,
    pub(super) refused: u64,
    pub(super) bytes_out: u64,
    pub(super) bytes_in: u64,
    pub(super) ms: u64,
}

type Uses = Arc<Mutex<BTreeMap<String, Use>>>;

/// The proxy while it runs: dropping it stops it and removes its socket, which ends the bridge.
pub(super) struct Egress {
    task: tokio::task::JoinHandle<()>,
    path: PathBuf,
    uses: Uses,
}

impl Drop for Egress {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Egress {
    /// What went through so far, one line a host for the log, busiest first.
    pub(super) fn summary(&self) -> String {
        let uses = mek_core::clock::lock(&self.uses).clone();
        let mut rows: Vec<(String, Use)> = uses.into_iter().collect();
        rows.sort_by(|a, b| (b.1.bytes_in + b.1.bytes_out).cmp(&(a.1.bytes_in + a.1.bytes_out)).then(a.0.cmp(&b.0)));
        let mut out = String::new();
        for (target, u) in rows {
            if u.connections > 0 {
                out.push_str(&format!(
                    "mek job: net: {target}: {} connections, {} KB in, {} KB out, {:.1} s open\n",
                    u.connections,
                    u.bytes_in / 1024,
                    u.bytes_out / 1024,
                    Duration::from_millis(u.ms).as_secs_f64()
                ));
            }
            if u.refused > 0 {
                out.push_str(&format!("mek job: net: {target}: {} refused (not on this tier's list, or not public)\n", u.refused));
            }
        }
        out
    }
}

/// Serves `tier`'s proxy at `path` until the [`Egress`] is dropped.
#[cfg(unix)]
pub(super) fn serve(tier: Tier, path: &Path) -> anyhow::Result<Egress> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(anyhow::Error::new(e).context("an old socket")),
        _ => {}
    }
    let listener = tokio::net::UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    let uses: Uses = Arc::default();
    let open = Arc::new(tokio::sync::Semaphore::new(MAX_OPEN));
    let kept = uses.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { return };
            let Ok(permit) = open.clone().acquire_owned().await else { return };
            let uses = kept.clone();
            tokio::spawn(async move {
                tunnel(tier, stream, &uses).await;
                drop(permit);
            });
        }
    });
    Ok(Egress { task, path: path.to_path_buf(), uses })
}

#[cfg(not(unix))]
pub(super) fn serve(_tier: Tier, _path: &Path) -> anyhow::Result<Egress> {
    anyhow::bail!("a listed network tier needs a unix socket, which this host lacks")
}

/// One client connection: its `CONNECT`, then the tunnel, counted in `uses`.
async fn tunnel(tier: Tier, mut client: tokio::net::UnixStream, uses: &Uses) {
    let Ok(Ok((head, rest))) = tokio::time::timeout(STEP, read_head(&mut client)).await else { return };
    let Some((host, port)) = connect_target(&head) else {
        let _ = client.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n").await;
        count(uses, "(not a CONNECT)", |u| u.refused += 1);
        return;
    };
    let target = format!("{host}:{port}");
    if !allows(tier, &host, port) {
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await;
        count(uses, &target, |u| u.refused += 1);
        return;
    }
    let Some(mut upstream) = connect(&host, port).await else {
        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
        count(uses, &target, |u| u.refused += 1);
        return;
    };
    if client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.is_err() {
        return;
    }
    let began = Instant::now();
    let early = if rest.is_empty() { Ok(()) } else { upstream.write_all(&rest).await };
    let (out, inn) = match early {
        Ok(()) => tokio::io::copy_bidirectional(&mut client, &mut upstream).await.unwrap_or((0, 0)),
        Err(_) => (0, 0),
    };
    let rest = u64::try_from(rest.len()).unwrap_or(u64::MAX);
    let ms = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
    count(uses, &target, |u| {
        u.connections += 1;
        u.bytes_out = u.bytes_out.saturating_add(out).saturating_add(rest);
        u.bytes_in = u.bytes_in.saturating_add(inn);
        u.ms = u.ms.saturating_add(ms);
    });
}

fn count(uses: &Uses, target: &str, f: impl FnOnce(&mut Use)) {
    f(mek_core::clock::lock(uses).entry(target.to_owned()).or_default());
}

/// The request's head, up to its blank line, and whatever came after it in the same reads.
async fn read_head(client: &mut tokio::net::UnixStream) -> std::io::Result<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(end + 4);
            return Ok((String::from_utf8_lossy(&buf).into_owned(), rest));
        }
        if buf.len() > MAX_HEAD {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let n = client.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// A connection to the first public address `host` resolves to that answers, within [`STEP`] for each step.
async fn connect(host: &str, port: u16) -> Option<tokio::net::TcpStream> {
    let found = tokio::time::timeout(STEP, tokio::net::lookup_host((host, port))).await.ok()?.ok()?;
    for address in found.filter(|a| public(a.ip())) {
        if let Ok(Ok(stream)) = tokio::time::timeout(STEP, tokio::net::TcpStream::connect(address)).await {
            return Some(stream);
        }
    }
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    async fn ask(path: &Path, request: &[u8]) -> String {
        let mut stream = tokio::net::UnixStream::connect(path).await.expect("connects");
        stream.write_all(request).await.expect("writes");
        let mut answer = vec![0u8; 256];
        let n = stream.read(&mut answer).await.expect("reads");
        String::from_utf8_lossy(&answer[..n]).into_owned()
    }

    #[tokio::test]
    async fn a_host_off_the_list_or_a_plain_request_is_refused_and_counted() {
        let scratch = mek_testkit::Scratch::short("egress");
        let path = scratch.path().join("egress.sock");
        let egress = serve(Tier::Registries, &path).expect("serves");
        assert!(ask(&path, b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com\r\n\r\n").await.starts_with("HTTP/1.1 403"));
        assert!(ask(&path, b"CONNECT crates.io:22 HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 403"));
        assert!(ask(&path, b"GET http://crates.io/ HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 405"));
        let summary = egress.summary();
        assert!(summary.contains("example.com:443: 1 refused"), "{summary}");
        assert!(summary.contains("crates.io:22: 1 refused"), "{summary}");
        drop(egress);
        assert!(!path.exists(), "dropping it removes the socket, which ends the bridge");
    }
}
