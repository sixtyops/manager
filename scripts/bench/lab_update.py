"""Update only the configured lab AP through Manager dev."""
from __future__ import annotations

import argparse
import asyncio
import ipaddress
import logging
import os
import re
import secrets
import select
import sys
import time
from pathlib import Path
from urllib.parse import urlencode

from trusted_api.client import ClientError, Session, _json

# Leave time within the four-hour holder for read-backs and local-poll.
MAX_WAIT = 4 * 60 * 60 - 30 * 60
POLL_SECONDS = 15
job_may_be_active = False


class JobStillRunning(ClientError):
    """A submitted job did not reach a terminal state before the wait deadline."""


class SubmissionStateUnknown(ClientError):
    """A write may have reached Manager but has no clear response."""


class LockSessionLost(ClientError):
    """The remote hardware lock holder did not confirm the challenge."""


def require_lock_session(read_fd: int, write_fd: int, timeout: float = 10) -> None:
    challenge = secrets.token_hex(16).encode("ascii") + b"\n"
    deadline = time.monotonic() + timeout
    message = "lab-update: FAIL: SSH lock session unavailable"
    try:
        if os.write(write_fd, challenge) != len(challenge):
            raise LockSessionLost(message)
        response = b""
        while len(response) < len(challenge):
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([read_fd], [], [], remaining)[0]:
                raise LockSessionLost(message)
            data = os.read(read_fd, len(challenge) - len(response))
            response += data
            if not data or not challenge.startswith(response):
                raise LockSessionLost(message)
    except (OSError, ValueError) as exc:
        raise LockSessionLost(message) from exc


def parse_approved_cpe_ips(value: str) -> list[str]:
    if not isinstance(value, str) or not value.strip():
        raise ClientError("approved lab CPE list is missing")
    parts = [item.strip() for item in value.split(",")]
    try:
        ips = [str(ipaddress.IPv4Address(item)) for item in parts]
    except ipaddress.AddressValueError as exc:
        raise ClientError("approved lab CPE list is invalid") from exc
    if any(not item for item in parts) or len(set(ips)) != len(ips):
        raise ClientError("approved lab CPE list is invalid")
    return ips


def _valid_bank(value: object) -> bool:
    return type(value) is int and value in (1, 2)


def select_targets(ap_ip: str, cpe_ips: list[str], target: str) -> list[str]:
    if target not in ("ap", "cpe", "both"):
        raise ClientError("invalid target")
    if not 1 <= len(cpe_ips) <= 2:
        raise ClientError("lab AP must report one or two connected CPEs")
    if len(set(cpe_ips)) != len(cpe_ips) or ap_ip in cpe_ips:
        raise ClientError("lab AP CPE list is invalid")
    if target == "ap":
        return [ap_ip]
    if target == "cpe":
        return list(cpe_ips)
    return [ap_ip, *cpe_ips]


def inventory_matches(session, ip: str, ap_ip: str, cpe_ips: list[str]) -> bool:
    if ip == ap_ip:
        records = session.json("GET", "/api/aps").get("aps")
        matches = [row for row in records if isinstance(row, dict) and row.get("ip") == ip] if isinstance(records, list) else []
        return len(matches) == 1 and matches[0].get("role") == "ap"
    if ip not in cpe_ips:
        return False
    aps = session.json("GET", "/api/aps").get("aps")
    switches = session.json("GET", "/api/switches").get("switches")
    if not isinstance(aps, list) or not isinstance(switches, list):
        return False
    if any(isinstance(row, dict) and row.get("ip") == ip for row in aps):
        return False
    if any(isinstance(row, dict) and row.get("ip") == ip for row in switches):
        return False
    records = session.json("GET", "/api/cpes").get("cpes")
    matches = [row for row in records if isinstance(row, dict) and row.get("ip") == ip] if isinstance(records, list) else []
    return (len(matches) == 1 and matches[0].get("ap_ip") == ap_ip
            and matches[0].get("role", "cpe") == "cpe")


