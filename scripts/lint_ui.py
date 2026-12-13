"""Deterministic UI quality, design-token, contrast, and hygiene linter.

Enforces SixtyOps Manager 2.0 operator-console invariants on
``rust/src/ui/assets/`` without relying on subjective agentic review:
- CSS token lock: no raw hex colors outside ``:root``
- WCAG 2.2 AA contrast lock on ``:root`` semantic color pairs
- CSS baseline invariants (``:focus-visible``, ``prefers-reduced-motion``, ``tabular-nums``)
- JS security/UX hygiene: no ``innerHTML``/``document.write``, no blocking
  ``prompt()``/``alert()``/``confirm()``, no ``ev.currentTarget`` after ``await``
- HTML CSP/a11y hygiene: viewport meta, no inline ``style=`` or ``on*=`` handlers
"""

from __future__ import annotations

import re
from pathlib import Path

UI_ASSETS_REL = Path("rust") / "src" / "ui" / "assets"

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

# Required WCAG 2.2 AA pairs checked against `:root` CSS variables in v2.css:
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
        elif suffix == ".js":
            errors.extend(check_js(path, rel_path))
        elif suffix == ".html":
            errors.extend(check_html(path, rel_path))
    return errors
