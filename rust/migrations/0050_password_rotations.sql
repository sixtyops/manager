-- Local KDF seed per purpose. The seed value is a SecretStore secret
-- ('kdf-seed:' || seed_id, version 1). A new seed always gets a new seed_id.
CREATE TABLE password_kdf_seeds (
    purpose TEXT PRIMARY KEY CHECK (length(purpose) > 0),
    seed_id TEXT NOT NULL UNIQUE CHECK (length(seed_id) > 0)
) STRICT;

-- Last allocated KDF version per (seed_id, slot, purpose). Allocation commits
-- before derivation. Versions are never reused, so restore keeps the larger value.
CREATE TABLE password_kdf_versions (
    seed_id TEXT NOT NULL,
    slot TEXT NOT NULL CHECK (length(slot) > 0),
    purpose TEXT NOT NULL,
    last_version INTEGER NOT NULL CHECK (last_version > 0),
    PRIMARY KEY (seed_id, slot, purpose)
) STRICT, WITHOUT ROWID;

-- Write-ahead record for one device password rotation. NEW is staged as a pending
-- secret version before any device write; devices.secret_version keeps the
-- verified OLD version until a fenced cutover proves NEW.
CREATE TABLE password_rotations (
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    secret_id TEXT NOT NULL,
    old_secret_version INTEGER NOT NULL,
    new_secret_version INTEGER NOT NULL CHECK (new_secret_version > old_secret_version),
    source TEXT NOT NULL CHECK (source IN ('local')),
    seed_id TEXT NOT NULL,
    slot TEXT NOT NULL,
    purpose TEXT NOT NULL,
    -- NULL when OLD did not come from this seed and purpose.
    old_version INTEGER CHECK (old_version > 0),
    new_version INTEGER NOT NULL CHECK (new_version > coalesce(old_version, 0)),
    state TEXT NOT NULL CHECK (state IN (
        'staged', 'dispatched', 'recovery_pending', 'succeeded', 'no_effect', 'cancelled'
    )),
    pinned_fingerprint BLOB NOT NULL CHECK (length(pinned_fingerprint) = 32),
    expected_model TEXT NOT NULL,
    expected_role TEXT NOT NULL,
    expected_serial TEXT NOT NULL CHECK (expected_serial = slot),
    expected_firmware TEXT NOT NULL CHECK (length(expected_firmware) > 0),
    restore_epoch INTEGER NOT NULL CHECK (restore_epoch >= 0),
    probe_attempts_used INTEGER NOT NULL DEFAULT 0
        CHECK (probe_attempts_used BETWEEN 0 AND probe_budget),
    probe_budget INTEGER NOT NULL CHECK (probe_budget >= 0),
    next_probe_at INTEGER NOT NULL DEFAULT 0,
    created_by TEXT NOT NULL CHECK (length(created_by) > 0),
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    resolved_at INTEGER,
    CHECK ((state IN ('succeeded', 'no_effect', 'cancelled')) = (resolved_at IS NOT NULL)),
    FOREIGN KEY (secret_id, old_secret_version) REFERENCES secret_versions (secret_id, version),
    FOREIGN KEY (secret_id, new_secret_version) REFERENCES secret_versions (secret_id, version)
) STRICT;

CREATE UNIQUE INDEX password_rotations_one_unresolved ON password_rotations (device_id)
    WHERE state IN ('staged', 'dispatched', 'recovery_pending');
CREATE UNIQUE INDEX password_rotations_kdf_tuple
    ON password_rotations (seed_id, slot, purpose, new_version);
CREATE INDEX password_rotations_secret ON password_rotations (secret_id, state);

-- Quarantine: while a rotation is unresolved, keep the device address and credential
-- pointer fixed, keep the device row, and add no other secret version. Only a
-- terminal state releases these locks. A migration that rebuilds devices must
-- recreate the two device triggers.
CREATE TRIGGER password_rotation_locks_device_update
BEFORE UPDATE OF ip, secret_id, secret_version ON devices
WHEN EXISTS (
    SELECT 1 FROM password_rotations r WHERE r.device_id = OLD.id
        AND r.state IN ('staged', 'dispatched', 'recovery_pending')
)
BEGIN SELECT RAISE(ABORT, 'password rotation unresolved'); END;

CREATE TRIGGER password_rotation_locks_device_delete
BEFORE DELETE ON devices
WHEN EXISTS (
    SELECT 1 FROM password_rotations r WHERE r.device_id = OLD.id
        AND r.state IN ('staged', 'dispatched', 'recovery_pending')
)
BEGIN SELECT RAISE(ABORT, 'password rotation unresolved'); END;

CREATE TRIGGER password_rotation_locks_secret_versions
BEFORE INSERT ON secret_versions
WHEN EXISTS (
    SELECT 1 FROM password_rotations r WHERE r.secret_id = NEW.secret_id
        AND r.state IN ('staged', 'dispatched', 'recovery_pending')
)
BEGIN SELECT RAISE(ABORT, 'password rotation unresolved'); END;
