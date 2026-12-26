-- Machines' bookings (crates/mek-machines, docs/design.md "The monthly limit" and "No machine lost or doubled"):
-- written before a machine is asked for, its id the machine's label. New tables the version before never reads.
CREATE TABLE mek_machine_budget (
    tenant        text   PRIMARY KEY,
    limit_cents   bigint NOT NULL CHECK (limit_cents >= 0),
    server_cents  bigint NOT NULL CHECK (server_cents >= 0)
);
CREATE TABLE mek_machine_booking (
    id          text   PRIMARY KEY,
    tenant      text   NOT NULL REFERENCES mek_machine_budget (tenant),
    job         text   NOT NULL,
    size        text   NOT NULL,
    most_cents  bigint NOT NULL CHECK (most_cents >= 0),
    month       text   NOT NULL,
    machine     text,
    cost_cents  bigint CHECK (cost_cents >= 0),
    closed      boolean NOT NULL DEFAULT false
);
CREATE INDEX mek_machine_booking_month ON mek_machine_booking (tenant, month);
CREATE INDEX mek_machine_booking_open ON mek_machine_booking (tenant) WHERE NOT closed;
