-- Exists already if the Django app has migrated the database
ALTER TABLE clipping_manager_donationconfig
    ADD COLUMN IF NOT EXISTS show_above_percentage smallint NOT NULL DEFAULT 0 CHECK (show_above_percentage >= 0);
