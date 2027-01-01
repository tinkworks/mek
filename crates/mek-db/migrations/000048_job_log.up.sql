-- The logs of jobs that go on over a deploy (crates/mek-machines `handover`, #415): the mek that stops writes them, encrypted,
-- and the next one deletes them as it takes them over. A new table only: the version before neither writes nor reads it.
CREATE TABLE mek_job_log (
    -- The job's id on its machine, as in mek_machine_booking; a runner's job has no booking.
    job     text        PRIMARY KEY,
    sealed  bytea       NOT NULL,
    kept_at timestamptz NOT NULL DEFAULT now()
);
