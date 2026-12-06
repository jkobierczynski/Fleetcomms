-- Build step 5: group kinds and locks, who runs a channel, who is in which group,
-- mutes and kicks, and op templates.

ALTER TABLE groups ADD COLUMN kind TEXT NOT NULL DEFAULT 'squad';     -- 'squad' or 'command'
ALTER TABLE groups ADD COLUMN locked INTEGER NOT NULL DEFAULT 0;      -- only assigned members
ALTER TABLE groups ADD COLUMN monitor_allowed INTEGER NOT NULL DEFAULT 1;
-- At most one command net per channel.
CREATE UNIQUE INDEX groups_one_command_net ON groups(channel_id) WHERE kind = 'command';

-- Fleet command members appointed to run a channel. Org admins run every channel.
CREATE TABLE channel_commanders (
    channel_id   TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    user_id      TEXT NOT NULL REFERENCES users(id),
    appointed_by TEXT NOT NULL,
    appointed_at INTEGER NOT NULL,
    PRIMARY KEY (channel_id, user_id)
);

-- Each member's primary group in a channel (one per channel).
CREATE TABLE assignments (
    user_id     TEXT NOT NULL REFERENCES users(id),
    channel_id  TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    group_id    TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    is_lead     INTEGER NOT NULL DEFAULT 0,
    assigned_by TEXT NOT NULL,                 -- the user themselves for a self-join
    assigned_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, channel_id)
);
CREATE INDEX assignments_group ON assignments(group_id);

-- Mutes and kicks, per channel. A kicked member may only come back when
-- someone who runs the channel assigns them again.
CREATE TABLE channel_flags (
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    user_id    TEXT NOT NULL REFERENCES users(id),
    muted      INTEGER NOT NULL DEFAULT 0,
    kicked     INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (channel_id, user_id)
);

-- Saved group layouts ("Mining op": Command net, Escort, Mining, Hauling).
CREATE TABLE templates (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    groups     TEXT NOT NULL,                  -- JSON array of {name, kind}
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
