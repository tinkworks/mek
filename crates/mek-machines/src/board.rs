//! Jobs waiting for a machine or running on one: what mek's `/machine/jobs/*` routes serve (`mek-server`'s
//! `machine_jobs`) and what a [`Dispatcher`](crate::dispatch::Dispatcher) posts and waits on.
//!
//! The board is in memory. A mek that stops [closes](Board::close) it and hands the logs of the jobs that go on to the
//! next one ([`handover`](crate::handover)), which posts each job again under the same id when its run asks for it. One
//! that crashes loses the logs so far.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mek_core::clock::lock;
use tokio::sync::watch;

use crate::job::{self, MAX_LOG, Report, Spec};
use crate::muztazh::{Answer, Muztazh};

/// Jobs waiting for a machine or running on one.
pub struct Board {
    secret: Vec<u8>,
    jobs: Mutex<HashMap<String, Entry>>,
    /// Which job each reused machine was started for, by machine id ([`Board::seat`]).
    seats: Mutex<HashMap<String, String>>,
    /// The reused machines this mek started for no job ([`Board::spare`]).
    spares: Mutex<std::collections::HashSet<String>>,
    /// The logs an earlier mek handed over, by job, until the job is posted here ([`Board::keep_log`]).
    kept: Mutex<HashMap<String, Vec<u8>>>,
    /// The logs of checks' jobs the mek before handed over, by job, until the job is posted here
    /// ([`handover`](crate::handover)). Locked after `jobs`.
    handed: Mutex<HashMap<String, Left>>,
    /// Set by [`Board::close`], while it holds `jobs`.
    closed: AtomicBool,
    /// Told whenever a job's log grows or its report comes, for a reader that follows a log (a box run, #279).
    changed: tokio::sync::Notify,
    /// Gives the tokens that jobs fetch their crates with.
    muztazh: Option<std::sync::Arc<Muztazh>>,
}

/// A job's token for muztazh. It is never in the job's [`Spec`].
enum Crates {
    NotAsked,
    Coming(tokio::task::JoinHandle<Answer>),
    /// Or not needed, or the job was already on its machine when posted ([`Board::post_again`]).
    Given,
}

/// The function of a box run's job.
const BOX: &str = "box";

/// What a mek had of a job's log as it stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Left {
    pub(crate) log: Vec<u8>,
    /// As an entry's: once a byte of a log is dropped, all after it are, or a check could show half a line for a whole one.
    pub(crate) dropped: usize,
    /// When it was handed over first, in Unix milliseconds; `None` for now.
    pub(crate) kept_ms: Option<i64>,
}

struct Entry {
    spec: Spec,
    log: Vec<u8>,
    dropped: usize,
    /// What comes next may begin in the middle of a line whose start no mek has any more: it is left out to the line's end.
    amid: bool,
    report: watch::Sender<Option<Report>>,
    unwanted: watch::Sender<bool>,
    crates: Crates,
}

impl std::fmt::Debug for Board {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Board").field("jobs", &lock(&self.jobs).len()).finish_non_exhaustive()
    }
}

/// A posted job: its token for the machine, and its report when it comes.
pub struct Posted {
    /// The token to start the machine with, as `MEK_JOB_TOKEN`.
    pub token: String,
    report: watch::Receiver<Option<Report>>,
    unwanted: watch::Receiver<bool>,
}

impl Posted {
    /// Whether the report has come.
    pub(crate) fn reported(&self) -> bool {
        self.report.borrow().is_some()
    }

    /// [`Posted::report`], or `None` as soon as nobody wants it ([`Board::unwant`]). A report that came counts all the same.
    pub(crate) async fn wanted_report(self, id: &str, limit: Duration) -> Option<Report> {
        let mut unwanted = self.unwanted();
        tokio::select! {
            biased;
            report = self.report(limit) => report,
            Ok(_) = unwanted.wait_for(|unwanted| *unwanted) => {
                tracing::info!(booking = id, "a job's run has ended: its machine is stopped");
                None
            }
        }
    }

    /// Turns true once nobody wants the job ([`Board::unwant`]).
    pub(crate) fn unwanted(&self) -> watch::Receiver<bool> {
        self.unwanted.clone()
    }

