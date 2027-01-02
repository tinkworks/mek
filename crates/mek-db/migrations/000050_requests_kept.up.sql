-- Strangers' requests never expire, and deleting one is to hide it (docs/issues.md, "Requests"). The version before this one
-- deletes those over 30 days old when it keeps a tenant's next one, and a deploy can roll back to it. So a deletion
-- is skipped, without an error, unless its transaction says it means it:
--   SELECT set_config('mek.delete_requests', 'on', true)
-- After a rollback that version doesn't show the old requests, but counts them towards its caps.
CREATE FUNCTION mek_stranger_request_keep() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF current_setting('mek.delete_requests', true) = 'on' THEN
        RETURN OLD;
    END IF;
    RETURN NULL;
END
$$;
CREATE TRIGGER mek_stranger_request_keep BEFORE DELETE ON mek_stranger_request
    FOR EACH ROW EXECUTE FUNCTION mek_stranger_request_keep();
