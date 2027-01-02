-- The job of mek's own that failed with the same inputs as this local answer, which said they passed (#431). Until a machine's
-- own answer for these inputs passes, no other answer of the same signer for them counts. Nullable and added only: the mek
-- before names its columns, and leaves the answer alone, as taken_back_at is set with it.
ALTER TABLE mek_run_local ADD COLUMN contradicted_by bigint;
CREATE INDEX mek_run_local_contradicted ON mek_run_local (inputs) WHERE contradicted_by IS NOT NULL;
