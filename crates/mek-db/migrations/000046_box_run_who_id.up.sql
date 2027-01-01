-- GitHub's numeric id of the developer who started a box run: `who` is their login, for display. Null for the operator's
-- runs and for those of the version before, which leaves it null and reads `who` as it did.
--
-- without_id_until_ms: until when a box token without an id may follow the run. A mek that takes over sets it on the
-- developers' runs without an id that go on then. The version before leaves it null too.
ALTER TABLE mek_box_run ADD COLUMN who_id bigint, ADD COLUMN without_id_until_ms bigint;
