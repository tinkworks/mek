-- When a booking was made, in milliseconds since the Unix epoch: a mek that takes a running job over counts its time
-- from there. Null on the bookings from before this column: nothing says when. The version before inserts without it, so
-- the default, set after the column is there, fills it in.
ALTER TABLE mek_machine_booking ADD COLUMN booked_ms bigint;
ALTER TABLE mek_machine_booking ALTER COLUMN booked_ms SET DEFAULT floor(extract(epoch FROM now()) * 1000)::bigint;
