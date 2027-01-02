//! Postgres [`Store`]. Whoever writes to a run locks its row first, which is also where it learns that
//! another mek has it.

use crate::{
    Answer, Below, Boot, CHECK_ROUNDS, Call, Commit, Contradicted, Dated, Disagreements, Ending, Error, Found, Held, Inputs, Job, JobId,
    Listed, LocalAnswer, LocalId, Log, MAX_AT_HEAD, MAX_ATTEMPTS, MAX_JOBS, MAX_RECENT, MAX_REPOSITORIES, NO_NAME, NewRun, Opened, Outcome,
    Repository, Run, RunId, RunOf, Scope, Seen, Store, Times, Timing, Trace, cant_contradict, check_note, is_advisory, no_such_job,
    no_such_run, nothing_to_take_back, shown, stored_trace, verdict,
};
use mek_core::cache::BoxFut;
use mek_db::pg::tokio_postgres::types::ToSql;
use mek_db::pg::tokio_postgres::{Row, Transaction};
use mek_db::pg::{Pool, PooledClient};

pub struct PgStore {
    pool: Pool,
}

const RUN: &str = "r.id, r.epoch, r.repository, r.name, r.scope, r.files, r.head, r.round, r.outcome, r.summary, r.timing";
const JOB: &str = "j.id, j.function, j.arguments, j.machine, j.inputs, j.attempt, j.outcome, j.value, j.summary, j.answer_from, j.local_from, j.taken_back_at IS NOT NULL AS taken_back, \
     CASE WHEN j.log_at <= now() - interval '7 days' AND j.log IS NOT NULL THEN '' ELSE j.log END AS log, j.log_key";

/// Empties the logs that [`LOG_LIFE`] is over for, a few at a time and none that another mek is at. An empty one says that
/// there was a log.
const FORGET_LOGS: &str = "UPDATE mek_run_job SET log = '' WHERE id IN (SELECT id FROM mek_run_job
     WHERE log <> '' AND log_at <= now() - interval '7 days' ORDER BY log_at LIMIT 100 FOR UPDATE SKIP LOCKED)";

/// When a run or a job began and ended, as `started_ms` and `ended_ms`, for the table `t`.
fn times_of(t: &str) -> String {
    format!(
        "floor(extract(epoch FROM {t}.created_at) * 1000)::bigint AS started_ms, floor(extract(epoch FROM {t}.ended_at) * 1000)::bigint AS ended_ms"
    )
}

fn times(row: &Row) -> Times {
    Times { started_ms: row.get("started_ms"), ended_ms: row.get("ended_ms") }
}

fn err(e: impl std::fmt::Display) -> Error {
    Error::Store(e.to_string())
}

/// A value that this version of mek doesn't know: a newer one wrote it before a rollback.
fn unknown(what: &str, value: &str) -> Error {
    Error::Store(format!("this mek doesn't know the {what} {value:?}"))
}

fn outcome(row: &Row) -> Result<Option<Outcome>, Error> {
    let Some(text) = row.get::<_, Option<&str>>("outcome") else { return Ok(None) };
    let known = Outcome::ALL.iter().find(|o| o.as_str() == text);
    known.copied().map(Some).ok_or_else(|| unknown("outcome", text))
}

fn run(row: &Row) -> Result<Run, Error> {
    let commit = |id: &str| Commit::new(id).ok_or_else(|| unknown("commit", id));
    let scope: &str = row.get("scope");
    let about = NewRun {
        repository: Repository { id: u64::try_from(row.get::<_, i64>("repository")).map_err(err)?, name: row.get("name") },
        scope: Scope::parse(scope).ok_or_else(|| unknown("scope", scope))?,
        files: commit(row.get("files"))?,
        head: row.get::<_, Option<&str>>("head").map(commit).transpose()?,
        round: row.get("round"),
    };
    Ok(Run { id: row.get("id"), about, outcome: outcome(row)?, summary: row.get("summary"), timing: timing(row) })
}

/// The run's timing, as JSON, when the worker recorded one.
fn timing(row: &Row) -> Option<Timing> {
    let value: Option<serde_json::Value> = row.get("timing");
    value.and_then(|value| serde_json::from_value(value).ok())
}

/// Where the job's log is.
fn log(row: &Row) -> Option<Log> {
    match (row.get::<_, Option<String>>("log_key"), row.get::<_, Option<String>>("log")) {
        (Some(key), _) => Some(Log::Key(key)),
        (None, Some(text)) if text.is_empty() => Some(Log::Expired),
        (None, text) => text.map(Log::Text),
    }
}

fn job(row: &Row) -> Result<Job, Error> {
    let inputs = row.get::<_, Option<&[u8]>>("inputs").map(|d| d.try_into().map(Inputs).map_err(err)).transpose()?;
    let answer = outcome(row)?.map(|outcome| Answer {
        outcome,
        value: row.get::<_, Option<_>>("value").unwrap_or_default(),
        summary: row.get::<_, Option<_>>("summary").unwrap_or_default(),
        log: log(row),
    });
    Ok(Job {
        id: row.get("id"),
        function: row.get("function"),
        arguments: row.get("arguments"),
        machine: row.get("machine"),
        inputs,
        attempt: row.get("attempt"),
        answer,
        answer_from: row.get("answer_from"),
        local_from: row.get("local_from"),
        taken_back: row.get("taken_back"),
    })
}

