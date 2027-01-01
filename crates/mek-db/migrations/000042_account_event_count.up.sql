-- Wrong passwords in a row are one entry of an account's security log (crates/mek-accounts, docs/accounts.md): `count` of
-- them, the first at `first_ms` and the last at `at_ms`. `first_ms` is null for an entry of one. The version before
-- writes neither column and reads such an entry as its last one.
ALTER TABLE mek_account_event ADD COLUMN count bigint NOT NULL DEFAULT 1;
ALTER TABLE mek_account_event ADD COLUMN first_ms bigint;
