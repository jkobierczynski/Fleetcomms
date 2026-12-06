-- Chat admin rules and pictures.

-- 0: only the chat's admins write. Pictures are for admins unless allowed.
ALTER TABLE chat_rooms ADD COLUMN members_may_post INTEGER NOT NULL DEFAULT 1;
ALTER TABLE chat_rooms ADD COLUMN members_may_post_pictures INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chat_rooms ADD COLUMN max_picture_kb INTEGER NOT NULL DEFAULT 1024;

-- A picture belongs to one message and goes with it (delete, retention,
-- a dissolved group).
CREATE TABLE chat_pictures (
    message_id INTEGER PRIMARY KEY REFERENCES chat_messages(id) ON DELETE CASCADE,
    mime       TEXT NOT NULL,
    bytes      BLOB NOT NULL
);
