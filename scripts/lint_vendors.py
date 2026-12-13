#!/usr/bin/env python3
"""Deterministic vendor/model conformance gate for SixtyOps Manager.

The single source of truth for supported vendors and models is
``rust/src/devices/registry.rs``. This linter statically verifies that
every other allowlist agrees with the registry, in both directions:

- ``rust/src/queue/poll.rs`` poll SQL ``IN (...)`` lists (and vice versa)
- ``rust/src/snapshots/backup.rs`` ``vendor IN (...)`` backup query
- ``rust/src/snapshots/scrub.rs`` SNMP ``sysLocation`` extractor
- ``rust/src/polling/vendors.rs`` poll/discovery dispatch
- no stray hardcoded model arrays outside the registry, poll SQL,
  standards capability profiles, and test files
- the vendor-driver skill exists with its required sections

Like ``lint_ui.check_ui``, ``check_vendors`` returns no errors for a
root with neither a registry nor ``rust/src/queue/poll.rs`` so minimal
temp roots in other linter tests stay green. Inside Manager's real
repo (``poll.rs`` present) a missing registry fails closed. The
standalone CLI also treats a missing registry as an error.
The gate runs in well under 0.5s: it only reads a handful of files.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

REGISTRY_REL = Path("rust") / "src" / "devices" / "registry.rs"
POLL_REL = Path("rust") / "src" / "queue" / "poll.rs"
BACKUP_REL = Path("rust") / "src" / "snapshots" / "backup.rs"
SCRUB_REL = Path("rust") / "src" / "snapshots" / "scrub.rs"
POLLING_VENDORS_REL = Path("rust") / "src" / "polling" / "vendors.rs"
SKILL_REL = Path(".claude") / "skills" / "vendor-driver" / "SKILL.md"
RUST_SRC_REL = Path("rust") / "src"

REQUIRED_SKILL_SECTIONS = ("Track A", "Track B", "Frictionless Human Setup")

# Files allowed to hardcode model lists, plus directory prefixes.
ALLOWED_MODEL_LIST_FILES = {REGISTRY_REL.as_posix(), POLL_REL.as_posix()}
ALLOWED_MODEL_LIST_PREFIXES = ("rust/src/standards/capability/",)

VENDOR_CONST_RE = re.compile(r"SUPPORTED_VENDORS\s*:\s*&\[&str\]\s*=\s*&\[([^\]]*)\]", re.DOTALL)
MODEL_BLOCK_RE = re.compile(r"ModelSpec\s*\{([^{}]*)\}", re.DOTALL)
VENDOR_FIELD_RE = re.compile(r'\bvendor\s*:\s*"([^"]+)"')
MODEL_FIELD_RE = re.compile(r'\bmodel\s*:\s*"([^"]+)"')
# End of extract_snmp_location: the next fn at any visibility, or #[cfg(test)].
NEXT_FN_RE = re.compile(
    r"\n[ \t]*(?:"
    r"pub(?:\s*\(\s*crate\s*\))?\s+fn\s+\w+"
    r"|#\[\s*cfg\s*\(\s*test\s*\)\s*\]"
    r"|fn\s+\w+"
    r")"
)
QUOTED_RE = re.compile(r'"([^"]+)"')
POLL_CLAUSE_RE = re.compile(
    r"vendor\s*=\s*'([^']+)'.*?model[^']*IN\s*\(([^)]*)\)",
    re.IGNORECASE | re.DOTALL,
)
SQL_QUOTED_RE = re.compile(r"'([^']+)'")
BACKUP_VENDOR_IN_RE = re.compile(r"vendor\s+IN\s*\(([^)]*)\)", re.IGNORECASE | re.DOTALL)
EXTRACTOR_RE = re.compile(r"fn\s+extract_snmp_location\b")
ARRAY_LITERAL_RE = re.compile(r"\[[^\[\]]*\]", re.DOTALL)
CFG_TEST_RE = re.compile(r"^\s*#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")


def _read(root: Path, rel: Path) -> str | None:
    path = root / rel
    if not path.is_file():
        return None
    return path.read_text(encoding="utf-8")


def parse_registry(text: str) -> tuple[list[str], list[tuple[str, str]]]:
    """Return (vendors, [(vendor, model)]) declared in registry.rs."""
    vendors: list[str] = []
    match = VENDOR_CONST_RE.search(text)
    if match:
        vendors = QUOTED_RE.findall(match.group(1))
    models: list[tuple[str, str]] = []
    for block in MODEL_BLOCK_RE.findall(text):
        vendor_match = VENDOR_FIELD_RE.search(block)
        model_match = MODEL_FIELD_RE.search(block)
        if vendor_match and model_match:
            models.append((vendor_match.group(1), model_match.group(1)))
    return vendors, models


def _disabled_vendors(text: str, capability: str) -> set[str]:
    """Exempt a vendor only when every registered model explicitly opts out."""
    disabled = re.compile(rf"(?:^|,)\s*{capability}\s*:\s*false\s*(?:,|$)")
    by_vendor: dict[str, list[bool]] = {}
    for block in MODEL_BLOCK_RE.findall(text):
        vendor = VENDOR_FIELD_RE.search(block)
        if vendor and MODEL_FIELD_RE.search(block):
            by_vendor.setdefault(vendor.group(1).lower(), []).append(bool(disabled.search(block)))
    return {vendor for vendor, flags in by_vendor.items() if all(flags)}


def parse_poll_sql(text: str) -> set[tuple[str, str]]:
    """Return lowercased (vendor, model) pairs from tachyon_poll_sql!."""
    pairs: set[tuple[str, str]] = set()
    for vendor, model_list in POLL_CLAUSE_RE.findall(text):
        if vendor.lower() == "unknown":
            continue
        for model in SQL_QUOTED_RE.findall(model_list):
            pairs.add((vendor.lower(), model.lower()))
    return pairs


def _normalize(vendor: str, model: str) -> tuple[str, str]:
    return (vendor.lower(), model.lower())


def _production_prefix(text: str) -> str:
    """Return file content before the first #[cfg(test)] block."""
    lines = text.splitlines(keepends=True)
    for idx, line in enumerate(lines):
        if CFG_TEST_RE.match(line):
            return "".join(lines[:idx])
    return text


