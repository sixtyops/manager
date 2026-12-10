"""Run the dev hardware acceptance case through the bench interfaces."""

from contextlib import contextmanager
from dataclasses import dataclass
from enum import Enum
from ipaddress import IPv4Address
from itertools import pairwise
from math import inf
import os
import re
from time import monotonic, sleep

from scripts.bench import manager_login

from .deadline import DeadlineExceeded, bounded

DEV_ORIGIN = "https://sixtyops-dev.infra.treehouse.mn"
LOCK_PATH = "/var/lock/sixtyops-dev-hardware.lock"
CHECK_SECONDS = 30
READ_SECONDS = 10
READ_BACK_SECONDS = 60
READ_POLL_SECONDS = 0.25
WRITE_SECONDS = 600
RECOVERY_SECONDS = 1800


class Refused(RuntimeError):
    """The stage stopped at a named check."""


class FirmwarePlanUnavailable(Refused):
    pass


FIRMWARE_GAP = "The Python firmware API lacks an AP-only dry run and a verified two-bank restore plan"


class WriteResult(Enum):
    APPLIED = "confirmed success"
    FAILED = "confirmed failure"


def require(condition, message):
    if not condition:
        raise Refused(message)


@dataclass(frozen=True)
class Device:
    ip: str
    role: str
    parent: str | None = None
    mac: str | None = None
    enabled: bool = True


@dataclass(frozen=True)
class State:
    serial: str
    config_hash: str
    active_bank: int
    banks: tuple[str, str]
    peers: frozenset[tuple[str, str]]


@dataclass(frozen=True)
class Change:
    target: Device
    operation: str
    before: State
    after: State


@contextmanager
def connect():
    require(os.environ.get("SIXTYOPS_TEST_URL", "").rstrip("/") == DEV_ORIGIN,
            "Manager dev origin required")
    session = None
    try:
        try:
            with bounded(CHECK_SECONDS):
                session = manager_login.checked_session("firmware-stop")
                username = os.environ["SIXTYOPS_TEST_USER"]
                manager_login.login(session, username, os.environ["SIXTYOPS_TEST_PASS"])
                require(session.json("GET", "/api/users/me") == {"username": username, "role": "admin"},
                        "Manager dev bench admin identity required")
        except Exception:
            raise Refused("Manager dev bench login refused") from None
        yield session
    finally:
        if session is not None and session.cookie:
            try:
                with bounded(CHECK_SECONDS):
                    session.logout()
            except Exception:
                raise Refused("Manager dev session revocation unconfirmed") from None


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


def inventory_rows(session, role, collection):
    rows = session.json("GET", f"/api/{collection}").get(collection)
    require(isinstance(rows, list), "Manager dev inventory unavailable")
    for row in rows:
        ip = row.get("ip")
        require(isinstance(ip, str) and ip == str(IPv4Address(ip)), "Invalid inventory address")
        if role == "cpe":
            yield Device(ip, role, row["ap_ip"], radio_mac(row.get("mac")), row.get("auth_status") == "ok")
        else:
            yield Device(ip, role, enabled=row.get("enabled") in (1, True))


def inventory(session):
    devices = {}
    for role, collection in (("switch", "switches"), ("ap", "aps"), ("cpe", "cpes")):
        for device in inventory_rows(session, role, collection):
            require(device.ip not in devices, "Manager dev inventory has duplicate addresses")
            devices[device.ip] = device
    return devices


def witnesses_available(devices, ap, expected):
    children = {}
    for device in devices:
        if device.role != "cpe":
            continue
        if device.parent != ap.ip:
            require(device.ip not in expected and device.mac not in expected.values(), "CPE peer reparented")
            continue
        require(device.ip in expected and device.mac == expected[device.ip] and device.ip not in children,
                "Unknown CPE peer in Manager dev inventory")
        children[device.ip] = device.enabled
    return children.keys() == expected.keys() and all(children.values())


def admit(session, bench, device=None):
    require(bench.has_lock(LOCK_PATH) is True, "Dev hardware lock unavailable")
    require(session.json("GET", "/api/active-jobs") == {"jobs": []}, "Firmware jobs are active or unknown")
    settings = session.json("GET", "/api/settings").get("settings")
    require(
        isinstance(settings, dict)
        and all(settings.get(key) is False or settings.get(key) == "false"
                for key in ("schedule_enabled", "autoupdate_enabled", "config_auto_enforce")),
        "Automatic changes are enabled or their settings are unknown",
    )
    require(bench.idle() is True, "Dev hardware writers are active or unknown")
    if device is not None:
        admit_device(session, bench, device)


