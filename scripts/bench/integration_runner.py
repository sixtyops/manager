#!/usr/bin/env python3
"""Run the fixed integration suite from the controller's trusted copy."""

import argparse
import contextlib
import io
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest


class Counts:
    def __init__(self):
        self.values = {"passed": 0, "failed": 0, "skipped": 0}
        self.tests = {}

    def pytest_runtest_logreport(self, report):
        outcome = self.tests.setdefault(report.nodeid, None)
        if report.failed:
            outcome = "failed"
        elif report.skipped and outcome != "failed":
            outcome = "skipped"
        elif report.when == "call" and report.passed and outcome is None:
            outcome = "passed"
        self.tests[report.nodeid] = outcome

    def pytest_runtest_logfinish(self, nodeid, location):
        outcome = self.tests.pop(nodeid, None)
        if outcome:
            self.values[outcome] += 1


def read_access(path, allowed):
    access_path = Path(path)
    current = Path(access_path.anchor)
    for part in access_path.parts[1:]:
        current /= part
        if current.is_symlink():
            raise ValueError("trusted access path contains a symlink")
    metadata = access_path.stat()
    if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != 0
            or stat.S_IMODE(metadata.st_mode) not in (0o400, 0o600)):
        raise ValueError("trusted access file permissions are invalid")
    values = {}
    for line in access_path.read_text(encoding="utf-8").splitlines():
        if not line or line.startswith("#"):
            continue
        if ":" not in line:
            raise ValueError("invalid trusted access file")
        key, value = (part.strip() for part in line.split(":", 1))
        if key not in allowed or key in values or len(value) < 3:
            raise ValueError("invalid trusted access field")
        values[key] = value
    return values


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--candidate", required=True)
    parser.add_argument("--digest", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--manager-access", required=True)
    parser.add_argument("--device-access", required=True)
    parser.add_argument("--ca", required=True)
    args = parser.parse_args()
    if args.candidate != "sixtyops-dev":
        raise ValueError("invalid candidate name")
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", args.digest):
        raise ValueError("invalid candidate digest")
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+-dev[0-9]+", args.tag):
        raise ValueError("invalid candidate tag")
    manager = read_access(args.manager_access, {
        "Manager URL", "Manager CA file", "Manager username", "Manager password"})
    devices = read_access(args.device_access, {
        "AP IP", "TNS-100 IP", "303L SM IP", "303X SM IP",
        "Shared device username", "Shared device password"})
    if manager.get("Manager CA file") != args.ca:
        raise ValueError("CA path does not match trusted configuration")
    ca_path = Path(args.ca)
    if ca_path.is_symlink() or not ca_path.is_file() or ca_path.stat().st_uid != 0:
        raise ValueError("trusted dev CA file is invalid")
    url = manager.get("Manager URL", "")
    if not re.fullmatch(r"https://sixtyops-dev\.infra\.treehouse\.mn(?::[0-9]+)?", url):
        raise ValueError("Manager URL is outside the authorized candidate host")
    controlled_env = {
        "SIXTYOPS_TEST_URL": url,
        "SIXTYOPS_TEST_CA_FILE": args.ca,
        "SSL_CERT_FILE": args.ca,
        "REQUESTS_CA_BUNDLE": args.ca,
        "SIXTYOPS_TEST_USER": manager["Manager username"],
        "SIXTYOPS_TEST_PASS": manager["Manager password"],
        "SIXTYOPS_TEST_AP_IP": devices["AP IP"],
        "SIXTYOPS_TEST_CONFIG_AP_IP": devices["AP IP"],
        "SIXTYOPS_TEST_SWITCH_IP": devices["TNS-100 IP"],
        "SIXTYOPS_BENCH_SM_303L_IP": devices["303L SM IP"],
        "SIXTYOPS_BENCH_SM_303X_IP": devices["303X SM IP"],
        "SIXTYOPS_BENCH_AP_USER": devices["Shared device username"],
        "SIXTYOPS_BENCH_AP_PASS": devices["Shared device password"],
    }
    for name in tuple(os.environ):
        if name.startswith(("SIXTYOPS_TEST_", "SIXTYOPS_BENCH_")):
            os.environ.pop(name)
    os.environ.update(controlled_env)
    trusted_root = Path(__file__).resolve().parent / "trusted-source"
    tests = [trusted_root / "tests" / "integration" / name for name in (
        "test_smoke.py", "test_device_polling.py", "test_cpe_lifecycle.py",
        "test_config_backup.py", "test_system_surface.py")]
    if any(not path.is_file() for path in tests):
        raise ValueError("trusted integration test copy is incomplete")

    # Import the candidate application source while keeping test code in the
    # controller's trusted copy. Use a temporary source copy outside the repo.
    candidate_source = tempfile.TemporaryDirectory(prefix="sixtyops-bench-source-")
    source_root = Path(candidate_source.name)
    subprocess.run(["/usr/bin/docker", "cp", f"{args.candidate}:/app/updater",
                    str(source_root / "updater")], check=True, capture_output=True,
                   timeout=30)
    sys.path.insert(0, str(source_root))
    os.environ["SIXTYOPS_DB_PATH"] = str(source_root / "bench-import.db")

    # Seed only the two named lab devices with the controller-read accounts.
    # The candidate has disposable data volumes. No firmware or config write
    # endpoint is used by this setup step.
    seed_code = (
        "import json,sys; from updater import database as db; "
        "data=json.load(sys.stdin); site=db.create_tower_site('Bench lab'); "
        "db.upsert_access_point(data['ap_ip'], data['user'], data['password'], site, enabled=True); "
        "db.upsert_switch(data['switch_ip'], data['user'], data['password'], site, enabled=True)"
    )
    subprocess.run(["/usr/bin/docker", "exec", "--user", "1500:1500", "-i",
                    args.candidate, "python", "-c", seed_code],
                   input=json.dumps({"ap_ip": devices["AP IP"],
                                     "switch_ip": devices["TNS-100 IP"],
                                     "user": devices["Shared device username"],
                                     "password": devices["Shared device password"]}),
                   text=True, check=True, capture_output=True, timeout=30)

    # Prime read-only AP and config snapshots so trusted tests see a real lab
    # topology and a connected CPE. TLS uses the dev CA and verifies the host.
    import httpx
    with httpx.Client(base_url=url, verify=args.ca, timeout=120.0) as client:
        login = client.post("/login", data={"username": manager["Manager username"],
                                            "password": manager["Manager password"]})
        if login.status_code != 200:
            raise ValueError("candidate Manager login failed")
        info = client.get("/api/system/info")
        if info.status_code != 200 or info.json().get("version") != args.tag[1:]:
            raise ValueError("dev CA endpoint does not serve the requested candidate")
        for endpoint in (f"/api/aps/{devices['AP IP']}/poll",
                         f"/api/configs/{devices['AP IP']}/poll",
                         f"/api/switches/{devices['TNS-100 IP']}/poll"):
            response = client.post(endpoint)
            if response.status_code >= 400:
                raise ValueError("candidate read-only device poll failed")
    counts = Counts()
    os.chdir(trusted_root)
    with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
        code = pytest.main(["-q", "-p", "no:cacheprovider", "-o", "addopts=",
                            "-m", "integration and dev_blocking and not slow",
                            *map(str, tests)], plugins=[counts])
    if code != pytest.ExitCode.OK and counts.values["failed"] == 0:
        counts.values["failed"] = max(1, counts.values["failed"])
    print(json.dumps(counts.values, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        print("trusted integration runner failed: " + type(error).__name__, file=sys.stderr)
        sys.exit(1)
