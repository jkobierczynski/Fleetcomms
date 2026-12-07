-- Build step 7: end-to-end encryption. The server is the MLS delivery
-- service; it never holds a key. A "room" here is a chat room id or a LiveKit
-- room name ('fc_…').

-- Key packages devices uploaded for others to add them with. Single use:
-- one is set aside for a room when a member is told to add the device, and
-- deleted once a commit adds it.
CREATE TABLE mls_key_packages (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id     TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    identity    TEXT NOT NULL,
    data        BLOB NOT NULL,
    reserved_room TEXT,
    created_at  INTEGER NOT NULL
);
CREATE INDEX mls_key_packages_identity ON mls_key_packages(identity);

-- The current group of each room.
CREATE TABLE mls_groups (
    room       TEXT PRIMARY KEY,
    group_id   TEXT NOT NULL UNIQUE,
    generation INTEGER NOT NULL,
    epoch      INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

-- Devices in each group, as accepted commits say.
CREATE TABLE mls_members (
    group_id TEXT NOT NULL REFERENCES mls_groups(group_id) ON DELETE CASCADE,
    identity TEXT NOT NULL,
    user_id  TEXT NOT NULL,
    PRIMARY KEY (group_id, identity)
);
CREATE INDEX mls_members_user ON mls_members(user_id);

-- Commits in order: `epoch` is the epoch the commit was made in.
CREATE TABLE mls_commits (
    group_id TEXT NOT NULL REFERENCES mls_groups(group_id) ON DELETE CASCADE,
    epoch    INTEGER NOT NULL,
    data     BLOB NOT NULL,
    at       INTEGER NOT NULL,
    PRIMARY KEY (group_id, epoch)
);

-- Welcomes waiting for added devices.
CREATE TABLE mls_welcomes (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    group_id TEXT NOT NULL REFERENCES mls_groups(group_id) ON DELETE CASCADE,
    identity TEXT NOT NULL,
    epoch    INTEGER NOT NULL,
    data     BLOB NOT NULL
);
CREATE INDEX mls_welcomes_identity ON mls_welcomes(identity);

-- Devices waiting to be added to a room's group (or re-added: `rejoin`).
CREATE TABLE mls_requests (
    room     TEXT NOT NULL,
    identity TEXT NOT NULL,
    user_id  TEXT NOT NULL,
    rejoin   INTEGER NOT NULL DEFAULT 0,
    at       INTEGER NOT NULL,
    PRIMARY KEY (room, identity)
);

-- Which key sealed a message (NULL: plain text from before encryption).
ALTER TABLE chat_messages ADD COLUMN mls_group TEXT;
ALTER TABLE chat_messages ADD COLUMN mls_epoch INTEGER;
