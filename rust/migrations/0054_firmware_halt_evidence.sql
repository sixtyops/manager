-- Append-only firmware halt evidence. Triggers write each row in the
-- transaction that changes the state, so no caller can skip one. Rows report
-- facts only. A missing row or field never proves that no write occurred.
-- A migration that rebuilds a source table must recreate its trigger.
ALTER TABLE firmware_attempts ADD COLUMN last_phase TEXT;
ALTER TABLE firmware_attempts ADD COLUMN observed_version TEXT;
ALTER TABLE firmware_rollout_devices ADD COLUMN result_reason TEXT;
ALTER TABLE firmware_rollout_devices ADD COLUMN claim_id INTEGER;

CREATE TABLE firmware_rollout_halt_evidence (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    rollout_id INTEGER NOT NULL REFERENCES firmware_rollouts(id),
    window_key TEXT NOT NULL,
    event TEXT NOT NULL,
    claim_id INTEGER,
    device_id INTEGER,
    attempt_id INTEGER,
    reason TEXT,
    attempt_outcome TEXT,
    last_phase TEXT,
    observed_version TEXT,
    recorded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX firmware_rollout_halt_evidence_rollout
ON firmware_rollout_halt_evidence(rollout_id, seq);

CREATE TRIGGER firmware_halt_evidence_no_update
BEFORE UPDATE ON firmware_rollout_halt_evidence
BEGIN SELECT RAISE(ABORT, 'firmware halt evidence is append-only'); END;

CREATE TRIGGER firmware_halt_evidence_no_delete
BEFORE DELETE ON firmware_rollout_halt_evidence
BEGIN SELECT RAISE(ABORT, 'firmware halt evidence is append-only'); END;

-- Keep the phase that the attempt left. Later recovery moves held to failed
-- and must not replace it.
CREATE TRIGGER firmware_attempt_last_phase
AFTER UPDATE OF state ON firmware_attempts
WHEN NEW.state IN ('held', 'failed') AND OLD.state NOT IN ('held', 'failed', 'succeeded')
BEGIN
    UPDATE firmware_attempts SET last_phase = OLD.state WHERE id = NEW.id;
END;

CREATE TRIGGER firmware_member_evidence
AFTER UPDATE OF status ON firmware_rollout_devices
WHEN NEW.status != OLD.status
BEGIN
    INSERT INTO firmware_rollout_halt_evidence
        (rollout_id, window_key, event, claim_id, device_id, attempt_id, reason,
         attempt_outcome, last_phase, observed_version)
    SELECT r.id, r.window_key, 'member_' || NEW.status, NEW.claim_id, NEW.device_id,
           NEW.attempt_id, NEW.result_reason, a.outcome, a.last_phase, a.observed_version
    FROM firmware_rollouts r
    LEFT JOIN firmware_attempts a ON a.id = NEW.attempt_id AND a.device_id = NEW.device_id
    WHERE r.id = NEW.rollout_id;
END;

CREATE TRIGGER firmware_rollout_held_evidence
AFTER UPDATE OF status ON firmware_rollouts
WHEN NEW.status = 'held' AND OLD.status != 'held'
BEGIN
    INSERT INTO firmware_rollout_halt_evidence
        (rollout_id, window_key, event, claim_id, device_id, attempt_id, reason,
         attempt_outcome, last_phase, observed_version)
    SELECT NEW.id, NEW.window_key, 'rollout_held', d.claim_id, NEW.held_device_id,
           d.attempt_id, NEW.held_reason, a.outcome, a.last_phase, a.observed_version
    FROM (SELECT 1)
    LEFT JOIN firmware_rollout_devices d
        ON d.rollout_id = NEW.id AND d.device_id = NEW.held_device_id
    LEFT JOIN firmware_attempts a ON a.id = d.attempt_id AND a.device_id = d.device_id;
    INSERT INTO audit_events (actor, request_id, action, target, detail_json)
    VALUES ('system', 'firmware-rollout-' || NEW.id, 'firmware.rollout.held', NEW.id,
            json_object('device_id', NEW.held_device_id, 'reason', NEW.held_reason,
                        'window_key', NEW.window_key));
END;
