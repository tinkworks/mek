-- A tenant's grotz is a setting (`grotz`, crates/mek-settings): the name of its Fly app. The key that opens
-- the app is derived from the name alone (HMAC of mek's root secret), so a name held by two tenants, one after
-- the other, would give the second the first's cache. This says who first wrote a value of a key whose values
-- are unique across tenants; unsetting or changing the setting keeps the row, and only destroying the app
-- (#270) releases it. No mek before this reads it, so the version before still works.
CREATE TABLE mek_setting_owner (
    key text NOT NULL,
    value text NOT NULL,
    tenant text NOT NULL,
    PRIMARY KEY (key, value)
);