    /// The report, or `None` when `limit` passes first or the job is forgotten.
    pub async fn report(mut self, limit: Duration) -> Option<Report> {
        let wait = self.report.wait_for(Option::is_some);
        match tokio::time::timeout(limit, wait).await {
            Ok(Ok(r)) => r.clone(),
            _ => None,
        }
    }
}

impl Board {
    /// A board whose tokens are HMACs under `secret`.
    pub fn new(secret: Vec<u8>) -> Self {
        Board {
            secret,
            jobs: Mutex::default(),
            seats: Mutex::default(),
            spares: Mutex::default(),
            kept: Mutex::default(),
            handed: Mutex::default(),
            closed: AtomicBool::new(false),
            changed: tokio::sync::Notify::new(),
            muztazh: None,
        }
    }

    /// Asks `muztazh` for the tokens of the jobs whose crates come through it.
    #[must_use]
    pub fn with_muztazh(mut self, muztazh: Muztazh) -> Self {
        self.muztazh = Some(std::sync::Arc::new(muztazh));
        self
    }

    /// Asks for job `id`'s token while its machine starts, if its crates come through muztazh.
    pub(crate) fn ask_ahead(&self, id: &str) {
        if let Some(e) = lock(&self.jobs).get_mut(id)
            && matches!(e.crates, Crates::NotAsked)
            && let Some(coming) = self.asking(&e.spec)
        {
            e.crates = Crates::Coming(coming);
        }
    }

    fn asking(&self, spec: &Spec) -> Option<tokio::task::JoinHandle<Answer>> {
        let (muztazh, crates) = (self.muztazh.clone()?, spec.fetch.muztazh.clone()?);
        Some(tokio::spawn(async move { muztazh.ask(&crates.repository).await }))
    }

    /// Job `id`'s token for muztazh, or why it has none, for its machine. Given once: what runs on the machine after the
    /// fetch gets none, whatever it learned. `None` then, for a job whose crates don't come through muztazh, and when asking
    /// broke off.
    pub async fn crates_answer(&self, id: &str) -> Option<Answer> {
        let coming = {
            let mut jobs = lock(&self.jobs);
            let e = jobs.get_mut(id)?;
            match std::mem::replace(&mut e.crates, Crates::Given) {
                Crates::Given => None,
                Crates::Coming(coming) => Some(coming),
                Crates::NotAsked => self.asking(&e.spec),
            }
        }?;
        coming.await.inspect_err(|error| tracing::error!(id, %error, "asking muztazh for a job's token broke off")).ok()
    }

    /// Job `id` needs no token for muztazh: from now on [`Board::crates_answer`] has none for it.
    pub fn no_crates_answer(&self, id: &str) {
        if let Some(e) = lock(&self.jobs).get_mut(id)
            && let Crates::Coming(coming) = std::mem::replace(&mut e.crates, Crates::Given)
        {
            coming.abort();
        }
    }

    /// Posts `spec` for a machine to take, replacing a job with the same id.
    pub fn post(&self, spec: Spec) -> Posted {
        self.posted(spec, false)
    }

    /// [`Board::post`], for a job that may be on its machine already. When the mek before handed over nothing of its log, as
    /// one that crashed doesn't, the log here begins with the next whole line. Unless the machine first asks for the spec
    /// here ([`Board::ask`]), as it does before it logs anything: then it is the whole log.
    ///
    /// It gets no token for muztazh: it was already on its machine when posted.
    pub(crate) fn post_again(&self, spec: Spec) -> Posted {
        self.posted(spec, true)
    }

    fn posted(&self, spec: Spec, again: bool) -> Posted {
        let token = job::token(&self.secret, &spec.id);
        let (tx, rx) = watch::channel(None);
        let (unwanted, is_unwanted) = watch::channel(false);
        let kept = self.take_kept(&spec.id);
        let mut jobs = lock(&self.jobs);
        let handed = lock(&self.handed).remove(&spec.id);
        let amid = again && kept.is_none() && handed.is_none();
        let (log, dropped) = match (kept, handed) {
            (Some(log), _) => (log, 0),
            (None, Some(left)) => (left.log, left.dropped),
            (None, None) => (Vec::new(), 0),
        };
        let crates = if again { Crates::Given } else { Crates::NotAsked };
        jobs.insert(spec.id.clone(), Entry { spec, log, dropped, amid, report: tx, unwanted, crates });
        drop(jobs);
        Posted { token, report: rx, unwanted: is_unwanted }
    }

