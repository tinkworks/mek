ALTER TABLE mek_issue
    DROP CONSTRAINT mek_issue_accepted,
    DROP COLUMN accepted_entry,
    DROP COLUMN accepted;
