-- Drops the limits and who lifted them, not the reports and not the 'vouch.lift' entries in mek_action: after a
-- down and up, no report limits anyone and the log still says who lifted what.
DROP INDEX mek_vouch_limit;
ALTER TABLE mek_vouch DROP COLUMN first_hidden_at_ms;
ALTER TABLE mek_vouch DROP COLUMN lifted_at_ms;
ALTER TABLE mek_vouch DROP COLUMN lifted_by;
ALTER TABLE mek_vouch DROP COLUMN limit_kind;
