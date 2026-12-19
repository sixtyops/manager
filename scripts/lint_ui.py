"""Deterministic UI quality, design-token, contrast, and hygiene linter.

Enforces SixtyOps Manager 2.0 operator-console invariants on
``web/src/`` without relying on subjective agentic review:
- CSS token lock: no raw hex colors outside ``:root``
- WCAG 2.2 AA contrast lock on ``:root`` semantic color pairs
- CSS baseline invariants (``:focus-visible``, ``prefers-reduced-motion``, ``tabular-nums``)
- JS security/UX hygiene: no ``innerHTML``/``document.write``, no blocking
  ``prompt()``/``alert()``/``confirm()``, no ``ev.currentTarget`` after ``await``
- UI-to-API contract: every literal/template ``/api/...`` path called via
  ``api(...)``/``fetch(...)`` matches a mounted Rust ``.route("/api/...", ...)``;
  legacy ``standard.ntp_server``/``standard.syslog_server`` keys are forbidden
- HTML CSP/a11y hygiene: viewport meta, no inline ``style=`` or ``on*=`` handlers
"""

from __future__ import annotations

import re
from pathlib import Path

UI_ASSETS_REL = Path("web") / "src"

HEX_RE = re.compile(r"#[0-9a-fA-F]{3,8}\b")
CSS_COMMENT_RE = re.compile(r"/\*.*?\*/", re.DOTALL)
ROOT_BLOCK_RE = re.compile(r":root\s*\{([^}]*)\}", re.DOTALL)
DARK_MEDIA_ROOT_RE = re.compile(
    r"@media\s*\(\s*prefers-color-scheme\s*:\s*dark\s*\)\s*\{\s*:root\s*\{([^}]*)\}\s*\}",
    re.DOTALL,
)
CSS_VAR_DECL_RE = re.compile(r"(--[a-zA-Z0-9_-]+)\s*:\s*([^;]+);")

JS_DOM_XSS_RE = re.compile(
    r"\.\s*(?:innerHTML|outerHTML|insertAdjacentHTML)\b|\bdocument\.write(?:ln)?\s*\("
)
JS_BLOCKING_DIALOG_RE = re.compile(
    r"(?<![.\w$])(?:window\.)?(?:prompt|alert|confirm)\s*\("
)
JS_ASYNC_EVENT_HANDLER_RE = re.compile(
    r"async\s*\(?\s*([a-zA-Z_$][\w$]*)\s*\)?\s*=>\s*\{",
)
HTML_INLINE_STYLE_RE = re.compile(r"""\sstyle\s*=\s*["']""", re.IGNORECASE)
HTML_INLINE_EVENT_RE = re.compile(r"""\son[a-z]+\s*=\s*["']""", re.IGNORECASE)
HTML_LABEL_INPUT_RE = re.compile(
    r"<label\b[^>]*>(.*?)</label\s*>", re.IGNORECASE | re.DOTALL
)
HTML_INPUT_RE = re.compile(r"<input\b[^>]*>", re.IGNORECASE | re.DOTALL)
HTML_ATTR_RE = re.compile(r"([\w:-]+)\s*=\s*([\"'])(.*?)\2", re.DOTALL)
DISCOVERABLE_METADATA_RE = re.compile(
    r"\b(?:radio\s+model|current\s+version(?:\s+on\s+radio)?|"
    r"starting[_ -]version|firmware[_ -]version|model|vendor|manufacturer|"
    r"sha[_ -]?256|checksum)\b",
    re.IGNORECASE,
)
JS_METADATA_FIELD_RE = re.compile(
    r"(?:<label\b[^>]*>[^<]*(?:radio\s+model|current\s+version|"
    r"starting[_ -]version|firmware[_ -]version|model|vendor|manufacturer|"
    r"sha[_ -]?256|checksum)[^<]*<input\b|"
    r"(?:name|id)\s*:\s*['\"](?:model|vendor|manufacturer|"
    r"(?:running|starting|firmware|current)_?version|sha256|checksum)['\"])",
    re.IGNORECASE,
)
HTML_ADVANCED_BLOCK_RE = re.compile(
    r"<(details|form)\b(?=[^>]*(?:id\s*=\s*['\"]firmware-advanced['\"]|"
    r"data-allow-manual-entry\s*=\s*['\"]true['\"]))[^>]*>.*?</\1\s*>",
    re.IGNORECASE | re.DOTALL,
)

