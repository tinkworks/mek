-- Whether a tenant's monthly limit only warns: past it mek books on and says so (docs/design.md, "The monthly limit").
-- The version before never names the column, so its writes keep the default or what is there: a cap unless told.
ALTER TABLE mek_machine_budget ADD COLUMN warns boolean NOT NULL DEFAULT false;
