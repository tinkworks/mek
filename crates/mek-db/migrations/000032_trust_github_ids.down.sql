-- Drops the ids, not the levels: after a down and up every row has none, so a level read for a delivery
-- is refused until it is bound again, and the ladder keys on logins alone as before.
ALTER TABLE mek_trust DROP COLUMN tenant_github_id;
ALTER TABLE mek_trust DROP COLUMN github_id;
