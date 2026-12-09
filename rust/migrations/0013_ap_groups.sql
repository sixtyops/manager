CREATE TABLE ap_groups (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE CHECK (length(trim(name)) > 0),
    revision INTEGER NOT NULL DEFAULT 1 CHECK (revision > 0)
);

CREATE TABLE ap_group_memberships (
    ap_id INTEGER PRIMARY KEY,
    group_id INTEGER NOT NULL REFERENCES ap_groups (id),
    role TEXT GENERATED ALWAYS AS ('ap') VIRTUAL,
    FOREIGN KEY (ap_id, role) REFERENCES devices (id, role)
) WITHOUT ROWID;

CREATE INDEX ap_group_memberships_group ON ap_group_memberships (group_id);

ALTER TABLE standard_assignments RENAME TO previous_standard_assignments;

CREATE TABLE standard_assignments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_level TEXT NOT NULL CHECK (scope_level IN ('global', 'vendor', 'model', 'site', 'ap_group', 'ap', 'cpe')),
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
    ap_group_id INTEGER GENERATED ALWAYS AS (
        CASE WHEN scope_level = 'ap_group' THEN CAST(scope_id AS INTEGER) END
    ) VIRTUAL REFERENCES ap_groups (id),
    device_id INTEGER GENERATED ALWAYS AS (
        CASE WHEN scope_level IN ('ap', 'cpe') THEN CAST(scope_id AS INTEGER) END
    ) VIRTUAL,
    UNIQUE (scope_level, scope_id, field),
    CHECK (scope_level != 'global' OR scope_id = 'all'),
    CHECK (site_id IS NULL OR (site_id > 0 AND scope_id = CAST(site_id AS TEXT))),
    CHECK (ap_group_id IS NULL OR (ap_group_id > 0 AND scope_id = CAST(ap_group_id AS TEXT))),
    CHECK (device_id IS NULL OR (device_id > 0 AND scope_id = CAST(device_id AS TEXT))),
    CHECK (
        (value_json IS NOT NULL AND json_valid(value_json)
         AND secret_id IS NULL AND secret_version IS NULL)
        OR (value_json IS NULL AND secret_id IS NOT NULL AND secret_version IS NOT NULL)
    ),
    FOREIGN KEY (device_id, scope_level) REFERENCES devices (id, role),
    FOREIGN KEY (secret_id, secret_version) REFERENCES secret_versions (secret_id, version)
);

INSERT INTO standard_assignments (
    id, scope_level, scope_id, field, value_json, secret_id, secret_version, revision, actor, at
)
SELECT id, scope_level, scope_id, field, value_json, secret_id, secret_version, revision, actor, at
FROM previous_standard_assignments;

-- Keep deleted assignment IDs reserved across the migration.
DELETE FROM sqlite_sequence WHERE name = 'standard_assignments';
UPDATE sqlite_sequence SET name = 'standard_assignments'
WHERE name = 'previous_standard_assignments';

DROP TABLE previous_standard_assignments;

CREATE INDEX standard_assignments_site ON standard_assignments (site_id);
CREATE INDEX standard_assignments_device ON standard_assignments (device_id, scope_level);
CREATE INDEX standard_assignments_secret ON standard_assignments (secret_id, secret_version);
CREATE INDEX standard_assignments_ap_group ON standard_assignments (ap_group_id);
