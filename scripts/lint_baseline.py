"""Reject increases in the debt allowed by the base revision."""

from collections import Counter
import json
from pathlib import Path
import subprocess


BASELINE = "scripts/lint-baseline.json"


def _increases(path: str, old: object, new: object) -> list[str]:
    if isinstance(old, dict) and isinstance(new, dict):
        errors = []
        for key, value in sorted(new.items()):
            if key not in old:
                errors.append(f"{path} adds {key}")
            else:
                errors.extend(_increases(f"{path}/{key}", old[key], value))
        return errors
    if isinstance(old, list) and isinstance(new, list):
        if all(isinstance(item, str) for item in old + new):
            return [f"{path} adds {item}" for item in sorted(Counter(new) - Counter(old))]
    if type(old) is int and type(new) is int and min(old, new) >= 0:
        return [f"{path} increases from {old} to {new}"] if new > old else []
    return [f"{path} has an invalid debt value or changed type"]


def check_base(root: Path, ref: str, baseline: dict) -> list[str]:
    """Compare the local baseline with the committed file at ref."""
    def git(*args: str) -> str:
        return subprocess.run(
            ["git", *args], cwd=root, capture_output=True, check=True, encoding="utf-8"
        ).stdout

    prefix = f"[baseline-ratchet] {BASELINE} against {ref}"
    try:
        commit = git("rev-parse", "--verify", "--end-of-options", f"{ref}^{{commit}}").strip()
        old = json.loads(git("show", f"{commit}:{BASELINE}"))
    except (OSError, subprocess.CalledProcessError, ValueError):
        return [f"{prefix} failed. Fetch the ref and check its baseline JSON."]

    if not isinstance(old, dict) or not isinstance(baseline, dict):
        return [f"{prefix} requires a JSON object."]
    errors = []
    for category, value in sorted(baseline.items()):
        if category in ("note", "version"):
            continue
        if category not in old:
            if value != {} and value != []:
                errors.append(f"{prefix} adds debt category {category}")
        else:
            for error in _increases(category, old[category], value):
                errors.append(f"{prefix} {error}")
    return errors
