#!/usr/bin/env python3
"""Ratchet vendor literals and adapter paths in production Rust, per file."""

import argparse
import json
import os
import re
import subprocess
import sys
import traceback
from pathlib import Path

import lint_rust
import lint_vendors

ROOT = Path(__file__).resolve().parents[1]
BASELINE = "scripts/lint_connectors_baseline.json"
REGISTRIES = (Path("rust/src/devices/registry.rs"), Path("rust/src/vendors/registry.rs"))
MODULE = re.compile(r'(?:#\s*\[\s*path\s*=\s*(@)\s*\]\s*)?(?:pub(?:\([^)]*\))?\s+)?\bmod\s+(\w+)\s*;')


def source(path):
    raw = path.read_text(encoding="utf-8")
    masked, strings = lint_rust.mask_literals(raw)
    # Keep one marker per literal so test filtering also removes its string values.
    chars = list(masked)
    for offset in strings:
        chars[offset] = "@"
    marked = "".join(chars)
    code, _ = lint_rust.production_code(raw, marked)
    if re.match(r"#!\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]", marked.lstrip()):
        code = lint_rust.blank(marked)
    return marked, code, strings


def vocabulary(sources):
    names = {}

    def register(name, owner):
        name, owner = name.casefold(), owner.casefold()
        if not name or names.setdefault(name, owner) != owner:
            raise ValueError(f"ambiguous vendor name {name!r}")

    for path in REGISTRIES:
        if path not in sources:
            if path == REGISTRIES[0]:
                raise ValueError(f"missing registry {path}")
            continue
        _, code, strings = sources[path]
        text = re.sub("@", lambda m: json.dumps(strings[m.start()]) if m.start() in strings else "@", code)
        ids, _ = lint_vendors.parse_registry(text)
        rows = re.findall(r'\b[A-Z]\w*\s*=>\s*(\w+)', text) if path == REGISTRIES[1] else []
        if not ids and not rows:
            raise ValueError(f"unrecognized vendor registry {path}")
        for vendor in ids + rows:
            register(vendor, vendor)
        constants = dict(re.findall(r'const\s+(\w+)\s*:\s*&str\s*=\s*"([^"]+)"', text))
        blocks = lint_vendors.MODEL_BLOCK_RE.findall(text)
        for block in blocks + lint_vendors.DESCRIPTOR_BLOCK_RE.findall(text):
            if not (field := lint_vendors.VENDOR_FIELD_RE.search(block)):
                continue
            vendor = field[1]
            register(vendor, vendor)
            for alias in re.findall(r'\b(?:alias|family)\s*:\s*"([^"]+)"', block):
                register(alias, vendor)
            for group in re.findall(r'\baliases\s*:\s*&?\[([^\]]*)\]', block):
                for alias in lint_vendors.QUOTED_RE.findall(group):
                    register(alias, vendor)
            if model := re.search(r'\bmodel\s*:\s*(?:"([^"]+)"|(\w+))', block):
                value = model[1] or constants.get(model[2], "")
                if prefix := re.match(r"\w+", value):
                    register(prefix[0], vendor)
    return names


def test_modules(sources):
    """Follow external test modules. Keep files with a production reference."""
    tests, edges = set(), {}
    for path, (marked, code, strings) in sources.items():
        base = path.parent if path.name in ("lib.rs", "main.rs", "mod.rs") else path.with_suffix("")
        edges[path] = set()
        for match in MODULE.finditer(marked):
            if match[1]:
                targets = [path.parent / strings[match.start(1)]]
            else:
                targets = [base / (match[2] + ".rs"), base / match[2] / "mod.rs"]
            for target in targets:
                target = Path(os.path.normpath(target))
                if code[match.start(2)].isspace():
                    tests.add(target)
                else:
                    edges[path].add(target)
        for match in re.finditer(r'\binclude!\s*\(\s*(@)', code):
            edges[path].add(Path(os.path.normpath(path.parent / strings[match.start(1)])))

    def reachable(roots):
        seen = set(roots)
        pending = list(seen)
        while pending:
            children = edges.get(pending.pop(), set()) - seen
            seen.update(children)
            pending.extend(children)
        return seen

    tests = reachable(tests)
    return tests - reachable(sources.keys() - tests)


