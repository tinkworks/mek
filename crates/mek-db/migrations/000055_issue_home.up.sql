-- One row for each repository of what is true of its issues as a whole (crates/mek-issues, docs/issues.md). A new
-- table the version before never reads or writes. A repository without a row follows GitHub's issues.
-- `next_number` is shared by mek's own issues and change requests. `stopped_ms` is when it stopped following.
-- `closes` is when its issues close: with the change that names them lands (`landing`), or when their checks pass
-- on main (`checks`); NULL is the default, `checks` for an issue that names checks and `landing` for one without.
CREATE TABLE mek_issue_home (
    tenant          text     NOT NULL,
    repository      text     NOT NULL,
    next_number     bigint   NOT NULL DEFAULT 1 CHECK (next_number > 0),
    follows_github  boolean  NOT NULL DEFAULT TRUE,
    stopped_ms      bigint,
    closes          text     CHECK (closes IN ('landing', 'checks')),
    PRIMARY KEY (tenant, repository)
);
