-- Exists already if the Django app has migrated the database. That migration also estimates the dates of
-- recent clippings, here they stay empty.
ALTER TABLE clipping_manager_clipping ADD COLUMN IF NOT EXISTS created_at timestamptz;
