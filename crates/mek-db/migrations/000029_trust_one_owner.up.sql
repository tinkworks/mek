-- A tenant has exactly one owner (crates/mek-settings `trust`, docs/platform.md, mek#482): the one
-- `found` records. The store already refuses a second one under the tenant's advisory lock; this index
-- makes the database refuse it too, whatever writes. An index only: it changes no row, lowers nobody
-- and the version before this one ignores it (it never writes a second owner: only `found` makes one,
-- once per tenant). It fails, leaving the migration dirty and nothing changed, on a database that
-- already holds two owners in one tenant, which neither version can have written; fix that row by hand
-- (decide who is the owner) and run the migration again.
CREATE UNIQUE INDEX mek_trust_one_owner ON mek_trust (tenant) WHERE level = 'owner';
