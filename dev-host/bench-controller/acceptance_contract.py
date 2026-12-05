"""Strict schema checks for published bench acceptance records."""

import json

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
    return record
