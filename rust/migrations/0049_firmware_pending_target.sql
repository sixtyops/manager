-- A pinned release waits here until its image is downloaded and verified.
-- `pin` holds only a verified SHA-256. A pending row never has a `pin`.
CREATE TABLE firmware_family_targets_new (
    vendor TEXT NOT NULL,
    family TEXT NOT NULL,
    pin TEXT,
    allow_downgrade INTEGER NOT NULL DEFAULT 0 CHECK (allow_downgrade IN (0,1)),
    min_days_between_updates INTEGER NOT NULL DEFAULT 0 CHECK (min_days_between_updates BETWEEN 0 AND 365),
    security_override INTEGER NOT NULL DEFAULT 0 CHECK (security_override IN (0,1)),
    pending_version TEXT CHECK (length(pending_version) BETWEEN 1 AND 64),
    pending_checksum TEXT CHECK (length(pending_checksum) <= 64),
    pending_state TEXT CHECK (pending_state IN ('downloading','verify_failed')),
    pending_error TEXT CHECK (length(pending_error) <= 120),
    pending_generation INTEGER NOT NULL DEFAULT 0,
    CHECK ((pending_version IS NULL) = (pending_state IS NULL)),
    CHECK ((pending_version IS NULL) = (pending_checksum IS NULL)),
    CHECK (pending_version IS NULL OR (pin IS NULL AND security_override=0)),
    CHECK (pending_state='verify_failed' OR pending_error IS NULL),
    CHECK (pin IS NOT NULL OR pending_version IS NOT NULL OR (security_override=0 AND allow_downgrade=0)),
    PRIMARY KEY (vendor, family)
) STRICT;

INSERT INTO firmware_family_targets_new
    (vendor, family, pin, allow_downgrade, min_days_between_updates, security_override)
SELECT vendor, family, pin, allow_downgrade, min_days_between_updates, security_override
FROM firmware_family_targets;

DROP TABLE firmware_family_targets;
ALTER TABLE firmware_family_targets_new RENAME TO firmware_family_targets;
