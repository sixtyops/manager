CREATE TABLE recovery_restores (
    id INTEGER PRIMARY KEY,
    operation_id INTEGER NOT NULL UNIQUE CHECK (operation_id > 0),
    backup_id INTEGER NOT NULL CHECK (backup_id > 0),
    generation INTEGER NOT NULL CHECK (generation > 0)
) STRICT;
