CREATE TABLE recovery_rotations (
    operation_id INTEGER PRIMARY KEY CHECK (operation_id > 0),
    generation INTEGER NOT NULL UNIQUE CHECK (generation > 1)
);
