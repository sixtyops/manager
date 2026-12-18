#!/usr/bin/env python3
"""Deterministic vendor/model conformance gate for SixtyOps Manager.

The single source of truth for supported vendors and models is
``rust/src/devices/registry.rs``. This linter statically verifies that
every other allowlist agrees with the registry, in both directions:

- ``rust/src/queue/poll.rs`` poll SQL, generated from the registry (no literal model lists)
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
BACKUP_SCHEDULE_REL = Path("rust") / "src" / "snapshots" / "backup" / "schedule.rs"
SCRUB_REL = Path("rust") / "src" / "snapshots" / "scrub.rs"
POLLING_VENDORS_REL = Path("rust") / "src" / "polling" / "vendors.rs"
CPE_ONBOARDING_REL = Path("rust") / "src" / "polling" / "cpe_onboarding.rs"
UI_API_REL = Path("web") / "src" / "lib" / "api.js"
SKILL_REL = Path(".claude") / "skills" / "vendor-driver" / "SKILL.md"
ONBOARDING_DOC_REL = Path("docs") / "vendor-onboarding.md"
VENDOR_TEMPLATE_REL = Path("docs") / "vendors" / "_template.md"
RUST_SRC_REL = Path("rust") / "src"
DEVICES_REL = Path("rust") / "src" / "devices"

REQUIRED_SKILL_SECTIONS = ("Track A", "Track B", "Frictionless Human Setup")

# Files allowed to hardcode model lists, plus directory prefixes.
ALLOWED_MODEL_LIST_FILES = {REGISTRY_REL.as_posix()}
ALLOWED_MODEL_LIST_PREFIXES = ("rust/src/standards/capability/",)

# Grandfathered legacy debt: do not add new entries.
LEGACY_DEVICE_DIRS = {"wave"}
LEGACY_CUSTOM_CONTRACT_FILES = {
    "rust/src/devices/cambium/read.rs",
    "rust/src/devices/ubiquiti/read.rs",
}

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
SCRUB_NATIVE_MATCH_RE = re.compile(
    r'export\.get\("_manager_vendor"\).*?matches!\(\s*vendor\s*,\s*([^)]*)\)',
    re.DOTALL,
)
SCRUB_FN_RE = re.compile(r"\bfn\s+scrub\s*\(")
REGISTRY_LOOKUP_RE = re.compile(
    r"\b(?:devices::registry::|SUPPORTED_MODELS|SUPPORTED_VENDORS)\b"
)
BACKUP_REGISTRY_REF_RE = re.compile(
    r"\b(?:SUPPORTED_MODELS|supports_backup|backup_eligibility|backup_sql)\b"
)
CPE_KNOWN_VENDORS_RE = re.compile(
    r"KNOWN_VENDORS\s*:\s*\[&str\s*;\s*\d+\]\s*=\s*\[([^\]]*)\]",
    re.DOTALL,
)
UI_VENDOR_LABEL_RE = re.compile(r"const\s+VENDOR_LABEL\s*=\s*\{([^}]*)\}", re.DOTALL)
UI_VENDOR_KEY_RE = re.compile(r"""(?:['"]([a-zA-Z0-9_-]+)['"]|\b([a-zA-Z0-9_-]+))\s*:""")
TLS_BYPASS_RE = re.compile(
    r"\b(?:Client::builder|ClientBuilder|danger_accept_invalid_certs"
    r"|danger_accept_invalid_hostnames|ServerCertVerifier)\b"
)
DRIVER_BOUNDARY_RE = re.compile(r"\b(?:sqlx::query\w*|SqlitePool|armed_grants)\b")
CUSTOM_CONTRACT_RE = re.compile(
    r"\bpub(?:\s*\([^)]*\))?\s+enum\s+\w*(?:ReadOutcome|ReadError|PollError)\b"
)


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
    """Return lowercased (vendor, model) pairs from literal poll SQL."""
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
    """Return file content before a trailing `#[cfg(test)] mod ...` block."""
    lines = text.splitlines(keepends=True)
    for idx, line in enumerate(lines):
        if CFG_TEST_RE.match(line):
            j = idx + 1
            while j < len(lines) and (
                lines[j].strip() == ""
                or lines[j].lstrip().startswith("#[")
                or lines[j].lstrip().startswith("//")
            ):
                j += 1
            if j < len(lines) and re.match(
                r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w*test\w*\s*[;{]",
                lines[j],
                re.IGNORECASE,
            ):
                return "".join(lines[:idx])
    return text


def _is_test_only_file(rel_posix: str) -> bool:
    parts = Path(rel_posix).parts
    name = parts[-1] if parts else ""
    if name == "tests.rs" or name.endswith("_tests.rs") or name.endswith("_test.rs"):
        return True
    return "tests" in parts


def _radio_vendors(text: str) -> set[str]:
    """Return lowercased vendors that support at least one radio role (AP or CPE).

    Supports both legacy boolean flags (`supports_ap` / `supports_cpe`) and
    `roles: &[Role::Ap, ...]` (#1508).
    """
    radio: set[str] = set()
    has_bool = re.compile(r"(?:^|,)\s*supports_(?:ap|cpe)\s*:\s*true\s*(?:,|$)")
    has_role = re.compile(r"\bRole::(?:Ap|Cpe)\b")
    for block in MODEL_BLOCK_RE.findall(text):
        vendor = VENDOR_FIELD_RE.search(block)
        if vendor and MODEL_FIELD_RE.search(block):
            if has_bool.search(block) or has_role.search(block):
                radio.add(vendor.group(1).lower())
    return radio


def _check_scrub_native(
    scrub_text: str, vendors: list[str], registry_text: str
) -> list[str]:
    prod = _production_prefix(scrub_text)
    disabled = _disabled_vendors(registry_text, "supports_backup")
    expected = {v.lower() for v in vendors if v.lower() != "tachyon"} - disabled
    match = SCRUB_NATIVE_MATCH_RE.search(prod)
    if not match:
        if expected and (SCRUB_FN_RE.search(prod) or '"_manager_vendor"' in prod):
            if REGISTRY_LOOKUP_RE.search(prod):
                return []
            return [
                f"[vendor-scrub-native] {SCRUB_REL.as_posix()}: missing "
                "_manager_vendor scrub allowlist or registry lookup in scrub()."
            ]
        return []
    allowed = {v.lower() for v in QUOTED_RE.findall(match.group(1))}
    errors: list[str] = []
    for vendor in sorted(expected - allowed):
        errors.append(
            f"[vendor-scrub-native] {SCRUB_REL.as_posix()}: backup-enabled vendor "
            f"{vendor!r} is missing from the _manager_vendor scrub allowlist."
        )
    for vendor in sorted(allowed - expected):
        errors.append(
            f"[vendor-scrub-native] {SCRUB_REL.as_posix()}: vendor {vendor!r} is "
            "in the _manager_vendor scrub allowlist without backup support."
        )
    return errors


def _check_backup_query(rel: Path, text: str, expected: set[str]) -> list[str]:
    prod = _production_prefix(text)
    literal_matches = BACKUP_VENDOR_IN_RE.findall(prod)
    if BACKUP_REGISTRY_REF_RE.search(prod):
        if literal_matches:
            return [
                f"[vendor-backup] {rel.as_posix()}: literal vendor IN (...) list "
                "alongside registry-driven backup eligibility; remove the literal list."
            ]
        return []
    if not literal_matches:
        return [
            f"[vendor-backup] {rel.as_posix()}: missing backup vendor filter or "
            "registry-driven eligibility."
        ]
    backup_vendors: set[str] = set()
    for vendor_list in literal_matches:
        backup_vendors.update(v.lower() for v in SQL_QUOTED_RE.findall(vendor_list))
    errors: list[str] = []
    for vendor in sorted(expected - backup_vendors):
        errors.append(
            f"[vendor-backup] {rel.as_posix()}: vendor {vendor!r} "
            "is missing from the backup query."
        )
    for vendor in sorted(backup_vendors - expected):
        errors.append(
            f"[vendor-backup] {rel.as_posix()}: vendor {vendor!r} "
            "is in the backup query without registered backup support."
        )
    return errors


def _check_cpe_onboarding(
    root: Path, vendors: list[str], registry_text: str
) -> list[str]:
    text = _read(root, CPE_ONBOARDING_REL)
    if text is None:
        return []
    prod = _production_prefix(text)
    known_match = CPE_KNOWN_VENDORS_RE.search(prod)
    if REGISTRY_LOOKUP_RE.search(prod):
        known_lower = {v.lower() for v in vendors}
        quoted_vendors = sorted(
            {hit.lower() for hit in QUOTED_RE.findall(prod) if hit.lower() in known_lower}
        )
        if known_match or len(quoted_vendors) >= 2:
            return [
                f"[vendor-cpe-onboarding] {CPE_ONBOARDING_REL.as_posix()}: hardcoded "
                f"vendor list {quoted_vendors} alongside registry lookup; rely on "
                "devices::registry instead."
            ]
        return []
    if not known_match:
        return [
            f"[vendor-cpe-onboarding] {CPE_ONBOARDING_REL.as_posix()}: missing "
            "devices::registry lookup for CPE-capable vendors; do not hardcode "
            "vendor match lists."
        ]
    listed = {v.lower() for v in QUOTED_RE.findall(known_match.group(1))}
    expected = _radio_vendors(registry_text) & {v.lower() for v in vendors}
    if not expected:
        return []
    errors: list[str] = []
    for vendor in sorted(expected - listed):
        errors.append(
            f"[vendor-cpe-onboarding] {CPE_ONBOARDING_REL.as_posix()}: radio vendor "
            f"{vendor!r} is missing from KNOWN_VENDORS."
        )
    for vendor in sorted(listed - expected):
        errors.append(
            f"[vendor-cpe-onboarding] {CPE_ONBOARDING_REL.as_posix()}: non-radio or "
            f"unregistered vendor {vendor!r} must not be in KNOWN_VENDORS."
        )
    return errors


def _check_ui_labels(root: Path, vendors: list[str]) -> list[str]:
    text = _read(root, UI_API_REL)
    if text is None:
        return []
    match = UI_VENDOR_LABEL_RE.search(text)
    if not match:
        return [
            f"[vendor-ui-label] {UI_API_REL.as_posix()}: missing VENDOR_LABEL map."
        ]
    labeled = {
        (m.group(1) or m.group(2)).lower()
        for m in UI_VENDOR_KEY_RE.finditer(match.group(1))
    }
    errors: list[str] = []
    for vendor in vendors:
        if vendor.lower() not in labeled:
            errors.append(
                f"[vendor-ui-label] {UI_API_REL.as_posix()}: vendor {vendor!r} "
                "is missing from VENDOR_LABEL."
            )
    return errors


def _check_device_dir_layout(root: Path, vendors: list[str]) -> list[str]:
    devices_dir = root / DEVICES_REL
    if not devices_dir.is_dir():
        return []
    allowed = {"read_contract"} | {v.lower() for v in vendors} | LEGACY_DEVICE_DIRS
    errors: list[str] = []
    for entry in sorted(devices_dir.iterdir()):
        if not entry.is_dir() or entry.name.startswith("."):
            continue
        if entry.name.lower() not in allowed:
            errors.append(
                f"[vendor-dir-layout] {DEVICES_REL.as_posix()}/{entry.name}: "
                "device directory does not match a vendor in SUPPORTED_VENDORS; "
                "keep each vendor inside rust/src/devices/<vendor>/."
            )
    return errors


def _check_device_driver_hygiene(root: Path) -> list[str]:
    devices_dir = root / DEVICES_REL
    if not devices_dir.is_dir():
        return []
    errors: list[str] = []
    for path in sorted(devices_dir.rglob("*.rs")):
        rel = path.relative_to(root).as_posix()
        if rel.startswith("rust/src/devices/read_contract/") or _is_test_only_file(rel):
            continue
        prod = _production_prefix(path.read_text(encoding="utf-8"))
        tls_hit = TLS_BYPASS_RE.search(prod)
        if tls_hit:
            errors.append(
                f"[vendor-tls-bypass] {rel}: forbidden {tls_hit.group(0)!r} in "
                "vendor driver; reuse crate::read_contract::tls instead."
            )
        boundary_hit = DRIVER_BOUNDARY_RE.search(prod)
        if boundary_hit:
            errors.append(
                f"[vendor-driver-boundary] {rel}: forbidden {boundary_hit.group(0)!r} "
                "in vendor driver; keep drivers pure and use Manager's queue/executor."
            )
        if rel not in LEGACY_CUSTOM_CONTRACT_FILES:
            contract_hit = CUSTOM_CONTRACT_RE.search(prod)
            if contract_hit:
                errors.append(
                    f"[vendor-custom-contract] {rel}: bespoke outcome/error enum "
                    f"({contract_hit.group(0)!r}); return Result<ReadOutcome, ReadError> "
                    "from crate::read_contract instead."
                )
    return errors


def _check_onboarding_docs(root: Path) -> list[str]:
    if not (root / "docs").is_dir():
        return []
    errors: list[str] = []
    for rel in (ONBOARDING_DOC_REL, VENDOR_TEMPLATE_REL):
        if not (root / rel).is_file():
            errors.append(
                f"[vendor-onboarding-doc] {rel.as_posix()}: file missing; "
                "keep the vendor onboarding guide and protocol sheet template present."
            )
    return errors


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
        # Poll eligibility is generated from SUPPORTED_MODELS, so it cannot
        # drift. Fail if someone reintroduces a literal model list or stops
        # reading the registry.
        if "SUPPORTED_MODELS" not in poll_text:
            errors.append(
                f"[vendor-poll-sql] {POLL_REL.as_posix()}: poll SQL must be "
                "generated from SUPPORTED_MODELS."
            )
        if parse_poll_sql(_production_prefix(poll_text)):
            errors.append(
                f"[vendor-poll-sql] {POLL_REL.as_posix()}: literal model list "
                "in poll SQL; register models in rust/src/devices/registry.rs."
            )

    # 2a. The backup queries must select exactly the enabled vendors (or derive from SUPPORTED_MODELS).
    expected_backup_vendors = {vendor.lower() for vendor in vendors} - _disabled_vendors(
        registry_text, "supports_backup"
    )
    backup_text = _read(root, BACKUP_REL)
    if backup_text is None:
        errors.append(
            f"[vendor-backup] {BACKUP_REL.as_posix()}: file missing; cannot "
            "verify the backup vendor query."
        )
    else:
        errors.extend(_check_backup_query(BACKUP_REL, backup_text, expected_backup_vendors))
    schedule_text = _read(root, BACKUP_SCHEDULE_REL)
    if schedule_text is not None:
        errors.extend(
            _check_backup_query(BACKUP_SCHEDULE_REL, schedule_text, expected_backup_vendors)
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
        errors.extend(_check_scrub_native(scrub_text, vendors, registry_text))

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

    # 3b. Anti-reinvention & cross-module consistency checks.
    errors.extend(_check_cpe_onboarding(root, vendors, registry_text))
    errors.extend(_check_ui_labels(root, vendors))
    errors.extend(_check_device_dir_layout(root, vendors))
    errors.extend(_check_device_driver_hygiene(root))

    # 4. Vendor-driver skill and onboarding docs exist with required sections.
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
    errors.extend(_check_onboarding_docs(root))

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
