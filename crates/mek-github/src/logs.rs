//! Logs in object storage (docs/hosting.md, "Logs"): the part of a job's log that its check shows, and a box run's output.
//! Postgres has their keys.
//!
//! They are in the fetch cache's bucket, each under `logs/<seconds>/`, the time it was written. No object is read once it is
//! [`LOG_LIFE`] old, whether or not the bucket's lifecycle rule has deleted it yet, and mek deletes none itself.
//!
//! What gets here is masked already. Whoever reads a log has found its key in the row of a job or a run that they may see:
//! a key or a signed URL never leaves mek, and a machine's URLs are of other objects.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use mek_client::s3::Bucket;
use mek_core::cache::BoxFut;
use mek_core::clock::{SharedClock, lock};
use mek_core::idgen::{IdGen, Random};
use mek_core::retry::{Executor, Policy, Verdict};
use mek_git::remote::Transport;
use mek_runs::{
    Answer, Boot, Call, Commit, Contradicted, Dated, Disagreements, Ending, Error, Found, Held, Job, JobId, LOG_LIFE, Listed, LocalAnswer,
    LocalId, Log, MAX_ATTEMPTS, NewRun, Opened, Outcome, Run, RunId, RunOf, Seen, Store, Timing, Trace, with_log,
};

/// What every log's key starts with: the bucket's lifecycle rule names it.
pub const PREFIX: &str = "logs/";

/// How long a signed URL lives.
const EXPIRY: Duration = Duration::from_mins(15);

/// How long a job's answer or its check waits for a log on its way to or from the bucket.
const JOB_LOG: Duration = Duration::from_secs(2);

/// The longest log: what a machine sends, with room to spare.
const MAX_LOG: usize = 16 << 20;

/// How many jobs' logs are kept in memory: a run's verdict shows the logs its own jobs just wrote.
const SEEN: usize = 100;

/// The logs' part of the bucket.
pub struct Logs {
    bucket: Bucket,
    transport: Arc<dyn Transport>,
    clock: SharedClock,
    ids: Random,
}

impl Logs {
    #[must_use]
    pub fn new(bucket: Bucket, transport: Arc<dyn Transport>, clock: SharedClock) -> Logs {
        Logs { bucket, transport, clock, ids: Random::default() }
    }

    /// The logs in `bucket`, over HTTPS.
    ///
    /// # Errors
    /// If TLS can't be set up.
    pub fn over_https(bucket: Bucket, clock: SharedClock) -> Result<Logs, mek_client::Error> {
        let options = mek_client::ClientOptions { max_body: Some(MAX_LOG), http1_only: true, ..mek_client::ClientOptions::default() };
        Ok(Logs::new(bucket, Arc::new(mek_client::HttpClient::new(options)?), clock))
    }

    /// Stores `log`, of `of` (`job/7`), and gives its key. It tries again until `within` is over.
    ///
    /// # Errors
    /// Why it isn't stored, for mek's own log.
    pub async fn put(&self, of: &str, log: Bytes, within: Duration) -> Result<String, String> {
        let key = format!("{PREFIX}{}/{of}/{}", self.clock.unix().as_secs(), self.ids.next_id());
        match self.send("PUT", &key, Some(log), within).await? {
            (200..=299, _) => Ok(key),
            (status, _) => Err(format!("status {status}")),
        }
    }

    /// The log at `key`; `None` when its time is over, or it is gone. It tries again until `within` is over.
    ///
    /// # Errors
    /// Why it can't be read now, for mek's own log.
    pub async fn get(&self, key: &str, within: Duration) -> Result<Option<Bytes>, String> {
        if self.over(key)? {
            return Ok(None);
        }
        match self.send("GET", key, None, within).await? {
            (200, log) => Ok(Some(log)),
            (404, _) => Ok(None),
            (status, _) => Err(format!("status {status}")),
        }
    }

    /// Whether the time of the log at `key` is over, by the key itself.
    fn over(&self, key: &str) -> Result<bool, String> {
        let written = key.strip_prefix(PREFIX).and_then(|rest| rest.split_once('/')).and_then(|(at, _)| at.parse().ok());
        let written = written.ok_or("not a log's key")?;
        Ok(self.clock.unix().saturating_sub(Duration::from_secs(written)) >= LOG_LIFE)
    }

