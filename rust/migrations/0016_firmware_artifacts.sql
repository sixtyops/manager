CREATE TABLE firmware_artifacts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sha256 TEXT NOT NULL UNIQUE
        CHECK (length(sha256) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
    filename TEXT NOT NULL CHECK (length(filename) BETWEEN 1 AND 255),
    size INTEGER NOT NULL CHECK (size BETWEEN 1 AND 524288000)
) STRICT;

CREATE TABLE firmware_approvals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sha256 TEXT NOT NULL REFERENCES firmware_artifacts (sha256),
    vendor TEXT NOT NULL CHECK (length(vendor) BETWEEN 1 AND 64),
    model TEXT NOT NULL CHECK (length(model) BETWEEN 1 AND 64),
    running_version TEXT NOT NULL CHECK (length(running_version) BETWEEN 1 AND 64),
    target_version TEXT NOT NULL CHECK (length(target_version) BETWEEN 1 AND 64),
    UNIQUE (sha256, vendor, model, running_version, target_version)
) STRICT;

CREATE TABLE firmware_pending_uploads (
    sha256 TEXT PRIMARY KEY
        CHECK (length(sha256) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*')
) STRICT;
