"""Lexical checks for production Rust. Keep offsets intact for diagnostics."""

import re
from pathlib import Path

LITERAL = re.compile(
    r'//[^\n]*|/\*|(?:b|c)?r(?P<hash>#{0,255})".*?"(?P=hash)'
    r'|"(?:\\.|[^"\\])*"|' + r"'(?:\\.|[^'\\\n])'",
    re.DOTALL,
)
BLOCK = re.compile(r"/\*|\*/")
DELIMITER = re.compile(r"[(){}\[\]]")
ATTRIBUTE = re.compile(r"#\s*\[\s*(?:cfg\s*\(|(?:tokio\s*::\s*)?test\b)")
ITEM_TOKEN = re.compile(r"->|[(){}\[\];,<>]")
DEVICE_PATH = re.compile(r"\b(?:devices|cambium|wave)\s*::|\btachyon\s*::\s*(?:prepare_|write)")
IMPORT = re.compile(r"\buse\b([^;]+);")
BLOCKING = re.compile(
    r"\bstd\s*::\s*thread\s*::\s*sleep\b|\bunbounded_channel\s*(?=\(|::\s*<)"
)
PRINT = re.compile(r"\be?println\s*!")
TRACE = re.compile(r"\btracing\s*::\s*(?:trace|debug|info|warn|error)\s*!\s*[(\[{]")
SENSITIVE = re.compile(r"(?:^|_)(?:password|passwd|secret|token|cookie|api_key|private_key)(?:_|$)")
SAFE_SUFFIX = ("_len", "_count", "_present", "_hash", "_id", "_version")
METADATA = re.compile(r"\s*\.\s*(?:len|is_some|is_none|is_empty)\s*\(\s*\)")


def blank(text: str) -> str:
    return re.sub(r"[^\n]", " ", text)


def mask_literals(source: str) -> tuple[str, dict[int, str]]:
    parts = []
    strings = {}
    pos = 0
    while match := LITERAL.search(source, pos):
        start, end = match.span()
        parts.append(source[pos:start])
        if match[0] == "/*":
            depth = 1
            for marker in BLOCK.finditer(source, end):
                depth += 1 if marker[0] == "/*" else -1
                if not depth:
                    end = marker.end()
                    break
            else:
                end = len(source)
        elif '"' in match[0] and not match[0].startswith(("/", "'")):
            strings[start] = match[0].split('"', 1)[1].rsplit('"', 1)[0]
        parts.append(blank(source[start:end]))
        pos = end
    parts.append(source[pos:])
    return "".join(parts), strings


def group_end(code: str, opening: int) -> int:
    depth = 0
    for token in DELIMITER.finditer(code, opening):
        depth += 1 if token[0] in "([{" else -1
        if not depth:
            return token.end()
    return len(code)


def item_end(code: str, pos: int) -> int:
    """Skip stacked attributes and parameter lists before the item body."""
    angles = 0
    while token := ITEM_TOKEN.search(code, pos):
        pos = token.end()
        if token[0] in ")]}":
            return token.start()
        if token[0] == ";" or (token[0] == "," and not angles):
            return token.end()
        if token[0] == "<":
            angles += 1
        elif token[0] == ">":
            angles = max(angles - 1, 0)
        elif token[0] in "([{":
            pos = group_end(code, token.start())
            if token[0] == "{":
                return pos
    return len(code)


def production_code(raw: str, code: str) -> tuple[str, list[tuple[int, int]]]:
    parts = []
    bench = []
    pos = 0
    for attr in ATTRIBUTE.finditer(code):
        if attr.start() < pos:
            continue
        end = group_end(code, code.index("[", attr.start()))
        condition = re.sub(r"\s+", "", raw[attr.start():end])
        if condition == '#[cfg(feature="bench")]':
            bench.append((end, item_end(code, end)))
        elif condition in ("#[cfg(test)]", "#[test]", "#[tokio::test]") or re.match(
            r"#\[cfg\(all\((?:[^(),]+,)*test[,)]", condition
        ):
            parts.append(code[pos:attr.start()])
            pos = item_end(code, end)
            parts.append(blank(code[attr.start():pos]))
    parts.append(code[pos:])
    return "".join(parts), bench


