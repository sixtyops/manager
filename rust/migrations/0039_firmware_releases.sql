CREATE TABLE firmware_releases (
    vendor TEXT NOT NULL,
    family TEXT NOT NULL,
    version TEXT NOT NULL,
    channel TEXT NOT NULL CHECK (channel IN ('stable','beta')),
    checksum TEXT NOT NULL,
    sha256 TEXT UNIQUE REFERENCES firmware_artifacts(sha256) ON DELETE CASCADE,
    PRIMARY KEY (vendor, family, version)
) STRICT;
