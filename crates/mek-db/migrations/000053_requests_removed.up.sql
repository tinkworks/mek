-- The ids of strangers' requests whose text was removed by a secret purge or a legal takedown (docs/requests.md,
-- "Removing a request's text"), never a word of one. `removal` is the entry of mek_action that asked for it. They are
-- kept so that a database restored to an earlier time can have them removed again.
CREATE TABLE mek_request_deleted (
    id         bigint PRIMARY KEY,
    removed_ms bigint NOT NULL,
    removal    bigint NOT NULL
);
