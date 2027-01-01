-- Box runs that survive a deploy (crates/mek-server/src/boxes/runs.rs, mek#387): what the next mek needs to go on with a
-- run, and a run's end for the developer who still follows it. A new table the version before never reads or writes, so
-- a rollback to it leaves the rows as they were. What looks like a secret is masked before it gets here; masking says how
-- to go on with a log that was handed over.
CREATE TABLE mek_box_run (
    run         text    PRIMARY KEY,
    job         text    NOT NULL,
    who         text,
    request     text    NOT NULL,
    started_ms  bigint  NOT NULL,
    lost        integer NOT NULL DEFAULT 0,
    log         bytea,
    masking     text,
    report      text,
    ended       text,
    ended_ms    bigint
);