def admit_device(session, bench, device):
    require(inventory(session).get(device.ip) == device, "Device left Manager dev inventory")
    require(bench.approved(device) is True, "Device is outside the approved lab scope")


def admit_scope(session, bench, device, peers):
    devices = inventory(session)
    require(devices.get(device.ip) == device, "Device left Manager dev inventory")
    require(witnesses_available(devices.values(), device, dict(peers))
            and all(bench.approved(devices[ip]) is True for ip, _ in peers),
            "Connected device is outside the approved Manager dev inventory")
    require(bench.has_lock(LOCK_PATH) is True, "Dev hardware lock unavailable")


def backup(session, device, state):
    path = f"/api/configs/{device.ip}"
    polled = session.json("POST", path + "/poll")
    require(polled.get("success") is True and polled.get("config_hash") == state.config_hash,
            "Starting config changed during backup")
    history = session.json("GET", path + "?limit=1").get("history")
    require(isinstance(history, list) and len(history) == 1, "Starting config backup unavailable")
    snapshot = history[0]
    require(snapshot.get("ip") == device.ip and snapshot.get("config_hash") == state.config_hash
            and type(snapshot.get("id")) is int and snapshot["id"] > 0,
            "Starting config backup does not match the device")
    return snapshot["id"]


class ReadUnavailable(Refused):
    pass


def observe(session, bench, device, *, limit=inf):
    try:
        with bounded(CHECK_SECONDS, limit=limit):
            admit(session, bench)
    except (manager_login.ClientError, OSError):
        raise Refused("Dev hardware ownership or writer state is unknown") from None
    with bounded(CHECK_SECONDS, limit=limit):
        admit_device(session, bench, device)
    try:
        with bounded(READ_SECONDS, limit=limit) as deadline:
            state = bench.read(device, deadline=deadline)
    except OSError:
        raise ReadUnavailable("Device read-back unavailable") from None
    require(
        isinstance(state, State) and state.serial and state.config_hash
        and type(state.active_bank) is int and state.active_bank in (1, 2)
        and len(state.banks) == 2 and all(state.banks) and isinstance(state.peers, frozenset),
        "Device read-back is incomplete",
    )
    with bounded(CHECK_SECONDS, limit=limit):
        admit_scope(session, bench, device, state.peers)
    return state


def read_back(session, bench, change, allowed, *, deadline):
    previous = None
    while monotonic() < deadline:
        try:
            state = observe(session, bench, change.target, limit=deadline)
        except (ReadUnavailable, manager_login.ClientError, DeadlineExceeded):
            state = None
        if state is not None:
            require(state.serial == change.before.serial and state.peers == change.before.peers,
                    "Device identity or scope changed during read-back")
            if state == previous and state in allowed:
                return state
        previous = state
        sleep(max(0, min(READ_POLL_SECONDS, deadline - monotonic())))
    return None


def record(bench, change, status):
    require(bench.record(change.target, change.operation, status) is True, "Bench audit failed")


def write(session, bench, change, *, limit=inf):
    device = change.target
    require(observe(session, bench, device, limit=limit) == change.before,
            "Device state changed before dry run")
    with bounded(CHECK_SECONDS, limit=limit) as deadline:
        record(bench, change, "dry run started")
        require(bench.dry_run(change, deadline=deadline) == (device,),
                "Dry run refused or includes other devices")
        record(bench, change, "dry run passed")
    require(observe(session, bench, device, limit=limit) == change.before,
            "Device state changed after dry run")
    with bounded(CHECK_SECONDS, limit=limit):
        record(bench, change, "write intent")
        require(bench.has_lock(LOCK_PATH) is True, "Dev hardware lock unavailable")
    try:
        with bounded(WRITE_SECONDS, limit=limit) as deadline:
            result = bench.write(change, deadline=deadline)
    except DeadlineExceeded:
        raise Refused("Write deadline expired. Check the recovery record.") from None
    except Exception:
        raise Refused("Write completion is unknown. Check the recovery record.") from None
    require(isinstance(result, WriteResult), "Write completion is unknown. Check the recovery record.")
    with bounded(CHECK_SECONDS, limit=limit):
        record(bench, change, result.value)
        record(bench, change, "read-back started")
    read_deadline = min(monotonic() + READ_BACK_SECONDS, limit)
    verified = read_back(session, bench, change, (change.after,), deadline=read_deadline)
    with bounded(CHECK_SECONDS, limit=limit):
        record(bench, change, "read-back passed" if verified else "read-back expired")
    require(verified is not None or not change.before.peers,
            "AP and CPE read-back expired. Check the recovery record.")
    return result is WriteResult.APPLIED, verified