/// Locks the run until the transaction ends, if `held` still has it and it is open.
async fn lock(tx: &Transaction<'_>, held: Held) -> Result<(), Error> {
    let mine = "SELECT ended_at IS NOT NULL FROM mek_run WHERE id = $1 AND epoch = $2 FOR UPDATE";
    let row = tx.query_opt(mine, &[&held.run, &held.epoch]).await.map_err(err)?.ok_or(Error::Lost)?;
    if row.get(0) { Err(Error::Ended) } else { Ok(()) }
}

/// The newest answer that a job of the run may use: one that needed no machine, or is main's or its own scope's.
/// It stays locked until the copy is stored, so that nobody can take it back in between and miss the copy.
/// A run of the pull request below in a stack counts too, if it is of that pull request's newest commit ([`Below`]).
async fn earlier(tx: &Transaction<'_>, run: RunId, inputs: &[u8], below: Option<&Below>) -> Result<Option<JobId>, Error> {
    let (scope, head) = (below.map(|b| Scope::Pull(b.number).to_string()), below.map(|b| b.head.as_str()));
    let row = tx
        .query_opt(
            "SELECT j.id FROM mek_run_job j
             JOIN mek_run r ON r.id = j.run_id
             JOIN mek_run mine ON mine.id = $1
             WHERE j.inputs = $2 AND j.outcome = 'passed' AND j.answer_from IS NULL AND j.local_from IS NULL AND j.taken_back_at IS NULL
               AND r.repository = mine.repository
               AND (NOT j.machine OR r.scope = 'main' OR r.scope = mine.scope OR (r.scope = $3 AND r.head = $4))
             ORDER BY j.id DESC LIMIT 1 FOR SHARE OF j",
            &[&run, &inputs, &scope, &head],
        )
        .await
        .map_err(err)?;
    Ok(row.map(|row| row.get(0)))
}

/// The answer that the call's proof run has for it ([`Call::proved_by`]): a group's `group/<n>` takes it from a passed run of
/// `pull/<n>`, the original job's own, with the same inputs (none included). Locked like [`earlier`]'s.
async fn proved(tx: &Transaction<'_>, run: RunId, proof: RunId, call: &Call) -> Result<Option<JobId>, Error> {
    let (key, inputs) = (call.key.as_slice(), call.inputs.as_ref().map(|i| i.0.as_slice()));
    let row = tx
        .query_opt(
            "SELECT j.id FROM mek_run_job j
             JOIN mek_run r ON r.id = j.run_id
             JOIN mek_run mine ON mine.id = $1
             WHERE j.run_id = $2 AND j.call = $3 AND j.inputs IS NOT DISTINCT FROM $4
               AND j.machine AND j.outcome = 'passed' AND j.answer_from IS NULL AND j.local_from IS NULL AND j.taken_back_at IS NULL
               AND r.outcome = 'passed' AND r.repository = mine.repository
               AND mine.scope LIKE 'group/%' AND r.scope = 'pull/' || substr(mine.scope, 7)
             FOR SHARE OF j",
            &[&run, &proof, &key, &inputs],
        )
        .await
        .map_err(err)?;
    Ok(row.map(|row| row.get(0)))
}

/// That a machine's own answer for the inputs of the local answer `d` passed, in its repository.
const CONFIRMED: &str = "EXISTS (
    SELECT 1 FROM mek_run_job j JOIN mek_run r ON r.id = j.run_id
    WHERE j.inputs = d.inputs AND j.outcome = 'passed' AND j.answer_from IS NULL AND j.taken_back_at IS NULL
      AND j.local_from IS NULL AND j.machine AND r.repository = d.repository)";

/// That the local answer `d` was contradicted ([`Store::contradict`]), and is still not [`CONFIRMED`]: where there was such a
/// pass already, nothing is contradicted.
fn stands() -> String {
    format!("d.contradicted_by IS NOT NULL AND NOT {CONFIRMED}")
}

/// The newest local answer that passed and that a job of the run may use: one of its own pull request. Locked like
/// [`earlier`]'s. None of a signer that was wrong about these inputs ([`stands`]).
async fn local(tx: &Transaction<'_>, run: RunId, inputs: &[u8]) -> Result<Option<LocalId>, Error> {
    let row = tx
        .query_opt(
            &format!(
                "SELECT l.id FROM mek_run_local l
                 JOIN mek_run mine ON mine.id = $1
                 WHERE l.inputs = $2 AND l.outcome = 'passed' AND l.taken_back_at IS NULL AND l.pull_signature IS NOT NULL
                   AND l.repository = mine.repository AND l.scope = mine.scope AND mine.scope <> 'main'
                   AND NOT EXISTS (SELECT 1 FROM mek_run_local d
                       WHERE d.repository = l.repository AND d.inputs = l.inputs AND d.signer = l.signer AND {})
                 ORDER BY l.id DESC LIMIT 1 FOR SHARE OF l",
                stands()
            ),
            &[&run, &inputs],
        )
        .await
        .map_err(err)?;
    Ok(row.map(|row| row.get(0)))
}

impl PgStore {
    pub fn new(pool: Pool) -> Self {
        PgStore { pool }
    }

    async fn client(&self) -> Result<PooledClient, Error> {
        mek_db::pg::client(&self.pool).await.map_err(err)
    }

