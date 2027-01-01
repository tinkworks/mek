DELETE FROM mek_app_session WHERE account IS NOT NULL;
DROP INDEX mek_app_session_account;
ALTER TABLE mek_app_session DROP COLUMN account;
DROP TABLE mek_account_grant_log;
DROP TABLE mek_account_grant;