# UI-to-API contract patterns.
ROUTE_LITERAL_RE = re.compile(r"""\.route\(\s*"([^"]+)"\s*,""")
ROUTE_CONST_RE = re.compile(r"""\.route\(\s*([A-Z][A-Z0-9_]*)\s*,""")
CONST_STR_RE = re.compile(r"""const\s+([A-Z][A-Z0-9_]*)\s*:\s*&str\s*=\s*"([^"]+)"\s*;""")
JS_API_CALL_RE = re.compile(
    r"""\b(?:api|fetch)\s*\(\s*(['"`])(/api/[^'"`]+?)\1""", re.DOTALL
)
JS_API_LITERAL_RE = re.compile(r"""(['"`])(/api/[^'"`]+?)\1""")
LEGACY_STANDARD_KEY_RE = re.compile(r"\b(?:ntp_server|syslog_server)\b")
TEMPLATE_EXPR_RE = re.compile(r"\$\{[^}]*\}")
RUST_SRC_REL = Path("rust") / "src"

# Required WCAG 2.2 AA pairs checked against `:root` CSS variables in console.css:
# (fg_var, bg_var, min_ratio, label)
CONTRAST_CHECKS: tuple[tuple[str, str, float, str], ...] = (
    ("--text", "--card-bg", 4.5, "primary text on card"),
    ("--text", "--page-bg", 4.5, "primary text on page"),
    ("--muted", "--card-bg", 4.5, "muted text on card"),
    ("--muted", "--page-bg", 4.5, "muted text on page"),
    ("--primary-fill-text", "--primary-fill", 4.5, "primary button text"),
    ("--danger-fill-text", "--danger", 4.5, "danger button text"),
    ("--success-text", "--success-bg", 4.5, "success pill text"),
    ("--warning-text", "--warning-bg", 4.5, "warning pill text"),
    ("--danger-text", "--danger-bg", 4.5, "danger pill/alert text"),
    ("--info-text", "--info-bg", 4.5, "info pill/alert text"),
    ("--neutral-text", "--neutral-bg", 4.5, "neutral pill text"),
    ("--control-border", "--card-bg", 3.0, "control border on card"),
)


def parse_hex_rgb(raw: str) -> tuple[int, int, int] | None:
    value = raw.strip()
    if not value.startswith("#"):
        return None
    digits = value[1:]
    if len(digits) == 3 and all(c in "0123456789abcdefABCDEF" for c in digits):
        return tuple(int(c * 2, 16) for c in digits)  # type: ignore[return-value]
    if len(digits) == 6 and all(c in "0123456789abcdefABCDEF" for c in digits):
        return (
            int(digits[0:2], 16),
            int(digits[2:4], 16),
            int(digits[4:6], 16),
        )
    return None


def _channel_luminance(channel: int) -> float:
    srgb = channel / 255.0
    if srgb <= 0.04045:
        return srgb / 12.92
    return ((srgb + 0.055) / 1.055) ** 2.4


def contrast_ratio(fg: tuple[int, int, int], bg: tuple[int, int, int]) -> float:
    lum_fg = (
        0.2126 * _channel_luminance(fg[0])
        + 0.7152 * _channel_luminance(fg[1])
        + 0.0722 * _channel_luminance(fg[2])
    )
    lum_bg = (
        0.2126 * _channel_luminance(bg[0])
        + 0.7152 * _channel_luminance(bg[1])
        + 0.0722 * _channel_luminance(bg[2])
    )
    lighter = max(lum_fg, lum_bg)
    darker = min(lum_fg, lum_bg)
    return (lighter + 0.05) / (darker + 0.05)


