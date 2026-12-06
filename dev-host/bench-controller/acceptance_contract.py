"""Strict schema checks for published bench acceptance records."""

import json
import math

SCHEMA_VERSION = 1
REQUIRED_FIELDS = (
    "schema_version", "request_id", "sha", "digest", "run_id",
    "suite_revision", "lab_manifest", "completed_at", "api", "devices",
    "verdict", "storage_verified", "recovery_verified",
)


def _unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON key")
        result[key] = value
    return result


def validate(raw_bytes):
    try:
        record = json.loads(raw_bytes, object_pairs_hook=_unique_object)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ValueError("invalid JSON") from error
    if not isinstance(record, dict):
        raise ValueError("record must be an object")
    missing = set(REQUIRED_FIELDS) - record.keys()
    if missing:
        raise ValueError("missing required fields")
    if record["schema_version"] != SCHEMA_VERSION or type(record["schema_version"]) is not int:
        raise ValueError("unknown schema version")
    if record["verdict"] != "PASS":
        raise ValueError("verdict must be PASS")
    if record["storage_verified"] is not True:
        raise ValueError("storage verification failed")
    if record["recovery_verified"] is not True:
        raise ValueError("recovery verification failed")
    api = record["api"]
    if (not isinstance(api, dict) or set(api) != {"version", "cases", "verdict"}
            or type(api["version"]) is not int or api["version"] != 1
            or api["cases"] != ["health", "topology"] or api["verdict"] != "PASS"):
        raise ValueError("invalid API evidence")
    devices = record["devices"]
    if not isinstance(devices, dict) or set(devices) != {"ap", "cpe"}:
        raise ValueError("invalid device evidence")
    for phases in devices.values():
        if not isinstance(phases, dict) or set(phases) != {"baseline", "target", "restored", "final"}:
            raise ValueError("incomplete device observations")
        baseline = phases["baseline"]
        previous = -1
        for phase in ("baseline", "target", "restored", "final"):
            row = phases[phase]
            if (not isinstance(row, dict)
                    or set(row) != {"model", "serial", "firmware", "active_bank", "started", "observed"}
                    or any(not isinstance(row[key], str) or not 0 < len(row[key]) <= 128
                           for key in ("model", "serial", "firmware"))
                    or any(row[key] != baseline[key] for key in ("model", "serial"))
                    or type(row["active_bank"]) is not int or row["active_bank"] not in (1, 2)
                    or any(type(row[key]) not in (int, float) or not math.isfinite(row[key])
                           for key in ("started", "observed"))
                    or not previous < row["started"] <= row["observed"]
                    or any((row[key] != baseline[key]) != (phase == "target")
                           for key in ("firmware", "active_bank"))):
                raise ValueError("unconfirmed device observation")
            previous = row["observed"]
    if devices["ap"]["baseline"]["serial"] == devices["cpe"]["baseline"]["serial"]:
        raise ValueError("device identities are not distinct")
    return record