def lab_cpe_inventory_matches(session, ap_ip: str, cpe_ips: list[str]) -> bool:
    records = session.json("GET", "/api/cpes").get("cpes")
    if not isinstance(records, list):
        return False
    managed = [row.get("ip") for row in records
               if isinstance(row, dict) and row.get("ap_ip") == ap_ip]
    return (all(isinstance(ip, str) for ip in managed)
            and len(managed) == len(set(managed))
            and set(managed) == set(cpe_ips))


def no_active_jobs(session) -> bool:
    try:
        result = session.json("GET", "/api/active-jobs")
    except Exception:
        print("lab-update: FAIL: active jobs check failed")
        return False
    jobs = result.get("jobs") if isinstance(result, dict) else None
    if not isinstance(jobs, list) or any(
            not isinstance(job, dict) or job.get("status") != "running"
            or not isinstance(job.get("job_id"), str) for job in jobs):
        print("lab-update: FAIL: active jobs check failed")
        return False
    if jobs:
        print("lab-update: FAIL: Manager has active update jobs")
        return False
    return True


def acceptance_firmware(session, *, ip, serial, filename, digest, bank_version,
                        deadline, require_lock, dry_run):
    if time.monotonic() >= deadline:
        raise ClientError("Firmware plan deadline expired")
    require_lock()
    fields = {"ip": ip, "firmware_file": filename, "bank_mode": "one",
              "bench_serial": serial, "bench_firmware_sha256": digest}
    operation = "bench-preview" if dry_run else "bench-write"
    submitted = _json(session.send(
        "POST", f"/api/update-device/{operation}", body=urlencode(fields),
        headers={"Content-Type": "application/x-www-form-urlencoded"},
    ))
    if dry_run:
        if submitted != {"targets": [ip], "bank_mode": "one", "version": bank_version}:
            raise ClientError("Firmware dry run differs from the AP plan")
        return True

    job = submitted.get("job_id")
    if (type(submitted.get("device_count")) is not int or submitted["device_count"] != 1
            or not isinstance(job, str) or not re.fullmatch(r"[0-9a-f]{8}", job)):
        raise SubmissionStateUnknown("Firmware submission is unconfirmed")
    while time.monotonic() < deadline:
        require_lock()
        try:
            state = session.json("GET", f"/api/job/{job}")
        except ClientError:
            state = {}
        if state.get("status") == "completed":
            devices = state.get("devices")
            if (state.get("job_id") != job or state.get("bank_mode") != "one"
                    or state.get("ap_cpe_map") != {ip: []} or not isinstance(devices, dict)
                    or set(devices) != {ip} or devices[ip].get("role") != "ap"
                    or not state.get("completed_at") or type(state.get("cancelled")) is not bool
                    or devices[ip].get("status") not in
                    ("success", "failed", "skipped", "cancelled", "deferred")):
                raise SubmissionStateUnknown("Firmware job scope or settlement is unconfirmed")
            require_lock()
            return devices[ip]["status"] == "success" and not state["cancelled"]
        time.sleep(min(1, max(0, deadline - time.monotonic())))
    raise JobStillRunning("Firmware job settlement is unconfirmed")


