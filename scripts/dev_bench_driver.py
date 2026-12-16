#!/usr/bin/env python3
"""Run a scheduled firmware bench on a dedicated Manager dev installation."""

import argparse
import base64
import hashlib
import http.cookiejar
import ipaddress
import json
import os
import re
import stat
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec


class BenchError(Exception):
    pass


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def client_data(kind, challenge, origin):
    return json.dumps(
        {"type": kind, "challenge": challenge, "origin": origin, "crossOrigin": False},
        separators=(",", ":"),
    ).encode()


class BenchKey:
    def __init__(self, key):
        self.key = key
        self.public = key.public_key().public_bytes(
            serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint
        )
        self.credential = hashlib.sha256(self.public).digest()

    def registration(self, challenge, origin, rp_id):
        cose = (
            bytes.fromhex("a5010203262001215820")
            + self.public[1:33]
            + bytes.fromhex("225820")
            + self.public[33:]
        )
        auth = (
            hashlib.sha256(rp_id.encode()).digest()
            + b"\x45" + bytes(4) + bytes(16)
            + len(self.credential).to_bytes(2, "big") + self.credential + cose
        )
        return {
            "challenge_id": challenge["id"],
            "credential_id": b64(self.credential),
            "public_key_sec1": b64(self.public),
            "client_data_json": b64(client_data("webauthn.create", challenge["challenge"], origin)),
            "authenticator_data": b64(auth),
            "attestation_format": "none",
            "dev_bench_key": True,
            "label": "Dev bench key",
        }

    def assertion(self, challenge, origin, rp_id):
        credential = b64(self.credential)
        if credential not in challenge["allow_credentials"]:
            raise BenchError("The server did not allow this bench key for the challenge.")
        client = client_data("webauthn.get", challenge["challenge"], origin)
        auth = hashlib.sha256(rp_id.encode()).digest() + b"\x05" + bytes(4)
        signature = self.key.sign(auth + hashlib.sha256(client).digest(), ec.ECDSA(hashes.SHA256()))
        return {
            "challenge_id": challenge["id"],
            "credential_id": credential,
            "client_data_json": b64(client),
            "authenticator_data": b64(auth),
            "signature": b64(signature),
        }


def read_private(path):
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as key_file:
        info = os.fstat(key_file.fileno())
        if not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o600:
            raise BenchError("Use a regular file with mode 0600 for --key-file.")
        key = serialization.load_pem_private_key(key_file.read(), password=None)
    if not isinstance(key, ec.EllipticCurvePrivateKey) or not isinstance(key.curve, ec.SECP256R1):
        raise BenchError("Use a P-256 PEM private key.")
    return BenchKey(key)


def manager_origin(value):
    url = urllib.parse.urlsplit(value)
    host = url.hostname
    if not host or url.path not in ("", "/") or url.query or url.fragment or url.username is not None:
        raise BenchError("Use a Manager origin with no path, query, or credentials.")
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        address = None
        rp_id = host.encode("idna").decode("ascii")
    else:
        rp_id = f"[{address}]" if address.version == 6 else str(address)
    if url.scheme != "https" and not (
        url.scheme == "http" and (host == "localhost" or (address and address.is_loopback))
    ):
        raise BenchError("Use HTTPS or a loopback HTTP origin.")
    port = url.port
    if port == 0:
        raise BenchError("Use a valid Manager port.")
    default = 443 if url.scheme == "https" else 80
    return f"{url.scheme}://{rp_id}" + (f":{port}" if port and port != default else ""), rp_id


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class Manager:
    def __init__(self, origin):
        self.origin = origin
        self.http = urllib.request.build_opener(
            NoRedirect(), urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar())
        )

    def request(self, method, path, body=None):
        headers = {"Origin": self.origin, "Accept": "application/json"}
        if body is not None:
            headers["Content-Type"] = "application/json"
        data = json.dumps(body).encode() if body is not None else None
        request = urllib.request.Request(self.origin + path, data, headers, method=method)
        try:
            with self.http.open(request, timeout=20) as response:
                return None if response.status == 204 else json.load(response)
        except urllib.error.HTTPError as error:
            with error:
                if path == "/login" and error.code == 303 and error.headers.get("Location") == "/":
                    return None
                raise BenchError(f"{method} {path} returned HTTP {error.code}.") from None

    def verify_install(self, username, password, head):
        self.request("POST", "/login", {"username": username, "password": password})
        user = self.request("GET", "/api/users/me")
        if user["username"].lower() != "dev-bench" or user["role"] != "admin":
            raise BenchError("Sign in as the dedicated dev-bench admin.")
        if user.get("dev_bench_key_enabled") is not True:
            raise BenchError("The server has disabled dev bench keys.")
        if user.get("dev_bench_build_commit") != head:
            raise BenchError("The Manager build commit does not match --head.")

    def register(self, key, rp_id, proof_file):
        keys = self.request("GET", "/api/arming/keys")
        matching = [k for k in keys if k.get("dev_bench_credential_hex") == key.credential.hex()]
        if matching:
            if matching[0]["revoked_at"] is not None:
                raise BenchError("This bench key is revoked. Use a new P-256 key.")
            return

        challenge = self.request("POST", "/api/arming/keys/challenge")
        registration = key.registration(challenge, self.origin, rp_id)
        if challenge["active_key_count"]:
            if proof_file is None:
                raise BenchError("An existing arming key must approve enrollment. Use --enrollment-proof-file.")
            registration["assertion"] = json.loads(proof_file.read_text())
        self.request("POST", "/api/arming/keys", registration)