def _is_test_only_file(rel_posix: str) -> bool:
    parts = Path(rel_posix).parts
    name = parts[-1] if parts else ""
    if name == "tests.rs" or name.endswith("_tests.rs") or name.endswith("_test.rs"):
        return True
    return "tests" in parts


def _check_stray_model_arrays(
    root: Path, models: list[tuple[str, str]]
) -> list[str]:
    errors: list[str] = []
    model_names = {model for _, model in models}
    if not model_names:
        return errors
    lowered = {name.lower(): name for name in model_names}
    rust_src = root / RUST_SRC_REL
    if not rust_src.is_dir():
        return errors
    for path in sorted(rust_src.rglob("*.rs")):
        rel = path.relative_to(root).as_posix()
        if rel in ALLOWED_MODEL_LIST_FILES:
            continue
        if rel.startswith(ALLOWED_MODEL_LIST_PREFIXES):
            continue
        if _is_test_only_file(rel):
            continue
        prod = _production_prefix(path.read_text(encoding="utf-8"))
        for array_match in ARRAY_LITERAL_RE.finditer(prod):
            found = {
                lowered[hit.lower()]
                for hit in QUOTED_RE.findall(array_match.group(0))
                if hit.lower() in lowered
            }
            if len(found) >= 2:
                errors.append(
                    f"[vendor-stray-model-array] {rel}: hardcoded model array "
                    f"{sorted(found)} outside rust/src/devices/registry.rs; "
                    "register the model in SUPPORTED_MODELS instead."
                )
                break
    return errors


