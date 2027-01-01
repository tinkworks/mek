//! The logs of jobs that go on over a deploy (#415). A machine sends its log in pieces and forgets a piece once mek has
//! it, and mek has it in memory ([`Board`]). So a mek that stops [hands over](hand_over) what it has of each job without
//! a report, and the next one [takes it over](take_over) before it starts to act: what the machine sends next goes after it.
//!
//! - **Sealed.** A log may hold a secret that only the whole of it shows for one, so it is masked at the job's end and not
//!   in the middle. Until then it is stored only encrypted (ChaCha20-Poly1305), under a key made from the board's secret and bound
//!   to the job's id, and for the time between two meks: [`JobLogs::take`] deletes it.
//! - **Box runs aren't here.** They hand over their own, which their follower reads on (`mek_server::boxes`).
//! - Best effort: a log that isn't handed over costs the log's start, not the job.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hmac;
use ring::rand::{SecureRandom as _, SystemRandom};

use crate::board::Board;

/// The most of one log that is handed over, its end: a check shows less of it than that.
pub const MAX_HANDED: usize = 1 << 20;

/// How old a log may be that is taken over, in seconds: one that nobody took, as after a rollback to a mek that
/// doesn't, is no part of what its job has written since.
pub const FRESH_SECS: u32 = 600;

/// The function of a box run's job.
const BOX: &str = "box";

/// What the key is made for.
const PURPOSE: &[u8] = b"mek: a job's log between two meks, 1";

/// A log couldn't be kept or read.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("handed-over logs: {0}")]
pub struct LogsError(pub String);

/// One job's log, sealed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handed {
    /// The job.
    pub id: String,
    /// The nonce, then the encrypted log and its tag.
    pub sealed: Vec<u8>,
}

/// Where the logs wait for the next mek.
pub trait JobLogs: Send + Sync {
    /// Keeps `log`, in place of an earlier one of the same job.
    fn keep<'a>(&'a self, log: &'a Handed) -> BoxFut<'a, Result<(), LogsError>>;
    /// Deletes all of them, and gives those kept within [`FRESH_SECS`], by id.
    fn take(&self) -> BoxFut<'_, Result<Vec<Handed>, LogsError>>;
}

/// [`Board::close`]s `board` and keeps in `logs` what it has of the jobs that go on; gives how many. The shortest go first, so
/// that a caller that stops waiting loses the fewest.
///
/// # Errors
/// The store, or sealing, failed: that log and the longer ones aren't handed over.
pub async fn hand_over(board: &Board, logs: &dyn JobLogs) -> Result<usize, LogsError> {
    let mut open = board.close();
    open.retain(|(spec, log, _)| spec.function != BOX && !log.is_empty());
    open.sort_by_key(|(_, log, _)| log.len());
    let count = open.len();
    for (spec, log, dropped) in open {
        let sealed = seal(board.secret(), &spec.id, &end_of(log, dropped)).ok_or_else(|| LogsError("sealing failed".to_owned()))?;
        logs.keep(&Handed { id: spec.id, sealed }).await?;
    }
    Ok(count)
}

/// Gives `board` the logs the mek before handed over, for when their jobs are posted; gives how many.
///
/// # Errors
/// The store failed: the jobs go on with what their machines send from now on.
pub async fn take_over(board: &Board, logs: &dyn JobLogs) -> Result<usize, LogsError> {
    let mut count: usize = 0;
    for Handed { id, sealed } in logs.take().await? {
        if let Some(log) = open(board.secret(), &id, sealed) {
            board.keep_log(&id, log);
            count = count.saturating_add(1);
        } else {
            tracing::warn!(job = id, "a handed-over log doesn't open: was it sealed under another MEK_MACHINE_SECRET?");
        }
    }
    Ok(count)
}

/// The last [`MAX_HANDED`] bytes of `log`, from a line's start, with a line in place of what is missing.
fn end_of(mut log: Vec<u8>, dropped: usize) -> Vec<u8> {
    let over = log.len().saturating_sub(MAX_HANDED);
    if over > 0 {
        let line = log
            .get(over..)
            .and_then(|rest| rest.iter().position(|b| *b == b'\n'))
            .map_or(over, |at| over.saturating_add(at).saturating_add(1));
        log.splice(..line, format!("mek: the log's first {line} bytes were left out when mek was deployed\n").into_bytes());
    }
    if dropped > 0 {
        log.extend_from_slice(format!("\nmek: {dropped} bytes past the log's limit were left out here\n").as_bytes());
    }
    log
}