    async fn open_run(&self, boot: Boot, new: &NewRun) -> Result<Opened, Error> {
        new.check()?;
        let c = self.client().await?;
        let (scope, files, head) = (new.scope.to_string(), new.files.as_str(), new.head.as_ref().map(Commit::as_str));
        let repository = new.repository.number()?;
        let same: [&(dyn ToSql + Sync); 4] = [&repository, &scope, &files, &new.round];
        let row = c
            .query_opt(
                "INSERT INTO mek_run (repository, scope, files, round, name, head, epoch) VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (repository, scope, files, round) DO NOTHING RETURNING id",
                &[same[0], same[1], same[2], same[3], &new.repository.name, &head, &boot.0],
            )
            .await
            .map_err(err)?;
        if let Some(row) = row {
            return Ok(Opened::New(Held { run: row.get(0), epoch: boot.0 }));
        }
        let known = "SELECT id, ended_at IS NULL AND epoch = $5 FROM mek_run
                     WHERE repository = $1 AND scope = $2 AND files = $3 AND round = $4";
        let row = c.query_one(known, &[same[0], same[1], same[2], same[3], &boot.0]).await.map_err(err)?;
        let run = row.get(0);
        Ok(if row.get(1) { Opened::Mine(Held { run, epoch: boot.0 }) } else { Opened::Known(run) })
    }

    async fn call_job(&self, held: Held, call: &Call) -> Result<Job, Error> {
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        lock(&tx, held).await?;
        let key = call.key.as_slice();
        let inputs = call.inputs.as_ref().map(|i| i.0.as_slice());
        let others = "SELECT count(*) FROM mek_run_job WHERE run_id = $1 AND called = $2 AND call <> $3";
        let others = tx.query_one(others, &[&held.run, &held.epoch, &key]).await.map_err(err)?;
        if usize::try_from(others.get::<_, i64>(0)).map_err(err)? >= MAX_JOBS {
            return Err(Error::TooManyJobs);
        }
        let known = format!("UPDATE mek_run_job j SET called = $3 WHERE j.run_id = $1 AND j.call = $2 RETURNING {JOB}");
        let id: JobId = if let Some(row) = tx.query_opt(&known, &[&held.run, &key, &held.epoch]).await.map_err(err)? {
            let mut job = job(&row)?;
            if job.answer.is_none() && job.machine && job.inputs != call.inputs {
                tx.execute("UPDATE mek_run_job SET inputs = NULL WHERE id = $1", &[&job.id]).await.map_err(err)?;
                job.inputs = None;
            }
            if job.answer.is_some() || job.machine {
                tx.commit().await.map_err(err)?;
                return Ok(job);
            }
            job.id
        } else {
            let insert = "INSERT INTO mek_run_job (run_id, function, arguments, call, machine, called)
                          VALUES ($1, $2, $3, $4, $5, $6) RETURNING id";
            let new: [&(dyn ToSql + Sync); 6] = [&held.run, &call.function, &call.arguments, &key, &call.machine, &held.epoch];
            tx.query_one(insert, &new).await.map_err(err)?.get(0)
        };
        let from = match inputs {
            Some(inputs) => earlier(&tx, held.run, inputs, call.below.as_ref()).await?,
            None => None,
        };
        let from = match (from, call.proof) {
            (None, Some(proof)) => proved(&tx, held.run, proof, call).await?,
            (from, _) => from,
        };
        let local_from = match inputs {
            Some(inputs) if from.is_none() && call.local => local(&tx, held.run, inputs).await?,
            _ => None,
        };
        let row = tx
            .query_one(
                &format!(
                    "UPDATE mek_run_job j SET machine = $2, inputs = $3, answer_from = e.id, local_from = l.id,
                         outcome = coalesce(e.outcome, l.outcome), value = coalesce(e.value, l.value),
                         summary = coalesce(e.summary, l.summary), log_key = e.log_key, log_at = e.log_at,
                         log = CASE WHEN e.log_at <= now() - interval '7 days' AND e.log IS NOT NULL THEN '' ELSE e.log END,
                         ended_at = CASE WHEN e.id IS NOT NULL OR l.id IS NOT NULL THEN now() END
                     FROM (SELECT) one LEFT JOIN mek_run_job e ON e.id = $4 LEFT JOIN mek_run_local l ON l.id = $5
                     WHERE j.id = $1 RETURNING {JOB}"
                ),
                &[&id, &call.machine, &inputs, &from, &local_from],
            )
            .await
            .map_err(err)?;
        let job = job(&row)?;
        tx.commit().await.map_err(err)?;
        Ok(job)
    }

    async fn finish_job(&self, held: Held, id: JobId, attempt: i16, answer: &Answer) -> Result<Job, Error> {
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        lock(&tx, held).await?;
        let open = "WHERE id = $1 AND run_id = $2 AND attempt = $3 AND outcome IS NULL";
        let (log, log_key) = match &answer.log {
            Some(Log::Text(text)) => (Some(text.as_str()), None),
            Some(Log::Key(key)) => (None, Some(key.as_str())),
            Some(Log::Expired | Log::Unread) => (Some(""), None),
            None => (None, None),
        };
        if answer.outcome == Outcome::NoAnswer && attempt < MAX_ATTEMPTS {
            tx.execute(&format!("UPDATE mek_run_job SET attempt = attempt + 1 {open}"), &[&id, &held.run, &attempt]).await
        } else {
            tx.execute(
                &format!("UPDATE mek_run_job SET outcome = $4, value = $5, summary = $6, log = $7, log_key = $8, log_at = now(), ended_at = now() {open}"),
                &[&id, &held.run, &attempt, &answer.outcome.as_str(), &answer.value, &answer.summary, &log, &log_key],
            )
            .await
        }
        .map_err(err)?;
        let now = format!("SELECT {JOB} FROM mek_run_job j WHERE j.id = $1 AND j.run_id = $2");
        let row = tx.query_opt(&now, &[&id, &held.run]).await.map_err(err)?.ok_or_else(|| no_such_job(id))?;
        let job = job(&row)?;
        tx.commit().await.map_err(err)?;
        if answer.log.is_some()
            && let Err(error) = c.execute(FORGET_LOGS, &[]).await
        {
            tracing::warn!(%error, "old logs aren't dropped; the next job with a log tries again");
        }
        Ok(job)
    }

