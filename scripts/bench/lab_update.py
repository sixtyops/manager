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
    if target in ("cpe", "both") and not 1 <= len(cpe_ips) <= 2:
        raise ClientError("lab AP must report one or two connected CPEs")
    if len(set(cpe_ips)) != len(cpe_ips) or ap_ip in cpe_ips:
        raise ClientError("lab AP CPE list is invalid")
    if target == "ap":
        return [ap_ip]
    if target == "cpe":
        return list(cpe_ips)
    return [ap_ip, *cpe_ips]


def update_one(*, session, ip: str, firmware_file: str, bank_mode: str,
        sleep=time.sleep, clock=time.monotonic) -> bool:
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
        status = raw_status if raw_status in ("running", "completed", "failed", "cancelled") else "unknown"
        print(f"lab-update: job={job_id} status={status}")
        if status == "completed":
            devices = state.get("devices")
            if (isinstance(devices, dict) and set(devices) == {ip}
                and devices[ip].get("status") == "success"):
                return True
            print("lab-update: FAIL: device update did not succeed")
            return False
        if status != "running":
            print("lab-update: FAIL: job state is invalid")
            return False
        sleep(min(POLL_SECONDS, max(0, deadline - clock())))
    print("lab-update: FAIL: timed out")
    return False


def run(*, session, ap_ip: str, cpe_ips: list[str], target: str,
        firmware_file: str, bank_mode: str, sleep=time.sleep,
        clock=time.monotonic) -> bool:
    targets = select_targets(ap_ip, cpe_ips, target)
    for ip in targets:
        if not update_one(session=session, ip=ip, firmware_file=firmware_file,
                          bank_mode=bank_mode, sleep=sleep, clock=clock):
            return False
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
        cpe_ips = []
        if args.target in ("cpe", "both"):
            cpe_ips = asyncio.run(connected_cpe_ips(
                ap_ip, os.environ["SIXTYOPS_BENCH_AP_USER"], os.environ["SIXTYOPS_BENCH_AP_PASS"]))
        return 0 if run(session=session, ap_ip=ap_ip, cpe_ips=cpe_ips, target=args.target,
                        firmware_file=args.firmware_file, bank_mode=args.bank_mode) else 1
    except Exception:
        print("lab-update: FAIL: request or AP read failed")
        return 1


if __name__ == "__main__":
    sys.exit(main())
