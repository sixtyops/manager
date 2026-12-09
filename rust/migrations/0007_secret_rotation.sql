CREATE TABLE recovery_rotations (
    actor TEXT NOT NULL,
    operation_id INTEGER NOT NULL CHECK (operation_id > 0),
    generation INTEGER NOT NULL UNIQUE CHECK (generation > 1),
    PRIMARY KEY (actor, operation_id)
) WITHOUT ROWID;

CREATE TABLE secret_write_results (
    actor TEXT NOT NULL,
    secret_id TEXT NOT NULL,
    operation_id INTEGER NOT NULL CHECK (operation_id > 0),
    version INTEGER NOT NULL CHECK (version > 0),
    PRIMARY KEY (actor, secret_id, operation_id)
) WITHOUT ROWID;
