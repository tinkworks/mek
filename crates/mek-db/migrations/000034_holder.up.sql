-- Which mek acts: one row, so that a new machine that serves while the old one still runs (a blue-green deploy)
-- waits for the old one to release it (crates/mek-runs/src/handover.rs). Seeded as released: no holder. A new table
-- the version before never reads or writes, so a rollback to it leaves the row as it was.
CREATE TABLE mek_holder (
    id       smallint    PRIMARY KEY,
    holder   text        NOT NULL,
    released boolean     NOT NULL
);
INSERT INTO mek_holder (id, holder, released) VALUES (1, '', TRUE);
