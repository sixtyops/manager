#!/usr/bin/env python3
"""Trusted, fixed-scope API checks for an isolated bench candidate."""
from __future__ import annotations

import http.client
import ipaddress
import hashlib
import json
import os
import re
import secrets
import ssl
import sys
import tempfile
from http.cookies import SimpleCookie
from urllib.parse import urlencode, urljoin, urlsplit
from pathlib import Path

MANIFEST = Path(__file__).with_name("manifest.json")
MAX_BODY = 65536
MAX_RESULT = 2048
TIMEOUT = 5
MAX_FIRMWARE = 128 * 1024 * 1024
BOOTSTRAP_USER = "bench"
OPERATOR_USER = "bench-operator"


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


def _request(base, method, route, *, cafile=None, body=None, headers=None, status=200, context=None):
    url = urlsplit(base)
    if url.scheme != "https" or not url.hostname or url.username or url.query or url.fragment:
        raise ClientError("invalid HTTPS API origin")
    if context is None:
        context = ssl.create_default_context(cafile=cafile)
    connection = http.client.HTTPSConnection(url.hostname, url.port, context=context, timeout=TIMEOUT)
    try:
        if headers is None:
            connection.request(method, url.path.rstrip("/") + route)
        else:
            connection.request(method, url.path.rstrip("/") + route, body, headers)
        with connection.getresponse() as response:
            if response.status != status:
                raise ClientError("unexpected HTTP status")
            if status == 303:
                return response.headers
            return _read_limited(response)
    except (OSError, http.client.HTTPException):
        raise ClientError("API request failed") from None
    finally:
        connection.close()


def _json(raw):
    try:
        return json.loads(raw)
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise ClientError("malformed API response") from None


def _get(base: str, route: str, *, cafile: Path | None = None) -> object:
    return _json(_request(base, "GET", route, cafile=cafile))


def check_health(base: str, *, cafile: Path | None = None) -> None:
    health = _get(base, "/healthz", cafile=cafile) if cafile is not None else _get(base, "/healthz")
    if health not in ({"status": "ok"}, {"status": "ok", "db": "ok"}):
        raise ClientError("health case failed")


class Session:
    def __init__(self, base, cafile, *, request=_request):
        self.base = base
        self.cafile = cafile
        self.request = request
        self.cookie = None

    def send(self, method, path, *, body=None, headers=None, status=200):
        headers = {"Accept": "application/json", **(headers or {})}
        if method != "GET":
            origin = urlsplit(self.base)
            headers["Origin"] = f"{origin.scheme}://{origin.netloc}"
        if self.cookie:
            headers["Cookie"] = self.cookie
        return self.request(self.base, method, path, cafile=self.cafile,
                            body=body, headers=headers, status=status)

    def check_redirect(self, headers, allowed_paths):
        locations = headers.get_all("Location", [])
        if len(locations) != 1:
            raise ClientError("invalid session redirect")
        target = urlsplit(urljoin(self.base, locations[0]))
        origin = urlsplit(self.base)
        if ((target.scheme, target.netloc) != (origin.scheme, origin.netloc)
                or target.path not in allowed_paths or target.query or target.fragment):
            raise ClientError("invalid session redirect")

    def login(self, username, password, role):
        self.cookie = None
        headers = self.send("POST", "/login", status=303,
                            body=urlencode({"username": username, "password": password}),
                            headers={"Content-Type": "application/x-www-form-urlencoded"})
        self.check_redirect(headers, {"/", "/setup"})
        cookies = [SimpleCookie(value).get("session_id")
                   for value in headers.get_all("Set-Cookie", [])]
        sessions = [cookie.value for cookie in cookies if cookie is not None]
        if len(sessions) != 1 or not re.fullmatch(r"[A-Za-z0-9_-]{16,128}", sessions[0]):
            raise ClientError("missing or invalid session cookie")
        self.cookie = "session_id=" + sessions[0]
        if self.json("GET", "/api/users/me") != {"username": username, "role": role}:
            raise ClientError("session identity or role differs")

    def json(self, method, path, data=None):
        headers = {"Content-Type": "application/json"} if data is not None else None
        body = json.dumps(data).encode() if data is not None else None
        return _json(self.send(method, path, body=body, headers=headers))

    def upload(self, filename, blob):
        boundary = secrets.token_hex(24)
        start = (f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; "
                 f"filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n").encode()
        end = f"\r\n--{boundary}--\r\n".encode()
        headers = {"Content-Type": f"multipart/form-data; boundary={boundary}",
                   "Content-Length": str(len(start) + len(blob) + len(end))}
        response = self.send("POST", "/api/upload-firmware", body=(start, blob, end), headers=headers)
        if _json(response) != {"filename": filename, "size": len(blob)}:
            raise ClientError("firmware upload confirmation differs")

    def logout(self):
        self.check_redirect(self.send("POST", "/logout", status=303), {"/login"})
        self.cookie = None


