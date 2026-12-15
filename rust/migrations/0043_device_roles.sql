-- Roles are rows, not a CHECK list: a new role is one INSERT into device_roles.
-- A populated rebuild needs the isolated migration connection. Dropping devices
-- with foreign keys active would delete snapshots and clear write evidence.
CREATE TABLE device_roles (
    role TEXT PRIMARY KEY CHECK (role = lower(trim(role)) AND length(role) > 0)
) WITHOUT ROWID;
INSERT INTO device_roles (role) VALUES ('ap'), ('cpe'), ('router');

CREATE TEMP TABLE rebuild_guard (ok INTEGER NOT NULL CHECK (ok = 1));
INSERT INTO rebuild_guard SELECT NOT EXISTS (SELECT 1 FROM devices)
    OR (SELECT foreign_keys FROM pragma_foreign_keys) = 0;

CREATE TABLE devices_new (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ip TEXT NOT NULL UNIQUE,
    site_id INTEGER NOT NULL REFERENCES sites (id),
    vendor TEXT NOT NULL CHECK (length(trim(vendor)) > 0),
    model TEXT NOT NULL CHECK (length(trim(model)) > 0),
    role TEXT NOT NULL REFERENCES device_roles (role),
    parent_device_id INTEGER,
    parent_role TEXT GENERATED ALWAYS AS ('ap') VIRTUAL,
    secret_id TEXT NOT NULL UNIQUE,
    secret_version INTEGER NOT NULL,
    measured_status TEXT CHECK (measured_status IN ('online', 'offline')),
    observed_at INTEGER,
    last_seen_at INTEGER,
    pending_fingerprint BLOB CHECK (length(pending_fingerprint) = 32),
    poll_revision INTEGER NOT NULL DEFAULT 0,
    next_poll_at INTEGER NOT NULL DEFAULT 0,
    verified_serial TEXT,
    firmware_version TEXT,
    last_error TEXT,
    pinned_fingerprint BLOB CHECK (length(pinned_fingerprint) = 32),
    pin_approved_by TEXT,
    pin_approved_at INTEGER,
    last_poll_operation_key TEXT,
    observed_snmp_location TEXT,
    pin_transport TEXT NOT NULL DEFAULT 'tls'
        CHECK (pin_transport = 'tls' OR (
            pin_transport = 'ssh' AND role = 'router'
            AND vendor COLLATE NOCASE IN ('unknown', 'mikrotik')
            AND parent_device_id IS NULL
        )),
    UNIQUE (id, role),
    CHECK ((role = 'cpe') = (parent_device_id IS NOT NULL)),
    FOREIGN KEY (parent_device_id, parent_role) REFERENCES devices_new (id, role),
    FOREIGN KEY (secret_id, secret_version) REFERENCES secret_versions (secret_id, version)
);

INSERT INTO devices_new
SELECT id, ip, site_id, vendor, model, role, parent_device_id, secret_id, secret_version,
       measured_status, observed_at, last_seen_at, pending_fingerprint, poll_revision,
       next_poll_at, verified_serial, firmware_version, last_error, pinned_fingerprint,
       pin_approved_by, pin_approved_at, last_poll_operation_key, observed_snmp_location,
       pin_transport
FROM devices;

-- Keep deleted IDs reserved even if inventory is empty.
DELETE FROM sqlite_sequence WHERE name = 'devices_new';
INSERT INTO sqlite_sequence SELECT 'devices_new', seq FROM sqlite_sequence WHERE name = 'devices';

DROP VIEW inventory_device_state;
DROP TABLE devices;
ALTER TABLE devices_new RENAME TO devices;
CREATE INDEX devices_role_id ON devices (role, id);
CREATE INDEX devices_site_id ON devices (site_id);
CREATE INDEX devices_parent_id ON devices (parent_device_id);

CREATE VIEW inventory_device_state AS
SELECT id, ip, site_id, vendor, model, role, parent_device_id, last_seen_at,
       observed_at + 180 AS expires_at,
       CASE WHEN unixepoch() < observed_at + 180 THEN measured_status
            ELSE 'unknown' END AS status
FROM devices;

INSERT INTO rebuild_guard SELECT NOT EXISTS (SELECT 1 FROM pragma_foreign_key_check(NULL, 'main'));
DROP TABLE rebuild_guard;