    async fn note_job_started(&self, held: Held, id: JobId, attempt: i16, note: &str) -> Result<String, Error> {
        check_note(note)?;
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        lock(&tx, held).await?;
        let mine = "SELECT 1 FROM mek_run_job WHERE id = $1 AND run_id = $2";
        tx.query_opt(mine, &[&id, &held.run]).await.map_err(err)?.ok_or_else(|| no_such_job(id))?;
        let add = "INSERT INTO mek_run_job_started (job_id, attempt, note) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING";
        tx.execute(add, &[&id, &attempt, &note]).await.map_err(err)?;
        let kept = "SELECT note FROM mek_run_job_started WHERE job_id = $1 AND attempt = $2";
        let note: String = tx.query_one(kept, &[&id, &attempt]).await.map_err(err)?.get(0);
        tx.commit().await.map_err(err)?;
        Ok(note)
    }

    async fn job_started(&self, id: JobId, attempt: i16) -> Result<Option<String>, Error> {
        let c = self.client().await?;
        let kept = "SELECT note FROM mek_run_job_started WHERE job_id = $1 AND attempt = $2";
        Ok(c.query_opt(kept, &[&id, &attempt]).await.map_err(err)?.map(|row| row.get(0)))
    }

    async fn end_run(&self, held: Held, ending: Ending, summary: &str) -> Result<Run, Error> {
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        match lock(&tx, held).await {
            Ok(()) => {}
            Err(Error::Ended) => {
                let ended = format!("SELECT {RUN} FROM mek_run r WHERE r.id = $1");
                return run(&tx.query_one(&ended, &[&held.run]).await.map_err(err)?);
            }
            Err(e) => return Err(e),
        }
        let called = "SELECT outcome, taken_back_at IS NOT NULL, arguments FROM mek_run_job WHERE run_id = $1 AND called = $2";
        let called = tx.query(called, &[&held.run, &held.epoch]).await.map_err(err)?;
        let jobs = called
            .iter()
            .map(|row| Ok((outcome(row)?, row.get(1), is_advisory(&row.get::<_, serde_json::Value>(2)))))
            .collect::<Result<Vec<_>, Error>>()?;
        let rest = Answer::cancelled();
        tx.execute(
            "UPDATE mek_run_job SET outcome = $2, value = $3, summary = $4, ended_at = now() WHERE run_id = $1 AND outcome IS NULL",
            &[&held.run, &rest.outcome.as_str(), &rest.value, &rest.summary],
        )
        .await
        .map_err(err)?;
        let end = format!("UPDATE mek_run r SET outcome = $2, summary = $3, ended_at = now() WHERE r.id = $1 RETURNING {RUN}");
        let row = tx.query_one(&end, &[&held.run, &verdict(ending, &jobs).as_str(), &shown(summary)]).await.map_err(err)?;
        let run = run(&row)?;
        tx.commit().await.map_err(err)?;
        Ok(run)
    }

    async fn end_other_runs(&self, boot: Boot, name: &str, scope: Scope, current: Option<&Commit>, why: &str) -> Result<Vec<RunId>, Error> {
        let left = format!(
            "ended_at IS NULL AND epoch <= $1 AND lower(name) = lower($2) AND scope = $3 AND ($4::text IS NULL OR files <> $4)
             AND NOT (scope LIKE 'pull/%' AND round >= {CHECK_ROUNDS})"
        );
        let (scope, current) = (scope.to_string(), current.map(Commit::as_str));
        let which: [&(dyn ToSql + Sync); 4] = [&boot.0, &name, &scope, &current];
        let mut c = self.client().await?;
        // Nearly always there is none, and then this is the one query.
        let any = format!("SELECT EXISTS (SELECT 1 FROM mek_run WHERE {left})");
        if !c.query_one(&any, &which).await.map_err(err)?.get::<_, bool>(0) {
            return Ok(Vec::new());
        }
        let tx = c.transaction().await.map_err(err)?;
        let rest = Answer::cancelled_for(why);
        // The runs first, which waits for whoever is writing to one, so that the next statement sees its jobs.
        let end = format!("UPDATE mek_run SET outcome = $5, summary = $6, ended_at = now(), epoch = $1 WHERE {left} RETURNING id");
        let cancelled = rest.outcome.as_str();
        let ended = tx.query(&end, &[which[0], which[1], which[2], which[3], &cancelled, &rest.summary]).await.map_err(err)?;
        let mut ended: Vec<RunId> = ended.iter().map(|row| row.get(0)).collect();
        ended.sort_unstable();
        tx.execute(
            "UPDATE mek_run_job SET outcome = $2, value = $3, summary = $4, ended_at = now() WHERE run_id = ANY($1) AND outcome IS NULL",
            &[&ended, &cancelled, &rest.value, &rest.summary],
        )
        .await
        .map_err(err)?;
        tx.commit().await.map_err(err)?;
        Ok(ended)
    }

