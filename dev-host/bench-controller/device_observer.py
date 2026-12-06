"""Collect Tachyon device evidence for the controller journal."""

import hashlib
import http.client
import ipaddress
import json
import math
import re
import ssl
import time
from dataclasses import dataclass, field
from http.cookies import CookieError, SimpleCookie

LOGIN = "/cgi.lua/login"
SYSTEM = "/cgi.lua/status?type=system"
BOOTBANK = "/cgi.lua/bootbank"
ROLES = ("ap", "cpe")
MAX_BODY = 65536
MAX_AGE = 15


class ObservationError(Exception):
    pass


@dataclass(frozen=True)
class Device:
    address: str
    port: int
    model: str
    serial: str
    certificate_sha256: str
    username: str = field(repr=False)
    password: str = field(repr=False)


def identity(value):
    return (isinstance(value, str)
            and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,127}", value)
            and value.lower() not in {"unknown", "none", "null", "na", "serial"})


def approved_devices(manifest, endpoints, candidate_credentials):
    try:
        if set(manifest) != set(ROLES) or len(endpoints) != len(ROLES):
            raise ValueError()
        devices = {}
        for role, endpoint in zip(ROLES, endpoints):
            device = Device(**manifest[role])
            if (str(ipaddress.IPv4Address(device.address)) != device.address
                    or type(device.port) is not int or not 1 <= device.port <= 65535
                    or (device.address, device.port) != tuple(endpoint)
                    or not identity(device.model) or not identity(device.serial)
                    or not re.fullmatch(r"[a-f0-9]{64}", device.certificate_sha256)
                    or any(not isinstance(value, str) or not 1 <= len(value) <= 256
                           or value in candidate_credentials
                           for value in (device.username, device.password))):
                raise ValueError()
            devices[role] = device
        ap, cpe = devices.values()
        if (ap.address == cpe.address or ap.serial == cpe.serial
                or ap.certificate_sha256 == cpe.certificate_sha256):
            raise ValueError()
    except (KeyError, TypeError, ValueError):
        raise ObservationError("invalid device observer manifest") from None
    return devices


def request_device(device, method, path, body, headers, deadline):
    if (method, path) not in {("POST", LOGIN), ("GET", SYSTEM), ("GET", BOOTBANK)}:
        raise ObservationError("device request is outside the observer allowlist")

    # The exact leaf certificate is the trust anchor, including for self-signed devices.
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.check_hostname = False
    context.verify_mode = ssl.CERT_NONE
    timeout = min(5, deadline - time.monotonic())
    if timeout <= 0:
        raise ObservationError("device observation is stale")
    conn = http.client.HTTPSConnection(device.address, device.port, context=context, timeout=timeout)
    conn.auto_open = False
    try:
        conn.connect()
        certificate = conn.sock.getpeercert(binary_form=True)
        if not certificate or hashlib.sha256(certificate).hexdigest() != device.certificate_sha256:
            raise ObservationError("unexpected device certificate")
        conn.request(method, path, body, headers)
        with conn.getresponse() as response:
            if response.status != 200:
                raise ObservationError("device rejected observer request")
            payload = bytearray()
            while time.monotonic() < deadline:
                chunk = response.read1(min(4096, MAX_BODY + 1 - len(payload)))
                if not chunk:
                    return response.headers, bytes(payload)
                payload.extend(chunk)
                if len(payload) > MAX_BODY:
                    raise ObservationError("device response exceeds size limit")
            raise ObservationError("device observation is stale")
    finally:
        conn.close()


def firmware(value):
    if not isinstance(value, str):
        raise ValueError()
    version = value.strip().replace(" rev ", ".").replace(".r", ".")
    if not re.fullmatch(r"[0-9]+(?:\.[0-9]+){2,4}", version) or len(version) > 64:
        raise ValueError()
    return version