def update_one(*, session, ip: str, ap_ip: str, cpe_ips: list[str],
               firmware_file: str, bank_mode: str, username: str, password: str,
               pre_snapshots: dict, approved_cpe_ips: list[str], deadline: float,
               require_lock, sleep=time.sleep, clock=time.monotonic) -> tuple[set[str], dict] | None:
    if (not re.fullmatch(r"[^/\\]+\.bin", firmware_file)
            or firmware_file in (".", "..")):
        raise ClientError("firmware file must be a .bin filename without a path")
    if bank_mode != "one":
        raise ClientError("only one bank is allowed")
    require_lock()
    if not no_active_jobs(session):
        return None
    if (not lab_cpe_inventory_matches(session, ap_ip, cpe_ips)
            or not inventory_matches(session, ap_ip, ap_ip, cpe_ips)
            or not inventory_matches(session, ip, ap_ip, cpe_ips)):
        print("lab-update: FAIL: inventory mismatch")
        return None
    if clock() >= deadline:
        print("lab-update: FAIL: update deadline reached before submission")
        return None
    require_lock()
    global job_may_be_active
    job_may_be_active = True
    try:
        response = session.send(
            "POST", "/api/update-device",
            body=urlencode({"ip": ip, "firmware_file": firmware_file,
                            "bank_mode": "one"}),
            headers={"Content-Type": "application/x-www-form-urlencoded"},
        )
    except Exception as exc:
        job_may_be_active = False
        if isinstance(exc, ClientError) and str(exc) == "unexpected HTTP status":
            print("lab-update: FAIL: update request rejected")
            return None
        raise SubmissionStateUnknown(
            "lab-update: FAIL: submission state unknown; check Manager dev jobs before the next run"
        ) from exc
    try:
        result = _json(response)
    except Exception as exc:
        raise SubmissionStateUnknown(
            "lab-update: FAIL: submission state unknown; check Manager dev jobs before the next run"
        ) from exc
    if not isinstance(result, dict):
        raise SubmissionStateUnknown(
            "lab-update: FAIL: submission state unknown; check Manager dev jobs before the next run"
        )
    job_id = result.get("job_id")
    if not isinstance(job_id, str) or not re.fullmatch(r"[0-9a-f]{8}", job_id):
        raise SubmissionStateUnknown(
            "lab-update: FAIL: submission state unknown; check Manager dev jobs before the next run"
        )
    if type(result.get("device_count")) is not int or result["device_count"] != 1:
        raise SubmissionStateUnknown(
            "lab-update: FAIL: submission state unknown; check Manager dev jobs before the next run"
        )
    while clock() < deadline:
        try:
            state = session.json("GET", f"/api/job/{job_id}")
            raw_status = state.get("status") if isinstance(state, dict) else None
        except Exception:
            raw_status = None
        status = raw_status if raw_status in ("pending", "running", "completed") else "unavailable"
        print(f"lab-update: job={job_id} status={status}")
        if raw_status == "completed":
            job_may_be_active = False
            if state.get("cancelled") is True:
                print("lab-update: FAIL: device status=cancelled")
                return None
            devices = state.get("devices")
            ap_cpe_map = state.get("ap_cpe_map")
            mapped_cpes = ap_cpe_map.get(ap_ip, []) if isinstance(ap_cpe_map, dict) else None
            if (not isinstance(mapped_cpes, list)
                    or any(not isinstance(value, str) for value in mapped_cpes)
                    or len(set(mapped_cpes)) != len(mapped_cpes)
                    or not set(mapped_cpes).issubset(cpe_ips)
                    or not set(mapped_cpes).issubset(approved_cpe_ips)):
                print("lab-update: FAIL: device status=unknown")
                return None
            if not isinstance(devices, dict) or ip not in devices:
                print("lab-update: FAIL: device status=unknown")
                return None
            job_cpes = {device_ip for device_ip, device_state in devices.items()
                        if isinstance(device_state, dict) and device_state.get("role") == "cpe"}
            if job_cpes != set(mapped_cpes):
                print("lab-update: FAIL: device status=unknown")
                return None
            target_state = devices[ip]
            target_status = target_state.get("status") if isinstance(target_state, dict) else None
            if target_status != "success":
                safe_status = target_status if target_status in ("pending", "running", "failed", "skipped", "cancelled", "deferred") else "unknown"
                print(f"lab-update: FAIL: device status={safe_status}")
                return None
            successful_cpes = set()
            expected = {}
            for device_ip, device_state in devices.items():
                if not isinstance(device_state, dict):
                    print("lab-update: FAIL: device status=unknown")
                    return None
                if device_ip != ip and device_state.get("status") != "success":
                    continue
                version = device_state.get("new_version")
                active_bank = device_state.get("active_bank")
                if active_bank is None:
                    previous = pre_snapshots.get(device_ip, {}).get("active_bank")
                    active_bank = 3 - previous if _valid_bank(previous) else None
                if not isinstance(version, str) or not version or not _valid_bank(active_bank):
                    print("lab-update: FAIL: device status=unknown")
                    return None
                expected[device_ip] = {"firmware_version": version, "active_bank": active_bank}
                if device_ip != ip:
                    successful_cpes.add(device_ip)
            for other_ip, other_state in devices.items():
                if other_ip == ip:
                    continue
                other_status = other_state.get("status") if isinstance(other_state, dict) else None
                safe_status = other_status if other_status in ("success", "skipped", "failed", "pending", "running", "cancelled", "deferred") else "unknown"
                if (other_ip not in cpe_ips or other_ip not in approved_cpe_ips
                        or other_status not in ("success", "skipped")):
                    print(f"lab-update: FAIL: device status={safe_status}")
                    return None
                if other_status == "success":
                    successful_cpes.add(other_ip)
            return successful_cpes, expected
        try:
            sleep(min(POLL_SECONDS, max(0, deadline - clock())))
        except Exception:
            continue
    raise JobStillRunning("lab-update: FAIL: job still running; closing the SSH lock session")