def restricted(path: Path) -> bool:
    return (
        path.name == "web.rs" or path.parent.name == "web"
        or path.parts[0] in {"config_preview", "admission", "standards"}
    )


def imports(code: str):
    """Expand grouped use paths and keep the local name of each import."""
    for imp in IMPORT.finditer(code):
        parents = [[]]
        path = []
        for token in re.findall(r"\w+|[{},*]", imp[1]) + [","]:
            if token == "{":
                parents.append(parents[-1] + path)
                path = []
            elif token in ",}":
                if path:
                    alias = path[-1]
                    if len(path) >= 3 and path[-2] == "as":
                        path = path[:-2]
                    if path[-1] == "self":
                        path.pop()
                    yield imp.start(), "::".join(parents[-1] + path), alias
                path = []
                if token == "}" and len(parents) > 1:
                    parents.pop()
            else:
                path.append(token)


def device_writes(code: str, uses: list):
    for match in DEVICE_PATH.finditer(code):
        yield match.start()
    for pos, path, alias in uses:
        if re.search(r"\b(?:devices|cambium|wave)\b|\btachyon::(?:\*|prepare_|write)", path):
            yield pos
        if path.split("::")[-1] == "tachyon" and alias not in ("self", "tachyon"):
            for call in re.finditer(rf"\b{alias}\s*::\s*(?:prepare_|write)", code):
                yield call.start()


def blocking_calls(code: str, uses: list):
    for match in BLOCKING.finditer(code):
        yield match.start()
    for pos, path, alias in uses:
        if path == "std::thread":
            name = "thread" if alias == "self" else alias
            for call in re.finditer(rf"\b{name}\s*::\s*sleep\b", code):
                yield call.start()
        elif path == "std::thread::sleep":
            yield pos
        elif path.endswith("::unbounded_channel") and alias != "unbounded_channel":
            yield pos
        elif path == "std::thread::*":
            for call in re.finditer(r"(?<!::)\bsleep\s*\(", code):
                yield call.start()


def sensitive(name: str) -> bool:
    name = re.sub(r"([a-z])([A-Z])", r"\1_\2", name).lower()
    return bool(SENSITIVE.search(name)) and not (
        name.startswith(("has_", "is_")) or name.endswith(SAFE_SUFFIX)
    )


def logs_secret(code: str, strings: dict[int, str], start: int, end: int) -> bool:
    for name in re.finditer(r"\w+", code[start:end]):
        if sensitive(name[0]) and not METADATA.match(code, start + name.end(), end):
            return True
    for offset, literal in strings.items():
        if start <= offset < end:
            if code[offset:end].lstrip().startswith("=") and any(
                sensitive(part) for part in re.findall(r"\w+", literal)
            ):
                return True
            # Ignore message prose and escaped braces. Check format captures.
            for name in re.findall(r"\{(\w+)", literal.replace("{{", "")):
                if sensitive(name):
                    return True
    return False


def check_source(path: Path, raw: str, masked: str, strings: dict[int, str]) -> list[str]:
    code, bench = production_code(raw, masked)
    uses = list(imports(code))
    code = IMPORT.sub(lambda m: blank(m[0]), code)
    errors = {}

    def report(rule: str, pos: int, message: str) -> None:
        line = code.count("\n", 0, pos) + 1
        errors[rule, line] = f"[{rule}] rust/src/{path}:{line}: {message}"

    if restricted(path):
        for pos in sorted(device_writes(code, uses)):
            report("no-direct-device-writes", pos, "Route device writes through executor or queue.")
    for pos in sorted(blocking_calls(code, uses)):
        report("no-blocking-or-unbounded", pos, "Use tokio::time::sleep or a bounded channel.")
    if path != Path("bench.rs"):
        for match in PRINT.finditer(code):
            if not any(start <= match.start() < end for start, end in bench):
                report("no-blocking-or-unbounded", match.start(), "Use tracing outside bench code.")
    for match in TRACE.finditer(code):
        end = group_end(code, match.end() - 1)
        if logs_secret(code, strings, match.end(), end):
            report("no-secret-tracing", match.start(), "Log only safe metadata.")
    return list(errors.values())