def verify_lab_inventory(session, plan):
    ap, cpe = plan["ap"], plan["cpe"]
    raw = session.send(
        "POST", "/api/aps",
        body=urlencode({"ip": ap, "username": plan["username"], "password": plan["password"]}),
        headers={"Content-Type": "application/x-www-form-urlencoded"},
    )
    if _json(raw).get("ip") != ap:
        raise ClientError("lab AP enrollment differs")
    aps = session.json("GET", "/api/aps")["aps"]
    cpes = session.json("GET", "/api/cpes")["cpes"]
    switches = session.json("GET", "/api/switches")["switches"]
    if (len(aps) != 1 or aps[0]["ip"] != ap or len(cpes) != 1
            or (cpes[0]["ip"], cpes[0]["ap_ip"]) != (cpe, ap) or switches != []):
        raise ClientError("candidate inventory differs from the approved lab")


def firmware_command(session, plan):
    ip = plan["ip"]
    if str(ipaddress.IPv4Address(ip)) != ip:
        raise ClientError("invalid lab address")
    if plan["action"] == "start":
        image = plan["image"]
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}", image):
            raise ClientError("invalid lab firmware filename")
        raw = session.send(
            "POST", "/api/update-device",
            body=urlencode({"ip": ip, "firmware_file": image,
                            "firmware_file_303l": image, "bank_mode": "one"}),
            headers={"Content-Type": "application/x-www-form-urlencoded"},
        )
        result = _json(raw)
        job = result.get("job_id")
        if (type(result.get("device_count")) is not int or result["device_count"] != 1 or not isinstance(job, str)
                or not re.fullmatch(r"[0-9a-f]{8}", job)):
            raise ClientError("lab firmware submission is unconfirmed")
        return job

    job = plan["job"]
    if plan["action"] != "status" or not re.fullmatch(r"[0-9a-f]{8}", job):
        raise ClientError("invalid lab firmware job")
    result = session.json("GET", f"/api/job/{job}")
    devices = result["devices"]
    if (result.get("job_id") != job or result.get("bank_mode") != "one"
            or set(devices) != {ip} or devices[ip].get("role") != plan["role"]):
        raise ClientError("lab firmware job identity differs")
    if result.get("status") == "running" and result.get("completed_at") is None:
        return "running"
    outcome = devices[ip].get("status")
    if (result.get("status") != "completed" or not isinstance(result.get("completed_at"), str)
            or not result["completed_at"] or type(result.get("cancelled")) is not bool
            or outcome not in ("success", "failed", "skipped", "cancelled", "deferred")):
        raise ClientError("lab firmware job state is unconfirmed")
    return "success" if not result["cancelled"] and outcome == "success" else "failure"


def read_artifact(fd, limit):
    with os.fdopen(fd, "rb") as stream:
        return stream.read(limit)


