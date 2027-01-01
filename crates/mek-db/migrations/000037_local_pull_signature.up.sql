-- The signer's signature over the pull request an answer is for (mek#432): the receipt names the repository and the
-- inputs, not the pull request. 64 bytes, Ed25519, over `mek_server::local::pull_message`.
--
-- A row without one is from the mek before this column, where whoever held the daemon's token chose the pull request.
-- It stays as evidence and answers no job any more, until its signer sends the receipt again with a signature. Jobs
-- that had its answer already keep it. Added only, nullable, no default: the mek before names its columns in every
-- statement, so it goes on reading and writing these rows, and what it writes after a rollback has none.
ALTER TABLE mek_run_local ADD COLUMN pull_signature bytea;
