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

use crate::board::{Board, Left};

/// How old a log may be that is taken over, in seconds: one that nobody took, as after a rollback to a mek that
/// doesn't, is no part of what its job has written since.
pub const FRESH_SECS: u32 = 600;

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
    /// The nonce, then, encrypted, how many bytes were dropped after the log, the log, and the tag.
    pub sealed: Vec<u8>,
    /// When it was first handed over, in Unix milliseconds: a mek that stops before the job's run asks for it hands it on as
    /// it is. `None` for now; [`JobLogs::take`] always says.
    pub kept_ms: Option<i64>,
}

/// Where the logs wait for the next mek.
pub trait JobLogs: Send + Sync {
    /// Keeps `log`, in place of an earlier one of the same job.
    fn keep<'a>(&'a self, log: &'a Handed) -> BoxFut<'a, Result<(), LogsError>>;
    /// Deletes all of them, and gives `each` of those kept within [`FRESH_SECS`], one after the other, in any order.
    fn take<'a>(&'a self, each: &'a mut (dyn FnMut(Handed) + Send)) -> BoxFut<'a, Result<(), LogsError>>;
}

/// Keeps in `logs` what `board`, [closed](Board::close) before, has of the jobs that go on; gives how many. The shortest
/// go first, so that a caller that stops waiting loses the fewest, and one at a time is copied.
///
/// # Errors
/// The store, or sealing, failed: that log and the longer ones aren't handed over.
pub async fn hand_over(board: &Board, logs: &dyn JobLogs) -> Result<usize, LogsError> {
    let mut count: usize = 0;
    for (id, _) in board.going_on() {
        let Some(left) = board.left_of(&id) else { continue };
        let kept_ms = left.kept_ms;
        let sealed = seal(board.secret(), &id, &left).ok_or_else(|| LogsError("sealing failed".to_owned()))?;
        drop(left);
        logs.keep(&Handed { id, sealed, kept_ms }).await?;
        count = count.saturating_add(1);
    }
    Ok(count)
}

/// Gives `board` the logs the mek before handed over, for when their jobs are posted; gives how many. Each is opened as it
/// comes, so that no more than one is here twice.
///
/// # Errors
/// The store failed: the jobs whose logs hadn't come go on with what their machines send from now on.
pub async fn take_over(board: &Board, logs: &dyn JobLogs) -> Result<usize, LogsError> {
    let mut count: usize = 0;
    let mut each = |Handed { id, sealed, kept_ms }: Handed| {
        if let Some((log, dropped)) = open(board.secret(), &id, sealed) {
            board.hand(id, Left { log, dropped, kept_ms });
            count = count.saturating_add(1);
        } else {
            tracing::warn!(job = id, "a handed-over log doesn't open: was it sealed under another MEK_MACHINE_SECRET?");
        }
    };
    logs.take(&mut each).await?;
    Ok(count)
}

fn key(secret: &[u8]) -> Option<LessSafeKey> {
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, secret), PURPOSE);
    UnboundKey::new(&CHACHA20_POLY1305, tag.as_ref()).ok().map(LessSafeKey::new)
}

/// How many bytes say how many were dropped.
const DROPPED_LEN: usize = 8;

fn seal(secret: &[u8], id: &str, left: &Left) -> Option<Vec<u8>> {
    let mut nonce = [0; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).ok()?;
    let mut text = u64::try_from(left.dropped).unwrap_or(u64::MAX).to_le_bytes().to_vec();
    text.extend_from_slice(&left.log);
    key(secret)?.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(id.as_bytes()), &mut text).ok()?;
    let mut sealed = nonce.to_vec();
    sealed.append(&mut text);
    Some(sealed)
}

fn open(secret: &[u8], id: &str, mut sealed: Vec<u8>) -> Option<(Vec<u8>, usize)> {
    let (nonce, text) = sealed.split_at_mut_checked(NONCE_LEN)?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
    let text = key(secret)?.open_in_place(nonce, Aad::from(id.as_bytes()), text).ok()?;
    let (dropped, log) = text.split_first_chunk::<DROPPED_LEN>()?;
    Some((log.to_vec(), usize::try_from(u64::from_le_bytes(*dropped)).unwrap_or(usize::MAX)))
}

