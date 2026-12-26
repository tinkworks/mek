-- Every change of a tenant's monthly limit (mek_machine_budget), written in the same transaction: who, when, the
-- limit before (NULL: none) and after. Append-only. A new table the version before never reads or writes: after a
-- rollback that version sets limits as it did, without an entry here.
CREATE TABLE mek_machine_limit_log (
    id               bigint  GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    at_ms            bigint  NOT NULL,
    actor            text    NOT NULL,
    tenant           text    NOT NULL,
    old_limit_cents  bigint,
    old_warns        boolean,
    new_limit_cents  bigint  NOT NULL,
    new_warns        boolean NOT NULL
);
CREATE INDEX mek_machine_limit_log_tenant ON mek_machine_limit_log (tenant, id);
