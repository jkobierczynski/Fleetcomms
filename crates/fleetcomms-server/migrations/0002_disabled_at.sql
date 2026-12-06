-- When access was removed. A membership check that started before this moment
-- is stale and must not re-enable the account.
ALTER TABLE users ADD COLUMN disabled_at INTEGER;