    async fn report_local_answer(&self, local: &LocalAnswer) -> Result<LocalId, Error> {
        local.check()?;
        let c = self.client().await?;
        let (repository, scope, inputs) = (local.repository.number()?, local.scope.to_string(), local.inputs.0.as_slice());
        let (signer, receipt, outcome) = (local.signer.as_slice(), local.receipt.as_slice(), local.answer.outcome.as_str());
        let pull_signature = local.pull_signature.as_slice();
        // A mek before the signature over the pull request kept the receipt for the one in the sender's URL: what its
        // signer says now counts instead.
        let row = c
            .query_opt(
                "INSERT INTO mek_run_local (repository, scope, inputs, signer, receipt, outcome, value, summary, pull_signature)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                 ON CONFLICT (receipt) DO UPDATE
                     SET scope = EXCLUDED.scope, value = EXCLUDED.value, summary = EXCLUDED.summary,
                         pull_signature = EXCLUDED.pull_signature
                     WHERE mek_run_local.pull_signature IS NULL
                 RETURNING id",
                &[&repository, &scope, &inputs, &signer, &receipt, &outcome, &local.answer.value, &local.answer.summary, &pull_signature],
            )
            .await
            .map_err(err)?;
        if let Some(row) = row {
            return Ok(row.get(0));
        }
        let known = c
            .query_one(
                "SELECT id, repository = $2 AND scope = $3 AND inputs = $4 AND signer = $5 AND outcome = $6 AND value = $7
                     AND summary = $8
                 FROM mek_run_local WHERE receipt = $1",
                &[&receipt, &repository, &scope, &inputs, &signer, &outcome, &local.answer.value, &local.answer.summary],
            )
            .await
            .map_err(err)?;
        if known.get(1) { Ok(known.get(0)) } else { Err(crate::same_receipt_other_answer()) }
    }

    async fn take_back_answer(&self, job: JobId) -> Result<Vec<RunId>, Error> {
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        let local = "SELECT local_from FROM mek_run_job WHERE id = $1 AND outcome = 'passed' AND local_from IS NOT NULL";
        if let Some(row) = tx.query_opt(local, &[&job]).await.map_err(err)? {
            let local: LocalId = row.get(0);
            // The local answer first: this waits for a copy that is being made, so that the next statement sees it.
            let set = "taken_back_at = coalesce(taken_back_at, now())";
            tx.execute(&format!("UPDATE mek_run_local SET {set} WHERE id = $1"), &[&local]).await.map_err(err)?;
            tx.execute(&format!("UPDATE mek_run_job SET {set} WHERE local_from = $1"), &[&local]).await.map_err(err)?;
            let runs = "SELECT DISTINCT run_id FROM mek_run_job WHERE local_from = $1 ORDER BY run_id";
            let runs = tx.query(runs, &[&local]).await.map_err(err)?;
            tx.commit().await.map_err(err)?;
            return Ok(runs.iter().map(|row| row.get(0)).collect());
        }
        let first = "SELECT coalesce(answer_from, id) FROM mek_run_job WHERE id = $1 AND outcome = 'passed'";
        let first: JobId = tx.query_opt(first, &[&job]).await.map_err(err)?.ok_or_else(|| nothing_to_take_back(job))?.get(0);
        // The first answer alone, and before the copies: this waits for a copy that is being made, so that the next
        // statement sees it.
        let set = "UPDATE mek_run_job SET taken_back_at = coalesce(taken_back_at, now())";
        tx.execute(&format!("{set} WHERE id = $1"), &[&first]).await.map_err(err)?;
        tx.execute(&format!("{set} WHERE answer_from = $1"), &[&first]).await.map_err(err)?;
        let runs = "SELECT DISTINCT run_id FROM mek_run_job WHERE id = $1 OR answer_from = $1 ORDER BY run_id";
        let runs = tx.query(runs, &[&first]).await.map_err(err)?;
        tx.commit().await.map_err(err)?;
        Ok(runs.iter().map(|row| row.get(0)).collect())
    }

    async fn contradict_with(&self, job: JobId) -> Result<Contradicted, Error> {
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        let about = "SELECT r.repository, r.scope, j.inputs FROM mek_run_job j JOIN mek_run r ON r.id = j.run_id
                     WHERE j.id = $1 AND j.inputs IS NOT NULL AND j.machine AND j.answer_from IS NULL AND j.local_from IS NULL
                       AND j.outcome IS DISTINCT FROM 'passed'";
        let about = tx.query_opt(about, &[&job]).await.map_err(err)?.ok_or_else(|| cant_contradict(job))?;
        let (repository, scope, inputs): (i64, &str, &[u8]) = (about.get(0), about.get(1), about.get(2));
        // The local answers first, as `take_back_answer` does.
        let wrong = format!(
            "UPDATE mek_run_local d SET taken_back_at = now(), contradicted_by = $1
             WHERE d.repository = $2 AND d.inputs = $3 AND d.outcome = 'passed' AND d.taken_back_at IS NULL AND NOT {CONFIRMED}"
        );
        tx.execute(&wrong, &[&job, &repository, &inputs]).await.map_err(err)?;
        // Found by their inputs, for which there is an index.
        let of = "local_from IN (SELECT id FROM mek_run_local WHERE inputs = $2 AND contradicted_by = $1)";
        let mark = format!("UPDATE mek_run_job SET taken_back_at = coalesce(taken_back_at, now()) WHERE {of}");
        tx.execute(&mark, &[&job, &inputs]).await.map_err(err)?;
        let runs = format!("SELECT DISTINCT run_id FROM mek_run_job WHERE {of} ORDER BY run_id");
        let runs = tx.query(&runs, &[&job, &inputs]).await.map_err(err)?;
        let signers = "SELECT DISTINCT coalesce(value->>'signer', $4) FROM mek_run_local
                       WHERE repository = $1 AND inputs = $2 AND scope = $3 AND contradicted_by IS NOT NULL ORDER BY 1";
        let signers = tx.query(signers, &[&repository, &inputs, &scope, &NO_NAME]).await.map_err(err)?;
        tx.commit().await.map_err(err)?;
        let signers = signers.iter().map(|row| row.get(0)).collect();
        Ok(Contradicted { signers, runs: runs.iter().map(|row| row.get(0)).collect() })
    }

