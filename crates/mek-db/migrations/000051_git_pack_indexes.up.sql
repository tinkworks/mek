-- The indexes stored beside a mirror's packs (crates/mek-git/src/manifest.rs). The version before names its columns, so it
-- reads and writes the table as before: its rows get the default, and its updates leave the value, which names packs by
-- their content and so stays right.
ALTER TABLE mek_git_manifest ADD COLUMN indexes text NOT NULL DEFAULT '';
