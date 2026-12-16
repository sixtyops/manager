ALTER TABLE hardware_keys ADD COLUMN dev_bench_key INTEGER NOT NULL DEFAULT 0
    CHECK (dev_bench_key IN (0, 1) AND (dev_bench_key = 0 OR hardware_attested = 0));