def device_map(topology):
    devices = {}
    for site in topology["sites"]:
        for group in ("aps", "unlinked_cpes", "routers", "switches"):
            for device in site.get(group, []):
                devices[device["id"]] = device
                for child in device.get("cpes", []):
                    devices[child["id"]] = child
    return devices


def check_plan(rollout, args):
    members = rollout["members"]
    if not rollout["scheduled"] or rollout["status"] != "queued" or (
        {row["device_id"] for row in members} != set(args.device_id)
    ):
        raise BenchError("The queued rollout does not match the requested lab devices.")
    if any(
        (member["vendor"], member["family"], member["target_version"])
        != (args.vendor, args.family, args.version)
        for member in members
    ):
        raise BenchError("The queued rollout does not match the requested family and version.")


def monitor(manager, path, grant_id, args):
    deadline = time.monotonic() + args.timeout
    last = None
    while time.monotonic() < deadline:
        rollout = manager.request("GET", path)
        if any(row.get("attempt_id") and row.get("grant_id") != grant_id for row in rollout["members"]):
            raise BenchError("A rollout attempt used a different arming grant.")
        attempts = {
            row["device_id"]: manager.request("GET", f"/api/firmware/attempts/{row['attempt_id']}")
            for row in rollout["members"] if row.get("attempt_id") is not None
        }
        devices = device_map(manager.request("GET", "/api/topology"))
        evidence = [
            (device_id, attempts.get(device_id, {}).get("state"),
             devices.get(device_id, {}).get("status"),
             devices.get(device_id, {}).get("firmware_version"))
            for device_id in args.device_id
        ]
        snapshot = rollout["status"], evidence
        if snapshot != last:
            print(f"Rollout {rollout['id']} {rollout['status']} (device, attempt, status, firmware): {evidence}",
                  flush=True)
            last = snapshot
        if rollout["status"] == "complete":
            if all(
                attempt == "succeeded" and status == "online"
                and firmware is not None and firmware.replace(" rev ", ".", 1) == args.version
                for _, attempt, status, firmware in evidence
            ):
                return rollout
        elif rollout["status"] not in ("queued", "running"):
            raise BenchError(f"Rollout stopped in state {rollout['status']} ({rollout['held_reason']}).")
        time.sleep(min(args.poll_interval, max(0, deadline - time.monotonic())))
    raise BenchError("Timed out waiting for successful attempts and matching device readbacks.")