    /// Keeps `log`, what an earlier mek had of job `id`'s, for when the job is posted here: what its machine sends next
    /// goes after it.
    pub fn keep_log(&self, id: &str, log: Vec<u8>) {
        lock(&self.kept).insert(id.to_owned(), log);
    }

    /// Takes back what [`Board::keep_log`] kept for job `id`, if the job wasn't posted since.
    pub fn take_kept(&self, id: &str) -> Option<Vec<u8>> {
        lock(&self.kept).remove(id)
    }

    /// Job `id`'s log so far, whether the job is posted here or only its log is kept.
    pub fn log_so_far(&self, id: &str) -> Option<Vec<u8>> {
        let posted = self.log(id).map(|(log, _)| log);
        posted.or_else(|| lock(&self.kept).get(id).cloned())
    }

    /// Whether `presented` is job `id`'s token and the job is here. The token is checked first, in constant
    /// time; an unknown job and a wrong token answer alike.
    pub fn known(&self, id: &str, presented: &str) -> bool {
        job::verify(&self.secret, id, presented) && {
            let jobs = lock(&self.jobs);
            !self.is_closed() && jobs.contains_key(id)
        }
    }

    /// Job `id`'s spec.
    pub fn spec(&self, id: &str) -> Option<Spec> {
        lock(&self.jobs).get(id).map(|e| e.spec.clone())
    }

    /// Job `id`'s spec, for its machine, which asks before it logs anything.
    pub fn ask(&self, id: &str) -> Option<Spec> {
        let mut jobs = lock(&self.jobs);
        let e = jobs.get_mut(id)?;
        e.amid = false;
        Some(e.spec.clone())
    }

    /// Adds `piece` to job `id`'s log, dropping what is past [`MAX_LOG`] and the rest of a line whose start an earlier
    /// mek lost; `false` for an unknown job.
    pub fn append(&self, id: &str, piece: &[u8]) -> bool {
        let mut jobs = lock(&self.jobs);
        let Some(e) = jobs.get_mut(id).filter(|_| !self.is_closed()) else { return false };
        let mut piece = piece;
        if e.amid {
            let end = piece.iter().position(|b| *b == b'\n');
            e.amid = end.is_none();
            piece = end.and_then(|end| piece.get(end.saturating_add(1)..)).unwrap_or_default();
        }
        let room = if e.dropped > 0 { 0 } else { MAX_LOG.saturating_sub(e.log.len()) };
        let take = room.min(piece.len());
        e.log.extend_from_slice(&piece[..take]);
        e.dropped = e.dropped.saturating_add(piece.len().saturating_sub(take));
        drop(jobs);
        self.changed.notify_waiters();
        true
    }

    /// Takes nothing from a machine any more, as this mek stops: from now on each job's routes answer as for an unknown
    /// job, so its machine keeps what it has and sends it to the next mek. A report that came before counts here.
    pub fn close(&self) {
        let _jobs = lock(&self.jobs);
        self.closed.store(true, Ordering::Relaxed);
    }

    /// The jobs whose logs the next mek needs, with each log's length, the shortest first: those here without a report,
    /// and those an earlier mek handed over whose run hasn't asked for them yet. No box run: it hands over its own. Nor a
    /// job whose run has ended, as no later mek posts it. Nor a
    /// job whose log is still amid a line: without one the next mek leaves out the rest of that line, as this one would.
    pub(crate) fn going_on(&self) -> Vec<(String, usize)> {
        let jobs = lock(&self.jobs);
        let here = jobs.iter().filter(|(_, e)| e.report.borrow().is_none() && !*e.unwanted.borrow() && e.spec.function != BOX && !e.amid);
        let mut all: Vec<(String, usize)> = here.map(|(id, e)| (id.clone(), e.log.len())).collect();
        all.extend(lock(&self.handed).iter().map(|(id, left)| (id.clone(), left.log.len())));
        all.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        all
    }

    /// A copy of what the next mek needs of job `id`, one of [`Board::going_on`].
    pub(crate) fn left_of(&self, id: &str) -> Option<Left> {
        let jobs = lock(&self.jobs);
        let here = jobs.get(id).map(|e| Left { log: e.log.clone(), dropped: e.dropped, kept_ms: None });
        here.or_else(|| lock(&self.handed).get(id).cloned())
    }