def run(*, session, ap_ip: str, cpe_ips: list[str], target: str,
        firmware_file: str, bank_mode: str, username: str, password: str,
        approved_cpe_ips: list[str], require_lock,
        readback=None, pre_read=None, deadline: float | None = None,
        sleep=time.sleep, clock=time.monotonic) -> bool:
    global job_may_be_active
    job_may_be_active = False
    deadline = deadline if deadline is not None else clock() + MAX_WAIT
    targets = select_targets(ap_ip, cpe_ips, target)
    if set(cpe_ips) != set(approved_cpe_ips) or len(cpe_ips) != len(approved_cpe_ips):
        print("lab-update: FAIL: lab CPE approval does not match connected clients")
        return False
    if (not re.fullmatch(r"[^/\\]+\.bin", firmware_file)
            or firmware_file in (".", "..")):
        raise ClientError("firmware file must be a .bin filename without a path")
    if bank_mode != "one":
        print("lab-update: FAIL: only one bank is allowed")
        return False
    if (not lab_cpe_inventory_matches(session, ap_ip, cpe_ips)
            or not inventory_matches(session, ap_ip, ap_ip, cpe_ips)
            or any(not inventory_matches(session, ip, ap_ip, cpe_ips) for ip in targets)):
        print("lab-update: FAIL: inventory mismatch")
        return False
    readback = readback or readback_twice
    pre_read = pre_read or read_device_snapshot
    pre_snapshots = {}
    for device_ip in [ap_ip, *cpe_ips]:
        require_lock()
        try:
            snapshot = pre_read(session=session, ip=device_ip, ap_ip=ap_ip,
                                cpe_ips=cpe_ips, username=username, password=password)
            if not isinstance(snapshot, dict) or not _valid_bank(snapshot.get("active_bank")):
                raise ClientError("pre-update read is incomplete")
            pre_snapshots[device_ip] = snapshot
        except Exception:
            print("lab-update: FAIL: pre-update read failed")
            return False

    updated_cpes = set()
    if target == "both":
        result = update_one(session=session, ip=ap_ip, ap_ip=ap_ip,
                            cpe_ips=cpe_ips, firmware_file=firmware_file,
                            bank_mode=bank_mode, username=username, password=password,
                            pre_snapshots=pre_snapshots, approved_cpe_ips=approved_cpe_ips,
                            deadline=deadline, require_lock=require_lock, sleep=sleep, clock=clock)
        if result is None:
            return False
        completed_cpes, expected = result
        for device_ip in [ap_ip, *sorted(completed_cpes)]:
            require_lock()
            if not readback(session=session, ip=device_ip, ap_ip=ap_ip,
                            cpe_ips=cpe_ips, username=username, password=password,
                            expected=expected[device_ip]):
                print("lab-update: FAIL: read-back failed")
                return False
        updated_cpes.update(completed_cpes)
        targets = [ip for ip in targets[1:] if ip not in updated_cpes]
    for ip in targets:
        result = update_one(session=session, ip=ip, ap_ip=ap_ip,
                            cpe_ips=cpe_ips, firmware_file=firmware_file,
                            bank_mode=bank_mode, username=username, password=password,
                            pre_snapshots=pre_snapshots, approved_cpe_ips=approved_cpe_ips,
                            deadline=deadline, require_lock=require_lock, sleep=sleep, clock=clock)
        if result is None:
            return False
        completed_cpes, expected = result
        for device_ip in [ip, *sorted(completed_cpes)]:
            require_lock()
            if not readback(session=session, ip=device_ip, ap_ip=ap_ip,
                            cpe_ips=cpe_ips, username=username, password=password,
                            expected=expected[device_ip]):
                print("lab-update: FAIL: read-back failed")
                return False
        updated_cpes.update(completed_cpes)
    print("lab-update: PASS")
    return True


