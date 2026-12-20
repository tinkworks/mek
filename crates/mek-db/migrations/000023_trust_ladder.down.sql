-- Drops the levels but not their trust.set entries in mek_action: after a down and up, levels are
-- empty while the log still names changes, and an undo reports the disagreement as a store error.
DROP TABLE mek_trust;
