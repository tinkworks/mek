-- When mek proved that a value is its tenant's (crates/mek-settings, `Store::claim`): it made the app the name is of, or
-- its operator assigned the name. Null: a tenant only wrote it, which keeps the value from others and proves nothing. The
-- version before leaves it null. A release names this time, so it never ends a claim made after the one it read.
ALTER TABLE mek_setting_owner ADD COLUMN claimed_at_ms bigint;
