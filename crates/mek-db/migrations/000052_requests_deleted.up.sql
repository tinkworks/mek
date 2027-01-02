-- Deleting a stranger's request hides its row (docs/issues.md, "Requests"). `hidden_action` is the newest entry of
-- mek_action that hid it or showed it again: that entry says who, and its undo takes back every row that names it. It
-- stays after a restoring, so that this can be undone too. `hidden_until_ms` is until when who hid it can take that
-- back; the repository's admins always can. The version before this one doesn't know these columns: after a rollback
-- it shows maintainers the hidden ones and counts them.
ALTER TABLE mek_stranger_request
    ADD COLUMN hidden          boolean NOT NULL DEFAULT false,
    ADD COLUMN hidden_action   bigint,
    ADD COLUMN hidden_ms       bigint,
    ADD COLUMN hidden_until_ms bigint,
    ADD CONSTRAINT mek_stranger_request_hidden CHECK (
        (hidden_action IS NULL) = (hidden_ms IS NULL)
        AND (hidden_action IS NULL) = (hidden_until_ms IS NULL)
        AND (hidden_action IS NOT NULL OR NOT hidden)
    );
CREATE INDEX mek_stranger_request_hidden_action ON mek_stranger_request (hidden_action) WHERE hidden_action IS NOT NULL;
