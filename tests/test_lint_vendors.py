"""Unit tests for the vendor/model conformance gate (scripts/lint_vendors.py)."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS_DIR = ROOT / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import lint_vendors  # noqa: E402

GOOD_REGISTRY = """\
pub const SUPPORTED_VENDORS: &[&str] = &["tachyon", "cambium", "ubiquiti"];
pub const SUPPORTED_MODELS: &[ModelSpec] = &[
    ModelSpec { vendor: "tachyon", model: "TNA-301", family: "tachyon" },
    ModelSpec { vendor: "tachyon", model: "TNA-303X", family: "tachyon" },
    ModelSpec { vendor: "cambium", model: "ePMP 4600", family: "epmp" },
    ModelSpec { vendor: "ubiquiti", model: "Wave-Nano", family: "wave" },
];
"""

GOOD_POLL = """\
fn poll_eligibility() -> &'static str {
    for spec in SUPPORTED_MODELS {
        let _ = (spec.vendor, spec.model, spec.roles);
    }
    ""
}
"""

GOOD_BACKUP = """\
const QUERY: &str = "SELECT id FROM devices WHERE ip = ? AND vendor IN ('tachyon', 'cambium', 'ubiquiti') COLLATE NOCASE";
"""

GOOD_SCRUB = """\
pub(crate) fn extract_snmp_location(vendor: &str, config: &Value) -> Option<String> {
    if vendor.contains("tachyon") {
        return config.pointer("/general/location").and_then(Value::as_str).map(str::to_owned);
    }
    if vendor.contains("cambium") {
        return config.pointer("/device_props/sysLocation").and_then(Value::as_str).map(str::to_owned);
    }
    if vendor.contains("ubiquiti") {
        return config.pointer("/services/snmpAgent/location").and_then(Value::as_str).map(str::to_owned);
    }
    None
}

