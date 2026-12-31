"""Reject wrong workload storage. The Docker test applies the same changes to real storage."""

import hashlib
import importlib.util
import json
import shutil
import sqlite3
from contextlib import closing
from pathlib import Path

import pytest
from cryptography.fernet import Fernet

SCRIPTS = Path(__file__).parents[1] / "scripts/bench"


def load(name):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


verifier = load("storage_verifier")
hook = load("controller_hook")

COPY = ("INSERT INTO config_snapshots (device_id, captured_at, schema_version, config_hash, generation, ciphertext)"
        " SELECT device_id, captured_at, schema_version, config_hash, generation, ciphertext"
        " FROM config_snapshots WHERE device_id = 1")
CHANGES = {
    "missing": "DELETE FROM config_snapshots WHERE device_id = 1",
    "duplicate": COPY,
    "substituted": "UPDATE config_snapshots SET device_id = 3 - device_id WHERE device_id IN (1, 2)",
    "corrupt": "UPDATE config_snapshots SET ciphertext = 'x' || substr(ciphertext, 2) WHERE device_id = 1",
    "hash": "UPDATE config_snapshots SET config_hash = printf('%064d', 0) WHERE device_id = 1",
    "extra_device": "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)"
                    " SELECT 250, '192.0.2.250', site_id, vendor, model, role, 'extra', 1 FROM devices WHERE id = 1",
    "unverified_key": "UPDATE recovery_keyring SET verified = 0",
}


def save_open(conn, source, target):
    """Copy the files while a connection is open, so SQLite does not checkpoint the WAL."""
    target.mkdir()
    for name in ("bench.db", "bench.db-wal"):
        shutil.copyfile(source / name, target / name)
    shutil.copyfile(source / "bench.key", target / "bench.key")


def changed_copy(source, target, sql):
    """Commit one change to a copy of the storage and keep it in the WAL."""
    work = target.with_name(target.name + "-work")
    shutil.copytree(source, work)
    for path in work.iterdir():
        path.chmod(0o600)
    with closing(sqlite3.connect(work / "bench.db", isolation_level=None)) as conn:
        conn.execute("PRAGMA wal_autocheckpoint = 0")
        assert conn.execute(sql).rowcount > 0
        save_open(conn, work, target)
    return target


@pytest.fixture
def storage(tmp_path):
    """Write storage in the manager format for three fixture devices."""
    fixtures = hook._fixture_records(3)
    source = tmp_path / "source"
    source.mkdir()
    recovery, key = Fernet.generate_key(), Fernet.generate_key()
    (source / "bench.key").write_bytes(recovery)
    comparison = hashlib.sha256(b"manager.snapshot-comparison.v1:" + recovery).digest()
    keyring = json.dumps({"generation": 1, "keys": [key.decode()]}).encode()
    with closing(sqlite3.connect(source / "bench.db", isolation_level=None)) as conn:
        conn.execute("PRAGMA journal_mode = WAL")
        conn.execute("CREATE TABLE recovery_keyring (generation, wrapped_keyring, verified)")
        conn.execute("INSERT INTO recovery_keyring VALUES (1, ?, 1)", (Fernet(recovery).encrypt(keyring).decode(),))
        conn.execute("CREATE TABLE devices (id INTEGER PRIMARY KEY, ip, site_id, vendor, model, role,"
                     " secret_id, secret_version)")
        conn.executemany("INSERT INTO devices (id, ip, vendor) VALUES (?, ?, 'tachyon')",
                         [(int(ip.rsplit(".", 1)[1]), ip) for ip in fixtures])
        conn.execute("CREATE TABLE config_snapshots (id INTEGER PRIMARY KEY, device_id, captured_at,"
                     " schema_version, config_hash, generation, ciphertext)")
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        for device, fixture in enumerate(fixtures.values(), 1):
            config, payload = verifier._expected_payload(fixture, device, comparison)
            digest = hashlib.sha256(config).hexdigest()
            context = f"manager.config:1:{device}:{device}:1000:{digest}:".encode()
            conn.execute("INSERT INTO config_snapshots VALUES (?, ?, 1000, 1, ?, 1, ?)",
                         (device, device, digest, Fernet(key).encrypt(context + payload).decode()))
        save_open(conn, source, tmp_path / "good")
    return tmp_path / "good", fixtures


def test_verifier_accepts_one_exact_snapshot_per_device(storage):
    verifier.verify(*storage)


@pytest.mark.parametrize("change", CHANGES)
def test_verifier_rejects_changed_storage(storage, change):
    source, fixtures = storage
    with pytest.raises(Exception, match="workload|^$"):
        verifier.verify(changed_copy(source, source.with_name(change), CHANGES[change]), fixtures)


def test_verifier_rejects_a_fixture_that_the_workload_did_not_store(storage):
    source, fixtures = storage
    fixtures["192.0.2.1"] = fixtures["192.0.2.2"]
    with pytest.raises(ValueError, match="differs from its fixture"):
        verifier.verify(source, fixtures)


def test_verifier_rejects_snapshots_outside_the_wal(storage):
    source, fixtures = storage
    with closing(sqlite3.connect(source / "bench.db")) as conn:
        conn.execute("PRAGMA wal_checkpoint(PASSIVE)")
        save_open(conn, source, source.with_name("moved"))
    with pytest.raises(ValueError, match="before WAL verification"):
        verifier.verify(source.with_name("moved"), fixtures)


def test_verifier_rejects_a_cut_wal(storage):
    source, fixtures = storage
    wal = source / "bench.db-wal"
    wal.write_bytes(wal.read_bytes()[:32])
    with pytest.raises(ValueError, match="incomplete"):
        verifier.verify(source, fixtures)