def restore(session, bench, change, restores, state):
    deadline = monotonic() + RECOVERY_SECONDS
    if state is None:
        allowed = (change.before, *(step.before for step in restores))
        state = read_back(session, bench, change, allowed, deadline=deadline)
        require(state is not None, "No verified state in the saved restore plan")
    restored = True
    if state != change.before:
        start = next(i for i, step in enumerate(restores) if step.before == state)
        for step in restores[start:]:
            applied, verified = write(session, bench, step, limit=deadline)
            restored = restored and applied
            if verified is None:
                verified = read_back(session, bench, step, (step.after,), deadline=deadline)
                require(verified is not None, "Restore read-back expired. Check the recovery record.")
                with bounded(CHECK_SECONDS, limit=deadline):
                    record(bench, step, "read-back passed")
    with bounded(CHECK_SECONDS, limit=deadline):
        admit(session, bench)
        require(bench.approved(change.target) is True, "Device is outside the approved lab scope")
        admit_scope(session, bench, change.target, change.before.peers)
        record(bench, change, "starting state verified")
    require(restored, "Restore reported failure and starting state is verified")


def config_plan(bench, device, original, snapshot_id, *, deadline):
    configured = bench.expected_config(device, original, snapshot_id, deadline=deadline)
    require(configured.config_hash and configured.config_hash != original.config_hash
            and configured.serial == original.serial and configured.peers == original.peers
            and configured.banks == original.banks and configured.active_bank == original.active_bank,
            "Config plan cannot preserve starting state")
    return (Change(device, "config write", original, configured),
            (Change(device, "config restore", configured, original),))


def firmware_plan(bench, device, original, snapshot_id, *, deadline):
    if bench.supports_firmware_plan() is not True:
        raise FirmwarePlanUnavailable(FIRMWARE_GAP)
    upgraded, rollback_states = bench.expected_firmware(device, original, snapshot_id, deadline=deadline)
    require(rollback_states, "Firmware restore plan unavailable")
    rolled_back = rollback_states[-1]
    require(
        upgraded.active_bank == 3 - original.active_bank
        and upgraded.banks[original.active_bank - 1] == original.banks[original.active_bank - 1]
        and upgraded.banks[upgraded.active_bank - 1] not in original.banks
        and rolled_back.banks == original.banks and rolled_back.active_bank == original.active_bank
        and all(state.serial == original.serial and state.peers == original.peers and state.config_hash
                for state in (upgraded, *rollback_states)),
        "Firmware plan cannot preserve starting state",
    )
    restores = tuple(
        Change(device, "firmware restore", before, after)
        for before, after in pairwise((upgraded, *rollback_states))
    )
    if rolled_back != original:
        restores += (Change(device, "config restore after firmware", rolled_back, original),)
    return Change(device, "firmware write", original, upgraded), restores


def exercise(session, bench, device, plans):
    original = observe(session, bench, device)
    with bounded(CHECK_SECONDS):
        snapshot_id = backup(session, device, original)
    for plan in plans:
        with bounded(CHECK_SECONDS) as deadline:
            change, restores = plan(bench, device, original, snapshot_id, deadline=deadline)
            require(bench.prepare_restore(snapshot_id, restores, deadline=deadline) is True,
                    "Restore plan unavailable")
            require(bench.record(device, "backup", "ready") is True, "Bench audit failed")
        applied, verified = write(session, bench, change)
        restore(session, bench, change, restores, verified)
        require(verified is not None, "Change read-back expired and starting state is restored")
        require(applied, "Write reported failure and starting state is restored")


def run(bench, *, connection=None, plans=(config_plan, firmware_plan)):
    with bounded(CHECK_SECONDS):
        require(bench.has_lock(LOCK_PATH) is True, "Dev hardware lock unavailable")
        require(bench.ready() is True, "Bench dry-run or restore capability unavailable")
    with (connection or connect)() as session:
        with bounded(CHECK_SECONDS):
            admit(session, bench)
            selected = [device for device in inventory(session).values()
                        if device.enabled and device.role == "ap" and bench.approved(device) is True]
            require(selected, "No approved Tachyon AP in Manager dev inventory")
        for device in selected:
            exercise(session, bench, device, plans)