fn scrub_other() -> bool {
    true
}
"""

GOOD_POLLING_VENDORS = """\
pub(super) async fn poll(vendor: &str) {
    match vendor {
        "tachyon" => {}
        "cambium" => {}
        "ubiquiti" => {}
        _ => {}
    }
}
"""

GOOD_SKILL = """\
# Vendor Drivers
## Track A — Adding a New Model
## Track B — Adding a Brand-New Vendor
## Frictionless Human Setup
"""


def _write_fixture(
    root: Path,
    *,
    registry: str = GOOD_REGISTRY,
    poll: str = GOOD_POLL,
    backup: str = GOOD_BACKUP,
    scrub: str = GOOD_SCRUB,
    polling: str = GOOD_POLLING_VENDORS,
    skill: str | None = GOOD_SKILL,
    extra: dict[str, str] | None = None,
) -> Path:
    files = {
        "rust/src/devices/registry.rs": registry,
        "rust/src/queue/poll.rs": poll,
        "rust/src/snapshots/backup.rs": backup,
        "rust/src/snapshots/scrub.rs": scrub,
        "rust/src/polling/vendors.rs": polling,
    }
    if skill is not None:
        files[".claude/skills/vendor-driver/SKILL.md"] = skill
    if extra:
        files.update(extra)
    for rel_path, content in files.items():
        target = root / rel_path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")
    return root


class LintVendorsRealRepoTests(unittest.TestCase):
    def test_real_repo_passes(self) -> None:
        self.assertEqual(lint_vendors.check_vendors(ROOT), [])

    def test_real_repo_cli_passes(self) -> None:
        self.assertEqual(lint_vendors.main(["--root", str(ROOT)]), 0)


class LintVendorsFixtureTests(unittest.TestCase):
    def test_clean_fixture_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp))
            self.assertEqual(lint_vendors.check_vendors(root), [])

    def test_literal_model_list_in_poll_sql_fails(self) -> None:
        poll = GOOD_POLL + "const OLD: &str = \"vendor = 'tachyon' AND model IN ('TNA-999')\";\n"
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), poll=poll)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(any("[vendor-poll-sql]" in e and "literal" in e for e in errors), errors)

    def test_poll_sql_not_reading_registry_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), poll="fn poll_eligibility() {}\n")
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(any("[vendor-poll-sql]" in e and "generated" in e for e in errors), errors)

    def test_vendor_missing_from_scrub_fails(self) -> None:
        scrub = GOOD_SCRUB.replace(
            '    if vendor.contains("ubiquiti") {\n'
            '        return config.pointer("/services/snmpAgent/location").and_then(Value::as_str).map(str::to_owned);\n'
            "    }\n",
            "",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), scrub=scrub)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-snmp-location]" in e and "ubiquiti" in e for e in errors),
                errors,
            )

    def test_vendor_missing_from_backup_query_fails(self) -> None:
        backup = GOOD_BACKUP.replace(", 'cambium'", "")
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), backup=backup)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-backup]" in e and "cambium" in e for e in errors),
                errors,
            )

    def test_disabled_vendor_must_stay_out_of_backup_and_snmp(self) -> None:
        registry = GOOD_REGISTRY.replace(
            'family: "epmp"',
            'family: "epmp", supports_backup: false, supports_snmp_location: false',
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), registry=registry)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(any("[vendor-backup]" in e and "cambium" in e for e in errors))
            self.assertTrue(any("[vendor-snmp-location]" in e and "cambium" in e for e in errors))
            root = _write_fixture(
                root, registry=registry,
                backup=GOOD_BACKUP.replace(", 'cambium'", ""),
                scrub=GOOD_SCRUB.replace('vendor.contains("cambium")', 'vendor.contains("epmp")'),
            )
            self.assertEqual(lint_vendors.check_vendors(root), [])

    def test_one_disabled_model_does_not_exempt_a_vendor(self) -> None:
        registry = GOOD_REGISTRY.replace(
            'model: "TNA-301"',
            'model: "TNA-301", supports_backup: false, supports_snmp_location: false',
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(
                Path(tmp), registry=registry,
                backup=GOOD_BACKUP.replace("'tachyon', ", ""),
                scrub=GOOD_SCRUB.replace('vendor.contains("tachyon")', 'vendor.contains("other")'),
            )
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(any("[vendor-backup]" in e and "tachyon" in e for e in errors))
            self.assertTrue(any("[vendor-snmp-location]" in e and "tachyon" in e for e in errors))

    def test_backup_query_rejects_unknown_vendors(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            backup = GOOD_BACKUP.replace("'ubiquiti'", "'ubiquiti', 'unregistered'")
            root = _write_fixture(Path(tmp), backup=backup)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(any("[vendor-backup]" in e and "unregistered" in e for e in errors))

    def test_vendor_missing_from_polling_vendors_fails(self) -> None:
        polling = GOOD_POLLING_VENDORS.replace('        "ubiquiti" => {}\n', "")
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), polling=polling)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-polling]" in e and "ubiquiti" in e for e in errors),
                errors,
            )

    def test_duplicate_registry_entry_fails(self) -> None:
        registry = GOOD_REGISTRY.replace(
            '    ModelSpec { vendor: "tachyon", model: "TNA-303X", family: "tachyon" },\n',
            '    ModelSpec { vendor: "tachyon", model: "TNA-303X", family: "tachyon" },\n'
            '    ModelSpec { vendor: "tachyon", model: "TNA-303X", family: "tachyon" },\n',
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), registry=registry)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-registry-duplicate]" in e for e in errors), errors
            )

    def test_stray_model_array_fails(self) -> None:
        extra = {
            "rust/src/devices/tachyon/write.rs": (
                'pub fn gate(model: &str) -> bool {\n'
                '    ["TNA-301", "TNA-303X"].iter().any(|m| m == &model)\n'
                "}\n"
            )
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), extra=extra)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-stray-model-array]" in e for e in errors), errors
            )

    def test_stray_model_array_in_test_code_passes(self) -> None:
        extra = {
            "rust/src/devices/tachyon/write.rs": (
                "pub fn gate() -> bool { true }\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                '    fn t() { let _m = ["TNA-301", "TNA-303X"]; }\n'
                "}\n"
            )
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), extra=extra)
            self.assertEqual(lint_vendors.check_vendors(root), [])

    def test_missing_skill_section_fails(self) -> None:
        skill = GOOD_SKILL.replace("Frictionless Human Setup", "Easy Setup")
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), skill=skill)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any(
                    "[vendor-skill]" in e and "Frictionless Human Setup" in e
                    for e in errors
                ),
                errors,
            )

    def test_missing_skill_file_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), skill=None)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(any("[vendor-skill]" in e for e in errors), errors)

    def test_deleted_registry_fails_closed_when_poll_exists(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp))
            (root / "rust/src/devices/registry.rs").unlink()
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-registry]" in e and "missing" in e for e in errors),
                errors,
            )
            self.assertEqual(lint_vendors.main(["--root", str(root)]), 1)

    def test_missing_registry_is_silent_for_check_but_fails_cli(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertEqual(lint_vendors.check_vendors(root), [])
            self.assertEqual(lint_vendors.main(["--root", str(root)]), 1)

    def test_registry_fields_in_any_order_parse(self) -> None:
        registry = GOOD_REGISTRY.replace(
            'ModelSpec { vendor: "tachyon", model: "TNA-301", family: "tachyon" }',
            'ModelSpec { model: "TNA-301", family: "tachyon", vendor: "tachyon" }',
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), registry=registry)
            self.assertEqual(lint_vendors.check_vendors(root), [])

    def test_extractor_boundary_stops_at_pub_fn(self) -> None:
        # A later pub fn mentioning a vendor must not satisfy the extractor.
        scrub = GOOD_SCRUB.replace(
            '    if vendor.contains("ubiquiti") {\n'
            '        return config.pointer("/services/snmpAgent/location").and_then(Value::as_str).map(str::to_owned);\n'
            "    }\n",
            "",
        ).replace(
            "\nfn scrub_other() -> bool {",
            '\npub(crate) fn scrub_other() -> bool {\n    let _v = "ubiquiti";',
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), scrub=scrub)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-snmp-location]" in e and "ubiquiti" in e for e in errors),
                errors,
            )

    def test_cli_fails_on_broken_fixture(self) -> None:
        backup = GOOD_BACKUP.replace(", 'ubiquiti'", "")
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), backup=backup)
            self.assertEqual(lint_vendors.main(["--root", str(root)]), 1)

    def test_tls_bypass_in_vendor_driver_fails(self) -> None:
        extra = {
            "rust/src/devices/tachyon/read.rs": (
                "pub fn bad() { let _ = reqwest::Client::builder(); }\n"
            ),
            "rust/src/devices/read_contract/tls.rs": (
                "pub fn ok() { let _ = reqwest::Client::builder(); }\n"
            ),
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), extra=extra)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-tls-bypass]" in e and "tachyon/read.rs" in e for e in errors),
                errors,
            )
            self.assertFalse(any("read_contract/tls.rs" in e for e in errors), errors)

    def test_driver_boundary_forbids_sql_and_arming(self) -> None:
        extra = {
            "rust/src/devices/tachyon/write.rs": (
                'pub fn bad() { let _ = sqlx::query("SELECT 1 FROM armed_grants"); }\n'
            )
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), extra=extra)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-driver-boundary]" in e for e in errors), errors
            )

    def test_custom_outcome_or_error_enum_fails_for_new_vendor(self) -> None:
        extra = {
            "rust/src/devices/tachyon/read.rs": "pub enum TachyonReadOutcome { Ok }\n",
            "rust/src/devices/cambium/read.rs": "pub enum PollError { Failed }\n",
            "rust/src/devices/ubiquiti/read.rs": "pub enum WaveReadOutcome { Ok }\n",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), extra=extra)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any(
                    "[vendor-custom-contract]" in e and "tachyon/read.rs" in e
                    for e in errors
                ),
                errors,
            )
            self.assertFalse(any("cambium/read.rs" in e for e in errors), errors)
            self.assertFalse(any("ubiquiti/read.rs" in e for e in errors), errors)

    def test_unregistered_device_directory_fails(self) -> None:
        extra = {
            "rust/src/devices/epmp/mod.rs": "pub fn extra() {}\n",
            "rust/src/devices/wave/mod.rs": "pub fn legacy() {}\n",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), extra=extra)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-dir-layout]" in e and "/epmp" in e for e in errors),
                errors,
            )
            self.assertFalse(any("/wave" in e for e in errors), errors)

    def test_scrub_native_requires_all_backup_enabled_non_tachyon_vendors(self) -> None:
        scrub = (
            'pub(super) fn scrub(export: Map<String, Value>) {\n'
            '    if let Some(vendor) = export.get("_manager_vendor").and_then(Value::as_str) {\n'
            '        if !matches!(vendor, "cambium") { return; }\n'
            '    }\n'
            '}\n'
            + GOOD_SCRUB
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), scrub=scrub)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-scrub-native]" in e and "ubiquiti" in e for e in errors),
                errors,
            )

    def test_cpe_onboarding_matches_radio_vendors_for_bools_and_roles(self) -> None:
        registry = """\
