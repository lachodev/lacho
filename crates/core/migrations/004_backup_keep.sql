-- How many backups to keep for a target. 0 means keep all of them.
ALTER TABLE backup_schedules ADD COLUMN keep INTEGER NOT NULL DEFAULT 0;
