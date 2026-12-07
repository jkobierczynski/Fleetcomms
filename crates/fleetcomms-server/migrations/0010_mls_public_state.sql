-- The server keeps each group's public MLS state (ratchet tree, group
-- context, transcript hash; no secrets) and verifies every commit against
-- it, signature included, before it moves the group on. Groups from before
-- have no such state: they are retired like in 0009, and each room starts
-- its next generation.
ALTER TABLE mls_groups ADD COLUMN public_state BLOB;

INSERT INTO mls_retired (room, generation) SELECT room, generation FROM mls_groups
    WHERE true
    ON CONFLICT (room) DO UPDATE SET generation = excluded.generation;
DELETE FROM mls_welcomes;
DELETE FROM mls_commits;
DELETE FROM mls_members;
DELETE FROM mls_groups;
DELETE FROM mls_requests;
UPDATE mls_key_packages SET reserved_room = NULL;