async def connected_cpe_ips(ap_ip: str, username: str, password: str,
                            approved_cpe_ips: list[str]) -> list[str]:
    from updater.vendors.tachyon.client import TachyonClient

    logging.disable(logging.CRITICAL)
    client = TachyonClient(ap_ip, username, password)
    if await client.login() is not True:
        raise ClientError("lab AP login failed")
    cpes = await client.get_connected_cpes()
    if not getattr(client, "last_connected_cpes_valid", False):
        raise ClientError("lab AP CPE list is unavailable")
    ips = [str(ipaddress.IPv4Address(getattr(cpe, "ip", ""))) for cpe in cpes]
    if (any(str(ipaddress.IPv4Address(ip)) != ip for ip in ips)
            or not 1 <= len(ips) <= 2 or len(set(ips)) != len(ips)
            or set(ips) != set(approved_cpe_ips)):
        raise ClientError("lab AP CPE list is invalid")
    return ips


async def _read_ap_snapshot(ap_ip: str, username: str, password: str,
                            cpe_ips: list[str]) -> dict:
    from updater.vendors.tachyon.client import TachyonClient

    logging.disable(logging.CRITICAL)
    client = TachyonClient(ap_ip, username, password)
    if await client.login() is not True:
        raise ClientError("lab AP login failed")
    info = await client.get_device_info()
    peers = await client.get_connected_cpes()
    config = await client.get_config()
    peer_ips = {str(ipaddress.IPv4Address(getattr(peer, "ip", ""))) for peer in peers}
    if (not getattr(client, "last_connected_cpes_valid", False)
            or peer_ips != set(cpe_ips) or not info.current_version
            or not _valid_bank(info.active_bank) or not info.bank1_version
            or not info.bank2_version or not isinstance(config, dict)
            or any(not isinstance(key, str) for key in config)):
        raise ClientError("lab AP read-back is incomplete")
    return {"firmware_version": info.current_version, "active_bank": info.active_bank,
            "bank1_version": info.bank1_version, "bank2_version": info.bank2_version,
            "connected_count": len(peers), "config_sections": tuple(sorted(config))}


async def _read_cpe_snapshot(ip: str, username: str, password: str) -> dict:
    from updater.vendors.tachyon.client import TachyonClient

    logging.disable(logging.CRITICAL)
    client = TachyonClient(ip, username, password)
    if await client.login() is not True:
        raise ClientError("lab CPE login failed")
    info = await client.get_device_info()
    config = await client.get_config()
    if (not info.current_version or not _valid_bank(info.active_bank)
            or not info.bank1_version or not info.bank2_version
            or not isinstance(config, dict)
            or any(not isinstance(key, str) for key in config)):
        raise ClientError("lab CPE read-back is incomplete")
    return {"firmware_version": info.current_version, "active_bank": info.active_bank,
            "bank1_version": info.bank1_version, "bank2_version": info.bank2_version,
            "config_sections": tuple(sorted(config))}


def read_device_snapshot(*, session, ip: str, ap_ip: str, cpe_ips: list[str],
                         username: str, password: str) -> dict:
    ap = asyncio.run(_read_ap_snapshot(ap_ip, username, password, cpe_ips))
    if ip == ap_ip:
        return ap
    device = asyncio.run(_read_cpe_snapshot(ip, username, password))
    device.update({"connected_count": ap["connected_count"],
                   "ap_config_sections": ap["config_sections"]})
    return device


