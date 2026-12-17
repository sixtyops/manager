CREATE TABLE firmware_family_targets (
    vendor TEXT NOT NULL,
    family TEXT NOT NULL,
    pin TEXT,
    allow_downgrade INTEGER NOT NULL DEFAULT 0 CHECK (allow_downgrade IN (0,1)),
    min_days_between_updates INTEGER NOT NULL DEFAULT 0 CHECK (min_days_between_updates BETWEEN 0 AND 365),
    security_override INTEGER NOT NULL DEFAULT 0 CHECK (security_override IN (0,1)),
    CHECK (pin IS NOT NULL OR (security_override=0 AND allow_downgrade=0)),
    PRIMARY KEY (vendor, family)
) STRICT;

WITH pins AS (
    SELECT substr(key, length('firmware.target.') + 1) AS name, value
    FROM settings WHERE key GLOB 'firmware.target.*.*'
)
INSERT INTO firmware_family_targets(vendor, family, pin, allow_downgrade)
SELECT substr(name, 1, instr(name, '.') - 1), substr(name, instr(name, '.') + 1),
       json_extract(value, '$[0]'), json_extract(value, '$[1]')
FROM pins;

DELETE FROM settings WHERE key GLOB 'firmware.target.*.*';

CREATE INDEX firmware_attempts_last_success ON firmware_attempts(device_id, updated_at DESC)
WHERE state='succeeded';