def object_from_pairs(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError()
    return result


class DeviceObserver:
    def __init__(self, devices, state, save, *, transport=request_device, clock=time.monotonic):
        self._devices = dict(devices)
        self._state = state
        self._save = save
        self._transport = transport
        self._clock = clock

    def _read(self, role, *, after=None):
        device = self._devices[role]
        started = self._clock()
        if after is not None and not after < started:
            raise ObservationError("device observation is stale")
        deadline = started + MAX_AGE
        headers = {"Accept": "application/json", "Cache-Control": "no-cache, no-store"}

        def exchange(method, path, body=None, extra=None):
            response_headers, raw = self._transport(
                device, method, path, body, {**headers, **(extra or {})}, deadline,
            )
            if (not started <= self._clock() <= deadline
                    or any(age != "0" for age in response_headers.get_all("Age", []))):
                raise ObservationError("device observation is stale")
            if len(raw) > MAX_BODY:
                raise ObservationError("device response exceeds size limit")
            data = json.loads(raw, object_pairs_hook=object_from_pairs) if raw else {}
            if not isinstance(data, dict):
                raise ValueError()
            if data.get("auth") is False or data.get("statusCode") in (401, 403, "401", "403"):
                raise ObservationError("device rejected observer authentication")
            return response_headers, data

        try:
            login_headers, _ = exchange(
                "POST", LOGIN, json.dumps({"username": device.username, "password": device.password}),
                {"Content-Type": "application/json"},
            )
            cookies = SimpleCookie()
            for value in login_headers.get_all("Set-Cookie", []):
                cookies.load(value)
            token = cookies["token"].value
            if not re.fullmatch(r"[A-Za-z0-9._~+/%=-]{1,2048}", token):
                raise ValueError()
            headers["Cookie"] = f"token={token}"
            _, payload = exchange("GET", SYSTEM)
            system = payload.get("system", payload)
            model, serial = system.get("model"), system.get("serial")
            if not identity(model) or not identity(serial):
                raise ObservationError("missing device identity")
            if (model, serial) != (device.model, device.serial):
                raise ObservationError("unexpected device identity")
            _, banks = exchange("GET", BOOTBANK)
            active = banks["active"]
            bank = active["bootbank"]
            version = firmware(system["version"]["firmux"])
            if type(bank) is not int or bank not in (1, 2) or firmware(active["firmux"]) != version:
                raise ObservationError("invalid active boot bank or inconsistent firmware")
            if any(secret in value for secret in (device.username, device.password, token)
                   for value in (model, serial, version)):
                raise ObservationError("device evidence contains authentication data")
        except (OSError, http.client.HTTPException):
            raise ObservationError("device is unreachable") from None
        except (KeyError, TypeError, ValueError, AttributeError, RecursionError, CookieError):
            raise ObservationError("invalid device observer response") from None
        observed = self._clock()
        if not started <= observed <= deadline:
            raise ObservationError("device observation is stale")
        return {"model": model, "serial": serial, "firmware": version,
                "active_bank": bank, "started": started, "observed": observed}

    def _record(self, evidence):
        self._save({**self._state, "device_observer": evidence})
        self._state["device_observer"] = evidence

    def baseline(self):
        if "device_observer" in self._state:
            raise ObservationError("device baseline is already recorded")
        baseline = {role: self._read(role) for role in ROLES}
        if self._clock() - baseline[ROLES[0]]["started"] > MAX_AGE:
            raise ObservationError("device baseline is stale")
        self._record({"baseline": baseline, "post_operation": {}})

    def post_operation(self, role, *, after):
        if role not in self._devices:
            raise ObservationError("unexpected device role")
        evidence = self._state.get("device_observer")
        if evidence is None:
            raise ObservationError("device baseline is missing")
        posts = evidence["post_operation"]
        history = posts.get(role, [])
        previous = history[-1] if history else evidence["baseline"][role]
        if (type(after) not in (int, float) or not math.isfinite(after)
                or after < previous["observed"]):
            raise ObservationError("device operation boundary is stale")
        observation = self._read(role, after=after)
        self._record({
            **evidence,
            "post_operation": {**posts, role: [*history, {**observation, "after": after}]},
        })
        return observation
