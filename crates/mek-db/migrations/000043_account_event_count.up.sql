-- Wrong passwords in a row are one entry of an account's security log (crates/mek-accounts, docs/accounts.md): `count` of
-- them, the first at `first_ms` and the last at `at_ms`. `first_ms` is null for an entry of one. The version before
-- writes neither column and reads such an entry as its last one.
ALTER TABLE mek_account_event ADD COLUMN count bigint NOT NULL DEFAULT 1;
ALTER TABLE mek_account_event ADD COLUMN first_ms bigint;
-- How many times the account's password was reset by a mailed link. What is written for an account on an earlier proof
-- (a password, a session) names the generation it was proved at, and is refused once that is over.
ALTER TABLE mek_account ADD COLUMN generation bigint NOT NULL DEFAULT 0;
