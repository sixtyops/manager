import importlib.util
import json
from pathlib import Path

import pytest

MODULE = Path(__file__).parents[1] / "dev-host/bench-controller/acceptance_contract.py"
SPEC = importlib.util.spec_from_file_location("acceptance_contract", MODULE)
schema = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(schema)


@pytest.fixture
def record():
    return {
        "schema_version": 1, "request_id": "request-1", "sha": "a" * 40,
        "digest": "sha256:" + "b" * 64, "run_id": "c" * 32,
        "suite_revision": "sha256:" + "d" * 64,
        "lab_manifest": "sha256:" + "e" * 64, "completed_at": 1.0,
        "api": {"version": 1, "cases": ["health", "topology"], "verdict": "PASS"},
        "devices": {"ap": {}, "cpe": {}}, "verdict": "PASS",
        "storage_verified": True, "recovery_verified": True,
    }


def test_accepts_complete_record(record):
    assert schema.validate(json.dumps(record).encode()) == record


@pytest.mark.parametrize("field", schema.REQUIRED_FIELDS)
def test_rejects_each_missing_field(record, field):
    del record[field]
    with pytest.raises(ValueError, match="missing"):
        schema.validate(json.dumps(record).encode())


@pytest.mark.parametrize("field", ["storage_verified", "recovery_verified"])
def test_rejects_failed_verification(record, field):
    record[field] = False
    with pytest.raises(ValueError):
        schema.validate(json.dumps(record).encode())


def test_rejects_duplicate_keys(record):
    raw = json.dumps(record).encode()[:-1] + b', "verdict": "PASS"}'
    with pytest.raises(ValueError, match="duplicate"):
        schema.validate(raw)


def test_rejects_unknown_version(record):
    record["schema_version"] = 2
    with pytest.raises(ValueError, match="version"):
        schema.validate(json.dumps(record).encode())
