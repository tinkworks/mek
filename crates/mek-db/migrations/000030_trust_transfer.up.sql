-- An org's ownership transfer (crates/mek-settings `trust`, docs/platform.md, mek#492): the one open
-- transfer of a tenant, if any. Starting writes the row (a second start replaces it), withdrawing,
-- accepting and lowering its new owner below maintainer delete it, each in the transaction that holds the
-- tenant's advisory lock and writes the entry of the action log. A new table only: the version before this
-- one ignores it, so it never ends a transfer when it lowers someone. Accepting therefore reads both ends
-- again (the owner is still `from`, `to` is still a maintainer) and refuses when the action log has a
-- `trust.set` on `to` after `entry_id`, which every version writes, before it swaps the two levels.
CREATE TABLE mek_trust_transfer (
    tenant      text   NOT NULL PRIMARY KEY,
    from_owner  text   NOT NULL,
    to_owner    text   NOT NULL,
    entry_id    bigint NOT NULL
);