def extract_root_tokens(css: str) -> dict[str, str]:
    cleaned = CSS_COMMENT_RE.sub("", css)
    without_dark = DARK_MEDIA_ROOT_RE.sub("", cleaned)
    tokens: dict[str, str] = {}
    for match in ROOT_BLOCK_RE.finditer(without_dark):
        for var_match in CSS_VAR_DECL_RE.finditer(match.group(1)):
            tokens[var_match.group(1)] = var_match.group(2).strip()
    return tokens


def extract_dark_tokens(css: str) -> dict[str, str]:
    cleaned = CSS_COMMENT_RE.sub("", css)
    overrides: dict[str, str] = {}
    for match in DARK_MEDIA_ROOT_RE.finditer(cleaned):
        for var_match in CSS_VAR_DECL_RE.finditer(match.group(1)):
            overrides[var_match.group(1)] = var_match.group(2).strip()
    return overrides


def _check_token_contrast(
    tokens: dict[str, str], rel_path: str, theme: str
) -> list[str]:
    errors: list[str] = []
    for fg_var, bg_var, min_ratio, label in CONTRAST_CHECKS:
        fg_rgb = _resolve_token_hex(tokens, fg_var)
        bg_rgb = _resolve_token_hex(tokens, bg_var)
        if fg_rgb is None:
            errors.append(
                f"[ui-contrast] {rel_path} ({theme}): missing or non-hex :root token `{fg_var}` (needed for {label})"
            )
            continue
        if bg_rgb is None:
            errors.append(
                f"[ui-contrast] {rel_path} ({theme}): missing or non-hex :root token `{bg_var}` (needed for {label})"
            )
            continue
        ratio = contrast_ratio(fg_rgb, bg_rgb)
        if ratio < min_ratio:
            errors.append(
                f"[ui-contrast] {rel_path} ({theme}): `{fg_var}` on `{bg_var}` ({label}) contrast is "
                f"{ratio:.2f}:1, below WCAG 2.2 AA minimum {min_ratio:.1f}:1"
            )
    return errors


def _resolve_token_hex(tokens: dict[str, str], name: str) -> tuple[int, int, int] | None:
    seen: set[str] = set()
    current = name
    while current not in seen:
        seen.add(current)
        val = tokens.get(current)
        if val is None:
            return None
        rgb = parse_hex_rgb(val)
        if rgb is not None:
            return rgb
        var_ref = re.fullmatch(r"var\(\s*(--[a-zA-Z0-9_-]+)\s*\)", val)
        if not var_ref:
            return None
        current = var_ref.group(1)
    return None


def check_css(path: Path, rel_path: str) -> list[str]:
    errors: list[str] = []
    raw = path.read_text(encoding="utf-8")
    cleaned = CSS_COMMENT_RE.sub("", raw)

    outside_root = ROOT_BLOCK_RE.sub("", DARK_MEDIA_ROOT_RE.sub("", cleaned))
    raw_hexes = sorted(set(HEX_RE.findall(outside_root)))
    if raw_hexes:
        errors.append(
            f"[ui-raw-hex] {rel_path}: raw hex color(s) outside :root ({', '.join(raw_hexes)}); "
            "declare colors as :root design tokens and reference with var(--...)"
        )

    for required, label in (
        (":focus-visible", "visible keyboard focus style"),
        ("prefers-reduced-motion", "reduced-motion media query"),
        ("tabular-nums", "tabular-nums for aligned operational numbers"),
    ):
        if required not in cleaned:
            errors.append(
                f"[ui-css-baseline] {rel_path}: missing required {label} (`{required}`)"
            )

    light_tokens = extract_root_tokens(raw)
    errors.extend(_check_token_contrast(light_tokens, rel_path, "light"))
    dark_overrides = extract_dark_tokens(raw)
    if dark_overrides:
        dark_tokens = {**light_tokens, **dark_overrides}
        errors.extend(_check_token_contrast(dark_tokens, rel_path, "dark"))

    return errors


