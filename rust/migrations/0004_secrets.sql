CREATE TABLE recovery_keyring (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    format INTEGER NOT NULL CHECK (format = 1),
    key_slot TEXT NOT NULL,
    generation INTEGER NOT NULL CHECK (generation > 0),
    wrapped_keyring TEXT NOT NULL,
    verified INTEGER NOT NULL CHECK (verified IN (0, 1))
);

CREATE TABLE secret_versions (
    secret_id TEXT NOT NULL,
    version INTEGER NOT NULL CHECK (version > 0),
    state TEXT NOT NULL CHECK (state IN ('pending', 'verified', 'retired')),
    generation INTEGER NOT NULL CHECK (generation > 0),
    ciphertext TEXT NOT NULL,
    PRIMARY KEY (secret_id, version)
) WITHOUT ROWID;

CREATE UNIQUE INDEX one_verified_secret_version
    ON secret_versions (secret_id) WHERE state = 'verified';

CREATE TABLE backup_exports (
    operation_id INTEGER PRIMARY KEY CHECK (operation_id > 0)
);