    async fn all_disagreements(&self) -> Result<Vec<Disagreements>, Error> {
        let all = format!(
            "SELECT d.signer, (array_agg(coalesce(d.value->>'signer', $1) ORDER BY d.id DESC))[1],
                 count(DISTINCT (d.repository, d.inputs)) AS inputs
             FROM mek_run_local d WHERE {} GROUP BY d.signer ORDER BY inputs DESC, d.signer",
            stands()
        );
        let rows = self.client().await?.query(&all, &[&NO_NAME]).await.map_err(err)?;
        let one =
            |row: &Row| Ok(Disagreements { signer: row.get::<_, &[u8]>(0).try_into().map_err(err)?, name: row.get(1), inputs: row.get(2) });
        rows.iter().map(one).collect()
    }

    async fn revoke_signers_but(&self, keep: &[[u8; 32]]) -> Result<Vec<RunId>, Error> {
        let keep: Vec<&[u8]> = keep.iter().map(<[u8; 32]>::as_slice).collect();
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        // The local answers first, as `take_back_answer` does.
        let revoke = "UPDATE mek_run_local SET taken_back_at = now() WHERE taken_back_at IS NULL AND NOT (signer = ANY($1))";
        tx.execute(revoke, &[&keep]).await.map_err(err)?;
        let theirs = "local_from IN (SELECT id FROM mek_run_local WHERE NOT (signer = ANY($1)))";
        let open = "run_id IN (SELECT id FROM mek_run WHERE ended_at IS NULL)";
        let again = format!(
            "UPDATE mek_run_job SET outcome = NULL, value = NULL, summary = NULL, ended_at = NULL, local_from = NULL,
                 taken_back_at = NULL
             WHERE {theirs} AND {open}"
        );
        tx.execute(&again, &[&keep]).await.map_err(err)?;
        let mark = format!("UPDATE mek_run_job SET taken_back_at = now() WHERE {theirs} AND taken_back_at IS NULL RETURNING run_id");
        let ended = tx.query(&mark, &[&keep]).await.map_err(err)?;
        tx.commit().await.map_err(err)?;
        let ended: std::collections::BTreeSet<RunId> = ended.iter().map(|row| row.get(0)).collect();
        Ok(ended.into_iter().collect())
    }

    async fn runs_at_head(&self, name: &str, head: &Commit) -> Result<Vec<Listed>, Error> {
        let limit = i64::try_from(MAX_AT_HEAD).map_err(err)?;
        let runs = format!(
            "SELECT {RUN}, {} FROM mek_run r WHERE r.head = $1 AND lower(r.name) = lower($2) ORDER BY r.id DESC LIMIT $3",
            times_of("r")
        );
        self.listed(&runs, &[&head.as_str(), &name, &limit]).await
    }

    async fn recent_runs(&self, name: Option<&str>) -> Result<Vec<Listed>, Error> {
        let limit = i64::try_from(MAX_RECENT).map_err(err)?;
        let runs = format!(
            "SELECT {RUN}, {} FROM mek_run r WHERE $1::text IS NULL OR lower(r.name) = lower($1) ORDER BY r.id DESC LIMIT $2",
            times_of("r")
        );
        self.listed(&runs, &[&name, &limit]).await
    }

    async fn newest_of_each(&self) -> Result<Vec<Dated>, Error> {
        let limit = i64::try_from(MAX_REPOSITORIES).map_err(err)?;
        let runs = format!(
            "SELECT * FROM (SELECT DISTINCT ON (lower(r.name)) {RUN}, {} FROM mek_run r ORDER BY lower(r.name), r.id DESC LIMIT $1) n \
             ORDER BY n.id DESC",
            times_of("r")
        );
        self.dated(&runs, &[&limit]).await
    }

    async fn runs_before(&self, name: Option<&str>, before: Option<RunId>, limit: usize) -> Result<Vec<Dated>, Error> {
        let limit = i64::try_from(limit.min(MAX_RECENT)).map_err(err)?;
        let runs = format!(
            "SELECT {RUN}, {} FROM mek_run r WHERE ($1::text IS NULL OR lower(r.name) = lower($1)) \
             AND ($2::bigint IS NULL OR r.id < $2) ORDER BY r.id DESC LIMIT $3",
            times_of("r")
        );
        self.dated(&runs, &[&name, &before, &limit]).await
    }

