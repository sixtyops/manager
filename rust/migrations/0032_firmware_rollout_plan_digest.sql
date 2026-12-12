ALTER TABLE firmware_rollouts ADD COLUMN plan_digest TEXT NOT NULL DEFAULT '';
ALTER TABLE firmware_rollout_devices ADD COLUMN starting_version TEXT NOT NULL DEFAULT '';
