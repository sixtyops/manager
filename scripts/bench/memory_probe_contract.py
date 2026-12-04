"""Validate the bounded result from one offline memory probe."""

import json
import math


CGROUP_MEMORY_LIMIT_BYTES = 1024 ** 3


MEMORY_FIELDS = {"configs", "successful_fetches", "stored_snapshots",
                 "retained_rss_mb", "peak_rss_mb", "allocation_growth_mb"}


def validate_memory_result(result, expected_configs):
    if not isinstance(result, dict) or set(result) != MEMORY_FIELDS:
        raise ValueError("memory probe returned invalid fields")
    for key in ("configs", "successful_fetches", "stored_snapshots"):
        value = result[key]
        if type(value) is not int or value != expected_configs:
            raise ValueError("memory probe did not complete every config")
    for key in ("retained_rss_mb", "peak_rss_mb", "allocation_growth_mb"):
        value = result[key]
        if type(value) not in (int, float) or not math.isfinite(value) or value < 0 or value > 1024:
            raise ValueError("memory probe returned an invalid measurement")
    if result["peak_rss_mb"] < result["retained_rss_mb"]:
        raise ValueError("memory probe peak RSS is below retained RSS")
    return result


def parse_memory_result(output, expected_configs):
    def reject_duplicate_keys(pairs):
        result = dict(pairs)
        if len(result) != len(pairs):
            raise ValueError("duplicate memory probe JSON key")
        return result

    return validate_memory_result(
        json.loads(output, object_pairs_hook=reject_duplicate_keys), expected_configs,
    )
