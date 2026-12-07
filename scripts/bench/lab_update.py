"""Update only the configured lab AP through Manager dev."""
from __future__ import annotations

import argparse
import asyncio
import ipaddress
import logging
import os
import re
import sys
import time
from pathlib import Path
from urllib.parse import urlencode

from trusted_api.client import ClientError, Session, _json

MAX_WAIT = 30 * 60
POLL_SECONDS = 15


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


def update_one(*, session, ip: str, ap_ip: str, cpe_ips: list[str],
               firmware_file: str, bank_mode: str,
               sleep=time.sleep, clock=time.monotonic) -> set[str] | None:
    if (not re.fullmatch(r"[^/\\]+\.bin", firmware_file)
            or firmware_file in (".", "..")):
        raise ClientError("firmware file must be a .bin filename without a path")
    if bank_mode not in ("one", "both"):
        raise ClientError("invalid bank mode")
    response = session.send(
        "POST", "/api/update-device",
        body=urlencode({"ip": ip, "firmware_file": firmware_file,
                        "bank_mode": bank_mode}),
        headers={"Content-Type": "application/x-www-form-urlencoded"},
    )
    result = _json(response)
    job_id = result.get("job_id")
    if (type(result.get("device_count")) is not int or result["device_count"] != 1
            or not isinstance(job_id, str) or not re.fullmatch(r"[0-9a-f]{8}", job_id)):
        raise ClientError("update submission is unconfirmed")
    deadline = clock() + MAX_WAIT
    while clock() < deadline:
        state = session.json("GET", f"/api/job/{job_id}")
        raw_status = state.get("status")
        status = raw_status if raw_status in ("pending", "running", "completed") else "unknown"
        print(f"lab-update: job={job_id} status={status}")
        if raw_status not in ("pending", "running", "completed"):
            print(f"lab-update: FAIL: job status={status}")
            return None
        if raw_status == "completed":
            if state.get("cancelled") is True:
                print("lab-update: FAIL: device status=cancelled")
                return None
            devices = state.get("devices")
            ap_cpe_map = state.get("ap_cpe_map")
            mapped_cpes = ap_cpe_map.get(ap_ip, []) if isinstance(ap_cpe_map, dict) else None
            if (not isinstance(mapped_cpes, list)
                    or any(not isinstance(value, str) for value in mapped_cpes)
                    or not set(mapped_cpes).issubset(cpe_ips)):
                print("lab-update: FAIL: device status=unknown")
                return None
            if not isinstance(devices, dict) or ip not in devices:
                print("lab-update: FAIL: device status=unknown")
                return None
            target_state = devices[ip]
            target_status = target_state.get("status") if isinstance(target_state, dict) else None
            if target_status != "success":
                safe_status = target_status if target_status in ("pending", "running", "failed", "skipped", "cancelled", "deferred") else "unknown"
                print(f"lab-update: FAIL: device status={safe_status}")
                return None
            successful_cpes = set()
            for other_ip, other_state in devices.items():
                if other_ip == ip:
                    continue
                other_status = other_state.get("status") if isinstance(other_state, dict) else None
                safe_status = other_status if other_status in ("success", "skipped", "failed", "pending", "running", "cancelled", "deferred") else "unknown"
                if other_ip not in cpe_ips or other_status not in ("success", "skipped"):
                    print(f"lab-update: FAIL: device status={safe_status}")
                    return None
                if other_status == "success":
                    successful_cpes.add(other_ip)
            return successful_cpes
        sleep(min(POLL_SECONDS, max(0, deadline - clock())))
    print("lab-update: FAIL: timed out")
    return None


def run(*, session, ap_ip: str, cpe_ips: list[str], target: str,
        firmware_file: str, bank_mode: str, sleep=time.sleep,
        clock=time.monotonic) -> bool:
    targets = select_targets(ap_ip, cpe_ips, target)
    updated_cpes = set()
    if target == "both":
        completed_cpes = update_one(session=session, ip=ap_ip, ap_ip=ap_ip,
                                    cpe_ips=cpe_ips, firmware_file=firmware_file,
                                    bank_mode=bank_mode, sleep=sleep, clock=clock)
        if completed_cpes is None:
            return False
        updated_cpes.update(completed_cpes)
        targets = [ip for ip in targets[1:] if ip not in updated_cpes]
    for ip in targets:
        completed_cpes = update_one(session=session, ip=ip, ap_ip=ap_ip,
                                    cpe_ips=cpe_ips, firmware_file=firmware_file,
                                    bank_mode=bank_mode, sleep=sleep, clock=clock)
        if completed_cpes is None:
            return False
        updated_cpes.update(completed_cpes)
    print("lab-update: PASS")
    return True


async def connected_cpe_ips(ap_ip: str, username: str, password: str) -> list[str]:
    from updater.vendors.tachyon.client import TachyonClient

    logging.disable(logging.CRITICAL)
    client = TachyonClient(ap_ip, username, password)
    if await client.login() is not True:
        raise ClientError("lab AP login failed")
    cpes = await client.get_connected_cpes()
    if not getattr(client, "last_connected_cpes_valid", False):
        raise ClientError("lab AP CPE list is unavailable")
    ips = [str(ipaddress.IPv4Address(getattr(cpe, "ip", ""))) for cpe in cpes]
    if any(str(ipaddress.IPv4Address(ip)) != ip for ip in ips):
        raise ClientError("lab AP CPE list is invalid")
    return ips


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", required=True)
    parser.add_argument("--firmware-file", required=True)
    parser.add_argument("--bank-mode", choices=("one", "both"), default="one")
    parser.add_argument("--target", choices=("ap", "cpe", "both"), default="ap")
    args = parser.parse_args()
    sys.path.insert(0, str(Path(args.repo).resolve()))
    required = ("SIXTYOPS_TEST_URL", "SIXTYOPS_TEST_CA_FILE", "SIXTYOPS_TEST_USER",
                "SIXTYOPS_TEST_PASS", "SIXTYOPS_BENCH_AP_IP")
    if any(not os.environ.get(name, "").strip() for name in required):
        print("lab-update: FAIL: required access fields are missing")
        return 1
    try:
        ca = Path(os.environ["SIXTYOPS_TEST_CA_FILE"])
        if not ca.is_file():
            raise ClientError("Manager CA file is unavailable")
        session = Session(os.environ["SIXTYOPS_TEST_URL"], ca)
        session.login(os.environ["SIXTYOPS_TEST_USER"], os.environ["SIXTYOPS_TEST_PASS"], "admin")
        ap_ip = os.environ["SIXTYOPS_BENCH_AP_IP"]
        cpe_ips = asyncio.run(connected_cpe_ips(
            ap_ip, os.environ["SIXTYOPS_BENCH_AP_USER"], os.environ["SIXTYOPS_BENCH_AP_PASS"]))
        return 0 if run(session=session, ap_ip=ap_ip, cpe_ips=cpe_ips, target=args.target,
                        firmware_file=args.firmware_file, bank_mode=args.bank_mode) else 1
    except Exception:
        print("lab-update: FAIL: request or AP read failed")
        return 1


if __name__ == "__main__":
    sys.exit(main())
