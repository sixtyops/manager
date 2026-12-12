#!/usr/bin/env python3
"""Opinionated deterministic linter for SixtyOps Manager.

Enforces architecture invariants, anti-long-tail ratchets, Rust safety lints,
and the PR prompt contract without relying on subjective agentic review.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RUST_SRC = ROOT / "rust" / "src"
RUST_CARGO = ROOT / "rust" / "Cargo.toml"
BASELINE_PATH = ROOT / "scripts" / "lint-baseline.json"

MAX_PROD_LINES = 600

DEAD_CODE_RE = re.compile(r"\b(?:allow|expect)\s*\([^)]*\bdead_code\b", re.DOTALL)
EMPTY_SLICE_CONST_RE = re.compile(
    r"\bconst\s+([A-Z0-9_]+)\s*:\s*&\s*\[\s*[^\]]+\s*\]\s*=\s*&\s*\[\s*\]\s*;"
)
UNFINISHED_MACRO_RE = re.compile(r"\b(?:todo|unimplemented|dbg)\s*!")
CFG_TEST_RE = re.compile(r"^\s*#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
MOD_DECL_RE = re.compile(
    r"(?P<attrs>(?:\s*#\[[^\]]*\]\s*)*)\b(?:pub(?:\([^)]*\))?\s+)?mod\s+(?P<name>[A-Za-z_][A-Za-z0-9_]*)\s*;",
    re.DOTALL,
)
PATH_ATTR_RE = re.compile(r'#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]')
HTML_COMMENT_RE = re.compile(r"<!--.*?-->", re.DOTALL)
PROMPT_HEADING_RE = re.compile(r"(?im)^##\s+prompt\s*$")
NEXT_HEADING_RE = re.compile(r"(?m)^##\s+")

GENERIC_PR_TITLES = {
    "fix",
    "update",
    "wip",
    "changes",
    "refactor",
    "cleanup",
    "test",
    "docs",
    "pr",
    "patch",
}

REQUIRED_CARGO_LINTS = (
    'unsafe_code = "deny"',
    'unsafe_op_in_unsafe_fn = "deny"',
    'await_holding_lock = "deny"',
    'unwrap_used = "deny"',
    'expect_used = "deny"',
    'panic = "deny"',
    'todo = "deny"',
    'unimplemented = "deny"',
    'dbg_macro = "deny"',
)


def rel(path: Path, root: Path = ROOT) -> str:
    return path.relative_to(root).as_posix()


def is_test_only_file(path: Path, rust_src: Path = RUST_SRC) -> bool:
    r = path.relative_to(rust_src).as_posix()
    name = path.name
    if name == "tests.rs" or name.endswith("_tests.rs") or name.endswith("_test.rs"):
        return True
    parts = Path(r).parts
    return "tests" in parts


def strip_comments_and_strings(text: str) -> str:
    """Replace comments and string literals with spaces while preserving newlines."""
    out: list[str] = []
    i = 0
    n = len(text)
    in_line_comment = False
    block_depth = 0
    in_string = False
    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if in_line_comment:
            if ch == "\n":
                in_line_comment = False
                out.append("\n")
            else:
                out.append(" ")
            i += 1
        elif block_depth > 0:
            if ch == "/" and nxt == "*":
                block_depth += 1
                out.append("  ")
                i += 2
            elif ch == "*" and nxt == "/":
                block_depth -= 1
                out.append("  ")
                i += 2
            else:
                out.append("\n" if ch == "\n" else " ")
                i += 1
        elif in_string:
            if ch == "\\" and i + 1 < n:
                out.append("  ")
                i += 2
            elif ch == '"':
                in_string = False
                out.append('"')
                i += 1
            else:
                out.append("\n" if ch == "\n" else " ")
                i += 1
        else:
            if ch == "/" and nxt == "/":
                in_line_comment = True
                out.append("  ")
                i += 2
            elif ch == "/" and nxt == "*":
                block_depth = 1
                out.append("  ")
                i += 2
            elif ch == '"':
                in_string = True
                out.append('"')
                i += 1
            else:
                out.append(ch)
                i += 1
    return "".join(out)


def production_prefix(text: str) -> str:
    """Return file content before a trailing `#[cfg(test)] mod ...` block."""
    lines = text.splitlines(keepends=True)
    for idx, line in enumerate(lines):
        if CFG_TEST_RE.match(line):
            # Look ahead past other attributes/comments for `mod `
            j = idx + 1
            while j < len(lines) and (
                lines[j].strip() == ""
                or lines[j].lstrip().startswith("#[")
                or lines[j].lstrip().startswith("//")
            ):
                j += 1
            if j < len(lines) and re.match(
                r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w*test\w*\s*\{",
                lines[j],
                re.IGNORECASE,
            ):
                return "".join(lines[:idx])
    return text


def discover_mounted_production_files(rust_src: Path = RUST_SRC) -> set[Path]:
    """Walk `mod` declarations from lib.rs and main.rs, skipping #[cfg(test)] mods."""
    visited: set[Path] = set()
    stack: list[Path] = []
    for entry in (rust_src / "lib.rs", rust_src / "main.rs"):
        if entry.exists():
            stack.append(entry.resolve())

    while stack:
        current = stack.pop()
        if current in visited or not current.exists():
            continue
        visited.add(current)
        text = current.read_text(encoding="utf-8")
        # Strip comments so commented-out `mod` lines are ignored, keeping attribute strings intact
        cleaned_lines = []
        for line in text.splitlines():
            stripped = line.lstrip()
            if stripped.startswith("//"):
                cleaned_lines.append("")
            else:
                cleaned_lines.append(line)
        cleaned = "\n".join(cleaned_lines)

        is_root_or_mod = current.name in ("lib.rs", "main.rs", "mod.rs")
        base_dir = current.parent if is_root_or_mod else current.parent / current.stem

        for match in MOD_DECL_RE.finditer(cleaned):
            attrs = match.group("attrs") or ""
            if re.search(r"#\s*\[\s*cfg\s*\([^)]*\btest\b[^)]*\)\s*\]", attrs):
                continue
            name = match.group("name")
            path_match = PATH_ATTR_RE.search(attrs)
            candidates: list[Path] = []
            if path_match:
                rel_target = path_match.group(1)
                # Rust resolves #[path] relative to current file's directory for mod.rs/lib.rs/main.rs
                # or the module's directory for sibling files; check both safely.
                candidates.append((current.parent / rel_target).resolve())
                candidates.append((base_dir / rel_target).resolve())
            else:
                candidates.append((base_dir / f"{name}.rs").resolve())
                candidates.append((base_dir / name / "mod.rs").resolve())
                # Also handle sibling resolution when #[path] mounted a file outside mod.rs
                candidates.append((current.parent / f"{name}.rs").resolve())
                candidates.append((current.parent / name / "mod.rs").resolve())

            for cand in candidates:
                if cand.exists() and cand.is_file():
                    if cand not in visited:
                        stack.append(cand)
                    break

    return visited