/// [`JobLogs`] in memory, for tests: none is ever too old, and one kept now is kept at 1.
#[derive(Default)]
pub struct MemJobLogs(Mutex<BTreeMap<String, Handed>>);

impl JobLogs for MemJobLogs {
    fn keep<'a>(&'a self, log: &'a Handed) -> BoxFut<'a, Result<(), LogsError>> {
        lock(&self.0).insert(log.id.clone(), Handed { kept_ms: log.kept_ms.or(Some(1)), ..log.clone() });
        Box::pin(std::future::ready(Ok(())))
    }

    fn take<'a>(&'a self, each: &'a mut (dyn FnMut(Handed) + Send)) -> BoxFut<'a, Result<(), LogsError>> {
        std::mem::take(&mut *lock(&self.0)).into_values().for_each(each);
        Box::pin(std::future::ready(Ok(())))
    }
}

#[cfg(feature = "postgres")]
pub use pg::PgJobLogs;

#[cfg(feature = "postgres")]
mod pg {
    use super::{BoxFut, FRESH_SECS, Handed, JobLogs, LogsError};
    use futures_util::TryStreamExt as _;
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
            let keep = "INSERT INTO mek_job_log (job, sealed, kept_at)
                        VALUES ($1, $2, coalesce(to_timestamp($3::bigint / 1000.0), now()))
                        ON CONFLICT (job) DO UPDATE SET sealed = excluded.sealed, kept_at = excluded.kept_at";
            Box::pin(async move {
                let client = self.pool.get().await.map_err(store)?;
                client.execute(keep, &[&log.id, &log.sealed, &log.kept_ms]).await.map_err(store).map(drop)
            })
        }

        fn take<'a>(&'a self, each: &'a mut (dyn FnMut(Handed) + Send)) -> BoxFut<'a, Result<(), LogsError>> {
            // One statement deletes them all, so that none is left for a later mek with a gap after it. Of a stale one only
            // the row's being there is sent, and the rows are read as they come.
            let take = "DELETE FROM mek_job_log
                        RETURNING job, (extract(epoch FROM kept_at) * 1000)::bigint AS kept_ms,
                                  CASE WHEN kept_at > now() - make_interval(secs => $1) THEN sealed END AS sealed";
            Box::pin(async move {
                let client = self.pool.get().await.map_err(store)?;
                let rows = client.query_raw(take, [f64::from(FRESH_SECS)]).await.map_err(store)?;
                let mut rows = std::pin::pin!(rows);
                while let Some(row) = rows.try_next().await.map_err(store)? {
                    if let Some(sealed) = row.get("sealed") {
                        each(Handed { id: row.get("job"), sealed, kept_ms: Some(row.get("kept_ms")) });
                    }
                }
                Ok(())
            })
        }
    }
}