def readback_twice(*, session, ip: str, ap_ip: str, cpe_ips: list[str],
                   username: str, password: str, expected: dict) -> bool:
    try:
        snapshots = [read_device_snapshot(session=session, ip=ip, ap_ip=ap_ip,
                                          cpe_ips=cpe_ips, username=username,
                                          password=password) for _ in range(2)]
        if any(snapshot != snapshots[0] for snapshot in snapshots[1:]):
            return False
        if (snapshots[0].get("firmware_version") != expected.get("firmware_version")
                or snapshots[0].get("active_bank") != expected.get("active_bank")):
            return False
        print("lab-update: read-back: PASS")
        return True
    except Exception:
        return False


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", required=True)
    parser.add_argument("--firmware-file", required=True)
    parser.add_argument("--bank-mode", choices=("one",), default="one")
    parser.add_argument("--target", choices=("ap", "cpe", "both"), default="ap")
    parser.add_argument("--lock-stdio", action="store_true", required=True)
    args = parser.parse_args()

    # Keep the lock pipe and send all diagnostic output to the redactor.
    lock_write_fd = os.dup(sys.stdout.fileno())
    os.dup2(sys.stderr.fileno(), sys.stdout.fileno())

    def require_lock():
        require_lock_session(sys.stdin.fileno(), lock_write_fd)

    sys.path.insert(0, str(Path(args.repo).resolve()))
    required = ("SIXTYOPS_TEST_URL", "SIXTYOPS_TEST_CA_FILE", "SIXTYOPS_TEST_USER",
                "SIXTYOPS_TEST_PASS", "SIXTYOPS_BENCH_AP_IP")
    if any(not os.environ.get(name, "").strip() for name in required):
        print("lab-update: FAIL: required access fields are missing")
        return 1
    try:
        require_lock()
        deadline = time.monotonic() + MAX_WAIT
        approved_values = [os.environ.get(name, "") for name in
                           ("SIXTYOPS_BENCH_SM_303L_IP", "SIXTYOPS_BENCH_SM_303X_IP")]
        approved_cpe_ips = parse_approved_cpe_ips(",".join(value for value in approved_values if value))
        ap_ip = os.environ["SIXTYOPS_BENCH_AP_IP"]
        cpe_ips = asyncio.run(connected_cpe_ips(
            ap_ip, os.environ["SIXTYOPS_BENCH_AP_USER"],
            os.environ["SIXTYOPS_BENCH_AP_PASS"], approved_cpe_ips))
        select_targets(ap_ip, cpe_ips, args.target)
        ca = Path(os.environ["SIXTYOPS_TEST_CA_FILE"])
        if not ca.is_file():
            raise ClientError("Manager CA file is unavailable")
        session = Session(os.environ["SIXTYOPS_TEST_URL"], ca)
        session.login(os.environ["SIXTYOPS_TEST_USER"], os.environ["SIXTYOPS_TEST_PASS"], "admin")
        return 0 if run(session=session, ap_ip=ap_ip, cpe_ips=cpe_ips, target=args.target,
                        firmware_file=args.firmware_file, bank_mode=args.bank_mode,
                        approved_cpe_ips=approved_cpe_ips,
                        deadline=deadline, require_lock=require_lock,
                        username=os.environ["SIXTYOPS_BENCH_AP_USER"],
                        password=os.environ["SIXTYOPS_BENCH_AP_PASS"]) else 1
    except SubmissionStateUnknown as exc:
        print(str(exc))
        return 1
    except (JobStillRunning, LockSessionLost) as exc:
        print(str(exc))
        return 75
    except Exception:
        if job_may_be_active:
            print("lab-update: FAIL: job still running; closing the SSH lock session")
            return 75
        print("lab-update: FAIL: request or AP read failed")
        return 1


if __name__ == "__main__":
    sys.exit(main())
