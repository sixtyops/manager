ALTER TABLE firmware_rollouts ADD COLUMN start_utc_ms INTEGER;
ALTER TABLE firmware_rollouts ADD COLUMN scheduled INTEGER NOT NULL DEFAULT 0 CHECK (scheduled IN (0, 1));
