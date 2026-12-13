"""Unit tests for the deterministic Manager 2.0 UI linter (scripts/lint_ui.py)."""

from __future__ import annotations

from pathlib import Path
import sys
import tempfile
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parent.parent / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import lint_ui  # noqa: E402


GOOD_CSS = """\
:root {
  --page-bg: #f5f5f5;
  --card-bg: #ffffff;
  --text: #111827;
  --muted: #4b5563;
  --primary-fill: #0F766E;
  --primary-fill-text: #ffffff;
  --danger: #b91c1c;
  --danger-fill-text: #ffffff;
  --success-bg: #d1fae5;
  --success-text: #065f46;
  --warning-bg: #fef3c7;
  --warning-text: #92400e;
  --danger-bg: #fee2e2;
  --danger-text: #991b1b;
  --info-bg: #dbeafe;
  --info-text: #1d4ed8;
  --neutral-bg: #f3f4f6;
  --neutral-text: #374151;
  --control-border: #868e96;
}
body { background: var(--page-bg); color: var(--text); }
table { font-variant-numeric: tabular-nums; }
button:focus-visible { outline: 2px solid var(--primary-fill); }
@media (prefers-reduced-motion: reduce) { * { transition: none !important; } }
"""

GOOD_HTML = (
    '<!doctype html><html><head>'
    '<meta name="viewport" content="width=device-width, initial-scale=1">'
    "</head><body></body></html>\n"
)


def _write_ui(
    root: Path,
    *,
    css: str = GOOD_CSS,
    js: str = "'use strict';\n",
    html: str = GOOD_HTML,
) -> Path:
    assets = root / "rust" / "src" / "ui" / "assets"
    assets.mkdir(parents=True, exist_ok=True)
    (assets / "v2.css").write_text(css, encoding="utf-8")
    (assets / "v2.js").write_text(js, encoding="utf-8")
    (assets / "index.html").write_text(html, encoding="utf-8")
    return root


class LintUiTests(unittest.TestCase):
    def test_clean_ui_assets_pass(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_ui(Path(tmp))
            self.assertEqual(lint_ui.check_ui(root), [])

    def test_raw_hex_outside_root_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad_css = GOOD_CSS + "\n.badge { color: #ff0000; }\n"
            errors = lint_ui.check_ui(_write_ui(Path(tmp), css=bad_css))
            self.assertTrue(
                any("[ui-raw-hex]" in err and "#ff0000" in err for err in errors),
                errors,
            )

    def test_low_contrast_token_fails_wcag_aa(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad_css = GOOD_CSS.replace("--muted: #4b5563;", "--muted: #9ca3af;")
            errors = lint_ui.check_ui(_write_ui(Path(tmp), css=bad_css))
            self.assertTrue(
                any("[ui-contrast]" in err and "--muted" in err for err in errors),
                errors,
            )

    def test_missing_css_accessibility_baselines_fail(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            minimal_css = GOOD_CSS.replace("tabular-nums", "normal").replace(
                "prefers-reduced-motion", "print"
            )
            errors = lint_ui.check_ui(_write_ui(Path(tmp), css=minimal_css))
            self.assertTrue(any("tabular-nums" in err for err in errors), errors)
            self.assertTrue(
                any("prefers-reduced-motion" in err for err in errors), errors
            )

    def test_js_forbids_innerhtml_blocking_dialogs_and_post_await_current_target(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad_js = (
                "'use strict';\n"
                "el.innerHTML = '<b>unsafe</b>';\n"
                "const why = prompt('Reason');\n"
                "form.addEventListener('submit', async ev => {\n"
                "  ev.preventDefault();\n"
                "  await fetch('/api/test');\n"
                "  ev.currentTarget.reset();\n"
                "});\n"
            )
            errors = lint_ui.check_ui(_write_ui(Path(tmp), js=bad_js))
            self.assertTrue(any("innerHTML" in err for err in errors), errors)
            self.assertTrue(any("prompt()" in err for err in errors), errors)
            self.assertTrue(any("ev.currentTarget" in err for err in errors), errors)

    def test_js_allows_capturing_current_target_before_await(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            good_js = (
                "'use strict';\n"
                "form.addEventListener('submit', async ev => {\n"
                "  ev.preventDefault();\n"
                "  const formEl = ev.currentTarget;\n"
                "  await fetch('/api/test');\n"
                "  formEl.reset();\n"
                "});\n"
            )
            self.assertEqual(lint_ui.check_ui(_write_ui(Path(tmp), js=good_js)), [])

    def test_html_forbids_inline_style_and_inline_event_handlers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad_html = (
                "<!doctype html><html><head></head><body>"
                '<button style="color:red" onclick="go()">Go</button>'
                "</body></html>"
            )
            errors = lint_ui.check_ui(_write_ui(Path(tmp), html=bad_html))
            self.assertTrue(any("viewport" in err for err in errors), errors)
            self.assertTrue(any("style=" in err for err in errors), errors)
            self.assertTrue(any("on*=" in err for err in errors), errors)

    def test_dark_mode_contrast_is_checked_automatically(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad_dark = GOOD_CSS + (
                "\n@media (prefers-color-scheme: dark) { :root { "
                "--page-bg: #0c1417; --card-bg: #131f24; --text: #edf3f2; --muted: #2a3438; "
                "} }\n"
            )
            errors = lint_ui.check_ui(_write_ui(Path(tmp), css=bad_dark))
            self.assertTrue(
                any("[ui-contrast]" in err and "(dark)" in err and "--muted" in err for err in errors),
                errors,
            )

    def test_repo_ui_assets_pass_lint_ui(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        self.assertEqual(lint_ui.check_ui(repo_root), [])


if __name__ == "__main__":
    unittest.main()
