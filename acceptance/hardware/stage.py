"""Run the dev hardware acceptance case through the bench interfaces."""

from dataclasses import dataclass
from enum import Enum
from ipaddress import IPv4Address
from itertools import pairwise
import os

from scripts.bench import manager_login
from scripts.bench.trusted_api.client import Session

DEV_ORIGIN = "https://sixtyops-dev.infra.treehouse.mn"
LOCK_PATH = "/var/lock/sixtyops-dev-hardware.lock"


class Refused(RuntimeError):
    """The stage stopped at a named check."""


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


@dataclass(frozen=True)
class State:
    serial: str
    config_hash: str
    active_bank: int
    banks: tuple[str, str]
    peers: frozenset[str]


@dataclass(frozen=True)
class Change:
    target: Device
    operation: str
    before: State
    after: State


def connect():
    require(os.environ.get("SIXTYOPS_TEST_URL", "").rstrip("/") == DEV_ORIGIN,
            "Manager dev origin required")
    require(manager_login.main("firmware-stop") == 0, "Manager dev bench login refused")
    session = Session(DEV_ORIGIN, os.environ["SIXTYOPS_TEST_CA_FILE"])
    session.login(os.environ["SIXTYOPS_TEST_USER"], os.environ["SIXTYOPS_TEST_PASS"], "admin")
    return session


def inventory(session):
    devices = {}
    for role, collection in (("ap", "aps"), ("cpe", "cpes"), ("switch", "switches")):
        rows = session.json("GET", f"/api/{collection}").get(collection)
        require(isinstance(rows, list), "Manager dev inventory unavailable")
        for row in rows:
            ip = row.get("ip")
            require(isinstance(ip, str) and ip == str(IPv4Address(ip)), "Invalid inventory address")
            require(ip not in devices, "Manager dev inventory has duplicate addresses")
            enabled = row.get("auth_status") == "ok" if role == "cpe" else row.get("enabled") in (1, True)
            device = Device(ip, role, row["ap_ip"] if role == "cpe" else None)
            devices[ip] = device if enabled else None
    return devices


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
        require(inventory(session).get(device.ip) == device, "Device left Manager dev inventory")
        require(bench.approved(device) is True, "Device is outside the approved lab scope")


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


def observe(session, bench, device):
    admit(session, bench, device)
    state = bench.read(device)
    require(
        isinstance(state, State) and state.serial and state.config_hash
        and type(state.active_bank) is int and state.active_bank in (1, 2)
        and len(state.banks) == 2 and all(state.banks) and isinstance(state.peers, frozenset),
        "Device read-back is incomplete",
    )
    devices = inventory(session)
    require(devices.get(device.ip) == device, "Device left Manager dev inventory during read-back")
    for ip in state.peers:
        peer = devices.get(ip)
        require(
            peer == Device(ip, "cpe", device.ip) and bench.approved(peer) is True,
            "Connected device is outside the approved Manager dev inventory",
        )
    return state


def write(session, bench, change):
    device = change.target
    operation = change.operation
    require(observe(session, bench, device) == change.before, "Device state changed before dry run")
    bench.record(device, operation, "dry run started")
    require(bench.dry_run(change) == (device,), "Dry run refused or includes other devices")
    bench.record(device, operation, "dry run passed")
    require(observe(session, bench, device) == change.before, "Device state changed after dry run")
    bench.record(device, operation, "write intent")
    try:
        result = bench.write(change)
    except Exception:
        result = None
    try:
        outcome = result.value if isinstance(result, WriteResult) else "write unconfirmed"
        bench.record(device, operation, outcome)
        bench.record(device, operation, "read-back started")
    finally:
        first = observe(session, bench, device)
        second = observe(session, bench, device)
    require(first == second == change.after, "Device read-back differs from the plan")
    bench.record(device, operation, "read-back passed")
    require(isinstance(result, WriteResult), "Write completion is unknown")
    return result is WriteResult.APPLIED


def exercise(session, bench, device):
    original = observe(session, bench, device)
    snapshot_id = backup(session, device, original)
    configured, upgraded, rollback_states = bench.expected_states(device, original, snapshot_id)
    require(rollback_states, "Firmware restore plan unavailable")
    rolled_back = rollback_states[-1]
    require(
        configured.config_hash != original.config_hash
        and configured.banks == original.banks and configured.active_bank == original.active_bank
        and upgraded.active_bank == 3 - original.active_bank
        and upgraded.banks[original.active_bank - 1] == original.banks[original.active_bank - 1]
        and upgraded.banks[upgraded.active_bank - 1] not in original.banks
        and rolled_back.banks == original.banks and rolled_back.active_bank == original.active_bank
        and all(state.serial == original.serial and state.peers == original.peers and state.config_hash
                for state in (configured, upgraded, *rollback_states)),
        "Config or firmware plan cannot preserve starting state",
    )
    config_restore = Change(device, "config restore", configured, original)
    firmware_restore = tuple(
        Change(device, "firmware restore", before, after)
        for before, after in pairwise((upgraded, *rollback_states))
    )
    if rolled_back != original:
        firmware_restore += (Change(device, "config restore after firmware", rolled_back, original),)
    require(bench.prepare_restore(snapshot_id, (config_restore, *firmware_restore)) is True,
            "Restore plan unavailable")
    bench.record(device, "backup", "ready")
    phases = (
        (Change(device, "config write", original, configured), (config_restore,)),
        (Change(device, "firmware write", original, upgraded), firmware_restore),
    )
    for change, restores in phases:
        try:
            applied = write(session, bench, change)
            for restore in restores:
                require(write(session, bench, restore), "Restore reported failure")
            require(applied, "Write reported failure and starting state is restored")
        except Exception:
            bench.record(device, change.operation, "stopped - check recovery record")
            raise
    bench.record(device, "restore", "starting state verified")


def run(bench):
    require(bench.has_lock(LOCK_PATH) is True, "Dev hardware lock unavailable")
    require(bench.ready() is True, "Bench dry-run or restore capability unavailable")
    session = connect()
    admit(session, bench)
    selected = [device for device in inventory(session).values()
                if device and device.role == "ap" and bench.approved(device) is True]
    require(selected, "No approved Tachyon AP in Manager dev inventory")
    for device in selected:
        exercise(session, bench, device)
