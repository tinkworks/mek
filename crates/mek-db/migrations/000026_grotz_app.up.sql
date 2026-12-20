-- A tenant's grotz is a setting (`grotz`, crates/mek-settings): the name of its Fly app. The key that opens
-- the app is derived from the name alone (HMAC of mek's root secret), so two tenants holding one name would
-- each read and write the other's cache: the database refuses it. Only rows of that key are indexed, and no
-- mek before this writes one, so the version before still works.
CREATE UNIQUE INDEX mek_setting_grotz_app ON mek_setting (value) WHERE key = 'grotz';
