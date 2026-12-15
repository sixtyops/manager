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
    rust_routes: tuple[str, ...] = ("/api/test",),
) -> Path:
    assets = root / "web" / "src"
    assets.mkdir(parents=True, exist_ok=True)
    (assets / "console.css").write_text(css, encoding="utf-8")
    (assets / "api.js").write_text(js, encoding="utf-8")
    (assets / "index.html").write_text(html, encoding="utf-8")
    (root / "rust/src").mkdir(parents=True, exist_ok=True)
    if rust_routes:
        routes_rs = root / "rust" / "src" / "stub_routes.rs"
        lines = ["pub fn router() -> Router {"]
        for route in rust_routes:
            lines.append(f'    Router::new().route("{route}", get(stub));')
        lines.append("}")
        routes_rs.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return root


class LintUiTests(unittest.TestCase):
    def test_svelte_components_check_api_and_markup(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_ui(Path(tmp))
            (root / "web/src/Panel.svelte").write_text(
                "<script>api('missing')</script>{@html data}", encoding="utf-8"
            )
            errors = lint_ui.check_ui(root)
            self.assertTrue(any("/api/missing" in err for err in errors))
            self.assertTrue(any("unsafe or inline" in err for err in errors))

    def test_clean_ui_assets_pass(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_ui(Path(tmp))
            self.assertEqual(lint_ui.check_ui(root), [])

    def test_discoverable_metadata_inputs_fail_outside_advanced_form(self) -> None:
        html = GOOD_HTML.replace(
            "</body>",
            '<form><label>Radio model<input name="model"></label>'
            '<label>Current version on radio<input name="running_version"></label>'
            "</form></body>",
        )
        with tempfile.TemporaryDirectory() as tmp:
            errors = lint_ui.check_ui(_write_ui(Path(tmp), html=html))
            self.assertTrue(
                any("[ui-north-star]" in error and "Radio model" in error for error in errors),
                errors,
            )
            self.assertTrue(
                any("[ui-north-star]" in error and "version" in error.lower() for error in errors),
                errors,
            )

    def test_advanced_manual_metadata_and_clean_forms_pass(self) -> None:
        html = GOOD_HTML.replace(
            "</body>",
            '<form><label>Radio IP address<input name="ip"></label></form>'
            '<details id="firmware-advanced"><form>'
            '<label>Radio model<input name="model"></label>'
            '<label>Current version on radio<input name="running_version"></label>'
            "</form></details></body>",
        )
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(lint_ui.check_ui(_write_ui(Path(tmp), html=html)), [])

    def test_discoverable_metadata_inputs_in_javascript_fail(self) -> None:
        js = "const form = `<label>Radio model<input name=\"model\"></label>`;\n"
        with tempfile.TemporaryDirectory() as tmp:
            errors = lint_ui.check_ui(_write_ui(Path(tmp), js=js))
            self.assertTrue(any("[ui-north-star]" in error for error in errors), errors)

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

    def test_svelte_api_paths_include_relative_calls(self) -> None:
        paths = lint_ui.extract_js_api_paths(
            "fetch('/api/' + path); api('arming/keys'); api('firmware/releases');"
        )
        self.assertEqual(paths, ["/api/arming/keys", "/api/firmware/releases"])

    def test_unmounted_api_route_call_fails_contract(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            js = "'use strict';\nawait api('/api/definitely-not-mounted');\n"
            errors = lint_ui.check_ui(_write_ui(Path(tmp), js=js))
            self.assertTrue(
                any(
                    "[ui-api-contract]" in err
                    and "/api/definitely-not-mounted" in err
                    for err in errors
                ),
                errors,
            )

    def test_mounted_template_route_and_query_string_pass_contract(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            js = (
                "'use strict';\n"
                "await api(`/api/configs/${encodeURIComponent(ip)}/latest`);\n"
                "await api('/api/test?limit=5');\n"
            )
            root = _write_ui(
                Path(tmp),
                js=js,
                rust_routes=("/api/test", "/api/configs/{ip}/latest"),
            )
            self.assertEqual(lint_ui.check_ui(root), [])

    def test_legacy_standard_server_keys_fail_contract(self) -> None:
        for key in ("ntp_server", "syslog_server"):
            with tempfile.TemporaryDirectory() as tmp:
                js = f"'use strict';\nstandard.{key} = 'x';\n"
                errors = lint_ui.check_ui(_write_ui(Path(tmp), js=js))
                self.assertTrue(
                    any("[ui-api-contract]" in err and key in err for err in errors),
                    errors,
                )

    def _write_scope(self, root: Path) -> None:
        scope_dir = root / "rust" / "src" / "standards" / "scope"
        scope_dir.mkdir(parents=True, exist_ok=True)
        (scope_dir / "mod.rs").write_text(
            'pub(crate) fn precedence(level: &str) -> usize {\n'
            '    ["global", "vendor", "model", "site", "ap_group", "ap", "cpe"]\n'
            "        .iter()\n"
            "        .position(|name| *name == level)\n"
            "        .unwrap_or(0)\n"
            "}\n",
            encoding="utf-8",
        )

    def test_route_only_in_cfg_test_block_does_not_mask_unmounted_call(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_ui(
                Path(tmp),
                js="'use strict';\nawait api('/api/only-in-test');\n",
                rust_routes=(),
            )
            (root / "rust" / "src" / "stub_routes.rs").write_text(
                'pub fn router() -> Router { Router::new().route("/api/test", get(stub)) }\n'
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    pub fn test_router() -> Router {\n"
                '        Router::new().route("/api/only-in-test", get(stub))\n'
                "    }\n"
                "}\n",
                encoding="utf-8",
            )
            errors = lint_ui.check_ui(root)
            self.assertTrue(
                any(
                    "[ui-api-contract]" in err and "/api/only-in-test" in err
                    for err in errors
                ),
                errors,
            )

    def test_production_route_before_cfg_test_block_still_counts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_ui(
                Path(tmp),
                js="'use strict';\nawait api('/api/test');\n",
                rust_routes=("/api/test",),
            )
            routes = root / "rust" / "src" / "stub_routes.rs"
            routes.write_text(
                routes.read_text(encoding="utf-8")
                + '#[cfg(test)]\nmod tests { fn t() { Router::new().route("/api/nope", get(stub)); } }\n',
                encoding="utf-8",
            )
            self.assertEqual(lint_ui.check_ui(root), [])

    def test_route_in_tests_file_does_not_mask_unmounted_call(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_ui(
                Path(tmp),
                js="'use strict';\nawait api('/api/in-tests-file');\n",
                rust_routes=(),
            )
            (root / "rust" / "src" / "stub_routes.rs").write_text(
                'pub fn router() -> Router { Router::new().route("/api/test", get(stub)) }\n',
                encoding="utf-8",
            )
            (root / "rust" / "src" / "stub_routes_tests.rs").write_text(
                'pub fn t() { Router::new().route("/api/in-tests-file", get(stub)); }\n',
                encoding="utf-8",
            )
            errors = lint_ui.check_ui(root)
            self.assertTrue(
                any("/api/in-tests-file" in err for err in errors), errors
            )

    def test_legacy_standard_server_keys_in_index_html_fail(self) -> None:
        for key in ("ntp_server", "syslog_server"):
            with tempfile.TemporaryDirectory() as tmp:
                html = GOOD_HTML.replace(
                    "</body>", f"<p>standard.{key}</p></body>"
                )
                errors = lint_ui.check_ui(_write_ui(Path(tmp), html=html))
                self.assertTrue(
                    any(
                        "[ui-api-contract]" in err
                        and "index.html" in err
                        and key in err
                        for err in errors
                    ),
                    errors,
                )

    def test_invalid_scope_level_in_js_and_html_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_ui(
                Path(tmp),
                js="'use strict';\nif (level === 'planet') { go(); }\n",
            )
            self._write_scope(root)
            errors = lint_ui.check_ui(root)
            self.assertTrue(
                any("scope level `planet`" in err for err in errors), errors
            )
        with tempfile.TemporaryDirectory() as tmp:
            html = GOOD_HTML.replace(
                "</body>",
                '<select name="level"><option value="planet">Planet</option></select></body>',
            )
            root = _write_ui(Path(tmp), html=html)
            self._write_scope(root)
            errors = lint_ui.check_ui(root)
            self.assertTrue(
                any("scope level `planet`" in err for err in errors), errors
            )

    def test_valid_scope_levels_pass(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = _write_ui(
                Path(tmp),
                js=(
                    "'use strict';\n"
                    "if (level === 'global' || level === 'ap_group') { go(); }\n"
                ),
                html=GOOD_HTML.replace(
                    "</body>",
                    '<select name="level">'
                    '<option value="site">Site</option>'
                    '<option value="cpe">CPE</option>'
                    "</select></body>",
                ),
            )
            self._write_scope(root)
            self.assertEqual(lint_ui.check_ui(root), [])

    def test_repo_ui_assets_pass_lint_ui(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        self.assertEqual(lint_ui.check_ui(repo_root), [])


if __name__ == "__main__":
    unittest.main()