fn key(secret: &[u8]) -> Option<LessSafeKey> {
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, secret), PURPOSE);
    UnboundKey::new(&CHACHA20_POLY1305, tag.as_ref()).ok().map(LessSafeKey::new)
}

fn seal(secret: &[u8], id: &str, log: &[u8]) -> Option<Vec<u8>> {
    let mut nonce = [0; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).ok()?;
    let mut text = log.to_vec();
    key(secret)?.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(id.as_bytes()), &mut text).ok()?;
    let mut sealed = nonce.to_vec();
    sealed.append(&mut text);
    Some(sealed)
}

fn open(secret: &[u8], id: &str, mut sealed: Vec<u8>) -> Option<Vec<u8>> {
    let (nonce, text) = sealed.split_at_mut_checked(NONCE_LEN)?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
    key(secret)?.open_in_place(nonce, Aad::from(id.as_bytes()), text).ok().map(|log| log.to_vec())
}

/// [`JobLogs`] in memory, for tests: none is ever too old.
#[derive(Default)]
pub struct MemJobLogs(Mutex<BTreeMap<String, Vec<u8>>>);

impl JobLogs for MemJobLogs {
    fn keep<'a>(&'a self, log: &'a Handed) -> BoxFut<'a, Result<(), LogsError>> {
        lock(&self.0).insert(log.id.clone(), log.sealed.clone());
        Box::pin(std::future::ready(Ok(())))
    }

    fn take(&self) -> BoxFut<'_, Result<Vec<Handed>, LogsError>> {
        let all = std::mem::take(&mut *lock(&self.0));
        Box::pin(std::future::ready(Ok(all.into_iter().map(|(id, sealed)| Handed { id, sealed }).collect())))
    }
}

#[cfg(feature = "postgres")]
pub use pg::PgJobLogs;

#[cfg(feature = "postgres")]
mod pg {
    use super::{BoxFut, FRESH_SECS, Handed, JobLogs, LogsError};
    use mek_db::pg::Pool;

    /// [`JobLogs`] in Postgres, in the table `mek_job_log` (migration `000048_job_log`).
    pub struct PgJobLogs {
        pool: Pool,
    }

    impl PgJobLogs {
        pub fn new(pool: Pool) -> PgJobLogs {
            PgJobLogs { pool }
        }
    }

    fn store(e: impl std::fmt::Display) -> LogsError {
        LogsError(e.to_string())
    }

    impl JobLogs for PgJobLogs {
        fn keep<'a>(&'a self, log: &'a Handed) -> BoxFut<'a, Result<(), LogsError>> {
            let keep = "INSERT INTO mek_job_log (job, sealed) VALUES ($1, $2)
                        ON CONFLICT (job) DO UPDATE SET sealed = excluded.sealed, kept_at = now()";
            Box::pin(async move {
                let client = self.pool.get().await.map_err(store)?;
                client.execute(keep, &[&log.id, &log.sealed]).await.map_err(store).map(drop)
            })
        }

        fn take(&self) -> BoxFut<'_, Result<Vec<Handed>, LogsError>> {
            let take = "DELETE FROM mek_job_log RETURNING job, sealed, kept_at > now() - make_interval(secs => $1) AS fresh";
            Box::pin(async move {
                let client = self.pool.get().await.map_err(store)?;
                let rows = client.query(take, &[&f64::from(FRESH_SECS)]).await.map_err(store)?;
                let fresh = rows.iter().filter(|row| row.get("fresh"));
                let mut logs: Vec<Handed> = fresh.map(|row| Handed { id: row.get("job"), sealed: row.get("sealed") }).collect();
                logs.sort_by(|a, b| a.id.cmp(&b.id));
                Ok(logs)
            })
        }
    }
}

