-- Writes to mek's own fields of an issue (crates/mek-issues, docs/issues.md). New tables the version before never
-- reads or writes: it still reads the fields from `mek_issue.own`, which is written too for one release.
-- A link of an issue to another of the same tenant: `series` is `gh` for GitHub's numbers, `mek` for mek's own.
-- `set_by` says who set it: an import adds and removes only GitHub's.
CREATE TABLE mek_issue_link (
    tenant            text     NOT NULL,
    repository        text     NOT NULL,
    series            text     NOT NULL CHECK (series IN ('gh', 'mek')),
    number            bigint   NOT NULL,
    kind              text     NOT NULL CHECK (kind IN ('parent', 'blocked_by')),
    set_by            text     NOT NULL CHECK (set_by IN ('github', 'mek')),
    other_repository  text     NOT NULL,
    other_series      text     NOT NULL CHECK (other_series IN ('gh', 'mek')),
    other_number      bigint   NOT NULL,
    position          integer  NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant, repository, series, number, kind, set_by, other_repository, other_series, other_number)
);
CREATE INDEX mek_issue_link_other ON mek_issue_link (tenant, other_repository, other_series, other_number);

-- mek's own fields of an issue as they were before each change, by the revision they had: what the action log's
-- undo names.
CREATE TABLE mek_issue_own_history (
    tenant      text    NOT NULL,
    repository  text    NOT NULL,
    series      text    NOT NULL CHECK (series IN ('gh', 'mek')),
    number      bigint  NOT NULL,
    revision    bigint  NOT NULL,
    own         text    NOT NULL,
    PRIMARY KEY (tenant, repository, series, number, revision)
);