def collect_metrics(root: Path = ROOT) -> dict[str, object]:
    rust_src = root / "rust" / "src"
    mounted = discover_mounted_production_files(rust_src) if rust_src.exists() else set()

    dead_code: dict[str, int] = {}
    empty_proof_tables: dict[str, list[str]] = {}
    oversized_files: dict[str, int] = {}
    unmounted_production_files: list[str] = []
    unfinished_macros: dict[str, list[int]] = {}

    if rust_src.exists():
        for path in sorted(rust_src.rglob("*.rs")):
            if is_test_only_file(path, rust_src):
                continue
            r = rel(path, root)
            raw = path.read_text(encoding="utf-8")
            prod = production_prefix(raw)
            prod_no_strings = strip_comments_and_strings(prod)

            if path.resolve() not in mounted:
                unmounted_production_files.append(r)

            dc_matches = DEAD_CODE_RE.findall(prod_no_strings)
            if dc_matches:
                dead_code[r] = len(dc_matches)

            consts = sorted(set(EMPTY_SLICE_CONST_RE.findall(prod_no_strings)))
            if consts:
                empty_proof_tables[r] = consts

            prod_lines = len(prod.splitlines())
            if prod_lines > MAX_PROD_LINES:
                oversized_files[r] = prod_lines

            bad_lines: list[int] = []
            for lineno, line in enumerate(prod_no_strings.splitlines(), start=1):
                if UNFINISHED_MACRO_RE.search(line):
                    bad_lines.append(lineno)
            if bad_lines:
                unfinished_macros[r] = bad_lines

    return {
        "dead_code": dead_code,
        "unmounted_production_files": sorted(unmounted_production_files),
        "empty_proof_tables": empty_proof_tables,
        "oversized_files": oversized_files,
        "unfinished_macros": unfinished_macros,
    }


def check_cargo_lints(root: Path = ROOT) -> list[str]:
    cargo_path = root / "rust" / "Cargo.toml"
    if not cargo_path.exists():
        return []
    text = cargo_path.read_text(encoding="utf-8")
    errors: list[str] = []
    for required in REQUIRED_CARGO_LINTS:
        if required not in text:
            errors.append(
                f"rust/Cargo.toml is missing required workspace safety lint: `{required}`"
            )
    return errors


