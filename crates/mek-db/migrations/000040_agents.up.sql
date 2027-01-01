-- What agents outside mek tell it about a repository (crates/mek-agents): the log of events, and the claims held.
-- New tables the version before never reads or writes. Every write takes an advisory lock for its repository.
-- `id` counts 1, 2, 3 in each repository. `agent` is NULL when a person acts themselves. `detail` is JSON.
-- `bytes` is what the event takes and `total_bytes` the sum up to and with it, dropped ones included: the write that
-- adds an event drops the oldest past the repository's caps by them, never the newest, so no `id` is used again.
CREATE TABLE mek_agent_event (
    tenant      text    NOT NULL,
    repository  text    NOT NULL,
    id          bigint  NOT NULL,
    at_ms       bigint  NOT NULL,
    agent       text,
    person      text    NOT NULL,
    grant_name  text    NOT NULL,
    kind        text    NOT NULL,
    about       text    NOT NULL,
    detail      text    NOT NULL,
    bytes       bigint  NOT NULL,
    total_bytes bigint  NOT NULL,
    PRIMARY KEY (tenant, repository, id)
);
CREATE INDEX mek_agent_event_about ON mek_agent_event (tenant, repository, about, id);

-- One row per subject someone claimed; over from `until_ms` on, and deleted by the next claim in the repository.
-- `id` is the event's that took it.
CREATE TABLE mek_agent_claim (
    tenant      text    NOT NULL,
    repository  text    NOT NULL,
    subject     text    NOT NULL,
    id          bigint  NOT NULL,
    note        text    NOT NULL,
    agent       text,
    person      text    NOT NULL,
    grant_name  text    NOT NULL,
    at_ms       bigint  NOT NULL,
    until_ms    bigint  NOT NULL,
    PRIMARY KEY (tenant, repository, subject)
);
