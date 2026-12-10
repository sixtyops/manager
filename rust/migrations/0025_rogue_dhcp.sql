CREATE TABLE rogue_dhcp_incidents (
    id INTEGER PRIMARY KEY,
    operation_key TEXT NOT NULL UNIQUE CHECK (length(operation_key) BETWEEN 1 AND 128),
    device_id INTEGER NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    site_id INTEGER NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    state TEXT NOT NULL CHECK (state IN ('clear', 'detected', 'cleared')),
    rogue_server_ip TEXT,
    evidence_count INTEGER NOT NULL DEFAULT 1 CHECK (evidence_count >= 1),
    detected_at_ms INTEGER,
    cleared_at_ms INTEGER,
    last_evidence_at_ms INTEGER NOT NULL,
    CHECK (state != 'detected' OR (rogue_server_ip IS NOT NULL AND detected_at_ms IS NOT NULL)),
    CHECK (state != 'cleared' OR cleared_at_ms IS NOT NULL)
) STRICT;
CREATE UNIQUE INDEX rogue_dhcp_one_active_per_device
    ON rogue_dhcp_incidents (device_id) WHERE state = 'detected';
CREATE INDEX rogue_dhcp_device_latest
    ON rogue_dhcp_incidents (device_id, id DESC);
