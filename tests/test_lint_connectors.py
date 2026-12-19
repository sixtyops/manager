"""Exercise the connector ratchet with small Rust trees."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import lint_connectors as lint

REGISTRY = """
pub const SUPPORTED_VENDORS: &[&str] = &["acme", "other"];
pub const SUPPORTED_MODELS: &[ModelSpec] = &[
    ModelSpec { vendor: "acme", model: "ZX-30", family: "wave", aliases: &["radiox"] },
];
"""
BENCH = "rust/src/bench.rs"


class ConnectorTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.write(lint.REGISTRIES[0], REGISTRY)
        self.write("rust/examples/probe.rs", "fn main() {}")
        self.write(lint.BASELINE, "{}")

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def test_case_folded_literals(self):
        self.write(BENCH, '''
            fn run() {
                log!("aCME {}", r##"OTHER"##, b"Wave", br#"RadioX"#, "ZX-55");
                let _ = "acmeworks";
            }
        ''')
        self.assertEqual(lint.counts(self.root)[BENCH], {"literals": 5, "paths": 0})

    def test_grouped_imports_and_paths(self):
        self.write(BENCH, """
            pub use crate::devices::{acme as a, other::Reader};
            use super::MAX_WAVE_CONCURRENCY;
            fn run() { vendors :: wave::read(); crate::devices::r#acme::go(); }
        """)
        self.assertEqual(lint.counts(self.root)[BENCH], {"literals": 0, "paths": 4})

    def test_production_after_test(self):
        self.write(BENCH, '''
            /// "other"
            /* "acme" /* wave::go() */ */
            #[cfg(test)] mod tests { fn one() { log!("}", "acme"); } }
            #[cfg(test)] #[test] fn check() { other::run(); }
            // "wave"
            #[cfg(not(test))] fn run() { log!("acme"); }
        ''')
        self.assertEqual(lint.counts(self.root), {BENCH: {"literals": 1, "paths": 0}})

    def test_external_test_module_with_production_reuse(self):
        self.write("rust/src/lib.rs", "#[cfg(test)] mod checks;")
        self.write("rust/src/checks.rs", 'mod nested; fn check() { log!("acme"); }')
        nested = "rust/src/checks/nested.rs"
        self.write(nested, "fn run() { wave::go(); }")
        self.assertEqual(lint.counts(self.root), {})
        self.write(BENCH, '#[path = "checks/nested.rs"] mod live;')
        self.assertEqual(set(lint.counts(self.root)), {nested})

    def test_cross_adapter_and_second_registry(self):
        self.write(lint.REGISTRIES[1], "vendors! { NewCo => newco }")
        self.write("rust/src/devices/wave/mod.rs", 'fn run() { log!("acme"); }')
        path = "rust/src/vendors/newco/read.rs"
        self.write(path, 'fn run() { log!("NEWCO", "other"); devices::wave::go(); }')
        self.assertEqual(lint.counts(self.root), {path: {"literals": 1, "paths": 1}})

    def test_new_example_fails_without_rewriting_baseline(self):
        self.write("rust/examples/probe.rs", 'fn main() { log!("Acme"); }')
        self.assertIn("rust/examples/probe.rs", lint.check_connectors(self.root)[0])
        self.assertEqual((self.root / lint.BASELINE).read_text(), "{}")

    def test_second_occurrence_fails(self):
        self.write(BENCH, 'fn run() { log!("acme"); }')
        self.assertEqual(lint.check_connectors(self.root, update=True), [])
        self.write(BENCH, 'fn run() { log!("acme", "acme"); }')
        self.assertIn("increased from 1 to 2", lint.check_connectors(self.root)[0])

    def test_stale_baseline_reports_exact_fix(self):
        self.write(lint.BASELINE, json.dumps({BENCH: {"literals": 2, "paths": 0}}))
        for body, fix in [('log!("Acme");', "set to 1"), ("", f'delete "{BENCH}"')]:
            self.write(BENCH, "fn run() {" + body + "}")
            error, = lint.check_connectors(self.root)
            self.assertIn(f'{lint.BASELINE}["{BENCH}"]["literals"] = 2', error)
            self.assertIn(fix, error)
            self.assertIn("python3 scripts/lint_connectors.py --update-baseline", error)

    def test_base_ref_blocks_baseline_inflation(self):
        def git(*args):
            subprocess.run(["git", *args], cwd=self.root, check=True)
        git("init", "-q")
        git("add", lint.BASELINE)
        git("-c", "user.name=lint", "-c", "user.email=lint@example.invalid",
            "commit", "-qm", "fixture", "--no-gpg-sign")
        self.write(BENCH, "fn run() { devices::acme::go(); }")
        self.assertEqual(lint.check_connectors(self.root, update=True), [])
        self.assertIn("increased", lint.check_connectors(self.root, "HEAD")[0])

    def test_missing_registry_fails_closed(self):
        self.write(BENCH, "fn run() {}")
        (self.root / lint.REGISTRIES[0]).unlink()
        self.assertIn("missing registry", lint.check_connectors(self.root)[0])

    def test_missing_root_fails_closed(self):
        (self.root / "rust/examples").rename(self.root / "elsewhere")
        self.assertIn("rust/examples", lint.check_connectors(self.root)[0])

    def test_invalid_syntax_fails_closed(self):
        for source in ["fn run() {", "fn run() { let x = ; }"]:
            self.write(BENCH, source)
            self.assertIn("syntax check failed", lint.check_connectors(self.root)[0])