    /// Keeps what the mek before had of job `id`'s log, for when the job is posted here.
    pub(crate) fn hand(&self, id: String, left: Left) {
        lock(&self.handed).insert(id, left);
    }

    /// Read with `jobs` held where it has to agree with what [`Board::close`] gave.
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub(crate) fn secret(&self) -> &[u8] {
        &self.secret
    }

    /// What tells a follower that some job's log grew or its report came: make the [`Notify::notified`] future
    /// before looking, so a change between the look and the wait still wakes it.
    ///
    /// [`Notify::notified`]: tokio::sync::Notify::notified
    #[must_use]
    pub fn changes(&self) -> &tokio::sync::Notify {
        &self.changed
    }

    /// Job `id`'s log from byte `from` on, at most `max` bytes, and whether its report has come; `None` for a job
    /// not here.
    pub fn log_from(&self, id: &str, from: usize, max: usize) -> Option<(Vec<u8>, bool)> {
        let jobs = lock(&self.jobs);
        let e = jobs.get(id)?;
        let end = e.log.len().min(from.saturating_add(max));
        let piece = e.log.get(from..end).map_or_default(<[u8]>::to_vec);
        Some((piece, e.report.borrow().is_some()))
    }

    /// Job `id`'s report. The first counts: a second changes nothing. `false` for an unknown job.
    pub fn finish(&self, id: &str, report: Report) -> bool {
        let jobs = lock(&self.jobs);
        let Some(e) = jobs.get(id).filter(|_| !self.is_closed()) else { return false };
        e.report.send_if_modified(|r| {
            if r.is_some() {
                return false;
            }
            *r = Some(report);
            true
        });
        drop(jobs);
        self.changed.notify_waiters();
        true
    }

    /// Job `id`'s log so far, and how many bytes past [`MAX_LOG`] were dropped.
    pub fn log(&self, id: &str) -> Option<(Vec<u8>, usize)> {
        lock(&self.jobs).get(id).map(|e| (e.log.clone(), e.dropped))
    }

    /// Notes that nobody waits for job `id`'s answer any more: its run has ended.
    pub(crate) fn unwant(&self, id: &str) {
        if let Some(e) = lock(&self.jobs).get(id) {
            e.unwanted.send_replace(true);
        }
    }

    /// Forgets job `id`: its machine's later calls are refused, and a machine seated for it is no longer.
    pub fn forget(&self, id: &str) {
        lock(&self.jobs).remove(id);
        lock(&self.seats).retain(|_, job| job != id);
    }

    /// The token reused machine `machine` keeps in its config ([`job::machine_token`]).
    #[must_use]
    pub fn machine_token(&self, machine: &str) -> String {
        job::machine_token(&self.secret, machine)
    }

    /// Notes that machine `machine` is started for job `job`: what it is told when it asks ([`Board::seated`]).
    /// Before the machine starts, so its first question has the answer.
    pub fn seat(&self, machine: &str, job: &str) {
        lock(&self.spares).remove(machine);
        lock(&self.seats).insert(machine.to_owned(), job.to_owned());
    }

    /// Notes that machine `machine` is started for no job, as a spare is to pull a new image, until it is seated. So
    /// that it is told at once, and doesn't wait as a machine does whose job an earlier mek knows.
    pub fn spare(&self, machine: &str) {
        lock(&self.spares).insert(machine.to_owned());
    }

    /// Whether `presented` is the token of a machine started for no job.
    pub fn is_spare(&self, machine: &str, presented: &str) -> bool {
        job::verify_machine(&self.secret, machine, presented) && lock(&self.spares).contains(machine)
    }

    /// The job machine `machine` was last started for here, while that job is.
    pub(crate) fn seat_of(&self, machine: &str) -> Option<String> {
        lock(&self.seats).get(machine).cloned()
    }

    /// Whether job `id` is here: this mek waits for its report.
    pub fn has(&self, id: &str) -> bool {
        lock(&self.jobs).contains_key(id)
    }

