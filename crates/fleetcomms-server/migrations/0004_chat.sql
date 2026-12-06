-- Build step 6: chat groups. Rooms for the org, channels, command nets and
-- voice groups are created from the voice structure (ids derived from it);
-- ad-hoc groups and direct chats are created by members.

CREATE TABLE chat_rooms (
    id             TEXT PRIMARY KEY,            -- 'announcements', 'org', 'c_<channel>', 'k_<channel>', 'g_<group>', 'a_…', 'd_…'
    kind           TEXT NOT NULL,
    ref            TEXT NOT NULL DEFAULT '',    -- channel or group id; 'userA|userB' for direct chats
    name           TEXT NOT NULL DEFAULT '',    -- ad-hoc groups only; others are named from the voice structure
    created_by     TEXT NOT NULL DEFAULT '',
    slow_mode_secs INTEGER NOT NULL DEFAULT 0,
    retention_days INTEGER,                     -- NULL keeps messages
    archived       INTEGER NOT NULL DEFAULT 0,
    created_at     INTEGER NOT NULL,
    UNIQUE (kind, ref)
);

-- Members of ad-hoc groups and direct chats (other rooms derive membership).
CREATE TABLE chat_members (
    room_id   TEXT NOT NULL REFERENCES chat_rooms(id) ON DELETE CASCADE,
    user_id   TEXT NOT NULL REFERENCES users(id),
    added_by  TEXT NOT NULL,
    joined_at INTEGER NOT NULL,
    PRIMARY KEY (room_id, user_id)
);
CREATE INDEX chat_members_user ON chat_members(user_id);

CREATE TABLE chat_messages (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    room_id   TEXT NOT NULL REFERENCES chat_rooms(id) ON DELETE CASCADE,
    author_id TEXT NOT NULL REFERENCES users(id),
    body      TEXT NOT NULL,
    at        INTEGER NOT NULL,
    pinned    INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX chat_messages_room ON chat_messages(room_id, id);

-- Who may not post in a room until when (unix seconds).
CREATE TABLE chat_mutes (
    room_id TEXT NOT NULL REFERENCES chat_rooms(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id),
    until   INTEGER NOT NULL,
    PRIMARY KEY (room_id, user_id)
);
