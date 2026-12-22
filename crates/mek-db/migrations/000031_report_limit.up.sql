-- The limit a vetted person's report puts on the reported person for 24 hours (crates/mek-settings `vouch`,
-- docs/vouching.md, mek#482): the report says how strict a limit it put (`limit_kind`, NULL for a report that
-- put none and for every vouch), and a maintainer who lifts it stamps who and when. The end is the report's
-- own `at_ms` and 24 hours, read when it is used: no timer; which report carries it is derived from the
-- reports that stand. Added columns only, all nullable: the version
-- before this one reads the same rows by name and ignores them, so a rollback leaves reports that limit
-- nobody.
ALTER TABLE mek_vouch ADD COLUMN limit_kind text;
ALTER TABLE mek_vouch ADD COLUMN lifted_by text;
ALTER TABLE mek_vouch ADD COLUMN lifted_at_ms bigint;
-- When a maintainer first hid it, kept when it is shown again: the limit it put on someone ended then, for good.
ALTER TABLE mek_vouch ADD COLUMN first_hidden_at_ms bigint;
-- Which limits run on a person is a read of their own reports: few rows, found by tenant and subject.
CREATE INDEX mek_vouch_limit ON mek_vouch (tenant, subject) WHERE limit_kind IS NOT NULL;