    /// The job machine `machine` was started for, when `presented` is its token and that job is here. The
    /// token is checked first, in constant time; a wrong token, a machine with no seat and a seat whose job
    /// is gone all answer `None`.
    pub fn seated(&self, machine: &str, presented: &str) -> Option<job::Seat> {
        if !job::verify_machine(&self.secret, machine, presented) || self.is_closed() {
            return None;
        }
        let id = lock(&self.seats).get(machine).cloned()?;
        let spec = self.ask(&id)?;
        Some(job::Seat { token: job::token(&self.secret, &id), job: id, spec })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::job::Source;

    fn spec(id: &str) -> Spec {
        Spec {
            id: id.to_owned(),
            function: "lint".to_owned(),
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
            network: crate::job::Network::None,
            handoff: None,
            round: 0,
            parts: Vec::new(),
        }
    }

    #[test]
    fn a_seated_machine_learns_its_job_with_its_own_token_only() {
        let board = Board::new(b"a secret of thirty-two characters".to_vec());
        let posted = board.post(spec("job1"));
        let token = board.machine_token("m1");
        assert_eq!(board.seated("m1", &token), None, "no seat yet");
        board.seat("m1", "job1");
        let seat = board.seated("m1", &token).expect("seated");
        assert_eq!((seat.job.as_str(), seat.token.as_str(), seat.spec.id.as_str()), ("job1", posted.token.as_str(), "job1"));
        assert_eq!(board.seated("m1", &board.machine_token("m2")), None, "another machine's token");
        assert_eq!(board.seated("m1", &posted.token), None, "the job's own token isn't the machine's");
        assert!(!board.known("machine:m1", &token) || board.spec("machine:m1").is_none(), "a machine token opens no job");
        board.forget("job1");
        assert_eq!(board.seated("m1", &token), None, "the job is gone, and its seat with it");
    }

    /// The mek before crashed: what the machine sends next can begin anywhere.
    #[test]
    fn a_log_whose_start_is_lost_begins_with_the_next_whole_line() {
        let board = || Board::new(b"a secret of thirty-two characters".to_vec());
        let log = |board: &Board| board.log("job1").map(|(log, _)| String::from_utf8_lossy(&log).into_owned()).expect("posted");
        let adopted = board();
        let _posted = adopted.post_again(spec("job1"));
        for (piece, so_far) in [("half a", ""), (" line\nwhole\n", "whole\n"), ("next", "whole\nnext")] {
            assert!(adopted.append("job1", piece.as_bytes()));
            assert_eq!(log(&adopted), so_far);
        }

        // A machine that asks for its spec here has logged nothing before, as its own or as a reused one.
        let asked = board();
        let _posted = asked.post_again(spec("job1"));
        assert!(asked.ask("job1").is_some() && asked.append("job1", b"first\n"));
        assert_eq!(log(&asked), "first\n");
        let seated = board();
        let _posted = seated.post_again(spec("job1"));
        seated.seat("m1", "job1");
        assert!(seated.seated("m1", &seated.machine_token("m1")).is_some() && seated.append("job1", b"first\n"));
        assert_eq!(log(&seated), "first\n");

        // With what the mek before had, also when that was nothing yet, the log goes on where it was.
        for before in ["before, ", ""] {
            let handed = board();
            handed.hand("job1".to_owned(), Left { log: before.into(), dropped: 0, kept_ms: None });
            let _posted = handed.post_again(spec("job1"));
            assert!(handed.append("job1", b"after\n"));
            assert_eq!(log(&handed), format!("{before}after\n"));
        }
    }

    #[tokio::test]
    async fn a_follower_reads_the_log_from_where_it_was_and_is_woken_by_more() {
        let board = std::sync::Arc::new(Board::new(b"a secret of thirty-two characters".to_vec()));
        let _posted = board.post(spec("job1"));
        assert_eq!(board.log_from("job1", 0, 10), Some((Vec::new(), false)));
        let woken = board.changes().notified();
        assert!(board.append("job1", b"hello "));
        woken.await;
        assert!(board.append("job1", b"world"));
        assert_eq!(board.log_from("job1", 6, 3), Some((b"wor".to_vec(), false)));
        assert_eq!(board.log_from("job1", 99, 3), Some((Vec::new(), false)), "past the end is nothing yet");
        let woken = board.changes().notified();
        assert!(board.finish(
            "job1",
            Report {
                ending: crate::job::Ending::Passed,
                exit: Some(0),
                summary: String::new(),
                phases: crate::job::Phases::default(),
                parts: None,
                output_base: None,
                compared: true,
            }
        ));
        woken.await;
        assert_eq!(board.log_from("job1", 11, 3), Some((Vec::new(), true)), "the report has come");
        assert_eq!(board.log_from("nope", 0, 3), None);
    }
}