    async fn send(&self, method: &'static str, key: &str, body: Option<Bytes>, within: Duration) -> Result<(u16, Bytes), String> {
        let policy = Policy { max_attempts: u32::MAX, max_delay: Duration::from_secs(1), ..Policy::default() };
        let again = Executor::new(policy, mek_client::TokioSleeper);
        let last = Mutex::new("no answer".to_owned());
        let sent = again.run(
            |_| async {
                let url = self.bucket.presign(method, key, self.clock.unix(), EXPIRY);
                match self.transport.send(method, &url, body.clone()).await {
                    Ok((status @ (429 | 500..), _)) => Err(format!("status {status}")),
                    answer => answer,
                }
            },
            |why: &String| {
                lock(&last).clone_from(why);
                Verdict::Retry
            },
        );
        tokio::time::timeout(within, sent).await.unwrap_or_else(|_| Err(format!("{} for {within:?}", lock(&last))))
    }
}

/// A run store whose jobs' logs are in object storage. A log that doesn't get there stays in the store itself.
pub struct LoggedRuns {
    store: Arc<dyn Store>,
    texts: Arc<Texts>,
}

/// Logs by their keys, the last ones also in memory.
struct Texts {
    logs: Arc<Logs>,
    seen: Mutex<VecDeque<(String, String)>>,
}

impl Texts {
    fn remember(&self, key: &str, text: &str) {
        let mut seen = lock(&self.seen);
        seen.retain(|(known, _)| known != key);
        seen.truncate(SEEN.saturating_sub(1));
        seen.push_front((key.to_owned(), text.to_owned()));
    }

    async fn read(&self, key: &str) -> Log {
        let seen = lock(&self.seen).iter().find(|(known, _)| known == key).map(|(_, text)| text.clone());
        if let (Some(text), Ok(false)) = (seen, self.logs.over(key)) {
            return Log::Text(text);
        }
        match self.logs.get(key, JOB_LOG).await {
            Ok(Some(text)) => {
                let text = String::from_utf8_lossy(&text).into_owned();
                self.remember(key, &text);
                Log::Text(text)
            }
            Ok(None) => Log::Expired,
            Err(error) => {
                tracing::warn!(key, error, "a job's log can't be read");
                Log::Unread
            }
        }
    }
}

impl LoggedRuns {
    #[must_use]
    pub fn new(store: Arc<dyn Store>, logs: Arc<Logs>) -> LoggedRuns {
        LoggedRuns { store, texts: Arc::new(Texts { logs, seen: Mutex::default() }) }
    }

    /// `answer` of job `job` with its log in object storage; `None` when it stays as it is.
    async fn put(&self, job: JobId, attempt: i16, answer: &Answer) -> Option<Answer> {
        let Some(Log::Text(text)) = &answer.log else { return None };
        // The store only counts this one.
        if answer.outcome == Outcome::NoAnswer && attempt < MAX_ATTEMPTS {
            return None;
        }
        match self.texts.logs.put(&format!("job/{job}"), Bytes::from(text.clone()), JOB_LOG).await {
            Ok(key) => {
                self.texts.remember(&key, text);
                Some(Answer { log: Some(Log::Key(key)), ..answer.clone() })
            }
            Err(error) => {
                tracing::warn!(job, error, "a job's log isn't in object storage: the run store keeps it");
                None
            }
        }
    }
}

