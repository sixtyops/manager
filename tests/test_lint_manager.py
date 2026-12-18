"""Unit tests for the opinionated Manager linter (scripts/lint_manager.py)."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))

from lint_baseline import check_base  # noqa: E402
import lint_gate  # noqa: E402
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


class RustSourceTests(unittest.TestCase):
    def violations(self, path: str, source: str) -> list[str]:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_repo(root, {f"rust/src/{path}": source})
            metrics = lint_manager.collect_metrics(root)
            errors, _ = lint_manager.compare_against_baseline(metrics, EMPTY_BASELINE)
            return [e for e in errors if not e.startswith("[no-unmounted-rust-src]")]

    def test_device_writes_require_executor_or_queue(self) -> None:
        for path in ("web.rs", "jobs/web.rs", "jobs/web/routes.rs", "config_preview/plan.rs",
                     "admission/mod.rs", "standards/nested/check.rs"):
            for source in (
                "use crate::devices::Driver;",
                "use crate::{devices as d, other};",
                "use crate::tachyon :: {read, prepare_config};",
                "tachyon::write_config();",
                "use crate::tachyon as t; t::write();",
                "use crate::tachyon::*;",
                "use crate::tachyon::{self as t}; t::write();",
                "use crate::tachyon::{*}; write_config();",
                "crate::cambium::apply();",
                "wave /* comment */ :: firmware();",
            ):
                with self.subTest(path=path, source=source):
                    errors = self.violations(path, source)
                    self.assertTrue(any("[no-direct-device-writes]" in e for e in errors), errors)

    def test_allowed_routes_and_reads(self) -> None:
        self.assertEqual(self.violations("executor/mod.rs", "devices::apply();"), [])
        self.assertEqual(self.violations(
            "web.rs", "use crate::{queue, executor}; queue::submit(tachyon::ntp_evidence());"
        ), [])

    def test_blocking_and_unbounded_calls(self) -> None:
        for call in ("std :: thread::sleep(d)", "mpsc::unbounded_channel::<Job>()",
                     "unbounded_channel()", "println!()", "eprintln!()"):
            with self.subTest(call=call):
                errors = self.violations("main.rs", f"fn run() {{\n {call}; }}")
                self.assertEqual(len(errors), 1)
                self.assertIn("[no-blocking-or-unbounded] rust/src/main.rs:2:", errors[0])
        self.assertEqual(self.violations(
            "lib.rs", "tokio::time::sleep(d).await; mpsc::channel(16);"
        ), [])

    def test_blocking_imports_and_unrelated_names(self) -> None:
        for source in (
            "use std::thread; thread::sleep(d);",
            "use std::thread::{sleep}; sleep(d);",
            "use std::thread::sleep as pause; pause(d);",
        ):
            with self.subTest(source=source):
                errors = self.violations("lib.rs", source)
                self.assertTrue(any("no-blocking-or-unbounded" in e for e in errors), errors)
        self.assertEqual(self.violations(
            "lib.rs", "use tokio::time::sleep; sleep(d).await; let unbounded_channel = false;"
        ), [])

    def test_cfg_scopes_stop_at_field_boundaries_and_include_generic_signatures(self) -> None:
        source = """
            #[cfg(test)] fn sample() -> Result<(), E> { println!(); Ok(()) }
            #[cfg(feature = "bench")] fn bench() -> Result<(), E> { println!(); Ok(()) }
            struct S { #[cfg(test)] x: u32 }
            fn prod() { tracing::error!(password); }
        """
        errors = self.violations("lib.rs", source)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("[no-secret-tracing] rust/src/lib.rs:5:", errors[0])

    def test_bench_exempts_only_its_prints(self) -> None:
        self.assertEqual(self.violations("bench.rs", "eprintln!();"), [])
        self.assertEqual(len(self.violations("bench.rs", "std::thread::sleep(d);")), 1)
        source = """
            #[cfg(feature = "bench")]
            if bench() { match bench::run() { Err(e) => eprintln!("{e}"), _ => {} } }
            #[cfg(feature="bench")] fn stats() { println!(); }
            #[cfg(not(feature = "bench"))] fn server() { println!(); }
            eprintln!();
        """
        errors = self.violations("main.rs", source)
        self.assertEqual(len(errors), 2, errors)
        self.assertIn("main.rs:5:", errors[0])
        self.assertIn("main.rs:6:", errors[1])

    def test_secret_fields_values_and_captures(self) -> None:
        for level in ("trace", "debug", "info", "warn", "error"):
            for args in (
                'password = %input', '?passwd', 'secret', 'data = %user.access_token',
                '"session.token" = %value', '"cookie" = value', 'api_key', 'key = ?load(private_key)',
                '"{token:?}"', 'token_id = %token', 'r#"key {api_key}"#',
            ):
                with self.subTest(level=level, args=args):
                    errors = self.violations("lib.rs", f"tracing::{level}!(\n {args}\n);")
                    self.assertEqual(len(errors), 1, errors)
                    self.assertIn("[no-secret-tracing] rust/src/lib.rs:1:", errors[0])
                    self.assertNotIn(args, errors[0].split("] ", 1)[1])

    def test_safe_metadata_and_message_text(self) -> None:
        self.assertEqual(self.violations("lib.rs", """
            tracing::info!(
                password_len = password.len(), passwd_count,
                secret_present = secret.is_some(), token_hash, cookie_id,
                api_key_version, has_private_key, is_token_valid, tokenizer,
                "password reset {{token}} {token_id}"
            );
        """), [])

    def test_skip_tests_comments_and_literals_then_resume(self) -> None:
        bad = "wave::apply(); tracing::warn!(password); println!();"
        for path in ("web_tests.rs", "tests/web.rs", "web/tests.rs"):
            self.assertEqual(self.violations(path, bad), [])
        source = f'''
            /* outer /* comment */ {bad} */
            // {bad}
            let text = r##" " {bad} " "##;
            let brace = '}}';
            #[cfg(test)] mod tests {{ fn run() {{ {bad} }} }}
            #[cfg(test)] #[tokio::test] async fn extra() {{ {bad} }}
            #[cfg(not(test))] fn prod() {{ {bad} }}
        '''
        errors = self.violations("web.rs", source)
        self.assertEqual(len(errors), 3, errors)
        self.assertTrue(all("web.rs:8:" in e for e in errors), errors)


class WorkerGateTests(unittest.TestCase):
    def test_all_runs_checks_with_workspace_toolchain(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            write_repo(root, {"scripts/lint-baseline.json": json.dumps(EMPTY_BASELINE)})
            with (
                patch.dict(os.environ, {"HOME": str(root)}, clear=True),
                patch("lint_gate.subprocess.run") as run,
            ):
                run.return_value.stdout = "stable-test-host (overridden by rust-toolchain.toml)\n"
                self.assertEqual(lint_manager.main(["--root", tmp, "--all"]), 0)
                self.assertNotIn("CARGO_TARGET_DIR", os.environ)
            lookup, fmt, clippy, test, suite = run.call_args_list
            self.assertEqual(lookup.args[0], ["rustup", "show", "active-toolchain"])
            self.assertEqual(lookup.kwargs["cwd"], root / "rust")
            self.assertEqual(fmt.args[0], ["cargo", "fmt", "--all", "--", "--check"])
            self.assertEqual(
                clippy.args[0],
                "cargo clippy --workspace --all-targets --all-features --locked -- "
                "-D warnings -D clippy::pedantic -D clippy::unwrap_used "
                "-D clippy::expect_used -D clippy::panic".split(),
            )
            self.assertEqual(test.args[0], "cargo test --workspace --all-features --locked".split())
            for step in (fmt, clippy, test):
                self.assertEqual(step.kwargs["cwd"], root / "rust")
                self.assertEqual(
                    step.kwargs["env"]["CARGO_TARGET_DIR"],
                    str(root / ".cache/manager/cargo-target/stable-test-host"),
                )
            self.assertEqual(suite.kwargs["cwd"], root)
            self.assertEqual(
                suite.args[0],
                [sys.executable, "-m", "unittest", "discover", "-s", "tests",
                 "-p", "test_lint_manager.py", "-v"],
            )

    def test_all_stops_on_static_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            write_repo(Path(tmp), {
                "scripts/lint-baseline.json": json.dumps(EMPTY_BASELINE),
                "rust/src/lib.rs": "fn bad() { todo!(); }",
            })
            with patch("lint_gate.subprocess.run") as run:
                self.assertEqual(lint_manager.main(["--root", tmp, "--all"]), 1)
                run.assert_not_called()

    def test_all_keeps_target_and_stops_at_first_failure(self) -> None:
        with (
            patch.dict(os.environ, {"CARGO_TARGET_DIR": "/custom/target"}),
            patch("lint_gate.subprocess.run") as run,
        ):
            run.side_effect = subprocess.CalledProcessError(1, "cargo fmt")
            self.assertEqual(lint_gate.run_all(ROOT), 1)
            run.assert_called_once()
            self.assertEqual(run.call_args.args[0][:2], ["cargo", "fmt"])
            self.assertEqual(run.call_args.kwargs["env"]["CARGO_TARGET_DIR"], "/custom/target")

    def test_all_fails_before_cargo_without_a_toolchain(self) -> None:
        with (
            patch.dict(os.environ, {}, clear=True),
            patch("lint_gate.subprocess.run") as run,
        ):
            run.side_effect = FileNotFoundError("rustup")
            self.assertEqual(lint_gate.run_all(ROOT), 1)
            run.assert_called_once()

    def test_prune_shared_cargo_target_caps_own_crate_and_keeps_third_party(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            shared_root = root / ".cache" / "manager" / "cargo-target"
            target_dir = shared_root / "1.100.1-test"
            own_build = target_dir / "debug" / "build" / "sixtyops-manager"
            dep_build = target_dir / "debug" / "build" / "tokio" / "abc123"
            incremental = target_dir / "debug" / "incremental"
            dep_build.mkdir(parents=True)
            (dep_build / "libtokio.rlib").write_text("keep")

            for index in range(6):
                build_entry = own_build / f"hash-{index}"
                build_entry.mkdir(parents=True)
                os.utime(build_entry, (1_000 + index, 1_000 + index))
                inc_entry = incremental / f"sixtyops_manager-{index}"
                inc_entry.mkdir(parents=True)
                os.utime(inc_entry, (2_000 + index, 2_000 + index))

            removed = lint_gate.prune_shared_cargo_target(
                target_dir, keep=2, shared_root=shared_root
            )
            self.assertEqual(removed, 8)
            self.assertEqual(
                sorted(p.name for p in own_build.iterdir()),
                ["hash-4", "hash-5"],
            )
            self.assertEqual(
                sorted(p.name for p in incremental.iterdir()),
                ["sixtyops_manager-4", "sixtyops_manager-5"],
            )
            self.assertTrue((dep_build / "libtokio.rlib").exists())

            outside = root / "custom-target"
            outside_entry = outside / "debug" / "build" / "sixtyops-manager" / "hash-0"
            outside_entry.mkdir(parents=True)
            self.assertEqual(
                lint_gate.prune_shared_cargo_target(outside, keep=0, shared_root=shared_root),
                0,
            )
            self.assertTrue(outside_entry.exists())

    def test_acceptance_cargo_target_uses_shared_cache_and_blocks_root_builds(self) -> None:
        if str(ROOT) not in sys.path:
            sys.path.insert(0, str(ROOT))
        from acceptance import cargo_target

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "rust").mkdir()
            shared = root / ".cache" / "manager" / "cargo-target" / "1.100.1-test"
            shared.mkdir(parents=True)
            with (
                patch.dict(os.environ, {"HOME": str(root)}, clear=True),
                patch.object(cargo_target.subprocess, "run") as run,
            ):
                run.return_value.stdout = "1.100.1-test (overridden)\n"
                self.assertEqual(cargo_target.resolve_cargo_target_dir(root), shared)

            with (
                patch.dict(os.environ, {"HOME": str(root)}, clear=True),
                patch.object(cargo_target.os, "geteuid", return_value=0),
                patch.object(cargo_target.subprocess, "run") as run,
            ):
                run.return_value.stdout = "1.100.1-test\n"
                with self.assertRaises(RuntimeError):
                    cargo_target.example_command("tachyon_ntp_probe", "ACCEPTANCE_TACHYON_NTP_COMMAND", repo_root=root)

                prebuilt = shared / "debug" / "examples" / "tachyon_ntp_probe"
                prebuilt.parent.mkdir(parents=True)
                prebuilt.write_text("#!/bin/sh\n")
                self.assertEqual(
                    cargo_target.example_command("tachyon_ntp_probe", "ACCEPTANCE_TACHYON_NTP_COMMAND", repo_root=root),
                    [str(prebuilt)],
                )

            with (
                patch.dict(os.environ, {"HOME": str(root)}, clear=True),
                patch.object(cargo_target.os, "geteuid", return_value=501),
                patch.object(cargo_target.subprocess, "run") as run,
            ):
                run.side_effect = [
                    type("R", (), {"stdout": "1.100.1-test\n"})(),
                    type("R", (), {"returncode": 0})(),
                ]
                cmd = cargo_target.example_command("tachyon_ntp_probe", repo_root=root)
                self.assertEqual(cmd, [str(shared / "debug" / "examples" / "tachyon_ntp_probe")])
                self.assertEqual(run.call_args_list[1].kwargs["env"]["CARGO_TARGET_DIR"], str(shared))

                with patch.dict(os.environ, {"CARGO_TARGET_DIR": str(shared)}):
                    self.assertEqual(cargo_target.example_command("tachyon_ntp_probe", repo_root=root), cmd)
                    self.assertEqual(run.call_count, 2)
                    with patch.dict(os.environ, {"ACCEPTANCE_TACHYON_NTP_COMMAND": '"/tmp/prebuilt probe" --flag'}):
                        self.assertEqual(
                            cargo_target.example_command("tachyon_ntp_probe", "ACCEPTANCE_TACHYON_NTP_COMMAND", repo_root=root),
                            ["/tmp/prebuilt probe", "--flag"],
                        )
                    self.assertEqual(run.call_count, 2)


class BaselineTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.git("init", "-q")
        self.base = {
            "version": 1,
            "dead_code": {"src.rs": 2},
            "oversized_files": {"src.rs": 602},
            "empty_proof_tables": {"src.rs": ["A", "B"]},
            "unmounted_production_files": ["old.rs"],
        }
        write_repo(self.root, {"scripts/lint-baseline.json": json.dumps(self.base)})
        self.commit_fixture()

    def git(self, *args: str) -> None:
        subprocess.run(["git", *args], cwd=self.root, capture_output=True, check=True)

    def commit_fixture(self) -> None:
        self.git("add", ".")
        self.git(
            "-c", "user.name=lint", "-c", "user.email=lint@example.invalid",
            "-c", "commit.gpgSign=false", "commit", "-qm", "Save lint fixture",
        )

    def test_base_ref_accepts_equal_and_reduced_debt(self) -> None:
        self.assertEqual(check_base(self.root, "HEAD", self.base), [])
        reduced = {
            "note": "Fewer exceptions",
            "dead_code": {"src.rs": 1},
            "empty_proof_tables": {"src.rs": ["B"]},
            "unmounted_production_files": [],
            "new_rule": {},
        }
        self.assertEqual(check_base(self.root, "HEAD", reduced), [])

    def test_base_ref_rejects_inflation(self) -> None:
        for category, value in (
            ("dead_code", {"src.rs": 3}),
            ("dead_code", {"new.rs": 1}),
            ("oversized_files", {"src.rs": 603}),
            ("empty_proof_tables", {"src.rs": ["B", "C"]}),
            ("unmounted_production_files", ["new.rs"]),
            ("unmounted_production_files", ["old.rs", "old.rs"]),
            ("new_rule", {"src.rs": 1}),
        ):
            with self.subTest(category=category, value=value):
                write_repo(self.root, {"scripts/lint-baseline.json": json.dumps({category: value})})
                self.assertEqual(lint_manager.main(["--root", str(self.root), "--base-ref", "HEAD"]), 1)

    def test_base_ref_rejects_bad_ref_or_broken_base(self) -> None:
        self.assertTrue(check_base(self.root, "missing", self.base))
        write_repo(self.root, {"scripts/lint-baseline.json": "{"})
        self.commit_fixture()
        self.assertTrue(check_base(self.root, "HEAD", self.base))
        (self.root / "scripts/lint-baseline.json").unlink()
        write_repo(self.root, {"scripts/lint_manager.py": ""})
        self.commit_fixture()
        self.assertTrue(check_base(self.root, "HEAD", self.base))

    def test_base_ref_requires_a_committed_baseline(self) -> None:
        (self.root / "scripts/lint-baseline.json").unlink()
        write_repo(self.root, {"README.md": "Before lint"})
        self.commit_fixture()
        self.assertTrue(check_base(self.root, "HEAD", self.base))


if __name__ == "__main__":
    unittest.main()
