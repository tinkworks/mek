-- Values decided once for a repository that then stand (crates/mek-runs `first`, #407): the split that every share of a
-- commit's partitioned test() runs by, and which push of main records the tests' times in a week. A new table only: the
-- version before splits by count, and never reads it.
CREATE TABLE mek_first_value (
    -- GitHub's number for the repository, as in mek_run.
    repository bigint      NOT NULL,
    -- The commit it was decided for, as in mek_run: it stays while a run of that commit is open.
    files      text        NOT NULL,
    name       text        NOT NULL,
    value      text        NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (repository, name)
);

-- A new value deletes the oldest ones that no run needs.
CREATE INDEX mek_first_value_created ON mek_first_value (created_at);
