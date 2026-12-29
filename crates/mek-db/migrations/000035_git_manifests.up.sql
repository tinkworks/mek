-- Each repository's refs and packs in object storage (crates/mek-git/src/manifest.rs), changed by compare-and-swap on
-- `generation`. A new table the version before never reads or writes, so a rollback to it leaves the rows as they were.
CREATE TABLE mek_git_manifest (
    repository  text    PRIMARY KEY,
    generation  bigint  NOT NULL CHECK (generation > 0),
    refs        text    NOT NULL,
    packs       text    NOT NULL
);