def _find_current_target_after_await(js: str) -> list[str]:
    """Detect `<event>.currentTarget` accessed after `await` in an async listener."""
    violations: list[str] = []
    for match in JS_ASYNC_EVENT_HANDLER_RE.finditer(js):
        param = match.group(1)
        # Walk balanced braces for this async arrow body.
        start = match.end()
        depth = 1
        pos = start
        in_str: str | None = None
        escape = False
        while pos < len(js) and depth > 0:
            ch = js[pos]
            if in_str is not None:
                if escape:
                    escape = False
                elif ch == "\\":
                    escape = True
                elif ch == in_str:
                    in_str = None
            else:
                if ch in ("'", '"', "`"):
                    in_str = ch
                elif ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
            pos += 1
        body = js[start : max(start, pos - 1)]
        await_match = re.search(r"\bawait\b", body)
        if not await_match:
            continue
        after_await = body[await_match.end() :]
        if re.search(rf"\b{re.escape(param)}\.currentTarget\b", after_await):
            violations.append(
                f"`{param}.currentTarget` used after `await` (null after async yield; "
                f"capture `const el = {param}.currentTarget` before the first `await`)"
            )
    return violations


def normalize_api_path(raw: str) -> str:
    """Strip the query string and normalize ``${...}`` segments to ``{param}``."""
    without_query = raw.split("?", 1)[0]
    return TEMPLATE_EXPR_RE.sub("{param}", without_query)


def _segments(path: str) -> list[str]:
    return [seg for seg in path.split("/") if seg != ""]


def api_path_matches_route(path: str, route: str) -> bool:
    """Segment-wise match: a ``{param}``/``{name}`` segment matches any segment."""
    path_segs = _segments(path)
    route_segs = _segments(route)
    if len(path_segs) != len(route_segs):
        return False
    for called, mounted in zip(path_segs, route_segs, strict=True):
        if called == mounted:
            continue
        if called.startswith("{param}") or mounted.startswith("{"):
            continue
        return False
    return True


CFG_TEST_RE = re.compile(r"#\[cfg\(test\)\]\s*")
IDENT_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
CFG_TEST_ITEM_KEYWORDS = frozenset(
    {"mod", "fn", "const", "impl", "struct", "enum", "trait", "type"}
)


def _matching_brace(text: str, open_pos: int) -> int:
    """Return index just past the brace matching text[open_pos] (string-aware)."""
    depth = 0
    pos = open_pos
    in_str: str | None = None
    escape = False
    in_line_comment = False
    in_block_comment = False
    while pos < len(text):
        ch = text[pos]
        nxt = text[pos + 1] if pos + 1 < len(text) else ""
        if in_line_comment:
            if ch == "\n":
                in_line_comment = False
        elif in_block_comment:
            if ch == "*" and nxt == "/":
                in_block_comment = False
                pos += 1
        elif in_str is not None:
            if escape:
                escape = False
            elif ch == "\\":
                escape = True
            elif ch == in_str:
                in_str = None
        elif ch == "/" and nxt == "/":
            in_line_comment = True
            pos += 1
        elif ch == "/" and nxt == "*":
            in_block_comment = True
            pos += 1
        elif ch in ('"', "'"):
            # Raw strings and lifetimes are rare near cfg(test); treat quote as string start.
            in_str = ch
        elif ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return pos + 1
        pos += 1
    return len(text)