def check_pr_prompt_contract(title: str, body: str) -> list[str]:
    """Validate that PR title + description capture the prompt given to the agent."""
    errors: list[str] = []
    clean_title = title.strip()
    if len(clean_title) < 12:
        errors.append(
            "PR subject (title) must be a meaningful prompt summary (at least 12 characters)."
        )
    elif clean_title.lower().rstrip(".:!") in GENERIC_PR_TITLES:
        errors.append(
            f"PR subject (title) '{clean_title}' is too generic; summarize the prompt given to the agent."
        )

    match = PROMPT_HEADING_RE.search(body)
    if not match:
        errors.append(
            "PR description must contain a `## Prompt` section with the exact prompt given to the agent."
        )
        return errors

    after = body[match.end() :]
    next_heading = NEXT_HEADING_RE.search(after)
    section = after[: next_heading.start()] if next_heading else after
    section_clean = HTML_COMMENT_RE.sub("", section).strip()
    if len(section_clean) < 20:
        errors.append(
            "PR `## Prompt` section must contain the actual prompt given to the agent (at least 20 non-comment characters)."
        )
    return errors


def compare_against_baseline(
    metrics: dict[str, object], baseline: dict[str, object]
) -> tuple[list[str], list[str]]:
    errors: list[str] = []
    shrink_notices: list[str] = []

    # 1. Unfinished macros (zero tolerance)
    unfinished: dict[str, list[int]] = metrics["unfinished_macros"]  # type: ignore[assignment]
    for path, lines in sorted(unfinished.items()):
        errors.append(
            f"[no-unfinished-macros] {path} lines {lines}: remove todo!/unimplemented!/dbg! from production code."
        )

    # 2. dead_code ratchet
    cur_dc: dict[str, int] = metrics["dead_code"]  # type: ignore[assignment]
    base_dc: dict[str, int] = baseline.get("dead_code", {})  # type: ignore[assignment]
    for path, count in sorted(cur_dc.items()):
        allowed = base_dc.get(path, 0)
        if count > allowed:
            errors.append(
                f"[no-new-dead-code] {path}: has {count} dead_code suppression(s), baseline allows {allowed}. "
                "Wire the code into production instead of adding dead_code."
            )
    for path, allowed in sorted(base_dc.items()):
        if cur_dc.get(path, 0) < allowed:
            shrink_notices.append(
                f"dead_code debt retired in {path} ({allowed} -> {cur_dc.get(path, 0)}): run --shrink-baseline"
            )

    # 3. unmounted production files ratchet
    cur_unmounted: set[str] = set(metrics["unmounted_production_files"])  # type: ignore[arg-type]
    base_unmounted: set[str] = set(baseline.get("unmounted_production_files", []))  # type: ignore[arg-type]
    for path in sorted(cur_unmounted - base_unmounted):
        errors.append(
            f"[no-unmounted-rust-src] {path}: not mounted from rust/src/lib.rs or main.rs (or gated behind #[cfg(test)]). "
            "Wire production modules into the binary instead of leaving test-only islands."
        )
    for path in sorted(base_unmounted - cur_unmounted):
        shrink_notices.append(
            f"unmounted file debt retired for {path}: run --shrink-baseline"
        )

    # 4. empty proof tables ratchet
    cur_empty: dict[str, list[str]] = metrics["empty_proof_tables"]  # type: ignore[assignment]
    base_empty: dict[str, list[str]] = baseline.get("empty_proof_tables", {})  # type: ignore[assignment]
    for path, names in sorted(cur_empty.items()):
        allowed_names = set(base_empty.get(path, []))
        extra = sorted(set(names) - allowed_names)
        if extra:
            errors.append(
                f"[no-new-empty-proof-tables] {path}: new empty const proof table(s) {extra}. "
                "Do not add unwired empty `&[]` proof tables; wire real verification."
            )
    for path, allowed_list in sorted(base_empty.items()):
        retired = sorted(set(allowed_list) - set(cur_empty.get(path, [])))
        if retired:
            shrink_notices.append(
                f"empty proof table debt retired in {path} ({retired}): run --shrink-baseline"
            )

    # 5. oversized files ratchet
    cur_big: dict[str, int] = metrics["oversized_files"]  # type: ignore[assignment]
    base_big: dict[str, int] = baseline.get("oversized_files", {})  # type: ignore[assignment]
    for path, lines in sorted(cur_big.items()):
        allowed = base_big.get(path, MAX_PROD_LINES)
        if lines > allowed:
            errors.append(
                f"[no-file-bloat] {path}: {lines} production lines exceeds limit {allowed}. "
                "Split into smaller focused modules."
            )
    for path, allowed in sorted(base_big.items()):
        cur_lines = cur_big.get(path, 0)
        if cur_lines < allowed:
            shrink_notices.append(
                f"oversized file debt retired in {path} ({allowed} -> {cur_lines}): run --shrink-baseline"
            )

    return errors, shrink_notices


