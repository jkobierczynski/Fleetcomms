-- Whether a channel allows voice activation (otherwise push-to-talk only),
-- and whether someone has set themselves away.
ALTER TABLE channels ADD COLUMN voice_activation INTEGER NOT NULL DEFAULT 0;
ALTER TABLE users ADD COLUMN away INTEGER NOT NULL DEFAULT 0;