def strip_cfg_test_blocks(text: str) -> str:
    """Remove ``#[cfg(test)]`` items so test-only routers cannot mask prod routes.

    Handles ``mod``/``fn``/``const``/``impl``/type items following the attribute.
    Other gated items (``use``, struct fields) are left in place because they
    cannot declare a ``.route(...)``.
    """
    out: list[str] = []
    pos = 0
    while True:
        match = CFG_TEST_RE.search(text, pos)
        if match is None:
            out.append(text[pos:])
            break
        cursor = match.end()
        # Skip visibility / async qualifiers before the item keyword.
        while True:
            word = IDENT_RE.search(text, cursor)
            if word is None or text[cursor : word.start()].strip():
                break
            if word.group(0) == "pub":
                cursor = word.end()
                # Skip pub(crate) style parenthesized visibility.
                rest = text[cursor:].lstrip()
                if rest.startswith("("):
                    close = rest.find(")")
                    if close != -1:
                        cursor += len(text[cursor:]) - len(rest) + close + 1
                continue
            if word.group(0) in ("async", "unsafe", "default"):
                cursor = word.end()
                continue
            break
        word = IDENT_RE.search(text, cursor)
        if (
            word is None
            or text[cursor : word.start()].strip()
            or word.group(0) not in CFG_TEST_ITEM_KEYWORDS
        ):
            out.append(text[pos : match.end()])
            pos = match.end()
            continue
        semi = text.find(";", word.end())
        brace = text.find("{", word.end())
        out.append(text[pos : match.start()])
        if brace != -1 and (semi == -1 or brace < semi):
            # A const may have a block expression before its semicolon; the
            # balanced-brace removal plus an optional trailing `;` covers it.
            end = _matching_brace(text, brace)
            tail = text[end:].lstrip()
            if tail.startswith(";"):
                end += len(text[end:]) - len(tail) + 1
            pos = end
        elif semi != -1:
            pos = semi + 1
        else:
            pos = match.end()
    return "".join(out)


def extract_mounted_routes(root: Path) -> set[str]:
    routes: set[str] = set()
    rust_src = root / RUST_SRC_REL
    if not rust_src.is_dir():
        return routes
    for path in sorted(rust_src.rglob("*.rs")):
        rel_parts = path.relative_to(rust_src).parts
        name = path.name
        if (
            name == "tests.rs"
            or name.endswith("_tests.rs")
            or name.endswith("_test.rs")
            or "tests" in rel_parts
        ):
            continue
        text = strip_cfg_test_blocks(path.read_text(encoding="utf-8", errors="ignore"))
        for match in ROUTE_LITERAL_RE.finditer(text):
            route = match.group(1)
            if route.startswith("/api/"):
                routes.add(route)
        consts = dict(CONST_STR_RE.findall(text))
        for match in ROUTE_CONST_RE.finditer(text):
            route = consts.get(match.group(1))
            if route and route.startswith("/api/"):
                routes.add(route)
    return routes


def extract_js_api_paths(text: str) -> list[str]:
    seen: list[str] = []
    for match in re.finditer(r"""\bapi\(\s*(['"`])([^/'"`][^'"`]*)\1""", text):
        normalized = normalize_api_path("/api/" + match.group(2))
        if normalized not in seen:
            seen.append(normalized)
    for match in JS_API_CALL_RE.finditer(text):
        normalized = normalize_api_path(match.group(2))
        if normalized not in seen:
            seen.append(normalized)
    # Paths assigned to a variable first (e.g. `const path = '/api/...'`) reach
    # `api(path)` indirectly; cover those literals too.
    called = set(seen)
    for match in JS_API_LITERAL_RE.finditer(text):
        normalized = normalize_api_path(match.group(2))
        if normalized not in seen and normalized not in called:
            seen.append(normalized)
    return seen


