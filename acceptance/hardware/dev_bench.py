"""Run the acceptance stage inside the existing dev hardware reservation."""

from contextlib import contextmanager
from dataclasses import replace
from hashlib import sha256
import http.client
from http.cookies import SimpleCookie
from ipaddress import IPv4Address
import json
import os
import re
import ssl
from time import monotonic
from types import MappingProxyType

from . import stage
from scripts.bench import acceptance_lock, lab_update
from trusted_api.client import _read_limited


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode()


def version(value):
    match = re.fullmatch(r"(\d+\.\d+\.\d+)(?:[.]([0-9]+)| rev ([0-9]+))?", value)
    stage.require(match is not None, "Exact firmware build unavailable")
    revision = match[2] or match[3]
    return f"{match[1]}.{revision}" if revision else match[1]


class Radio:
    def __init__(self, ip, serial, fingerprint, username, password):
        self.ip = str(IPv4Address(ip))
        self.serial = serial
        self.fingerprint = fingerprint
        self.credentials = encode({"username": username, "password": password})
        stage.require(serial and re.fullmatch(r"[0-9a-f]{64}", fingerprint),
                      "Protected AP identity unavailable")
        self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        self.context.check_hostname = False
        self.context.verify_mode = ssl.CERT_NONE

    def request(self, method, path, deadline, *, body=None, token=None):
        budget = deadline - monotonic()
        stage.require(budget > 0, "AP request deadline expired")
        headers = {"Content-Type": "application/json"}
        if token:
            headers["Cookie"] = "token=" + token
        connection = http.client.HTTPSConnection(
            self.ip, context=self.context, timeout=min(5, budget),
        )
        try:
            connection.connect()
            stage.require(sha256(connection.sock.getpeercert(binary_form=True)).hexdigest()
                          == self.fingerprint, "Protected AP certificate differs")
            connection.request(method, path, body=body, headers=headers)
            with connection.getresponse() as response:
                raw = _read_limited(response, 2 * 1024 * 1024)
                if response.status != 200:
                    raise OSError("AP response unavailable")
                return json.loads(raw), response.headers
        except (http.client.HTTPException, json.JSONDecodeError) as error:
            raise OSError("AP response unavailable") from error
        finally:
            connection.close()

    def login(self, deadline):
        _, headers = self.request("POST", "/cgi.lua/login", deadline, body=self.credentials)
        tokens = [SimpleCookie(value).get("token") for value in headers.get_all("Set-Cookie", [])]
        stage.require(len(tokens) == 1 and tokens[0] and tokens[0].value, "AP login unconfirmed")
        return tokens[0].value

    def identity(self, token, deadline):
        system, _ = self.request("GET", "/cgi.lua/status?type=system", deadline, token=token)
        return system["system"]["serial"]

    def snapshot(self, deadline):
        token = self.login(deadline)
        serial = self.identity(token, deadline)
        stage.require(serial == self.serial, "Protected AP serial differs")
        banks, _ = self.request("GET", "/cgi.lua/bootbank", deadline, token=token)
        wireless, _ = self.request("GET", "/cgi.lua/status?type=wireless,zones", deadline, token=token)
        config, _ = self.request("GET", "/cgi.lua/config", deadline, token=token)
        peers = wireless["wireless"]["peers"]
        ips = frozenset(str(IPv4Address(peer["ipv4"])) for peer in peers)
        active, backup = banks["active"], banks["backup"]
        active_bank, backup_bank = active["bootbank"], backup["bootbank"]
        stage.require(type(active_bank) is int and type(backup_bank) is int
                      and {active_bank, backup_bank} == {1, 2} and isinstance(peers, list)
                      and len(ips) == len(peers) and isinstance(config, dict) and config,
                      "AP read-back is incomplete")
        ordered = (active, backup) if active_bank == 1 else (backup, active)
        body = encode(config)
        state = stage.State(serial, sha256(body).hexdigest(), active_bank,
                            tuple(version(bank["firmux"]) for bank in ordered), ips)
        return token, state


