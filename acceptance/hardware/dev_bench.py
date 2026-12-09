"""Run the acceptance stage inside the existing dev hardware reservation."""

from contextlib import contextmanager
from dataclasses import replace
from hashlib import sha256
import http.client
from http.cookies import SimpleCookie
from ipaddress import IPv4Address
import json
import os
from pathlib import Path
import re
import ssl
import stat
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


def radio_mac(value):
    if not isinstance(value, str):
        return None
    value = value.strip().lower()
    if not re.fullmatch(r"[0-9a-f]{12}|(?:[0-9a-f]{2}[:-]){5}[0-9a-f]{2}", value):
        return None
    mac = value.replace(":", "").replace("-", "")
    if int(mac, 16):
        return mac
    return None


def require_owner_reservation(access_file, radio, run_name):
    stage.require(re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._-]{0,79}", run_name),
                  "A named owner reservation for the bench AP is required")
    expected = {
        b"AP IP": radio.ip.encode(),
        b"AP serial": radio.serial.encode(),
        b"AP owner reservation": f"{radio.ip} {radio.serial} {run_name}".encode(),
    }
    matched = set()
    message = "The protected owner reservation does not match the selected AP and run"
    try:
        path = Path(access_file).absolute()
        stage.require(not any(part.is_symlink() for part in (path, *path.parents))
                      and not path.resolve().is_relative_to(Path(__file__).resolve().parents[2]),
                      message)
        flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
        with open(path, "rb", opener=lambda name, _: os.open(name, flags)) as source:
            info = os.fstat(source.fileno())
            stage.require(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid()
                          and stat.S_IMODE(info.st_mode) in (0o400, 0o600), message)
            for line in source:
                key, sep, value = line.partition(b":")
                key = key.strip()
                if key in expected:
                    stage.require(sep and key not in matched and expected[key] == value.strip(), message)
                    matched.add(key)
    except (OSError, ValueError):
        raise stage.Refused(message) from None
    stage.require(matched == expected.keys(), message)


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
        if budget <= 0:
            raise stage.DeadlineExceeded()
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
        stage.require(isinstance(peers, list), "AP peer read is incomplete")
        identities = {str(IPv4Address(peer["ipv4"])): radio_mac(peer.get("mac")) for peer in peers}
        stage.require(len(identities) == len(peers) == len(set(identities.values()))
                      and None not in identities.values(), "AP peer identities are incomplete or duplicate")
        active, backup = banks["active"], banks["backup"]
        active_bank, backup_bank = active["bootbank"], backup["bootbank"]
        stage.require(type(active_bank) is int and type(backup_bank) is int
                      and {active_bank, backup_bank} == {1, 2} and isinstance(config, dict) and config,
                      "AP read-back is incomplete")
        ordered = (active, backup) if active_bank == 1 else (backup, active)
        body = encode(config)
        state = stage.State(serial, sha256(body).hexdigest(), active_bank,
                            tuple(version(bank["firmux"]) for bank in ordered), frozenset(identities))
        return token, state, identities