impl Store for LoggedRuns {
    fn boot(&self) -> BoxFut<'_, Result<Boot, Error>> {
        self.store.boot()
    }

    fn open<'a>(&'a self, boot: Boot, run: &'a NewRun) -> BoxFut<'a, Result<Opened, Error>> {
        self.store.open(boot, run)
    }

    fn take_over(&self, boot: Boot) -> BoxFut<'_, Result<Found, Error>> {
        self.store.take_over(boot)
    }

    fn call<'a>(&'a self, held: Held, call: &'a Call) -> BoxFut<'a, Result<Job, Error>> {
        Box::pin(async move {
            let job = self.store.call(held, call).await?;
            // An earlier job's log, which the verdict shows at the run's end: read by then, and nothing waits for it here.
            if let Some(Log::Key(key)) = job.answer.as_ref().and_then(|answer| answer.log.clone()) {
                let texts = self.texts.clone();
                tokio::spawn(async move { drop(texts.read(&key).await) });
            }
            Ok(job)
        })
    }

    fn report_local<'a>(&'a self, answer: &'a LocalAnswer) -> BoxFut<'a, Result<LocalId, Error>> {
        self.store.report_local(answer)
    }

    fn finish<'a>(&'a self, held: Held, job: JobId, attempt: i16, answer: &'a Answer) -> BoxFut<'a, Result<Job, Error>> {
        Box::pin(async move {
            let stored = self.put(job, attempt, answer).await;
            self.store.finish(held, job, attempt, stored.as_ref().unwrap_or(answer)).await
        })
    }

    fn note_started<'a>(&'a self, held: Held, job: JobId, attempt: i16, note: &'a str) -> BoxFut<'a, Result<String, Error>> {
        self.store.note_started(held, job, attempt, note)
    }

    fn started(&self, job: JobId, attempt: i16) -> BoxFut<'_, Result<Option<String>, Error>> {
        self.store.started(job, attempt)
    }

    fn end<'a>(&'a self, held: Held, ending: Ending, summary: &'a str) -> BoxFut<'a, Result<Run, Error>> {
        self.store.end(held, ending, summary)
    }

    fn end_others<'a>(
        &'a self,
        boot: Boot,
        name: &'a str,
        scope: mek_runs::Scope,
        current: Option<&'a Commit>,
        why: &'a str,
    ) -> BoxFut<'a, Result<Vec<RunId>, Error>> {
        self.store.end_others(boot, name, scope, current, why)
    }

    fn take_back(&self, job: JobId) -> BoxFut<'_, Result<Vec<RunId>, Error>> {
        self.store.take_back(job)
    }

    fn contradict(&self, job: JobId) -> BoxFut<'_, Result<Contradicted, Error>> {
        self.store.contradict(job)
    }

    fn disagreements(&self) -> BoxFut<'_, Result<Vec<Disagreements>, Error>> {
        self.store.disagreements()
    }

    fn revoke_signers<'a>(&'a self, keep: &'a [[u8; 32]]) -> BoxFut<'a, Result<Vec<RunId>, Error>> {
        self.store.revoke_signers(keep)
    }

    /// With the jobs' logs: the verdict is made from this.
    fn look(&self, run: RunId) -> BoxFut<'_, Result<Option<Seen>, Error>> {
        Box::pin(async move {
            let Some((run, jobs)) = self.store.look(run).await? else { return Ok(None) };
            let jobs = futures_util::future::join_all(jobs.into_iter().map(|job| with_log(self, job))).await;
            Ok(Some((run, jobs)))
        })
    }

    fn runs_of<'a>(&'a self, jobs: &'a [JobId]) -> BoxFut<'a, Result<std::collections::BTreeMap<JobId, RunOf>, Error>> {
        self.store.runs_of(jobs)
    }

    fn record_timing(&self, run: RunId, timing: Timing) -> BoxFut<'_, Result<bool, Error>> {
        self.store.record_timing(run, timing)
    }

    fn record_trace<'a>(&'a self, run: RunId, trace: &'a Trace) -> BoxFut<'a, Result<i32, Error>> {
        self.store.record_trace(run, trace)
    }

    fn traces(&self, run: RunId) -> BoxFut<'_, Result<Vec<Trace>, Error>> {
        self.store.traces(run)
    }

    fn at_head<'a>(&'a self, name: &'a str, head: &'a Commit) -> BoxFut<'a, Result<Vec<Listed>, Error>> {
        self.store.at_head(name, head)
    }

    fn recent<'a>(&'a self, name: Option<&'a str>) -> BoxFut<'a, Result<Vec<Listed>, Error>> {
        self.store.recent(name)
    }

    fn repositories(&self) -> BoxFut<'_, Result<Vec<Dated>, Error>> {
        self.store.repositories()
    }

    fn history<'a>(&'a self, name: Option<&'a str>, before: Option<RunId>, limit: usize) -> BoxFut<'a, Result<Vec<Dated>, Error>> {
        self.store.history(name, before, limit)
    }

    fn one(&self, run: RunId) -> BoxFut<'_, Result<Option<Listed>, Error>> {
        self.store.one(run)
    }

    fn read_log<'a>(&'a self, key: &'a str) -> BoxFut<'a, Log> {
        Box::pin(self.texts.read(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_core::clock::Fake;
    use mek_git::fake::{FakeS3, Fault};
    use mek_runs::{MemStore, Repository, Scope};
    use serde_json::json;

    struct World {
        clock: Arc<Fake>,
        s3: Arc<FakeS3>,
        store: Arc<MemStore>,
    }

    impl World {
        fn new() -> World {
            let clock = Arc::new(Fake::at_unix(1_798_761_600));
            World { s3: Arc::new(FakeS3::new(clock.clone())), store: Arc::new(MemStore::with_clock(clock.clone())), clock }
        }

        /// A mek's store, with nothing in its memory yet.
        fn runs(&self) -> LoggedRuns {
            let logs = Logs::new(self.s3.bucket(), self.s3.clone(), self.clock.clone());
            LoggedRuns::new(self.store.clone(), Arc::new(logs))
        }
    }

    fn files(n: u8) -> NewRun {
        NewRun {
            repository: Repository { id: 1, name: "o/r".to_owned() },
            scope: Scope::Pull(1),
            files: Commit::new(&format!("{n:02x}").repeat(20)).expect("a commit"),
            head: None,
            round: 1,
        }
    }

    /// Runs one job that passes with `log`, and gives its run.
    async fn ran(runs: &LoggedRuns, log: &str) -> RunId {
        let boot = runs.boot().await.expect("boot");
        let Opened::New(held) = runs.open(boot, &files(1)).await.expect("open") else { panic!("a new run") };
        let inputs = mek_runs::Inputs::new("test", &json!([]), [], []);
        let job = runs.call(held, &Call::new("test", json!([]), true, Some(inputs)).expect("a call")).await.expect("call");
        let answer = Answer::new(Outcome::Passed, json!({"title": "Passed"}), "ok").expect("an answer").with_log(log);
        runs.finish(held, job.id, 1, &answer).await.expect("finish");
        held.run()
    }

    async fn log_of(runs: &LoggedRuns, run: RunId) -> Option<Log> {
        runs.look(run).await.expect("look").expect("the run").1.remove(0).answer.expect("an answer").log
    }

    #[tokio::test(start_paused = true)]
    async fn a_jobs_log_is_in_the_bucket_and_the_store_has_its_key() {
        let world = World::new();
        let run = ran(&world.runs(), "the log").await;
        let keys = world.s3.keys();
        assert!(matches!(&keys[..], [key] if key.starts_with("logs/1798761600/job/1/")), "{keys:?}");
        assert_eq!(world.s3.get(&keys[0]).as_deref(), Some(&b"the log"[..]));
        let stored = world.store.one(run).await.expect("one").expect("the run").jobs.remove(0).0.answer.expect("an answer");
        assert_eq!((stored.summary.as_str(), stored.log), ("ok", Some(Log::Key(keys[0].clone()))));
        // The next mek reads it, and a listing reads none.
        let next = world.runs();
        assert!(matches!(
            next.recent(None).await.expect("runs")[0].jobs[0].0.answer.as_ref().and_then(|a| a.log.as_ref()),
            Some(Log::Key(_))
        ));
        assert!(!world.s3.requests().iter().any(|(method, _)| *method == "GET"));
        assert_eq!(log_of(&next, run).await, Some(Log::Text("the log".to_owned())));
    }

    #[tokio::test(start_paused = true)]
    async fn a_log_is_gone_after_7_days_also_while_the_bucket_has_it() {
        let world = World::new();
        let wrote = world.runs();
        let run = ran(&wrote, "the log").await;
        world.clock.advance(LOG_LIFE.saturating_sub(Duration::from_secs(1)));
        for runs in [&wrote, &world.runs()] {
            assert_eq!(log_of(runs, run).await, Some(Log::Text("the log".to_owned())));
        }
        world.clock.advance(Duration::from_secs(1));
        for runs in [&wrote, &world.runs()] {
            assert_eq!(log_of(runs, run).await, Some(Log::Expired), "nor from memory");
        }
        assert_eq!(world.s3.keys().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_log_the_bucket_has_dropped_is_gone_and_one_it_cannot_give_is_unread() {
        let world = World::new();
        let run = ran(&world.runs(), "the log").await;
        world.s3.fail("GET", Fault::Status(503), 4);
        assert_eq!(log_of(&world.runs(), run).await, Some(Log::Text("the log".to_owned())), "it tries for as long as it may");
        world.s3.fail("GET", Fault::Status(503), 100);
        assert_eq!(log_of(&world.runs(), run).await, Some(Log::Unread));
        let world = World::new();
        let run = ran(&world.runs(), "the log").await;
        world.s3.set(&world.s3.keys()[0], None);
        assert_eq!(log_of(&world.runs(), run).await, Some(Log::Expired));
    }

    #[tokio::test(start_paused = true)]
    async fn the_store_keeps_a_log_that_the_bucket_does_not_take() {
        let world = World::new();
        world.s3.fail("PUT", Fault::Cut, 100);
        let run = ran(&world.runs(), "the log").await;
        assert_eq!(world.s3.keys(), Vec::<String>::new());
        assert_eq!(log_of(&world.runs(), run).await, Some(Log::Text("the log".to_owned())));
        world.clock.advance(LOG_LIFE);
        assert_eq!(log_of(&world.runs(), run).await, Some(Log::Expired));
    }

    #[tokio::test]
    async fn only_a_logs_key_is_read() {
        let world = World::new();
        world.s3.set("fetch/o/r/main/k.manifest", Some(Bytes::from_static(b"x")));
        let logs = Logs::new(world.s3.bucket(), world.s3.clone(), world.clock.clone());
        for key in ["fetch/o/r/main/k.manifest", "logs/x/job/1/a", "logs/1", ""] {
            assert!(logs.get(key, JOB_LOG).await.is_err(), "{key}");
        }
        assert_eq!(world.s3.requests(), []);
    }
}
