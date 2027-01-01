-- Logs are kept in object storage for 7 days (docs/hosting.md, "Logs"), and here only their keys. New columns only, so the
-- version before keeps working: it writes a job's log in `summary` and a run's in `mek_box_run.log` as it did, and takes a
-- box run whose log has only a key for one whose log was lost.
--
-- mek_run_job.log is the log when object storage didn't take it, or isn't configured; '' once its 7 days are over. log_at is when
-- it was written, by the job that ran: a job that reuses the answer has that job's.
ALTER TABLE mek_run_job ADD COLUMN log text, ADD COLUMN log_key text, ADD COLUMN log_at timestamptz;
CREATE INDEX mek_run_job_log ON mek_run_job (log_at) WHERE log <> '';

-- log_masking is `masking` for a log that has a key. It isn't in `masking`, where the version before would go on with it
-- after a log it doesn't have, and keep output unmasked. log_lost is `lost` when the key was written: with another count
-- the version before has had the run since, and the key is of an older log.
ALTER TABLE mek_box_run ADD COLUMN log_key text, ADD COLUMN log_masking text, ADD COLUMN log_lost integer;
