#!/usr/bin/env python3
"""Trusted, fixed-scope API checks for an isolated bench candidate."""
from __future__ import annotations

import http.client
import json
import ssl
import sys
import tempfile
from urllib.parse import urlsplit
from pathlib import Path

MANIFEST = Path(__file__).with_name("manifest.json")
MAX_BODY = 65536
MAX_RESULT = 2048
TIMEOUT = 5


class ClientError(Exception):
    pass


def _read_limited(response, limit: int = MAX_BODY) -> bytes:
    chunks = bytearray()
    while len(chunks) <= limit:
        part = response.read(min(4096, limit + 1 - len(chunks)))
        if not part:
            return bytes(chunks)
        chunks.extend(part)
    raise ClientError("response exceeds size limit")


def _get(base: str, route: str, *, cafile: Path | None = None) -> object:
    url = urlsplit(base)
    if url.scheme != "https" or not url.hostname or url.username or url.query or url.fragment:
        raise ClientError("invalid HTTPS API origin")
    context = ssl.create_default_context(cafile=cafile)
    connection = http.client.HTTPSConnection(url.hostname, url.port, context=context, timeout=TIMEOUT)
    try:
        connection.request("GET", url.path.rstrip("/") + route)
        with connection.getresponse() as response:
            if response.status != 200:
                raise ClientError("unexpected HTTP status")
            raw = _read_limited(response)
    except (OSError, http.client.HTTPException) as exc:
        raise ClientError("API request failed") from exc
    finally:
        connection.close()
    try:
        return json.loads(raw)
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ClientError("malformed API response") from exc


def check_health(base: str, *, cafile: Path | None = None) -> None:
    health = _get(base, "/healthz", cafile=cafile) if cafile is not None else _get(base, "/healthz")
    if health != {"status": "ok"}:
        raise ClientError("health case failed")


def run(base: str, *, manifest: Path = MANIFEST, scratch: Path | None = None) -> dict:
    try:
        definition = json.loads(manifest.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise ClientError("invalid trusted manifest") from exc
    required = definition.get("required_cases")
    if definition.get("version") != 1 or required != ["health", "topology"]:
        raise ClientError("invalid trusted case manifest")
    root = scratch or Path(tempfile.mkdtemp(prefix="trusted-api-", dir="/tmp"))
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if root.stat().st_mode & 0o077:
        raise ClientError("scratch directory is not private")
    passed = []
    check_health(base)
    passed.append("health")
    topology = _get(base, "/api/topology")
    if not isinstance(topology, dict) or not isinstance(topology.get("sites"), list):
        raise ClientError("topology case failed")
    passed.append("topology")
    if passed != required:
        raise ClientError("required case missing")
    return {"version": 1, "cases": passed, "verdict": "PASS"}


def main() -> int:
    try:
        if len(sys.argv) == 4 and sys.argv[1] == "--health":
            check_health(sys.argv[2], cafile=Path(sys.argv[3]))
            return 0
        if len(sys.argv) != 2:
            return 2
        result = run(sys.argv[1])
        payload = json.dumps(result, separators=(",", ":")).encode()
        if len(payload) > MAX_RESULT:
            raise ClientError("result exceeds size limit")
        sys.stdout.buffer.write(payload + b"\n")
        sys.stdout.buffer.flush()
        return 0
    except ClientError as exc:
        print(str(exc), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
