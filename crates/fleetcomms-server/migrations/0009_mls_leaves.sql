-- The server now checks every commit against what it really does, which
-- needs each member's leaf in the group's tree, and commits sent unencrypted
-- (as MLS public messages) so it can read them. Groups from before cannot be
-- checked: they are retired, and the next device to sync starts the room's
-- next generation. Chat keys of the old generations stay on the devices.
ALTER TABLE mls_members ADD COLUMN leaf INTEGER;

-- The last generation of rooms whose group was retired.
CREATE TABLE mls_retired (
    room       TEXT PRIMARY KEY,
    generation INTEGER NOT NULL
);
INSERT INTO mls_retired (room, generation) SELECT room, generation FROM mls_groups;
DELETE FROM mls_welcomes;
DELETE FROM mls_commits;
DELETE FROM mls_members;
DELETE FROM mls_groups;
DELETE FROM mls_requests;
UPDATE mls_key_packages SET reserved_room = NULL;
