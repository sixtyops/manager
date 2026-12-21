CREATE TABLE ap_peer_hints (
    device_id INTEGER PRIMARY KEY,
    ap_id INTEGER NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    mac TEXT NOT NULL,
    ip TEXT NOT NULL,
    model TEXT,
    firmware TEXT,
    system_name TEXT,
    FOREIGN KEY (device_id, mac) REFERENCES device_radio_macs(device_id, mac) ON DELETE CASCADE
);