SCOPE_REL_CANDIDATES = (
    Path("rust") / "src" / "standards" / "scope.rs",
    Path("rust") / "src" / "standards" / "scope" / "mod.rs",
)
PRECEDENCE_ARRAY_RE = re.compile(
    r"fn\s+precedence\s*\([^)]*\)[^{]*\{\s*\[([^\]]*)\]", re.DOTALL
)
STRING_LITERAL_RE = re.compile(r'"([^"]+)"')
JS_LEVEL_COMPARE_RE = re.compile(
    r"\blevel\s*===\s*'([^']+)'|\blevel\s*!==\s*'([^']+)'"
    r"|\blevel\s*===\s*\"([^\"]+)\"|\blevel\s*!==\s*\"([^\"]+)\""
)
HTML_LEVEL_SELECT_RE = re.compile(
    r'<select[^>]*name="level"[^>]*>(.*?)</select>', re.DOTALL | re.IGNORECASE
)
HTML_OPTION_VALUE_RE = re.compile(r'<option[^>]*value="([^"]+)"', re.IGNORECASE)


def extract_scope_levels(root: Path) -> set[str]:
    """Read the valid ``scope.level`` values from the Rust scope module."""
    for rel in SCOPE_REL_CANDIDATES:
        path = root / rel
        if not path.is_file():
            continue
        text = path.read_text(encoding="utf-8", errors="ignore")
        match = PRECEDENCE_ARRAY_RE.search(text)
        if match:
            return set(STRING_LITERAL_RE.findall(match.group(1)))
        # Fallback: string literals in the validate() match arms.
        levels = set(re.findall(r'"([A-Za-z_][A-Za-z0-9_]*)"\s*(?:=>|\|)', text))
        if levels:
            return levels
    return set()


def extract_used_scope_levels(js_text: str, html_text: str) -> list[str]:
    seen: list[str] = []
    for match in JS_LEVEL_COMPARE_RE.finditer(js_text):
        value = next(group for group in match.groups() if group is not None)
        if value not in seen:
            seen.append(value)
    for select_match in HTML_LEVEL_SELECT_RE.finditer(html_text):
        for value in HTML_OPTION_VALUE_RE.findall(select_match.group(1)):
            if value not in seen:
                seen.append(value)
    return seen


def check_js_api_contract(root: Path) -> list[str]:
    errors: list[str] = []
    assets_dir = root / UI_ASSETS_REL
    mounted = extract_mounted_routes(root)
    allowed_levels = extract_scope_levels(root)
    for path in sorted(assets_dir.rglob("*")):
        if path.suffix not in {".js", ".html", ".svelte"}:
            continue
        text = path.read_text(encoding="utf-8")
        rel_path = path.relative_to(root).as_posix()
        match = LEGACY_STANDARD_KEY_RE.search(text)
        if match:
            errors.append(
                f"[ui-api-contract] {rel_path}: legacy key `{match.group(0)}` is forbidden; "
                "send the canonical `standard.ntp` / `standard.syslog` keys"
            )

        for value in extract_used_scope_levels(text, text):
            if allowed_levels and value not in allowed_levels:
                errors.append(
                    f"[ui-api-contract] {rel_path}: scope level `{value}` is not a valid "
                    f"scope level; allowed levels are {', '.join(sorted(allowed_levels))} "
                    "(see rust/src/standards/scope/mod.rs)"
                )
        for called in extract_js_api_paths(text):
            if mounted and not any(api_path_matches_route(called, route) for route in mounted):
                errors.append(
                    f"[ui-api-contract] {rel_path}: calls unmounted API path `{called}`; "
                    "mount a matching Rust `.route(...)` or remove the call"
                )
    return errors


def check_js(path: Path, rel_path: str) -> list[str]:
    errors: list[str] = []
    text = path.read_text(encoding="utf-8")
    if JS_DOM_XSS_RE.search(text):
        errors.append(
            f"[ui-js-hygiene] {rel_path}: forbidden HTML-injection sink "
            "(`innerHTML`/`outerHTML`/`insertAdjacentHTML`/`document.write`); use DOM nodes + `textContent`"
        )
    if JS_BLOCKING_DIALOG_RE.search(text):
        errors.append(
            f"[ui-js-hygiene] {rel_path}: forbidden blocking browser dialog "
            "(`prompt()`/`alert()`/`confirm()`); use an accessible `<dialog>` modal"
        )
    for detail in _find_current_target_after_await(text):
        errors.append(f"[ui-js-hygiene] {rel_path}: {detail}")
    return errors