def check_vendors(root: Path) -> list[str]:
    """Return vendor conformance violations under ``root``.

    Returns an empty list when neither the registry nor
    ``rust/src/queue/poll.rs`` exists, mirroring ``lint_ui.check_ui``
    on a root without UI assets. When ``poll.rs`` exists (Manager's
    real repo) a missing registry is a violation: fail closed, never
    pass silently. The standalone CLI reports a missing registry as
    an error in all cases.
    """
    root = Path(root)
    registry_text = _read(root, REGISTRY_REL)
    if registry_text is None:
        if (root / POLL_REL).is_file():
            return [
                f"[vendor-registry] {REGISTRY_REL.as_posix()}: file missing; "
                "the vendor/model registry is the single source of truth."
            ]
        return []
    errors: list[str] = []
    vendors, models = parse_registry(registry_text)

    if not vendors:
        errors.append(
            "[vendor-registry] rust/src/devices/registry.rs: SUPPORTED_VENDORS "
            "is missing or empty; declare every supported vendor there."
        )
    if not models:
        errors.append(
            "[vendor-registry] rust/src/devices/registry.rs: SUPPORTED_MODELS "
            "is missing or empty; declare every supported model there."
        )

    seen: set[tuple[str, str]] = set()
    for vendor, model in models:
        key = _normalize(vendor, model)
        if key in seen:
            errors.append(
                f"[vendor-registry-duplicate] rust/src/devices/registry.rs: "
                f"duplicate (vendor, model) entry ({vendor!r}, {model!r})."
            )
        seen.add(key)
        if vendors and vendor.lower() not in {v.lower() for v in vendors}:
            errors.append(
                f"[vendor-registry] rust/src/devices/registry.rs: model "
                f"{model!r} belongs to vendor {vendor!r} which is not in "
                "SUPPORTED_VENDORS."
            )

    # 1. Registry <-> poll SQL agreement, both directions.
    poll_text = _read(root, POLL_REL)
    if poll_text is None:
        errors.append(
            f"[vendor-poll-sql] {POLL_REL.as_posix()}: file missing; cannot "
            "verify poll SQL against the registry."
        )
    else:
        poll_pairs = parse_poll_sql(poll_text)
        registry_pairs = {_normalize(v, m) for v, m in models}
        for vendor, model in sorted(registry_pairs - poll_pairs):
            errors.append(
                f"[vendor-poll-sql] {POLL_REL.as_posix()}: registered model "
                f"({vendor!r}, {model!r}) is missing from tachyon_poll_sql!; "
                "the device would never be polled."
            )
        for vendor, model in sorted(poll_pairs - registry_pairs):
            errors.append(
                f"[vendor-poll-sql] {POLL_REL.as_posix()}: poll SQL model "
                f"({vendor!r}, {model!r}) is not in SUPPORTED_MODELS; "
                "register it in rust/src/devices/registry.rs or remove it."
            )

    # 2a. The backup query must select exactly the enabled vendors.
    backup_text = _read(root, BACKUP_REL)
    if backup_text is None:
        errors.append(
            f"[vendor-backup] {BACKUP_REL.as_posix()}: file missing; cannot "
            "verify the backup vendor query."
        )
    else:
        backup_vendors: set[str] = set()
        for vendor_list in BACKUP_VENDOR_IN_RE.findall(backup_text):
            backup_vendors.update(v.lower() for v in SQL_QUOTED_RE.findall(vendor_list))
        expected = {vendor.lower() for vendor in vendors} - _disabled_vendors(
            registry_text, "supports_backup"
        )
        for vendor in sorted(expected - backup_vendors):
            errors.append(
                f"[vendor-backup] {BACKUP_REL.as_posix()}: vendor {vendor!r} "
                "is missing from the backup query."
            )
        for vendor in sorted(backup_vendors - expected):
            errors.append(
                f"[vendor-backup] {BACKUP_REL.as_posix()}: vendor {vendor!r} "
                "is in the backup query without registered backup support."
            )

    # 2b. Explicit extractor paths must agree with each vendor's capability.
    scrub_text = _read(root, SCRUB_REL)
    if scrub_text is None:
        errors.append(
            f"[vendor-snmp-location] {SCRUB_REL.as_posix()}: file missing; "
            "cannot verify extract_snmp_location."
        )
    else:
        extractor_match = EXTRACTOR_RE.search(scrub_text)
        extractor_body = (
            scrub_text[extractor_match.start():] if extractor_match else ""
        )
        # The extractor ends at the next top-level fn (any visibility)
        # or #[cfg(test)] block after its body.
        next_fn = NEXT_FN_RE.search(extractor_body[len("fn extract_snmp_location"):])
        if next_fn:
            extractor_body = extractor_body[: len("fn extract_snmp_location") + next_fn.start()]
        disabled = _disabled_vendors(registry_text, "supports_snmp_location")
        for vendor in vendors:
            handled = f'"{vendor.lower()}"' in extractor_body.lower()
            if handled != (vendor.lower() not in disabled):
                errors.append(
                    f"[vendor-snmp-location] {SCRUB_REL.as_posix()}: vendor "
                    f"{vendor!r} handling in extract_snmp_location disagrees with "
                    "the registered SNMP location capability."
                )

    # 2c. Every vendor in polling/vendors.rs dispatch.
    polling_text = _read(root, POLLING_VENDORS_REL)
    if polling_text is None:
        errors.append(
            f"[vendor-polling] {POLLING_VENDORS_REL.as_posix()}: file "
            "missing; cannot verify vendor dispatch."
        )
    else:
        for vendor in vendors:
            if f'"{vendor.lower()}"' not in polling_text.lower():
                errors.append(
                    f"[vendor-polling] {POLLING_VENDORS_REL.as_posix()}: "
                    f"vendor {vendor!r} has no poll/discovery dispatch; "
                    "discovery would never route this vendor."
                )

    # 3. No stray hardcoded model arrays outside the allowed files.
    errors.extend(_check_stray_model_arrays(root, models))

    # 4. Vendor-driver skill exists with required sections.
    skill_text = _read(root, SKILL_REL)
    if skill_text is None:
        errors.append(
            f"[vendor-skill] {SKILL_REL.as_posix()}: file missing; the "
            "vendor-driver skill must exist for device-driver PRs."
        )
    else:
        for section in REQUIRED_SKILL_SECTIONS:
            if section not in skill_text:
                errors.append(
                    f"[vendor-skill] {SKILL_REL.as_posix()}: missing "
                    f"required section {section!r}."
                )

    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Vendor/model conformance linter")
    parser.add_argument(
        "--root", type=Path, default=ROOT, help="Repository root (default: repo root)"
    )
    args = parser.parse_args(argv)
    root = args.root.resolve()

    errors = check_vendors(root)
    if not (root / REGISTRY_REL).is_file() and not any(
        "[vendor-registry]" in err for err in errors
    ):
        errors.append(
            f"[vendor-registry] {REGISTRY_REL.as_posix()}: file missing; "
            "the vendor/model registry is the single source of truth."
        )

    if errors:
        print(f"lint_vendors: FAILED ({len(errors)} violation(s)):", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1
    print("lint_vendors: PASS")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
