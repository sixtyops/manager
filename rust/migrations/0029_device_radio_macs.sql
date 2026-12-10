CREATE TABLE device_radio_macs (
    device_id INTEGER NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    mac TEXT NOT NULL,
    PRIMARY KEY (device_id, mac)
);

CREATE INDEX device_radio_macs_mac ON device_radio_macs (mac, device_id);
