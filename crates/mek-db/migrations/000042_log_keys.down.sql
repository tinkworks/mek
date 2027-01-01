ALTER TABLE mek_box_run DROP COLUMN log_lost, DROP COLUMN log_masking, DROP COLUMN log_key;
DROP INDEX mek_run_job_log;
ALTER TABLE mek_run_job DROP COLUMN log_at, DROP COLUMN log_key, DROP COLUMN log;
