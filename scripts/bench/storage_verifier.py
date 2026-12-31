"""Verify a frozen workload's SQLite storage with host libraries."""

import hashlib
import hmac
import json
import os
import resource
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

from cryptography.fernet import Fernet, MultiFernet


def _compact(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode("ascii")


def _expected_payload(fixture, device, comparison_key):
    """Return the scrubbed config and the exact payload that the manager must store."""
    config = json.loads(fixture)
    tags = {}
    for index, user in enumerate(config["system"]["users"]):
        path = f"/system/users/{index}/password"
        message = device.to_bytes(8, "big") + path.encode("ascii") + b"\0" + _compact(user["password"])
        tags[path] = list(hmac.digest(comparison_key, message, "sha256"))
        user["password"] = "[redacted]"
    return _compact(config), _compact({"config": config, "tags": tags})


def _snapshot_keys(conn, recovery_key):
    rows = conn.execute("SELECT generation, wrapped_keyring, verified FROM main.recovery_keyring LIMIT 2").fetchall()
    if len(rows) != 1 or rows[0][2] != 1:
        raise ValueError("workload keyring is not verified")
    generation, wrapped, _ = rows[0]
    keyring = json.loads(Fernet(recovery_key).decrypt(wrapped.encode("ascii")))
    if keyring["generation"] != generation:
        raise ValueError("workload keyring generation differs")
    return generation, MultiFernet([Fernet(key) for key in keyring["keys"]])


def verify(directory, fixtures):
    database = (directory / "bench.db").as_uri()
    recovery_key = (directory / "bench.key").read_bytes()
    comparison_key = hashlib.sha256(b"manager.snapshot-comparison.v1:" + recovery_key).digest()
    with (directory / "bench.db-wal").open("rb") as stream:
        header = stream.read(32)
    if len(header) != 32 or header[:4] not in (b"\x37\x7f\x06\x82", b"\x37\x7f\x06\x83"):
        raise ValueError("invalid SQLite WAL header")

    with closing(sqlite3.connect(database + "?mode=ro&immutable=1", uri=True)) as base:
        base.execute("PRAGMA trusted_schema=OFF")
        if base.execute("SELECT 1 FROM main.config_snapshots LIMIT 1").fetchone():
            raise ValueError("snapshots reached the database before WAL verification")

    with closing(sqlite3.connect(database + "?mode=ro", uri=True, timeout=0)) as conn:
        conn.execute("PRAGMA trusted_schema=OFF")
        conn.execute("PRAGMA temp_store=MEMORY")
        if conn.execute("PRAGMA journal_mode").fetchone() != ("wal",):
            raise ValueError("workload database is outside WAL mode")
        if conn.execute("PRAGMA quick_check(1)").fetchone() != ("ok",):
            raise ValueError("workload database integrity check failed")

        required = {"recovery_keyring", "devices", "config_snapshots"}
        tables = {name for schema, name, kind, *_ in conn.execute("PRAGMA main.table_list")
                  if schema == "main" and kind == "table"}
        if not required <= tables:
            raise ValueError("workload database is missing a required table")

        expected = {int(ip.rsplit(".", 1)[1]): ip for ip in fixtures}
        devices = conn.execute("SELECT id, ip, vendor FROM main.devices LIMIT ?", (len(expected) + 1,)).fetchall()
        if (len(devices) != len(expected)
                or set(devices) != {(device, ip, "tachyon") for device, ip in expected.items()}):
            raise ValueError("workload device set differs from the fixture set")

        generation, keys = _snapshot_keys(conn, recovery_key)
        for row, device, captured_at, version, digest, row_generation, token in conn.execute(
            "SELECT id, device_id, captured_at, schema_version, config_hash, generation, ciphertext"
            " FROM main.config_snapshots"
        ):
            if device not in expected or version != 1 or row_generation != generation:
                raise ValueError("unexpected workload snapshot")
            config, payload = _expected_payload(fixtures[expected.pop(device)], device, comparison_key)
            context = f"manager.config:1:{device}:{row}:{captured_at}:{digest}:".encode("ascii")
            if (hashlib.sha256(config).hexdigest() != digest
                    or keys.decrypt(token.encode("ascii")) != context + payload):
                raise ValueError("workload snapshot differs from its fixture")
        if expected:
            raise ValueError("workload snapshots are incomplete")


if __name__ == "__main__":
    if not os.getuid() or not os.geteuid() or not os.getgid() or not os.getegid():
        raise SystemExit("storage verifier requires an unprivileged user")
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    resource.setrlimit(resource.RLIMIT_AS, (256 << 20, 256 << 20))
    resource.setrlimit(resource.RLIMIT_FSIZE, (1 << 20, 1 << 20))
    verify(Path.cwd(), json.load(sys.stdin))