def shrink_baseline(
    metrics: dict[str, object], baseline: dict[str, object]
) -> dict[str, object]:
    """Return a new baseline that ONLY tightens downward—never adds new debt."""
    cur_dc: dict[str, int] = metrics["dead_code"]  # type: ignore[assignment]
    base_dc: dict[str, int] = baseline.get("dead_code", {})  # type: ignore[assignment]
    new_dc = {
        path: min(allowed, cur_dc[path])
        for path, allowed in sorted(base_dc.items())
        if cur_dc.get(path, 0) > 0
    }

    cur_unmounted: set[str] = set(metrics["unmounted_production_files"])  # type: ignore[arg-type]
    base_unmounted: set[str] = set(baseline.get("unmounted_production_files", []))  # type: ignore[arg-type]
    new_unmounted = sorted(base_unmounted & cur_unmounted)

    cur_empty: dict[str, list[str]] = metrics["empty_proof_tables"]  # type: ignore[assignment]
    base_empty: dict[str, list[str]] = baseline.get("empty_proof_tables", {})  # type: ignore[assignment]
    new_empty: dict[str, list[str]] = {}
    for path, allowed_list in sorted(base_empty.items()):
        kept = sorted(set(allowed_list) & set(cur_empty.get(path, [])))
        if kept:
            new_empty[path] = kept

    cur_big: dict[str, int] = metrics["oversized_files"]  # type: ignore[assignment]
    base_big: dict[str, int] = baseline.get("oversized_files", {})  # type: ignore[assignment]
    new_big = {
        path: min(allowed, cur_big[path])
        for path, allowed in sorted(base_big.items())
        if cur_big.get(path, 0) > MAX_PROD_LINES
    }

    return {
        "version": 1,
        "note": "Shrink-only debt ratchet for Manager 2.0. Never add new entries; retire entries with --shrink-baseline.",
        "dead_code": new_dc,
        "unmounted_production_files": new_unmounted,
        "empty_proof_tables": new_empty,
        "oversized_files": new_big,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Opinionated linter for SixtyOps Manager")
    parser.add_argument(
        "--root", type=Path, default=ROOT, help="Repository root (default: repo root)"
    )
    parser.add_argument(
        "--baseline",
        type=Path,
        default=None,
        help="Path to lint-baseline.json (default: <root>/scripts/lint-baseline.json)",
    )
    parser.add_argument(
        "--init-baseline",
        action="store_true",
        help="Write a fresh baseline from current repo state (maintainer bootstrap only)",
    )
    parser.add_argument(
        "--shrink-baseline",
        action="store_true",
        help="Tighten baseline downward for retired debt without adding any new debt",
    )
    parser.add_argument("--pr-title", default=None, help="PR title to validate")
    parser.add_argument("--pr-body-file", type=Path, default=None, help="File with PR body")
    args = parser.parse_args(argv)

    root = args.root.resolve()
    baseline_path = (
        args.baseline.resolve()
        if args.baseline
        else root / "scripts" / "lint-baseline.json"
    )

    metrics = collect_metrics(root)

    if args.init_baseline:
        payload = {
            "version": 1,
            "note": "Shrink-only debt ratchet for Manager 2.0. Never add new entries; retire entries with --shrink-baseline.",
            "dead_code": metrics["dead_code"],
            "unmounted_production_files": metrics["unmounted_production_files"],
            "empty_proof_tables": metrics["empty_proof_tables"],
            "oversized_files": metrics["oversized_files"],
        }
        baseline_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        print(f"Wrote baseline to {baseline_path}")
        return 0

    if not baseline_path.exists():
        print(f"ERROR: missing baseline file: {baseline_path}", file=sys.stderr)
        return 1

    baseline = json.loads(baseline_path.read_text(encoding="utf-8"))

    if args.shrink_baseline:
        tightened = shrink_baseline(metrics, baseline)
        baseline_path.write_text(json.dumps(tightened, indent=2) + "\n", encoding="utf-8")
        print(f"Tightened baseline at {baseline_path}")
        return 0

    errors = check_cargo_lints(root)
    ratchet_errors, shrink_notices = compare_against_baseline(metrics, baseline)
    errors.extend(ratchet_errors)

    if args.pr_title is not None or args.pr_body_file is not None:
        title = args.pr_title or ""
        body = (
            args.pr_body_file.read_text(encoding="utf-8")
            if args.pr_body_file and args.pr_body_file.exists()
            else ""
        )
        errors.extend(check_pr_prompt_contract(title, body))

    for notice in shrink_notices:
        print(f"NOTICE: {notice}")

    if errors:
        print(f"lint_manager: FAILED ({len(errors)} violation(s)):", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(
        "lint_manager: PASS "
        f"(baseline debt: {sum(baseline.get('dead_code', {}).values())} dead_code, "
        f"{len(baseline.get('unmounted_production_files', []))} unmounted, "
        f"{sum(len(v) for v in baseline.get('empty_proof_tables', {}).values())} empty proof tables, "
        f"{len(baseline.get('oversized_files', {}))} oversized files)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
