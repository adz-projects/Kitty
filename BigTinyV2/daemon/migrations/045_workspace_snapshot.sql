-- The folder listing a chat's prompt starts with. It was only in memory, so
-- the first message after a restart began with a new listing and the provider
-- read the whole chat again.
ALTER TABLE sessions ADD COLUMN workspace_snapshot TEXT;
ALTER TABLE sessions ADD COLUMN workspace_snapshot_cwd TEXT;
ALTER TABLE sessions ADD COLUMN workspace_snapshot_at DATETIME;
