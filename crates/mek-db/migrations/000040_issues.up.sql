-- Repositories' issues (crates/mek-issues). New tables the version before never reads or writes.
-- `github` is the issue as JSON in GitHub's shape, and `own` mek's own fields as JSON: an import writes the first
-- and never the second. Both are `text`, not `jsonb`, which refuses a NUL that a stranger may have put in an issue.
CREATE TABLE mek_issue (
    tenant        text    NOT NULL,
    repository    text    NOT NULL,
    number        bigint  NOT NULL,
    state         text    NOT NULL,
    updated_ms    bigint  NOT NULL,
    github        text    NOT NULL,
    own           text    NOT NULL DEFAULT '{}',
    own_revision  bigint  NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant, repository, number)
);
CREATE INDEX mek_issue_state ON mek_issue (tenant, repository, state, number);

-- How far each repository's import has come: what GitHub changed from `since_ms` on, without its first `skip`,
-- the last of which is issue `anchor` (0 when none is skipped): with another in its place the import starts again there.
-- `complete` once it has reached the end.
CREATE TABLE mek_issue_sync (
    tenant      text     NOT NULL,
    repository  text     NOT NULL,
    since_ms    bigint   NOT NULL,
    skip        bigint   NOT NULL,
    anchor      bigint   NOT NULL,
    complete    boolean  NOT NULL,
    PRIMARY KEY (tenant, repository)
);
