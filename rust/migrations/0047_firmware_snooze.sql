ALTER TABLE devices ADD COLUMN firmware_snooze_until INTEGER;
ALTER TABLE devices ADD COLUMN firmware_snooze_reason TEXT
    CHECK (length(firmware_snooze_reason) <= 120);
ALTER TABLE sites ADD COLUMN firmware_snooze_until INTEGER;
ALTER TABLE sites ADD COLUMN firmware_snooze_reason TEXT
    CHECK (length(firmware_snooze_reason) <= 120);

CREATE VIEW active_firmware_snoozes AS
WITH deadlines AS (
    SELECT d.id AS device_id,
           max(coalesce(d.firmware_snooze_until, 0),
               coalesce(p.firmware_snooze_until, 0),
               coalesce(s.firmware_snooze_until, 0)) AS snooze_until,
           d.firmware_snooze_until AS own_until, d.firmware_snooze_reason AS own_reason,
           p.firmware_snooze_until AS parent_until, p.firmware_snooze_reason AS parent_reason,
           s.firmware_snooze_reason AS site_reason
    FROM devices d
    JOIN sites s ON s.id = d.site_id
    LEFT JOIN devices p ON p.id = d.parent_device_id AND p.role = 'ap'
)
SELECT device_id, snooze_until,
       CASE snooze_until WHEN own_until THEN own_reason
                         WHEN parent_until THEN parent_reason
                         ELSE site_reason END AS snooze_reason
FROM deadlines WHERE snooze_until > unixepoch();
