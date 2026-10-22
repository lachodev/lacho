-- When the process should back up an addon or the platform.
-- target is "platform" or "app/<app_id>/<kind>". every_secs 0 is not stored.
CREATE TABLE backup_schedules (
    target TEXT PRIMARY KEY NOT NULL,
    every_secs INTEGER NOT NULL,
    last_run TEXT
);