def counts(root):
    files = []
    for directory in ("rust/src", "rust/examples"):
        paths = sorted((root / directory).rglob("*.rs"))
        if not paths:
            raise ValueError(f"missing or empty Rust root {directory}")
        files.extend(paths)
    sources = {p.relative_to(root): source(p) for p in files}
    names = vocabulary(sources)
    result = {}
    for path in sorted(sources.keys() - set(REGISTRIES) - test_modules(sources)):
        _, code, strings = sources[path]
        owner = None
        if len(path.parts) >= 5 and path.parts[2] in ("devices", "vendors") and path.parts[1] == "src":
            owner = names.get(path.parts[3])
        foreign = "|".join(re.escape(n) for n, vendor in names.items() if vendor != owner)
        if not foreign:
            continue
        name = r"(?<![a-z0-9])(?:" + foreign + r")(?![a-z0-9])"
        literals = sum(
            len(re.findall(name, value.casefold()))
            for pos, value in strings.items() if code[pos] == "@"
        )
        name = r"\b(?:" + foreign + r")\b"
        code = code.replace("r#", "")
        paths = sum(bool(re.search(name, imp.casefold())) for _, imp, _ in lint_rust.imports(code))
        code = lint_rust.IMPORT.sub("", code)
        paths += len(re.findall(rf"{name}\s*::|::\s*{name}|\bmod\s+{name}", code.casefold()))
        if literals or paths:
            result[path.as_posix()] = {"literals": literals, "paths": paths}
    return result


def compare(old, current, *, increases_only=False):
    errors = []
    for path in sorted(old.keys() | current.keys()):
        for rule in ("literals", "paths"):
            before = old.get(path, {}).get(rule, 0)
            after = current.get(path, {}).get(rule, 0)
            key = f'{BASELINE}["{path}"]["{rule}"]'
            if after > before:
                errors.append(f"{key} increased from {before} to {after}")
            elif after < before and not increases_only:
                action = f"lower this entry to {after}" if path in current else f'delete "{path}"'
                errors.append(
                    f"{action} (stale {key} = {before}). "
                    "Alternatively, run python3 scripts/lint_connectors.py --update-baseline"
                )
    return errors


def read_baseline(text):
    data = json.loads(text)
    for path, entry in data.items():
        if (entry.keys() != {"literals", "paths"} or not any(entry.values())
                or any(type(n) is not int or n < 0 for n in entry.values())):
            raise ValueError(f"invalid {BASELINE} entry for {path}")
    return data


def check_connectors(root, base_ref=None, *, update=False, allow_increase=False):
    try:
        current = counts(root)
        baseline = root / BASELINE
        if update:
            baseline.write_text(json.dumps(current, indent=2) + "\n", encoding="utf-8")
            return []
        old = read_baseline(baseline.read_text(encoding="utf-8"))
        errors = compare(old, current)
        if base_ref:
            def git(*args):
                return subprocess.check_output(["git", *args], cwd=root, text=True)
            ref = git("rev-parse", "--verify", "--end-of-options", f"{base_ref}^{{commit}}").strip()
            # The PR that introduces the baseline has no previous counts.
            if git("ls-tree", ref, "--", BASELINE):
                previous = read_baseline(git("show", f"{ref}:{BASELINE}"))
                if not allow_increase:
                    errors.extend(compare(previous, old, increases_only=True))
        return errors
    except (OSError, ValueError, subprocess.CalledProcessError, AttributeError, TypeError, KeyError) as exc:
        traceback.print_exc()
        return [f"connector scan failed: {exc}"]


def check_manager(root, base_ref, *, allow_increase=False):
    # Other lint tests use --root with no Manager connector files.
    anchors = ("rust/src/devices", "rust/examples", BASELINE, "scripts/lint_manager.py")
    if root != ROOT and not any((root / path).exists() for path in anchors):
        return []
    return check_connectors(root, base_ref, allow_increase=allow_increase)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--base-ref", help="Compare committed baseline counts with this Git revision")
    parser.add_argument("--allow-increase", action="store_true", help="Permit reviewed baseline increases only")
    parser.add_argument("--update-baseline", action="store_true")
    args = parser.parse_args()
    violations = check_connectors(
        args.root.resolve(), args.base_ref, update=args.update_baseline, allow_increase=args.allow_increase
    )
    for error in violations:
        print(error, file=sys.stderr)
    sys.exit(bool(violations))
