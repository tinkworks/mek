-- What an account may do in a tenant (crates/mek-accounts/src/grants.rs, docs/accounts.md). New tables and a nullable
-- column the version before never reads, so it keeps working.
CREATE TABLE mek_account_grant (
    account  text   NOT NULL REFERENCES mek_account (id) ON DELETE CASCADE,
    tenant   text   NOT NULL,
    role     text   NOT NULL CHECK (role IN ('read', 'triage', 'write', 'maintain', 'admin')),
    actor    text   NOT NULL,
    at_ms    bigint NOT NULL,
    PRIMARY KEY (account, tenant)
);
CREATE INDEX mek_account_grant_tenant ON mek_account_grant (tenant);
-- Every change of a role: `role` is null when it was taken away. It names accounts by id only and outlives them, as the
-- settings' audit log does, so it refers to no account.
CREATE TABLE mek_account_grant_log (
    id       bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant   text   NOT NULL,
    account  text   NOT NULL,
    role     text,
    actor    text   NOT NULL,
    at_ms    bigint NOT NULL
);
CREATE INDEX mek_account_grant_log_tenant ON mek_account_grant_log (tenant, id);
-- The account whose app session a row is, so that deleting the account deletes it. Null for a person of MEK_API_TOKENS.
ALTER TABLE mek_app_session ADD COLUMN account text REFERENCES mek_account (id) ON DELETE CASCADE;
CREATE INDEX mek_app_session_account ON mek_app_session (account);
