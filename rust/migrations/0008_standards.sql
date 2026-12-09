CREATE TABLE standard_assignments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_level TEXT NOT NULL CHECK (scope_level IN ('global', 'vendor', 'model', 'site', 'ap', 'cpe')),
    scope_id TEXT NOT NULL CHECK (length(scope_id) > 0),
    field TEXT NOT NULL CHECK (length(field) > 0),
    value_json TEXT,
    secret_id TEXT,
    secret_version INTEGER,
    revision INTEGER NOT NULL DEFAULT 1 CHECK (revision > 0),
    actor TEXT NOT NULL,
    at INTEGER NOT NULL DEFAULT (unixepoch()),
    site_id INTEGER GENERATED ALWAYS AS (
        CASE WHEN scope_level = 'site' THEN CAST(scope_id AS INTEGER) END
    ) VIRTUAL REFERENCES sites (id),
    device_id INTEGER GENERATED ALWAYS AS (
        CASE WHEN scope_level IN ('ap', 'cpe') THEN CAST(scope_id AS INTEGER) END
    ) VIRTUAL,
    UNIQUE (scope_level, scope_id, field),
    CHECK (scope_level != 'global' OR scope_id = 'all'),
    CHECK (site_id IS NULL OR (site_id > 0 AND scope_id = CAST(site_id AS TEXT))),
    CHECK (device_id IS NULL OR (device_id > 0 AND scope_id = CAST(device_id AS TEXT))),
    CHECK (
        (value_json IS NOT NULL AND json_valid(value_json)
         AND secret_id IS NULL AND secret_version IS NULL)
        OR (value_json IS NULL AND secret_id IS NOT NULL AND secret_version IS NOT NULL)
    ),
    FOREIGN KEY (device_id, scope_level) REFERENCES devices (id, role),
    FOREIGN KEY (secret_id, secret_version) REFERENCES secret_versions (secret_id, version)
);

CREATE INDEX standard_assignments_site ON standard_assignments (site_id);
CREATE INDEX standard_assignments_device ON standard_assignments (device_id, scope_level);
CREATE INDEX standard_assignments_secret ON standard_assignments (secret_id, secret_version);
