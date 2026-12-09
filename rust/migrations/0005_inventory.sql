CREATE TABLE sites (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE CHECK (length(trim(name)) > 0),
    location TEXT,
    latitude REAL CHECK (latitude BETWEEN -90 AND 90),
    longitude REAL CHECK (longitude BETWEEN -180 AND 180)
);

CREATE TABLE devices (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ip TEXT NOT NULL UNIQUE,
    site_id INTEGER NOT NULL REFERENCES sites (id),
    vendor TEXT NOT NULL CHECK (length(trim(vendor)) > 0),
    model TEXT NOT NULL CHECK (length(trim(model)) > 0),
    role TEXT NOT NULL CHECK (role IN ('ap', 'cpe')),
    parent_device_id INTEGER,
    parent_role TEXT GENERATED ALWAYS AS ('ap') VIRTUAL,
    secret_id TEXT NOT NULL UNIQUE,
    secret_version INTEGER NOT NULL,
    UNIQUE (id, role),
    CHECK ((role = 'cpe') = (parent_device_id IS NOT NULL)),
    FOREIGN KEY (parent_device_id, parent_role) REFERENCES devices (id, role),
    FOREIGN KEY (secret_id, secret_version) REFERENCES secret_versions (secret_id, version)
);

CREATE INDEX devices_role_id ON devices (role, id);
CREATE INDEX devices_site_id ON devices (site_id);
CREATE INDEX devices_parent_id ON devices (parent_device_id);
