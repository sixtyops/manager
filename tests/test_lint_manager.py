"""Unit tests for the opinionated Manager linter (scripts/lint_manager.py)."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))

import lint_manager  # noqa: E402


def write_repo(base: Path, files: dict[str, str]) -> None:
    for rel_path, content in files.items():
        target = base / rel_path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")


MINIMAL_CARGO = """
[workspace.lints.rust]
unsafe_code = "deny"
unsafe_op_in_unsafe_fn = "deny"

[workspace.lints.clippy]
await_holding_lock = "deny"
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
todo = "deny"
unimplemented = "deny"
dbg_macro = "deny"
"""

EMPTY_BASELINE = {
    "version": 1,
    "dead_code": {},
    "unmounted_production_files": [],
    "empty_proof_tables": {},
    "oversized_files": {},
}


class LintManagerTests(unittest.TestCase):
    def test_clean_repo_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_repo(
                root,
                {
                    "rust/Cargo.toml": MINIMAL_CARGO,
                    "rust/src/lib.rs": "mod wired;\npub fn run() { wired::ok(); }\n",
                    "rust/src/wired.rs": "pub fn ok() {}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { todo!(); }\n}\n",
                    "scripts/lint-baseline.json": json.dumps(EMPTY_BASELINE),
                },
            )
            self.assertEqual(lint_manager.main(["--root", str(root)]), 0)

    def test_rejects_new_dead_code(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_repo(
                root,
                {
                    "rust/Cargo.toml": MINIMAL_CARGO,
                    "rust/src/lib.rs": "mod island;\n",
                    "rust/src/island.rs": "#![allow(dead_code)]\npub fn unused() {}\n",
                    "scripts/lint-baseline.json": json.dumps(EMPTY_BASELINE),
                },
            )
            metrics = lint_manager.collect_metrics(root)
            errors, _ = lint_manager.compare_against_baseline(metrics, EMPTY_BASELINE)
            self.assertTrue(any("no-new-dead-code" in e for e in errors), errors)

    def test_rejects_unmounted_and_cfg_test_production_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_repo(
                root,
                {
                    "rust/Cargo.toml": MINIMAL_CARGO,
                    "rust/src/lib.rs": '#[cfg(test)]\n#[path = "devices/fake_vendor.rs"]\nmod fake_vendor;\n',
                    "rust/src/devices/fake_vendor.rs": "pub fn poll() {}\n",
                    "rust/src/devices/orphan.rs": "pub fn orphan() {}\n",
                    "scripts/lint-baseline.json": json.dumps(EMPTY_BASELINE),
                },
            )
            metrics = lint_manager.collect_metrics(root)
            errors, _ = lint_manager.compare_against_baseline(metrics, EMPTY_BASELINE)
            self.assertEqual(len(errors), 2, errors)
            self.assertTrue(all("no-unmounted-rust-src" in e for e in errors))

    def test_rejects_empty_proof_table(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_repo(
                root,
                {
                    "rust/Cargo.toml": MINIMAL_CARGO,
                    "rust/src/lib.rs": "mod gate;\n",
                    "rust/src/gate.rs": "pub const PROVEN: &[&str] = &[];\n",
                    "scripts/lint-baseline.json": json.dumps(EMPTY_BASELINE),
                },
            )
            metrics = lint_manager.collect_metrics(root)
            errors, _ = lint_manager.compare_against_baseline(metrics, EMPTY_BASELINE)
            self.assertTrue(any("no-new-empty-proof-tables" in e for e in errors), errors)

    def test_rejects_unfinished_macros_in_production_code(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_repo(
                root,
                {
                    "rust/Cargo.toml": MINIMAL_CARGO,
                    "rust/src/lib.rs": "pub fn run() { todo!(\"later\"); }\n",
                    "scripts/lint-baseline.json": json.dumps(EMPTY_BASELINE),
                },
            )
            metrics = lint_manager.collect_metrics(root)
            errors, _ = lint_manager.compare_against_baseline(metrics, EMPTY_BASELINE)
            self.assertTrue(any("no-unfinished-macros" in e for e in errors), errors)

    def test_rejects_oversized_new_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            big = "\n".join(f"pub fn f{i}() {{}}" for i in range(lint_manager.MAX_PROD_LINES + 5))
            write_repo(
                root,
                {
                    "rust/Cargo.toml": MINIMAL_CARGO,
                    "rust/src/lib.rs": "mod big;\n",
                    "rust/src/big.rs": big + "\n",
                    "scripts/lint-baseline.json": json.dumps(EMPTY_BASELINE),
                },
            )
            metrics = lint_manager.collect_metrics(root)
            errors, _ = lint_manager.compare_against_baseline(metrics, EMPTY_BASELINE)
            self.assertTrue(any("no-file-bloat" in e for e in errors), errors)

    def test_shrink_baseline_only_tightens_downward(self) -> None:
        baseline = {
            "version": 1,
            "dead_code": {"rust/src/a.rs": 3, "rust/src/b.rs": 1},
            "unmounted_production_files": ["rust/src/old.rs"],
            "empty_proof_tables": {"rust/src/a.rs": ["PROVEN"]},
            "oversized_files": {"rust/src/a.rs": 700},
        }
        metrics = {
            "dead_code": {"rust/src/a.rs": 1, "rust/src/new_bad.rs": 2},
            "unmounted_production_files": ["rust/src/new_orphan.rs"],
            "empty_proof_tables": {"rust/src/new_bad.rs": ["NEW_EMPTY"]},
            "oversized_files": {"rust/src/a.rs": 650, "rust/src/new_big.rs": 900},
            "unfinished_macros": {},
        }
        shrunk = lint_manager.shrink_baseline(metrics, baseline)
        self.assertEqual(shrunk["dead_code"], {"rust/src/a.rs": 1})
        self.assertEqual(shrunk["unmounted_production_files"], [])
        self.assertEqual(shrunk["empty_proof_tables"], {})
        self.assertEqual(shrunk["oversized_files"], {"rust/src/a.rs": 650})

    def test_pr_prompt_contract(self) -> None:
        self.assertEqual(
            lint_manager.check_pr_prompt_contract(
                "Add opinionated linter and PR prompt gate",
                "## Prompt\nAdd an opinionated deterministic linter and enforce PR prompts.\n\n## Evidence\n- Passed\n",
            ),
            [],
        )
        missing_prompt = lint_manager.check_pr_prompt_contract(
            "Add opinionated linter",
            "## Summary\nSome summary without a prompt section.\n",
        )
        self.assertTrue(any("## Prompt" in e for e in missing_prompt), missing_prompt)

        placeholder_only = lint_manager.check_pr_prompt_contract(
            "fix",
            "## Prompt\n<!-- Paste the exact prompt given to the agent. -->\n",
        )
        self.assertEqual(len(placeholder_only), 2, placeholder_only)

    def test_missing_cargo_lint_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_repo(
                root,
                {
                    "rust/Cargo.toml": '[workspace.lints.clippy]\nunwrap_used = "deny"\n',
                    "scripts/lint-baseline.json": json.dumps(EMPTY_BASELINE),
                },
            )
            errors = lint_manager.check_cargo_lints(root)
            self.assertTrue(any("todo" in e for e in errors), errors)


if __name__ == "__main__":
    unittest.main()