pub const SUPPORTED_VENDORS: &[&str] = &["tachyon", "cambium", "ubiquiti", "mikrotik"];
pub const SUPPORTED_MODELS: &[ModelSpec] = &[
    ModelSpec { vendor: "tachyon", model: "TNA-301", family: "tachyon", roles: &[Role::Ap, Role::Cpe] },
    ModelSpec { vendor: "cambium", model: "ePMP 4600", family: "epmp", supports_ap: true, supports_cpe: false },
    ModelSpec { vendor: "ubiquiti", model: "Wave-Nano", family: "wave", roles: &[Role::Cpe] },
    ModelSpec { vendor: "mikrotik", model: "CHR", family: "routeros", roles: &[Role::Router], supports_backup: false, supports_snmp_location: false },
];
"""
        poll = GOOD_POLL.replace(
            "OR (vendor = 'unknown'",
            "OR (vendor = 'mikrotik' COLLATE NOCASE AND model COLLATE NOCASE IN ('CHR'))\n"
            "               OR (vendor = 'unknown'",
        ).replace(", 'TNA-303X'", "")
        polling = GOOD_POLLING_VENDORS.replace(
            '        "ubiquiti" => {}\n',
            '        "ubiquiti" => {}\n        "mikrotik" => {}\n',
        )
        extra = {
            "rust/src/polling/cpe_onboarding.rs": (
                'const KNOWN_VENDORS: [&str; 3] = ["tachyon", "cambium", "mikrotik"];\n'
            )
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(
                Path(tmp), registry=registry, poll=poll, polling=polling, extra=extra
            )
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-cpe-onboarding]" in e and "ubiquiti" in e for e in errors),
                errors,
            )
            self.assertTrue(
                any("[vendor-cpe-onboarding]" in e and "mikrotik" in e for e in errors),
                errors,
            )

    def test_ui_vendor_label_requires_every_vendor(self) -> None:
        extra = {
            "web/src/lib/api.js": (
                "const VENDOR_LABEL = { tachyon: 'Tachyon', cambium: 'Cambium' };\n"
            )
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), extra=extra)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-ui-label]" in e and "ubiquiti" in e for e in errors),
                errors,
            )

    def test_onboarding_docs_required_when_docs_dir_exists(self) -> None:
        extra = {"docs/README.md": "# Docs\n"}
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), extra=extra)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-onboarding-doc]" in e and "vendor-onboarding.md" in e for e in errors),
                errors,
            )
            self.assertTrue(
                any("[vendor-onboarding-doc]" in e and "_template.md" in e for e in errors),
                errors,
            )

    def test_cpe_onboarding_registry_lookup_passes_and_inline_match_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(
                Path(tmp),
                extra={
                    "rust/src/polling/cpe_onboarding.rs": (
                        "fn is_cpe_onboarding_vendor(vendor: &str) -> bool {\n"
                        "    crate::devices::registry::models_for_vendor(vendor).any(|s| s.roles.contains(&Role::Cpe))\n"
                        "}\n"
                    )
                },
            )
            self.assertEqual(lint_vendors.check_vendors(root), [])

        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(
                Path(tmp),
                extra={
                    "rust/src/polling/cpe_onboarding.rs": (
                        'fn probe() { let Ok(vendor @ ("tachyon" | "cambium" | "ubiquiti")) = identify(); }\n'
                    )
                },
            )
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-cpe-onboarding]" in e and "registry" in e for e in errors),
                errors,
            )

    def test_cpe_onboarding_rejects_hardcoded_list_alongside_registry(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(
                Path(tmp),
                extra={
                    "rust/src/polling/cpe_onboarding.rs": (
                        "fn check(v: &str) -> bool {\n"
                        '    let _ = crate::devices::registry::models_for_vendor(v);\n'
                        '    matches!(v, "tachyon" | "cambium")\n'
                        "}\n"
                    )
                },
            )
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-cpe-onboarding]" in e and "hardcoded" in e for e in errors),
                errors,
            )

    def test_scrub_native_missing_allowlist_in_scrub_fn_fails_closed(self) -> None:
        scrub = (
            "pub(super) fn scrub(export: Map<String, Value>) {\n"
            '    let _ = export.get("_manager_vendor");\n'
            "}\n"
            + GOOD_SCRUB
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), scrub=scrub)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-scrub-native]" in e and "missing" in e for e in errors),
                errors,
            )

    def test_backup_schedule_checks_literal_and_registry_sql(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(
                Path(tmp),
                extra={
                    "rust/src/snapshots/backup/schedule.rs": (
                        'const Q: &str = "SELECT id FROM devices WHERE d.vendor IN (\'tachyon\', \'cambium\')";\n'
                    )
                },
            )
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any(
                    "[vendor-backup]" in e and "schedule.rs" in e and "ubiquiti" in e
                    for e in errors
                ),
                errors,
            )

        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(
                Path(tmp),
                backup="fn backup_sql() { let _ = SUPPORTED_MODELS; }\n",
                extra={
                    "rust/src/snapshots/backup/schedule.rs": (
                        "fn due_backups() { let _ = super::backup_sql(); }\n"
                    )
                },
            )
            self.assertEqual(lint_vendors.check_vendors(root), [])

        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(
                Path(tmp),
                backup=(
                    "fn backup_sql() { let _ = SUPPORTED_MODELS; }\n"
                    'const OLD: &str = "WHERE vendor IN (\'tachyon\')";\n'
                ),
            )
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-backup]" in e and "literal" in e for e in errors),
                errors,
            )

    def test_ui_vendor_label_missing_map_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(
                Path(tmp),
                extra={"web/src/lib/api.js": "export const OTHER = {};\n"},
            )
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-ui-label]" in e and "missing" in e for e in errors),
                errors,
            )

    def test_inline_cfg_test_field_does_not_hide_production_code(self) -> None:
        backup = (
            "struct Backups {\n"
            "    #[cfg(test)]\n"
            "    interval: u64,\n"
            "}\n"
            'const QUERY: &str = "SELECT id FROM devices WHERE vendor IN (\'tachyon\', \'cambium\')";\n'
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_fixture(Path(tmp), backup=backup)
            errors = lint_vendors.check_vendors(root)
            self.assertTrue(
                any("[vendor-backup]" in e and "ubiquiti" in e for e in errors),
                errors,
            )


if __name__ == "__main__":
    unittest.main()
