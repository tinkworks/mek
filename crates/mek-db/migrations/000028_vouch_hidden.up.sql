-- A maintainer hides a report (crates/mek-settings `vouch`, docs/vouching.md, issue #476): the row
-- stays, with who hid it and when; the same two facts are an entry in mek_action ('vouch.hide'),
-- written in the same transaction. Both are NULL while the statement is shown. Added columns only,
-- both nullable: the version before this one reads the same rows by name and ignores them.
ALTER TABLE mek_vouch ADD COLUMN hidden_by text;
ALTER TABLE mek_vouch ADD COLUMN hidden_at_ms bigint;
