-- What a job of a run started outside mek, per attempt (crates/mek-runs `Store::started`): the GitHub
-- Actions run that `actions()` dispatched, say. A later start of mek that takes the run over waits on that
-- work instead of starting it again. The first note of an attempt stays.
CREATE TABLE mek_run_job_started (
    job_id   bigint   NOT NULL REFERENCES mek_run_job ON DELETE CASCADE,
    attempt  smallint NOT NULL,
    note     text     NOT NULL,
    PRIMARY KEY (job_id, attempt)
);
