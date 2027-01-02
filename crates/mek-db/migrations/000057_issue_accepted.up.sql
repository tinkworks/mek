-- What a maintainer accepted of an issue that someone outside wrote, so that agents may read it (docs/issues.md, "Whose
-- words an agent reads"). `accepted` is the digest of the title and body they saw: a read compares it with the text
-- that is kept. `accepted_entry` is the action log's entry that last changed it, which stays once it is undone. The
-- version before names its columns and leaves both alone: a text it imports has another digest, so it is outside.
ALTER TABLE mek_issue
    ADD COLUMN accepted       text,
    ADD COLUMN accepted_entry bigint,
    ADD CONSTRAINT mek_issue_accepted CHECK (accepted IS NULL OR accepted_entry IS NOT NULL);
