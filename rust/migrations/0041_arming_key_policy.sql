-- Existing keys were registered with trusted attestation.
ALTER TABLE hardware_keys ADD COLUMN hardware_attested INTEGER NOT NULL DEFAULT 1
    CHECK (hardware_attested IN (0, 1));
