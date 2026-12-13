-- Existing approvals and pending certificates belong to TLS on port 443.
-- SSH keys belong to port 22 and can only identify a standalone router.
ALTER TABLE devices ADD COLUMN pin_transport TEXT NOT NULL DEFAULT 'tls'
    CHECK (pin_transport = 'tls' OR (
        pin_transport = 'ssh' AND role = 'router'
        AND vendor COLLATE NOCASE IN ('unknown', 'mikrotik')
        AND parent_device_id IS NULL
    ));
