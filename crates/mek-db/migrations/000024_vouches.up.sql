-- Vouches and reports per project (crates/mek-settings `vouch`, docs/vouching.md, issue #76): who
-- vouched for or reported whom in a repository, when, and why in their own words. A row is never
-- deleted: its author retracting it stamps `retracted_at_ms`. One standing statement per author and
-- person in a project, enforced by the partial unique index. Names are lowercased. `at_ms` and
-- `retracted_at_ms` are milliseconds since the epoch from mek_core::clock::Clock. `kind` is text, not
-- an enum, so a mek rolled back past a new kind still starts and skips the row.
CREATE TABLE mek_vouch (
    id               bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    at_ms            bigint NOT NULL,
    tenant           text   NOT NULL,
    repository       text   NOT NULL,
    kind             text   NOT NULL,
    author           text   NOT NULL,
    subject          text   NOT NULL,
    reason           text,
    retracted_at_ms  bigint,
    CHECK (author <> subject)
);
CREATE UNIQUE INDEX mek_vouch_standing ON mek_vouch (tenant, repository, author, subject) WHERE retracted_at_ms IS NULL;
CREATE INDEX mek_vouch_subject ON mek_vouch (tenant, repository, subject, id);
