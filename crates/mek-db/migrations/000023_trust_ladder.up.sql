-- The trust ladder (crates/mek-settings `trust`, docs/platform.md, issue #75): each person's level in
-- a tenant. No row: a stranger. Every change of a row is also an entry in mek_action (what
-- 'trust.set', target 'trust/<tenant>/<subject>'), written in the same transaction, which is its
-- history and how it is undone. `level` is text, not an enum, so a mek rolled back past a new level
-- still starts, reads it as unknown, grants it nothing and changes nobody at it. A new table only:
-- the version before this one ignores it.
CREATE TABLE mek_trust (
    tenant   text NOT NULL,
    subject  text NOT NULL,
    level    text NOT NULL,
    PRIMARY KEY (tenant, subject)
);
