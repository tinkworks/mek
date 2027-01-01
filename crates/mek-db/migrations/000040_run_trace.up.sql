-- Where the time of each attempt at a run went (crates/mek-runs `Store::record_trace`, #190): a tree of
-- spans in milliseconds on mek's clock, as one JSON object. A look at a run that came to its end, was
-- stopped or gave up is an attempt. Each span has the time that none of its children covers as
-- `unattributed`.
CREATE TABLE mek_run_trace (
    run_id      bigint      NOT NULL REFERENCES mek_run ON DELETE CASCADE,
    attempt     integer     NOT NULL,
    trace       jsonb       NOT NULL,
    recorded_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (run_id, attempt)
);