/// What every [`JobLogs`] does.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{Handed, JobLogs, LogsError};

    /// What [`JobLogs::take`] gives, by id.
    pub async fn taken(store: &dyn JobLogs) -> Result<Vec<Handed>, LogsError> {
        let mut all = Vec::new();
        store.take(&mut |handed| all.push(handed)).await?;
        all.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(all)
    }

    /// Runs the suite on `store`, which holds nothing yet.
    pub async fn run(store: &dyn JobLogs) {
        let log = |id: &str, sealed: &[u8]| Handed { id: id.to_owned(), sealed: sealed.to_vec(), kept_ms: None };
        assert_eq!(taken(store).await, Ok(vec![]), "nothing yet");
        for handed in [log("b", b"1"), log("a", &[0, 255]), log("b", b"2")] {
            store.keep(&handed).await.expect("kept");
        }
        let all = taken(store).await.expect("taken");
        let without_time: Vec<Handed> = all.iter().cloned().map(|handed| Handed { kept_ms: None, ..handed }).collect();
        assert_eq!(without_time, vec![log("a", &[0, 255]), log("b", b"2")], "the last of each, by id");
        assert!(all.iter().all(|handed| handed.kept_ms.is_some()), "with when it was kept");
        assert_eq!(taken(store).await, Ok(vec![]), "once");
        for handed in &all {
            store.keep(handed).await.expect("kept on");
        }
        assert_eq!(taken(store).await, Ok(all), "one handed on keeps its time");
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
            tree: None,
            packages: None,
            network: Network::None,
            handoff: None,
            round: 0,
            parts: Vec::new(),
        }
    }

    fn passed() -> Report {
        Report {
            ending: Ending::Passed,
            exit: Some(0),
            summary: String::new(),
            phases: Phases::default(),
            parts: None,
            output_base: None,
            compared: true,
        }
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
        old.close();
        assert_eq!(hand_over(&old, &logs).await, Ok(2), "the one with a log and the silent one");

        let token = &posted[0].token;
        assert!(!old.known("going", token), "the machine is told to ask again");
        assert!(!old.append("going", b"late") && !old.finish("going", passed()), "or a piece or a report would be lost");
        let machine = old.machine_token("m1");
        old.seat("m1", "going");
        assert_eq!(old.seated("m1", &machine), None);
        for sealed in lock(&logs.0).values() {
            assert!(!sealed.sealed.windows(7).any(|w| w == b"hunter2"), "stored only sealed");
        }

        assert_eq!(take_over(&new, &logs).await, Ok(2));
        assert!(!new.known("going", token), "not before its run asks for it");
        let _going = new.post(spec("going", "test"));
        assert!(new.known("going", token) && new.append("going", b"and on"));
        assert_eq!(new.log("going"), Some((b"password=hunter2 and on".to_vec(), 0)));
        let _again = new.post(spec("reported", "test"));
        assert_eq!(new.log("reported"), Some((vec![], 0)), "its report was the old one's to store");
    }

    /// A second deploy before the run asks for its job again: the log goes on to the third mek, with its first time.
    #[tokio::test]
    async fn a_log_not_asked_for_yet_is_handed_on() {
        let boards: Vec<Board> = (0..3).map(|_| Board::new(SECRET.to_vec())).collect();
        let logs = MemJobLogs::default();
        let _posted = boards[0].post(spec("j1", "test"));
        assert!(boards[0].append("j1", b"before\n"));
        for pair in boards.windows(2) {
            pair[0].close();
            assert_eq!(hand_over(&pair[0], &logs).await, Ok(1));
            assert_eq!(lock(&logs.0).get("j1").and_then(|handed| handed.kept_ms), Some(1), "no younger for being handed on");
            assert_eq!(take_over(&pair[1], &logs).await, Ok(1));
        }
        let _posted = boards[2].post(spec("j1", "test"));
        assert_eq!(boards[2].log("j1"), Some((b"before\n".to_vec(), 0)));
    }

    /// The first mek crashed, and the second stops before the line its machine was in has ended: the third leaves out the
    /// rest of that line.
    #[tokio::test]
    async fn a_line_whose_start_is_lost_is_left_out_by_a_third_mek_too() {
        let (second, third, logs) = (Board::new(SECRET.to_vec()), Board::new(SECRET.to_vec()), MemJobLogs::default());
        let _posted = second.post_again(spec("j1", "test"));
        assert!(second.append("j1", b"half "));
        second.close();
        assert_eq!(hand_over(&second, &logs).await, Ok(0), "an empty log would say that the next piece begins a line");
        assert_eq!(take_over(&third, &logs).await, Ok(0));
        let _posted = third.post_again(spec("j1", "test"));
        assert!(third.append("j1", b"a line\nwhole\n"));
        assert_eq!(third.log("j1"), Some((b"whole\n".to_vec(), 0)));
    }

    #[test]
    fn a_sealed_log_opens_only_for_its_job_and_secret() {
        let left = Left { log: b"log".to_vec(), dropped: 7, kept_ms: None };
        let sealed = seal(SECRET, "a", &left).expect("sealed");
        assert_eq!(open(SECRET, "a", sealed.clone()), Some((b"log".to_vec(), 7)));
        assert_eq!(open(SECRET, "b", sealed.clone()), None);
        assert_eq!(open(b"another", "a", sealed.clone()), None);
        assert_eq!(open(SECRET, "a", sealed.get(..5).expect("cut").to_vec()), None);
        assert_ne!(seal(SECRET, "a", &left), Some(sealed), "a nonce of its own");
    }
}