    async fn dated(&self, runs: &str, params: &[&(dyn mek_db::pg::tokio_postgres::types::ToSql + Sync)]) -> Result<Vec<Dated>, Error> {
        let c = self.client().await?;
        let rows = c.query(runs, params).await.map_err(err)?;
        rows.iter().map(|row| Ok((run(row)?, times(row)))).collect()
    }

    async fn one_run(&self, run: RunId) -> Result<Option<Listed>, Error> {
        let runs = format!("SELECT {RUN}, {} FROM mek_run r WHERE r.id = $1", times_of("r"));
        Ok(self.listed(&runs, &[&run]).await?.pop())
    }

    /// The runs `runs` selects, with their jobs, read at one moment for both tables, as `look`.
    async fn listed(&self, runs: &str, params: &[&(dyn mek_db::pg::tokio_postgres::types::ToSql + Sync)]) -> Result<Vec<Listed>, Error> {
        let mut c = self.client().await?;
        let tx = c.build_transaction().isolation_level(mek_db::pg::tokio_postgres::IsolationLevel::RepeatableRead);
        let tx = tx.read_only(true).start().await.map_err(err)?;
        let runs = tx.query(runs, params).await.map_err(err)?;
        let jobs = format!("SELECT j.run_id, {JOB}, {} FROM mek_run_job j WHERE j.run_id = ANY($1) ORDER BY j.id", times_of("j"));
        let ids: Vec<RunId> = runs.iter().map(|row| row.get("id")).collect();
        let jobs = tx.query(&jobs, &[&ids]).await.map_err(err)?;
        let mut listed = Vec::with_capacity(runs.len());
        for row in &runs {
            let id: RunId = row.get("id");
            let of = jobs.iter().filter(|j| j.get::<_, RunId>("run_id") == id);
            let jobs = of.map(|j| Ok((job(j)?, times(j)))).collect::<Result<_, Error>>()?;
            listed.push(Listed { run: run(row)?, times: times(row), jobs });
        }
        Ok(listed)
    }

    async fn record_timing_run(&self, run: RunId, timing: Timing) -> Result<bool, Error> {
        let c = self.client().await?;
        let value = serde_json::to_value(timing).map_err(err)?;
        let set = c.execute("UPDATE mek_run SET timing = $2 WHERE id = $1 AND timing IS NULL", &[&run, &value]).await.map_err(err)?;
        Ok(set > 0)
    }

    async fn record_run_trace(&self, run: RunId, trace: &Trace) -> Result<i32, Error> {
        let trace = stored_trace(trace)?;
        let mut c = self.client().await?;
        let tx = c.transaction().await.map_err(err)?;
        // Two meks that say theirs at once get a number each.
        let known = tx.query_opt("SELECT 1 FROM mek_run WHERE id = $1 FOR UPDATE", &[&run]).await.map_err(err)?;
        known.ok_or_else(|| no_such_run(run))?;
        let same = "SELECT attempt FROM mek_run_trace WHERE run_id = $1 AND trace = $2";
        if let Some(row) = tx.query_opt(same, &[&run, &trace]).await.map_err(err)? {
            return Ok(row.get(0));
        }
        let add = "INSERT INTO mek_run_trace (run_id, attempt, trace)
                   SELECT $1, coalesce(max(attempt), 0) + 1, $2 FROM mek_run_trace WHERE run_id = $1 RETURNING attempt";
        let attempt = tx.query_one(add, &[&run, &trace]).await.map_err(err)?.get(0);
        tx.commit().await.map_err(err)?;
        Ok(attempt)
    }

    async fn run_traces(&self, run: RunId) -> Result<Vec<Trace>, Error> {
        let all = "SELECT trace FROM mek_run_trace WHERE run_id = $1 ORDER BY attempt";
        let rows = self.client().await?.query(all, &[&run]).await.map_err(err)?;
        Ok(rows.iter().filter_map(|row| Trace::from_json(&row.get(0))).collect())
    }
}

impl Store for PgStore {
    fn open<'a>(&'a self, boot: Boot, run: &'a NewRun) -> BoxFut<'a, Result<Opened, Error>> {
        Box::pin(self.open_run(boot, run))
    }

