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
    def phases(serial):
        def row(firmware, bank, started):
            return {"model": "Tachyon", "serial": serial, "firmware": firmware,
                    "active_bank": bank, "started": started, "observed": started + 0.1}
        return {"baseline": row("1.0", 1, 1), "target": row("2.0", 2, 2),
                "restored": row("1.0", 1, 3), "final": row("1.0", 1, 4)}
    return {
        "schema_version": 1, "request_id": "request-1", "sha": "a" * 40,
        "digest": "sha256:" + "b" * 64, "run_id": "c" * 32,
        "suite_revision": "sha256:" + "d" * 64,
        "lab_manifest": "sha256:" + "e" * 64, "completed_at": 1.0,
        "api": {"version": 1, "cases": ["health", "topology"], "verdict": "PASS"},
        "devices": {"ap": phases("AP-1"), "cpe": phases("CPE-1")}, "verdict": "PASS",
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


@pytest.mark.parametrize("field,value", [
    ("api", {}), ("devices", {}),
    ("api", {"version": 1, "cases": ["health"], "verdict": "PASS"}),
    ("api", {"version": 1, "cases": ["health", "topology"], "verdict": "FAIL"}),
])
def test_rejects_incomplete_api_or_devices(record, field, value):
    record[field] = value
    with pytest.raises(ValueError):
        schema.validate(json.dumps(record).encode())


@pytest.mark.parametrize("defect", ["missing_ap", "missing_cpe", "unconfirmed"])
def test_rejects_incomplete_device_observations(record, defect):
    if defect == "missing_ap":
        del record["devices"]["ap"]
    elif defect == "missing_cpe":
        del record["devices"]["cpe"]
    else:
        del record["devices"]["ap"]["target"]["observed"]
    with pytest.raises(ValueError):
        schema.validate(json.dumps(record).encode())
