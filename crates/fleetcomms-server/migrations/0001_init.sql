-- Accounts. Discord accounts are keyed by snowflake; local accounts come from
-- invite codes (players without Discord, break-glass admins).
CREATE TABLE users (
    id                TEXT PRIMARY KEY,            -- 'discord:<snowflake>' or 'local:<uuid>'
    discord_id        TEXT UNIQUE,
    display_name      TEXT NOT NULL,
    role              TEXT NOT NULL,               -- AppRole, last known snapshot
    role_checked_at   INTEGER NOT NULL,            -- when the role was last confirmed with Discord
    device_public_key BLOB,                        -- Ed25519, bound on first login
    disabled          INTEGER NOT NULL DEFAULT 0,  -- left the guild, banned, or removed by an admin
    created_at        INTEGER NOT NULL
);

-- One row per signed-in device session. Refresh tokens are single use: every
-- refresh replaces refresh_hash.
CREATE TABLE sessions (
    id           TEXT PRIMARY KEY,
    user_id      TEXT NOT NULL REFERENCES users(id),
    refresh_hash BLOB NOT NULL UNIQUE,
    expires_at   INTEGER NOT NULL,
    revoked      INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL
);
CREATE INDEX sessions_user ON sessions(user_id);

-- OAuth state between /auth/discord/start and the Discord callback.
CREATE TABLE oauth_states (
    state        TEXT PRIMARY KEY,
    client_port  INTEGER NOT NULL,
    client_state TEXT NOT NULL,
    expires_at   INTEGER NOT NULL
);

-- One-time codes handed to the client's 127.0.0.1 listener after login.
CREATE TABLE login_codes (
    code_hash  BLOB PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users(id),
    expires_at INTEGER NOT NULL
);

CREATE TABLE invites (
    code_hash   BLOB PRIMARY KEY,
    role        TEXT NOT NULL,
    created_by  TEXT NOT NULL,
    expires_at  INTEGER NOT NULL,
    redeemed_by TEXT,
    redeemed_at INTEGER
);

-- A channel is one operation or space; a group is a net inside it, and one LiveKit room.
CREATE TABLE channels (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
);

CREATE TABLE groups (
    id              TEXT PRIMARY KEY,
    channel_id      TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    guests_may_talk INTEGER NOT NULL DEFAULT 0,
    created_at      INTEGER NOT NULL,
    UNIQUE (channel_id, name)
);

-- Who did what and when; visible to Org admins.
CREATE TABLE audit_log (
    id     INTEGER PRIMARY KEY AUTOINCREMENT,
    at     INTEGER NOT NULL,
    actor  TEXT NOT NULL,
    action TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT ''
);
