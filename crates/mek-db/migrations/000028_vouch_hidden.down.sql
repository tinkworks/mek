-- Drops who hid a report and when, not the reports, and not the 'vouch.hide' entries in mek_action:
-- after a down and up, the reports are shown again and the log still says who hid them.
ALTER TABLE mek_vouch DROP COLUMN hidden_at_ms;
ALTER TABLE mek_vouch DROP COLUMN hidden_by;
