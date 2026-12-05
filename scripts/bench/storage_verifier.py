"""Verify a frozen probe's SQLite storage with host libraries."""

import hashlib
import json
import os
import resource
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

from cryptography.fernet import Fernet


def verify(directory, fixtures):
    database = (directory / "bench.db").as_uri()
    key = Fernet((directory / "bench.key").read_bytes().strip())
    with (directory / "bench.db-wal").open("rb") as stream:
        header = stream.read(32)
    if len(header) != 32 or header[:4] not in (b"\x37\x7f\x06\x82", b"\x37\x7f\x06\x83"):
        raise ValueError("invalid SQLite WAL header")

    with closing(sqlite3.connect(database + "?mode=ro&immutable=1", uri=True)) as base:
        base.execute("PRAGMA trusted_schema=OFF")
        if base.execute("SELECT 1 FROM main.device_configs LIMIT 1").fetchone():
            raise ValueError("snapshots reached the database before WAL verification")

    with closing(sqlite3.connect(database + "?mode=ro", uri=True, timeout=0)) as conn:
        conn.execute("PRAGMA trusted_schema=OFF")
        conn.execute("PRAGMA temp_store=MEMORY")
        if conn.execute("PRAGMA journal_mode").fetchone() != ("wal",):
            raise ValueError("probe database is outside WAL mode")
        if conn.execute("PRAGMA quick_check(1)").fetchone() != ("ok",):
            raise ValueError("probe database integrity check failed")

        required = {"access_points", "switches", "cpe_cache", "device_configs"}
        tables = {name for schema, name, kind, *_ in conn.execute("PRAGMA main.table_list")
                  if schema == "main" and kind == "table"}
        if not required <= tables:
            raise ValueError("probe database is missing a required table")

        expected = set(fixtures)
        devices = list(conn.execute("SELECT ip, enabled FROM main.access_points LIMIT ?", (len(expected) + 1,)))
        if len(devices) != len(expected) or set(devices) != {(ip, 1) for ip in expected}:
            raise ValueError("probe device set differs from the fixture set")
        if conn.execute("SELECT 1 FROM main.switches UNION ALL SELECT 1 FROM main.cpe_cache LIMIT 1").fetchone():
            raise ValueError("probe database contains unexpected devices")

        for ip, token, digest, kind, deleted in conn.execute(
            "SELECT ip, config_json, config_hash, kind, deleted_at FROM main.device_configs"
        ):
            if ip not in expected or kind != "poll" or deleted is not None:
                raise ValueError("unexpected probe snapshot")
            cleartext = key.decrypt(token.encode("ascii"))
            if (cleartext != fixtures[ip].encode("utf-8")
                    or hashlib.sha256(cleartext).hexdigest() != digest):
                raise ValueError("probe snapshot differs from its fixture")
            expected.remove(ip)
        if expected:
            raise ValueError("probe snapshots are incomplete")


if __name__ == "__main__":
    if not os.getuid() or not os.geteuid() or not os.getgid() or not os.getegid():
        raise SystemExit("storage verifier requires an unprivileged user")
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    resource.setrlimit(resource.RLIMIT_AS, (256 << 20, 256 << 20))
    resource.setrlimit(resource.RLIMIT_FSIZE, (1 << 20, 1 << 20))
    verify(Path.cwd(), json.load(sys.stdin))