def run(args):
    origin, rp_id = manager_origin(args.base_url)
    key = read_private(args.key_file)
    password = (args.password_file.read_text().rstrip("\r\n") if args.password_file
                else os.environ.get("MANAGER_DEV_BENCH_PASSWORD"))
    if not password:
        raise BenchError("Set --password-file or MANAGER_DEV_BENCH_PASSWORD.")
    manager = Manager(origin)
    manager.verify_install(args.username, password, args.head)
    manager.register(key, rp_id, args.enrollment_proof_file)
    if args.register_only:
        print("Dev bench key registered.")
        return
    devices = device_map(manager.request("GET", "/api/topology"))
    if not set(args.device_id) <= devices.keys():
        raise BenchError("One or more requested lab devices are absent from inventory.")
    if args.window:
        zone, days, start, end = args.window
        manager.request("PUT", "/api/settings", {
            "schedule_enabled": True, "timezone": zone, "schedule_days": days,
            "schedule_start_hour": int(start), "schedule_end_hour": int(end),
        })
    for device_id, fingerprint in args.approve_pin:
        manager.request("POST", f"/api/devices/{device_id}/pin-approval", {"fingerprint": fingerprint})

    manager.request("POST", "/api/firmware/targets", {
        "vendor": args.vendor, "family": args.family, "version": args.version,
        "allow_downgrade": args.allow_downgrade,
    })
    created = manager.request("POST", "/api/firmware/rollouts/auto", {})
    rollout_path = f"/api/firmware/rollouts/{created['id']}"
    print(f"Rollout {created['id']} staged.", flush=True)
    path = rollout_path + "?include_evidence=true"
    rollout = manager.request("GET", path)
    check_plan(rollout, args)
    challenge = manager.request("POST", "/api/arming/challenges", {
        "plan_digest": rollout["plan_digest"], "window_key": rollout["window_key"],
    })
    grant = manager.request("POST", "/api/arming/verify", key.assertion(challenge, origin, rp_id))
    print(f"Grant {grant['id']} issued for {rollout['window_key']}.", flush=True)
    result = monitor(manager, path, grant["id"], args)
    grant_status = manager.request("GET", f"/api/arming/grants/{grant['id']}")
    if grant_status["status"] != "consumed":
        raise BenchError("The scheduled rollout did not consume the bench grant.")
    attempts = ",".join(str(member["attempt_id"]) for member in result["members"])
    print(f"Bench: {args.head} | {origin} | {args.version} | "
          f"rollout {result['id']}, grant {grant['id']}, attempts {attempts} | PASS | {origin}{rollout_path}")


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", required=True)
    parser.add_argument("--username", default="dev-bench", choices=["dev-bench"])
    parser.add_argument("--password-file", type=Path, help="Defaults to MANAGER_DEV_BENCH_PASSWORD.")
    parser.add_argument("--key-file", required=True, type=Path, help="Local P-256 PEM with mode 0600.")
    parser.add_argument("--head", required=True, help="Full commit SHA reported by the Manager build.")
    parser.add_argument("--register-only", action="store_true")
    parser.add_argument("--enrollment-proof-file", type=Path, help="Fresh enrollment assertion from an existing key.")
    parser.add_argument("--vendor", default="tachyon")
    parser.add_argument("--family")
    parser.add_argument("--version")
    parser.add_argument("--device-id", type=int, action="append", default=[], help="Repeat for each lab device.")
    parser.add_argument("--allow-downgrade", action="store_true")
    parser.add_argument("--window", nargs=4, metavar=("TIMEZONE", "DAYS", "START_HOUR", "END_HOUR"),
                        help="Set the window using comma-separated weekdays and 24-hour clock hours.")
    parser.add_argument("--approve-pin", nargs=2, action="append", default=[], metavar=("DEVICE_ID", "SHA256"),
                        help="Approve an independently verified TLS fingerprint for a listed lab device.")
    parser.add_argument("--timeout", type=int, default=3600, help="Seconds to wait for completion.")
    parser.add_argument("--poll-interval", type=int, default=5, help="Seconds between status checks.")
    args = parser.parse_args()
    if not re.fullmatch(r"[a-f0-9]{40}", args.head):
        parser.error("--head must be a full lowercase commit SHA")
    if not args.register_only and not (args.family and args.version and args.device_id):
        parser.error("a rollout requires --family, --version, and each --device-id")
    if any(device_id <= 0 for device_id in args.device_id) or len(set(args.device_id)) != len(args.device_id):
        parser.error("--device-id values must be unique positive integers")
    if args.timeout <= 0 or args.poll_interval <= 0:
        parser.error("--timeout and --poll-interval must be positive")
    for device_id, fingerprint in args.approve_pin:
        if device_id not in {str(value) for value in args.device_id} or not re.fullmatch(r"[a-fA-F0-9]{64}", fingerprint):
            parser.error("--approve-pin requires a listed device ID and a SHA-256 fingerprint in hex")
    if args.window:
        zone, days, start, end = args.window
        try:
            ZoneInfo(zone)
            valid_hours = 0 <= int(start) <= 23 and 0 <= int(end) <= 23 and int(start) != int(end)
        except (ValueError, ZoneInfoNotFoundError):
            valid_hours = False
        if not valid_hours or not set(days.split(",")) <= {"mon", "tue", "wed", "thu", "fri", "sat", "sun"}:
            parser.error("--window requires a valid time zone, weekdays, and distinct hours from 0 to 23")
    return args


if __name__ == "__main__":
    try:
        run(parse_args())
    except (BenchError, OSError, ValueError, KeyError) as error:
        sys.exit(f"Bench failed: {error}")
