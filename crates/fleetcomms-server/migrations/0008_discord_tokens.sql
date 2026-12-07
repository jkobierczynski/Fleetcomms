-- Discord sign-in tokens, kept so the server can re-check roles without a
-- bot. Sealed with a key derived from the token secret; never sent anywhere
-- but Discord.
CREATE TABLE discord_tokens (
    user_id          TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    sealed           BLOB NOT NULL,
    access_expires_at INTEGER NOT NULL
);
