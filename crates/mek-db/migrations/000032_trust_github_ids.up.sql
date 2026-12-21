-- GitHub's numeric ids beside the logins the trust ladder keys on (crates/mek-settings `trust`,
-- docs/platform.md, mek#509). A login is renamed and, after a rename or a deletion, taken by another
-- account; an id never is. `github_id` is the subject's account and `tenant_github_id` the tenant's,
-- both written by `found` on the first owner's row, from the `installation` delivery. A level read for a
-- delivery, which carries both ids, is refused when a stored id is another account's, and also when the
-- row has none (written before this migration, by a change of level, which knows only a login, or by the
-- version before): such a row is never bound to the first account that shows up with its login.
--
-- Added columns only, both nullable, no default, no rename: the version before this one names its columns
-- in every statement, so it reads and writes the same rows after this migration and leaves the ids as
-- they are (its `INSERT ... ON CONFLICT DO UPDATE SET level` keeps them), and a row it inserts has none.
ALTER TABLE mek_trust ADD COLUMN github_id bigint;
ALTER TABLE mek_trust ADD COLUMN tenant_github_id bigint;