def provision(admin, operator, plan, *, read=read_artifact):
    admin.login(BOOTSTRAP_USER, plan["bootstrap"], "admin")
    for kind in ("aps", "cpes", "switches"):
        if admin.json("GET", f"/api/{kind}") != {kind: []}:
            raise ClientError("candidate inventory is not empty")
    user = {"username": OPERATOR_USER, "password": plan["operator"], "role": "operator"}
    admin.json("POST", "/api/users", user)
    operator.login(OPERATOR_USER, plan["operator"], "operator")

    staged = {}
    remaining = MAX_FIRMWARE
    for filename, digest, fd in plan["artifacts"]:
        if (filename in staged or not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._-]{0,127}", filename)
                or Path(filename).suffix not in {".bin", ".img", ".npk", ".tar", ".gz"}):
            raise ClientError("invalid approved firmware filename")
        blob = read(fd, remaining + 1)
        if not 0 < len(blob) <= remaining or hashlib.sha256(blob).hexdigest() != digest:
            raise ClientError("approved firmware digest or size differs")
        operator.upload(filename, blob)
        remaining -= len(blob)
        staged[filename] = len(blob)
    files = operator.json("GET", "/api/firmware-files")["files"]
    if (not staged or len(files) != len(staged)
            or {row["name"]: row["size"] for row in files} != staged):
        raise ClientError("candidate firmware inventory differs")
    if admin.json("PUT", "/api/auth/device-defaults", plan["defaults"]) != {"success": True}:
        raise ClientError("lab settings confirmation differs")
    admin.logout()


def run(base: str, *, manifest: Path = MANIFEST, scratch: Path | None = None,
        session: Session | None = None) -> dict:
    try:
        definition = json.loads(manifest.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise ClientError("invalid trusted manifest") from exc
    required = definition.get("required_cases")
    if type(definition.get("version")) is not int or definition["version"] != 1 or required != ["health", "topology"]:
        raise ClientError("invalid trusted case manifest")
    root = scratch or Path(tempfile.mkdtemp(prefix="trusted-api-", dir="/tmp"))
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if root.stat().st_mode & 0o077:
        raise ClientError("scratch directory is not private")
    passed = []
    if session is None:
        check_health(base)
        topology = _get(base, "/api/topology")
    else:
        check_health(base, cafile=session.cafile)
        topology = session.json("GET", "/api/topology")
    passed.append("health")
    if (not isinstance(topology, dict) or "skipped" in topology
            or not isinstance(topology.get("sites"), list)):
        raise ClientError("topology case failed")
    passed.append("topology")
    if passed != required:
        raise ClientError("required case missing")
    return {"version": 1, "cases": passed, "verdict": "PASS"}


def emit_result(result):
    payload = json.dumps(result, separators=(",", ":")).encode()
    if len(payload) > MAX_RESULT:
        raise ClientError("result exceeds size limit")
    sys.stdout.buffer.write(payload + b"\n")
    sys.stdout.buffer.flush()


def main() -> int:
    if len(sys.argv) == 4 and sys.argv[1] == "--lab-firmware":
        try:
            raw = sys.stdin.buffer.read(MAX_BODY + 1)
            if len(raw) > MAX_BODY:
                raise ClientError("lab firmware input exceeds size limit")
            plan = _json(raw)
            session = Session(sys.argv[2], Path(sys.argv[3]))
            session.login(OPERATOR_USER, plan["operator"], "operator")
            if plan["action"] == "enroll":
                verify_lab_inventory(session, plan)
            else:
                print(firmware_command(session, plan))
            return 0
        except Exception:
            print("lab firmware API command failed", file=sys.stderr)
            return 1
    if len(sys.argv) == 4 and sys.argv[1] in {"--provision", "--acceptance"}:
        try:
            base, ca = sys.argv[2], Path(sys.argv[3])
            check_health(base, cafile=ca)
            raw = sys.stdin.buffer.read(MAX_BODY + 1)
            if len(raw) > MAX_BODY:
                raise ClientError("candidate input exceeds size limit")
            plan = _json(raw)
            operator = Session(base, ca)
            provision(Session(base, ca), operator, plan)
            if sys.argv[1] == "--acceptance":
                with tempfile.TemporaryDirectory(prefix="trusted-api-", dir="/tmp") as scratch:
                    result = run(base, scratch=Path(scratch), session=operator)
                operator.logout()
                emit_result(result)
            return 0
        except Exception:
            print("candidate account or input provisioning failed", file=sys.stderr)
            return 1
    try:
        if len(sys.argv) == 4 and sys.argv[1] == "--health":
            check_health(sys.argv[2], cafile=Path(sys.argv[3]))
            return 0
        if len(sys.argv) != 2:
            return 2
        emit_result(run(sys.argv[1]))
        return 0
    except ClientError as exc:
        print(str(exc), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