class DevBench:
    def __init__(self, radio, peers, firmware, candidate, read_fd, write_fd):
        self.radio = radio
        self.ap = stage.Device(radio.ip, "ap")
        self.peers = frozenset(str(IPv4Address(ip)) for ip in peers)
        self.firmware = MappingProxyType({build: tuple(image) for build, image in firmware.items()})
        self.candidate = candidate
        self.fds = (read_fd, write_fd)
        self.session = None
        self.next_changes = []
        self.validated = None
        self.pending = False
        self.settled = True
        self.snapshot_id = None
        self.configs = {}

    @contextmanager
    def connect(self):
        with stage.connect() as self.session:
            yield self.session

    def lock(self):
        lab_update.require_lock_session(*self.fds, timeout=5)

    def has_lock(self, path):
        if path != stage.LOCK_PATH:
            return False
        try:
            self.lock()
        except lab_update.LockSessionLost:
            return False
        return True

    def ready(self):
        return acceptance_lock.exchange(*self.fds, "ready")

    def idle(self):
        return self.settled

    def approved(self, device):
        if device == self.ap:
            try:
                with stage.bounded(stage.READ_SECONDS) as deadline:
                    token = self.radio.login(deadline)
                    return self.radio.identity(token, deadline) == self.radio.serial
            except OSError:
                raise stage.manager_login.ClientError("AP identity read unavailable") from None
        return device == stage.Device(device.ip, "cpe", self.ap.ip) and device.ip in self.peers

    def read(self, device, *, deadline):
        stage.require(device == self.ap, "Read is outside the AP scope")
        _, state = self.radio.snapshot(deadline)
        if state.peers < self.peers:
            raise OSError("Approved peers have not returned")
        stage.require(state.peers == self.peers, "Protected peer scope differs")
        return state

    def expected_states(self, device, original, snapshot_id, *, deadline):
        stage.require(device == self.ap and original.banks[0] != original.banks[1]
                      and self.candidate not in original.banks,
                      "The bench requires two distinct starting builds and a third build for the update")
        snapshot = self.session.json("GET", f"/api/configs/{device.ip}/snapshot/{snapshot_id}")
        config = snapshot["config_json"]
        base = encode(config)
        stage.require(sha256(base).hexdigest() == original.config_hash
                      and isinstance(config.get("system", {}).get("location"), str),
                      "Starting config or AP location is unavailable")
        current = config["system"]["location"]
        marker = "Manager dev acceptance"
        config["system"]["location"] = marker if current != marker else marker + " 2"
        changed = encode(config)
        configured = replace(original, config_hash=sha256(changed).hexdigest())
        self.configs = MappingProxyType({original.config_hash: base, configured.config_hash: changed})
        states = []
        state = original
        active, inactive = original.banks[original.active_bank - 1], original.banks[2 - original.active_bank]
        for build in (self.candidate, active, inactive, active):
            bank = 3 - state.active_bank
            versions = list(state.banks)
            versions[bank - 1] = build
            state = replace(state, active_bank=bank, banks=tuple(versions))
            states.append(state)
        return configured, states[0], tuple(states[1:])

    def firmware_request(self, change, deadline, *, dry_run):
        build = change.after.banks[change.after.active_bank - 1]
        stage.require(build in self.firmware, "Approved firmware artifact is missing")
        filename, digest = self.firmware[build]
        stage.require(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*[.]bin", filename)
                      and re.fullmatch(r"[0-9a-f]{64}", digest), "Invalid approved firmware artifact")
        return lab_update.acceptance_firmware(
            self.session, ip=self.ap.ip, serial=self.radio.serial, filename=filename,
            digest=digest, bank_version=build, deadline=deadline, require_lock=self.lock,
            dry_run=dry_run,
        )

    def prepare_restore(self, snapshot_id, changes, *, deadline):
        config_restore, *firmware = changes
        original = config_restore.after
        stage.require(len(firmware) == 3 and firmware[-1].after == original
                      and all(change.target == self.ap for change in changes),
                      "Two-bank restore plan is incomplete")
        config_write = stage.Change(self.ap, "config write", original, config_restore.before)
        firmware_write = stage.Change(self.ap, "firmware write", original, firmware[0].before)
        for change in (firmware_write, *firmware):
            self.firmware_request(change, deadline, dry_run=True)
        token, state = self.radio.snapshot(deadline)
        self.lock()
        stage.require(state == original and self.config_request(config_restore, token, deadline, dry_run=True),
                      "Starting config dry run refused")
        self.next_changes = [[config_write, config_restore], [firmware_write, *firmware]]
        self.snapshot_id = snapshot_id
        return True

    def config_request(self, change, token, deadline, *, dry_run):
        path = "/cgi.lua/config" + ("?dry_run=true" if dry_run else "")
        result, _ = self.radio.request("POST", path, deadline, token=token,
                                       body=self.configs[change.after.config_hash])
        stage.require(type(result.get("success")) is bool and "error" not in result,
                      "AP config response is unconfirmed")
        return result["success"]

    def check_change(self, change, deadline):
        stage.require(self.next_changes and self.next_changes[0]
                      and self.next_changes[0][0] == change and self.settled,
                      "Change is outside the prepared restore plan")
        stage.admit(self.session, self, self.ap)
        token, state = self.radio.snapshot(deadline)
        stage.require(state == change.before, "AP state differs from the prepared change")
        self.lock()
        return token

    def dry_run(self, change, *, deadline):
        self.validated = None
        token = self.check_change(change, deadline)
        firmware = change.operation.startswith("firmware")
        accepted = (self.firmware_request(change, deadline, dry_run=True) if firmware
                    else self.config_request(change, token, deadline, dry_run=True))
        if not accepted:
            return ()
        self.validated = change
        return (self.ap,)

    def write(self, change, *, deadline):
        validated, self.validated = self.validated, None
        stage.require(validated == change, "Exact change has no passing dry run")
        token = self.check_change(change, deadline)
        self.settled = False
        if not self.pending:
            stage.require(acceptance_lock.exchange(*self.fds, "reserve", self.recovery_plan()),
                          "Lock holder did not retain the restore plan")
            self.pending = True
        stage.require(self.record(self.ap, change.operation, "dispatch"), "Bench audit failed")
        self.lock()
        applied = (self.firmware_request(change, deadline, dry_run=False)
                   if change.operation.startswith("firmware")
                   else self.config_request(change, token, deadline, dry_run=False))
        self.lock()
        self.next_changes[0].pop(0)
        self.settled = True
        return stage.WriteResult.APPLIED if applied else stage.WriteResult.FAILED

    def recovery_plan(self):
        def summary(state):
            return [state.config_hash, state.active_bank, list(state.banks)]
        changes = self.next_changes[0]
        builds = {step.after.banks[step.after.active_bank - 1]
                  for step in changes if step.operation.startswith("firmware")}
        return {"snapshot": self.snapshot_id, "artifacts": {build: self.firmware[build] for build in builds},
                "changes": [[step.operation, summary(step.before), summary(step.after)] for step in changes]}

    def record(self, device, operation, status):
        stage.require(device == self.ap, "Audit is outside the AP scope")
        self.lock()
        entry = {"operation": operation, "status": status}
        if status == "starting state verified":
            if not self.pending or not self.settled:
                return False
            if not acceptance_lock.exchange(*self.fds, "verified", entry):
                return False
            self.pending = False
            self.next_changes.pop(0)
        elif self.pending:
            if not acceptance_lock.exchange(*self.fds, "audit", entry):
                return False
        print(f"acceptance-hardware: {operation}: {status}", flush=True)
        return True


def from_environment():
    value = os.environ.__getitem__
    radio = Radio(value("SIXTYOPS_BENCH_AP_IP"), value("SIXTYOPS_BENCH_AP_SERIAL"),
                  value("SIXTYOPS_BENCH_AP_CERT_SHA256"), value("SIXTYOPS_BENCH_AP_USER"),
                  value("SIXTYOPS_BENCH_AP_PASS"))
    peers = [os.environ.get(key) for key in ("SIXTYOPS_BENCH_SM_303L_IP", "SIXTYOPS_BENCH_SM_303X_IP")]
    return DevBench(radio, filter(None, peers), json.loads(value("SIXTYOPS_BENCH_AP_IMAGES")),
                    value("SIXTYOPS_BENCH_AP_CANDIDATE"), int(value("SIXTYOPS_BENCH_LOCK_READ_FD")),
                    int(value("SIXTYOPS_BENCH_LOCK_WRITE_FD")))