    fn boot(&self) -> BoxFut<'_, Result<Boot, Error>> {
        Box::pin(async {
            let next = self.client().await?.query_one("SELECT nextval('mek_run_boot')::int", &[]).await;
            Ok(Boot(next.map_err(err)?.get(0)))
        })
    }

    fn take_over(&self, boot: Boot) -> BoxFut<'_, Result<Found, Error>> {
        Box::pin(async move {
            let c = self.client().await?;
            let open = format!("UPDATE mek_run r SET epoch = $1 WHERE r.ended_at IS NULL AND r.epoch <= $1 RETURNING {RUN}");
            let mut found = Found::default();
            for row in c.query(&open, &[&boot.0]).await.map_err(err)? {
                let id = row.get("id");
                match run(&row) {
                    Ok(run) => found.runs.push((Held { run: id, epoch: boot.0 }, run)),
                    Err(why) => found.unknown.push((id, why.to_string())),
                }
            }
            found.runs.sort_by_key(|(held, _)| held.run);
            found.unknown.sort();
            Ok(found)
        })
    }

    fn call<'a>(&'a self, held: Held, call: &'a Call) -> BoxFut<'a, Result<Job, Error>> {
        Box::pin(self.call_job(held, call))
    }

    fn report_local<'a>(&'a self, answer: &'a LocalAnswer) -> BoxFut<'a, Result<LocalId, Error>> {
        Box::pin(self.report_local_answer(answer))
    }

    fn finish<'a>(&'a self, held: Held, job: JobId, attempt: i16, answer: &'a Answer) -> BoxFut<'a, Result<Job, Error>> {
        Box::pin(self.finish_job(held, job, attempt, answer))
    }

    fn end<'a>(&'a self, held: Held, ending: Ending, summary: &'a str) -> BoxFut<'a, Result<Run, Error>> {
        Box::pin(self.end_run(held, ending, summary))
    }

    fn end_others<'a>(
        &'a self,
        boot: Boot,
        name: &'a str,
        scope: Scope,
        current: Option<&'a Commit>,
        why: &'a str,
    ) -> BoxFut<'a, Result<Vec<RunId>, Error>> {
        Box::pin(self.end_other_runs(boot, name, scope, current, why))
    }

    fn take_back(&self, job: JobId) -> BoxFut<'_, Result<Vec<RunId>, Error>> {
        Box::pin(self.take_back_answer(job))
    }

    fn contradict(&self, job: JobId) -> BoxFut<'_, Result<Contradicted, Error>> {
        Box::pin(self.contradict_with(job))
    }

    fn disagreements(&self) -> BoxFut<'_, Result<Vec<Disagreements>, Error>> {
        Box::pin(self.all_disagreements())
    }

    fn revoke_signers<'a>(&'a self, keep: &'a [[u8; 32]]) -> BoxFut<'a, Result<Vec<RunId>, Error>> {
        Box::pin(self.revoke_signers_but(keep))
    }

    fn look(&self, id: RunId) -> BoxFut<'_, Result<Option<Seen>, Error>> {
        Box::pin(async move {
            let mut c = self.client().await?;
            // One moment for both tables.
            let tx = c.build_transaction().isolation_level(mek_db::pg::tokio_postgres::IsolationLevel::RepeatableRead);
            let tx = tx.read_only(true).start().await.map_err(err)?;
            let Some(row) = tx.query_opt(&format!("SELECT {RUN} FROM mek_run r WHERE r.id = $1"), &[&id]).await.map_err(err)? else {
                return Ok(None);
            };
            let jobs = format!("SELECT {JOB} FROM mek_run_job j WHERE j.run_id = $1 ORDER BY j.id");
            let jobs = tx.query(&jobs, &[&id]).await.map_err(err)?;
            Ok(Some((run(&row)?, jobs.iter().map(job).collect::<Result<_, _>>()?)))
        })
    }

    fn runs_of<'a>(&'a self, jobs: &'a [JobId]) -> BoxFut<'a, Result<std::collections::BTreeMap<JobId, RunOf>, Error>> {
        Box::pin(async move {
            let of = format!(
                "SELECT j.id, j.run_id, r.scope = 'main' AS main, r.ended_at IS NULL AS open, {} FROM mek_run_job j JOIN mek_run r ON r.id = j.run_id
                 WHERE j.id = ANY($1)",
                times_of("r")
            );
            let rows = self.client().await?.query(&of, &[&jobs]).await.map_err(err)?;
            let run =
                |row: &Row| RunOf { run: row.get("run_id"), main: row.get("main"), open: row.get("open"), ended_ms: times(row).ended_ms };
            Ok(rows.iter().map(|row| (row.get("id"), run(row))).collect())
        })
    }

    fn record_timing(&self, run: RunId, timing: Timing) -> BoxFut<'_, Result<bool, Error>> {
        Box::pin(self.record_timing_run(run, timing))
    }

    fn record_trace<'a>(&'a self, run: RunId, trace: &'a Trace) -> BoxFut<'a, Result<i32, Error>> {
        Box::pin(self.record_run_trace(run, trace))
    }

    fn traces(&self, run: RunId) -> BoxFut<'_, Result<Vec<Trace>, Error>> {
        Box::pin(self.run_traces(run))
    }

    fn note_started<'a>(&'a self, held: Held, job: JobId, attempt: i16, note: &'a str) -> BoxFut<'a, Result<String, Error>> {
        Box::pin(self.note_job_started(held, job, attempt, note))
    }

    fn started(&self, job: JobId, attempt: i16) -> BoxFut<'_, Result<Option<String>, Error>> {
        Box::pin(self.job_started(job, attempt))
    }

    fn at_head<'a>(&'a self, name: &'a str, head: &'a Commit) -> BoxFut<'a, Result<Vec<Listed>, Error>> {
        Box::pin(self.runs_at_head(name, head))
    }

    fn recent<'a>(&'a self, name: Option<&'a str>) -> BoxFut<'a, Result<Vec<Listed>, Error>> {
        Box::pin(self.recent_runs(name))
    }

    fn repositories(&self) -> BoxFut<'_, Result<Vec<Dated>, Error>> {
        Box::pin(self.newest_of_each())
    }

    fn history<'a>(&'a self, name: Option<&'a str>, before: Option<RunId>, limit: usize) -> BoxFut<'a, Result<Vec<Dated>, Error>> {
        Box::pin(self.runs_before(name, before, limit))
    }

    fn one(&self, run: RunId) -> BoxFut<'_, Result<Option<Listed>, Error>> {
        Box::pin(self.one_run(run))
    }
}