/// What every [`JobLogs`] does.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{Handed, JobLogs};

    /// Runs the suite on `store`, which holds nothing yet.
    pub async fn run(store: &dyn JobLogs) {
        let log = |id: &str, sealed: &[u8]| Handed { id: id.to_owned(), sealed: sealed.to_vec() };
        assert_eq!(store.take().await, Ok(vec![]), "nothing yet");
        for handed in [log("b", b"1"), log("a", &[0, 255]), log("b", b"2")] {
            store.keep(&handed).await.expect("kept");
        }
        assert_eq!(store.take().await, Ok(vec![log("a", &[0, 255]), log("b", b"2")]), "the last of each, by id");
        assert_eq!(store.take().await, Ok(vec![]), "once");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{Ending, Network, Phases, Report, Source, Spec};

    const SECRET: &[u8] = b"a secret of thirty-two characters";

    fn spec(id: &str, function: &str) -> Spec {
        Spec {
            id: id.to_owned(),
            function: function.to_owned(),
            source: Source::Tarball { url: "https://example.invalid/t".to_owned(), token: "t".to_owned(), commit: "abc".to_owned() },
            workspace: String::new(),
            prepare: vec![],
            fetch: crate::fetch::Fetch::default(),
            argv: vec!["true".to_owned()],
            env: BTreeMap::new(),
            time_limit_secs: 60,
            overlay: Vec::new(),
            git: false,
            packages: None,
            network: Network::None,
            handoff: None,
            round: 0,
            parts: Vec::new(),
        }
    }

    fn passed() -> Report {
        Report { ending: Ending::Passed, exit: Some(0), summary: String::new(), phases: Phases::default(), parts: None, output_base: None }
    }

    #[tokio::test]
    async fn logs_in_memory_keep_the_contract() {
        conformance::run(&MemJobLogs::default()).await;
    }

    #[tokio::test]
    async fn the_next_mek_has_the_logs_of_the_jobs_that_go_on_and_the_old_one_takes_nothing_more() {
        let (old, new, logs) = (Board::new(SECRET.to_vec()), Board::new(SECRET.to_vec()), MemJobLogs::default());
        let posted: Vec<_> = [("going", "test"), ("reported", "test"), ("silent", "test"), ("boxed", "box")]
            .iter()
            .map(|(id, function)| old.post(spec(id, function)))
            .collect();
        for id in ["going", "reported", "boxed"] {
            assert!(old.append(id, b"password=hunter2 "));
        }
        assert!(old.finish("reported", passed()));
        assert_eq!(hand_over(&old, &logs).await, Ok(1));

        let token = &posted[0].token;
        assert!(!old.known("going", token), "the machine is told to ask again");
        assert!(!old.append("going", b"late") && !old.finish("going", passed()), "or a piece or a report would be lost");
        let machine = old.machine_token("m1");
        old.seat("m1", "going");
        assert_eq!(old.seated("m1", &machine), None);
        for sealed in lock(&logs.0).values() {
            assert!(!sealed.windows(7).any(|w| w == b"hunter2"), "stored only sealed");
        }

        assert_eq!(take_over(&new, &logs).await, Ok(1));
        assert!(!new.known("going", token), "not before its run asks for it");
        let _going = new.post(spec("going", "test"));
        assert!(new.known("going", token) && new.append("going", b"and on"));
        assert_eq!(new.log("going"), Some((b"password=hunter2 and on".to_vec(), 0)));
        let _again = new.post(spec("reported", "test"));
        assert_eq!(new.log("reported"), Some((vec![], 0)), "its report was the old one's to store");
    }

    #[test]
    fn a_sealed_log_opens_only_for_its_job_and_secret() {
        let sealed = seal(SECRET, "a", b"log").expect("sealed");
        assert_eq!(open(SECRET, "a", sealed.clone()), Some(b"log".to_vec()));
        assert_eq!(open(SECRET, "b", sealed.clone()), None);
        assert_eq!(open(b"another", "a", sealed.clone()), None);
        assert_eq!(open(SECRET, "a", sealed.get(..5).expect("cut").to_vec()), None);
        assert_ne!(seal(SECRET, "a", b"log"), Some(sealed), "a nonce of its own");
    }

    #[test]
    fn a_long_log_keeps_its_end_from_a_lines_start() {
        assert_eq!(end_of(b"a\nb".to_vec(), 0), b"a\nb");
        let mut log = b"first\n".to_vec();
        log.resize(MAX_HANDED, b'x');
        log.extend_from_slice(b"\nthe end\n");
        assert_eq!(
            String::from_utf8_lossy(&end_of(log, 7)),
            "mek: the log's first 1048577 bytes were left out when mek was deployed\nthe end\n\nmek: 7 bytes past the log's limit were left out here\n"
        );
    }
}