def check_html(path: Path, rel_path: str) -> list[str]:
    errors: list[str] = []
    text = path.read_text(encoding="utf-8")
    if 'name="viewport"' not in text and "name='viewport'" not in text:
        errors.append(f"[ui-html-hygiene] {rel_path}: missing `<meta name=\"viewport\" ...>`")
    if HTML_INLINE_STYLE_RE.search(text):
        errors.append(
            f"[ui-html-hygiene] {rel_path}: forbidden inline `style=` attribute (violates strict CSP/token rules)"
        )
    if HTML_INLINE_EVENT_RE.search(text):
        errors.append(
            f"[ui-html-hygiene] {rel_path}: forbidden inline `on*=` event handler attribute (violates strict CSP)"
        )
    errors.extend(check_discoverable_metadata_fields(text, rel_path))
    return errors


def check_discoverable_metadata_fields(text: str, rel_path: str) -> list[str]:
    """Reject free-text inputs for metadata Manager should discover itself."""
    errors: list[str] = []
    primary_html = HTML_ADVANCED_BLOCK_RE.sub("", text)
    for label_match in HTML_LABEL_INPUT_RE.finditer(primary_html):
        label_body = label_match.group(1)
        label_text = re.sub(
            r"<[^>]+>", " ", re.split(r"<input\b", label_body, maxsplit=1, flags=re.IGNORECASE)[0]
        )
        for input_match in HTML_INPUT_RE.finditer(label_body):
            attrs = {name.lower(): value for name, _, value in HTML_ATTR_RE.findall(input_match.group(0))}
            input_type = attrs.get("type", "text").lower()
            if input_type not in {"text", "search", "email", "url", "tel", "password"}:
                continue
            metadata = " ".join((label_text, attrs.get("name", ""), attrs.get("id", "")))
            match = DISCOVERABLE_METADATA_RE.search(metadata)
            if match:
                errors.append(
                    f"[ui-north-star] {rel_path}: free-text input for discoverable metadata "
                    f"`{match.group(0)}`; use Manager discovery or mark the manual escape hatch"
                )
    return errors


def check_js_metadata_fields(path: Path, rel_path: str) -> list[str]:
    """Catch source-defined free-text metadata controls in JavaScript templates."""
    text = path.read_text(encoding="utf-8")
    errors = check_discoverable_metadata_fields(text, rel_path)
    if JS_METADATA_FIELD_RE.search(text):
        errors.append(
            f"[ui-north-star] {rel_path}: free-text input for discoverable metadata; "
            "use Manager discovery or mark the manual escape hatch"
        )
    return errors


def check_ui(root: Path) -> list[str]:
    assets_dir = root / UI_ASSETS_REL
    if not assets_dir.is_dir():
        return []
    errors: list[str] = []
    for path in sorted(assets_dir.rglob("*")):
        if not path.is_file():
            continue
        rel_path = path.relative_to(root).as_posix()
        suffix = path.suffix.lower()
        if suffix == ".css":
            errors.extend(check_css(path, rel_path))
        elif suffix in {".js", ".svelte"}:
            if suffix == ".svelte":
                text = path.read_text(encoding="utf-8")
                if "{@html" in text or HTML_INLINE_EVENT_RE.search(text) or HTML_INLINE_STYLE_RE.search(text):
                    errors.append(f"[ui-html-hygiene] {rel_path}: unsafe or inline markup")
            errors.extend(check_js(path, rel_path))
            errors.extend(check_js_metadata_fields(path, rel_path))
        elif suffix == ".html":
            errors.extend(check_html(path, rel_path))
    errors.extend(check_js_api_contract(root))
    return errors