class DevBench:
    def __init__(self, radio, read_fd, write_fd, *, owner_reservation, ap_access_file):
        require_owner_reservation(ap_access_file, radio, owner_reservation)
        self.radio = radio
        self.ap = stage.Device(radio.ip, "ap")
        self.owner_reservation = owner_reservation
        self.ap_access_file = ap_access_file
        self.fds = (read_fd, write_fd)
        self.session = None
        self.next_changes = []
        self.validated = None
        self.pending = False
        self.settled = True
        self.snapshot_id = None
        self.configs = {}
        self.witnesses = None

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
        status = self.session.json("GET", "/api/config-enforce/status")
        return self.settled and isinstance(status, dict) and status.get("running") is False

    def approved(self, device):
        if device != self.ap:
            return (device.role == "cpe" and device.parent == self.ap.ip
                    and device.ip in (self.witnesses or {}))
        require_owner_reservation(self.ap_access_file, self.radio, self.owner_reservation)
        try:
            with stage.bounded(stage.READ_SECONDS) as deadline:
                token = self.radio.login(deadline)
                return self.radio.identity(token, deadline) == self.radio.serial
        except OSError:
            raise stage.manager_login.ClientError("AP identity read unavailable") from None

    def read(self, device, *, deadline):
        stage.require(device == self.ap, "Read is outside the AP scope")
        _, state = self.ap_snapshot(deadline)
        return state

    def ap_snapshot(self, deadline):
        token, state, peers = self.radio.snapshot(deadline)
        self.check_witnesses(peers)
        return token, state

    def check_witnesses(self, peers):
        baseline = peers if self.witnesses is None else self.witnesses
        stage.require(peers.items() <= baseline.items(), "Unknown CPE peer in AP read-back")
        rows = self.session.json("GET", "/api/cpes").get("cpes")
        stage.require(isinstance(rows, list), "Manager dev CPE inventory unavailable")
        children = {}
        for row in rows:
            ip, mac = row["ip"], radio_mac(row.get("mac"))
            if row["ap_ip"] != self.ap.ip:
                stage.require(ip not in baseline and mac not in baseline.values(), "CPE peer reparented")
                continue
            stage.require(ip in baseline and mac == baseline[ip] and ip not in children,
                          "Unknown CPE peer in Manager dev inventory")
            children[ip] = row.get("auth_status")
        if self.witnesses is None:
            stage.require(peers.keys() == children.keys(), "Unknown CPE peer in AP read-back")
        if (peers.keys() != baseline.keys() or children.keys() != baseline.keys()
                or any(status != "ok" for status in children.values())):
            raise stage.ReadUnavailable("Baseline CPE witness unavailable")
        for ip in baseline:
            try:
                polled = self.session.json("POST", f"/api/configs/{ip}/poll")
            except stage.manager_login.ClientError:
                raise stage.ReadUnavailable("CPE management read unavailable") from None
            if not isinstance(polled, dict) or polled.get("success") is not True or not polled.get("config_hash"):
                raise stage.ReadUnavailable("CPE management read unavailable")
        self.witnesses = baseline

    def expected_config(self, device, original, snapshot_id, *, deadline):
        stage.require(device == self.ap, "Config plan is outside the AP scope")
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
        return configured

    def supports_firmware_plan(self):
        return False

    def prepare_restore(self, snapshot_id, changes, *, deadline):
        stage.require(len(changes) == 1 and changes[0].target == self.ap
                      and changes[0].operation == "config restore",
                      "Restore plan is outside the AP config scope")
        config_restore = changes[0]
        original = config_restore.after
        config_write = stage.Change(self.ap, "config write", original, config_restore.before)
        stage.admit(self.session, self, self.ap)
        token, state = self.ap_snapshot(deadline)
        stage.admit(self.session, self)
        stage.require(state == original and self.config_request(config_restore, token, deadline, dry_run=True),
                      "Starting config dry run refused")
        self.next_changes = [config_write, config_restore]
        self.snapshot_id = snapshot_id
        return True

    def config_request(self, change, token, deadline, *, dry_run):
        require_owner_reservation(self.ap_access_file, self.radio, self.owner_reservation)
        path = "/cgi.lua/config" + ("?dry_run=true" if dry_run else "")
        result, _ = self.radio.request("POST", path, deadline, token=token,
                                       body=self.configs[change.after.config_hash])
        stage.require(type(result.get("success")) is bool and "error" not in result,
                      "AP config response is unconfirmed")
        return result["success"]

    def check_change(self, change, deadline):
        if change.operation.startswith("firmware"):
            raise stage.FirmwarePlanUnavailable(stage.FIRMWARE_GAP)
        stage.require(self.next_changes and self.next_changes[0] == change and self.settled,
                      "Change is outside the prepared restore plan")
        stage.admit(self.session, self, self.ap)
        token, state = self.ap_snapshot(deadline)
        stage.require(state == change.before, "AP state differs from the prepared change")
        stage.admit(self.session, self)
        return token

    def dry_run(self, change, *, deadline):
        self.validated = None
        token = self.check_change(change, deadline)
        if not self.config_request(change, token, deadline, dry_run=True):
            return ()
        self.validated = change
        return (self.ap,)

    def write(self, change, *, deadline):
        validated, self.validated = self.validated, None
        stage.require(validated == change, "Exact change has no passing dry run")
        self.check_change(change, deadline)
        if not self.pending:
            stage.require(acceptance_lock.exchange(*self.fds, "reserve", self.recovery_plan()),
                          "Lock holder did not retain the restore plan")
            self.pending = True
        stage.require(self.record(self.ap, change.operation, "dispatch"), "Bench audit failed")
        token = self.check_change(change, deadline)
        self.settled = False
        applied = self.config_request(change, token, deadline, dry_run=False)
        self.lock()
        self.next_changes.pop(0)
        self.settled = True
        return stage.WriteResult.APPLIED if applied else stage.WriteResult.FAILED

    def recovery_plan(self):
        def summary(state):
            return [state.config_hash, state.active_bank, list(state.banks)]
        return {
            "owner_reservation": self.owner_reservation,
            "ap": self.ap.ip,
            "ap_serial": self.radio.serial,
            "cpe_witnesses": self.witnesses,
            "snapshot": self.snapshot_id,
            "changes": [[step.operation, summary(step.before), summary(step.after)] for step in self.next_changes],
        }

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
            self.next_changes.clear()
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
    return DevBench(radio, int(value("SIXTYOPS_BENCH_LOCK_READ_FD")),
                    int(value("SIXTYOPS_BENCH_LOCK_WRITE_FD")),
                    owner_reservation=os.environ.get("SIXTYOPS_BENCH_OWNER_RESERVATION", ""),
                    ap_access_file=value("SIXTYOPS_BENCH_AP_ACCESS_FILE"))
