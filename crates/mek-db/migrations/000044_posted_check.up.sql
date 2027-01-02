-- The newest check mek posted of each name on each commit (crates/mek-runs `posted`, #447), so that "is it there
-- already" needs no read of GitHub. A new table only: the version before posts without it, and looks at GitHub.
CREATE TABLE mek_posted_check (
    -- GitHub's number for the repository, as in mek_run. A name can be given to another one later.
    repository  bigint      NOT NULL,
    commit_sha  text        NOT NULL,
    -- The check's name on GitHub.
    name        text        NOT NULL,
    -- Counts the posts that began. Only the one that began last may say what the newest check is.
    turn        bigint      NOT NULL DEFAULT 1,
    -- The newest check's external_id. Null while a post is under way, or if it never said how it ended.
    external_id text,
    -- A post began before the one before it had ended: nobody knows which GitHub took last, so GitHub is asked.
    contested   boolean     NOT NULL DEFAULT false,
    updated_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (repository, commit_sha, name)
);
