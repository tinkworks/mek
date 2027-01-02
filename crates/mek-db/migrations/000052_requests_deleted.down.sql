-- Shows every deleted request to the maintainers again: who hid which is lost, not the requests and not the
-- 'request.delete' entries in mek_action.
DROP INDEX mek_stranger_request_hidden_action;
ALTER TABLE mek_stranger_request
    DROP CONSTRAINT mek_stranger_request_hidden,
    DROP COLUMN hidden,
    DROP COLUMN hidden_action,
    DROP COLUMN hidden_ms,
    DROP COLUMN hidden_until_ms;
