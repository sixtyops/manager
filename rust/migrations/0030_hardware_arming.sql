CREATE TABLE hardware_keys (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id),
    credential_id BLOB NOT NULL UNIQUE,
    public_key_sec1 BLOB NOT NULL,
    label TEXT NOT NULL,
    sign_count INTEGER NOT NULL DEFAULT 0,
    registered_at INTEGER NOT NULL DEFAULT (unixepoch()),
    revoked_at INTEGER
);
CREATE TABLE arming_challenges (
    id INTEGER PRIMARY KEY,
    challenge BLOB NOT NULL UNIQUE,
    user_id INTEGER NOT NULL REFERENCES users(id),
    purpose TEXT NOT NULL CHECK (purpose IN ('register','arm')),
    plan_digest TEXT,
    window_key TEXT,
    expires_at INTEGER NOT NULL,
    used_at INTEGER
);
CREATE TABLE armed_grants (
    id INTEGER PRIMARY KEY,
    plan_digest TEXT NOT NULL,
    window_key TEXT NOT NULL,
    key_id INTEGER NOT NULL REFERENCES hardware_keys(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    sign_count INTEGER NOT NULL,
    armed_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    consumed_at INTEGER,
    revoked_at INTEGER
);
