-- GitHub's numeric id of the developer who started a box run: `who` is their login, for display. Null for the operator's
-- runs and for a box token from before tokens had the id. The version before leaves it null and reads `who` as it did.
ALTER TABLE mek_box_run ADD COLUMN who_id bigint;
