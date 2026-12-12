"""Build and run the scheduled NTP bench with private inputs."""

import fcntl
import ipaddress
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

# Isolated Python does not add the trusted script directory to sys.path.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from redact import redact


ACCESS_FIELDS = {
    "address": "AP IP",
    "pin": "AP certificate SHA256",
    "model": "AP model",
    "firmware": "AP firmware",
    "serial": "AP serial",
    "username": "Shared device username",
    "password": "Shared device password",
    "server": "NTP server",
    "run_name": "AP owner reservation",
}
ENV_FIELDS = {
    "AP model": "SIXTYOPS_BENCH_AP_MODEL",
    "AP firmware": "SIXTYOPS_BENCH_AP_FIRMWARE",
    "NTP server": "SIXTYOPS_BENCH_NTP_SERVER",
}
FIXTURE = dict(zip(ACCESS_FIELDS.values(), (
    "192.0.2.21", "a" * 64, "TNA-301", "0.0.0", "fixture-ap", "fixture-user",
    "fixture-password", "ntp.example.invalid", "192.0.2.21 fixture-ap fixture-run",
), strict=True))
EVIDENCE_LABELS = ("Target ", "Job ", "NTP before ", "NTP after ")
FIXED_EVIDENCE = (
    "ap_pending -> held (required config gate evidence source unavailable)",
    "State held",
    "Outbound config write requests 0",
)


def build(repo, sha, host, binary):
    env = {key: os.environ[key] for key in ("PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME",
           "CARGO_TARGET_DIR") if key in os.environ}
    env["MANAGER_BENCH_SHA"] = sha
    runner = [sys.executable, "-IB", str(Path(__file__).resolve()), "capture", binary]
    command = [
        "cargo", "run", "--locked", "--features", "device-bench",
        "--example", "tachyon_scheduled_ntp_bench",
        "--config", f"target.{host}.runner={json.dumps(runner)}",
    ]
    with (Path(env["CARGO_TARGET_DIR"]) / "bench-build.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        result = subprocess.run(
            command, cwd=Path(repo) / "rust", env=env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
    if result.returncode:
        for line in result.stdout.splitlines():
            print(redact(line, []), file=sys.stderr)
    return result.returncode


def input_files(access, directory):
    fields = {}
    for name, key in ACCESS_FIELDS.items():
        value = access.get(key)
        if not value and key in ENV_FIELDS:
            value = os.environ.get(ENV_FIELDS[key])
        if not value:
            raise ValueError(f"Missing access key {key}.")
        fields[name] = value

    try:
        ip = ipaddress.ip_address(fields["address"])
    except ValueError:
        raise ValueError("Use an IP address for AP IP.") from None
    fields["address"] = f"[{ip}]:443" if ip.version == 6 else f"{ip}:443"
    if not re.fullmatch(r"[0-9a-fA-F]{64}", fields["pin"]):
        raise ValueError("Use 64 hexadecimal digits for AP certificate SHA256.")
    fields["pin"] = list(bytes.fromhex(fields["pin"]))
    reservation = fields["run_name"].split()
    if len(reservation) != 3 or reservation[:2] != [str(ip), fields["serial"]]:
        raise ValueError("Use the AP IP, AP serial and run name in AP owner reservation.")
    fields["run_name"] = reservation[2]

    # The example verifies these three fields independently.
    proof = directory / "reservation"
    proof.write_text(
        f'AP IP: {ip}\nAP serial: {fields["serial"]}\n'
        f'AP owner reservation: {" ".join(reservation)}\n',
        encoding="utf-8",
    )
    fields["access_file"] = str(proof)
    path = directory / "input.json"
    path.write_text(json.dumps(fields), encoding="utf-8")
    return path


def run(binary, sha, dry_run, access_supplied):
    raw = sys.stdin.read().split("\0")
    access = dict(zip(raw[:-1:2], raw[1::2], strict=True))
    if dry_run and not access_supplied:
        print("rust-scheduled-ntp: validating with synthetic bench input")
        access = FIXTURE
    os.umask(0o077)
    directory = Path(binary).parent
    try:
        path = input_files(access, directory)
    except ValueError as error:
        print(f"run-readonly-bench: REFUSED: {error}", file=sys.stderr)
        return 2

    secrets = {
        value for key, value in access.items()
        if value and key not in ("AP model", "AP firmware", "NTP server")
    }
    secrets.add(str(directory))
    serial = access["AP serial"]
    address = str(ipaddress.ip_address(access["AP IP"]))
    secrets.update((address, serial, access["AP owner reservation"].split()[-1]))
    # JSON output may escape credentials that contain quotes or backslashes.
    secrets.update(json.dumps(value)[1:-1] for value in tuple(secrets))
    values = sorted(secrets, key=len, reverse=True)

    def invoke(*args):
        return subprocess.run(
            [binary, *args], input=f"{path}\n", env={}, text=True, errors="replace",
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )

    # Confirm the copied executable has the verified SHA before device access.
    result = invoke("--dry-run")
    if result.returncode == 0 and f"SHA {sha}" not in result.stdout.splitlines():
        print("run-readonly-bench: REFUSED: example SHA does not match the checked-out commit",
              file=sys.stderr)
        return 2
    if not dry_run and result.returncode == 0:
        result = invoke()
    fixed_evidence = (f"SHA {sha}", *FIXED_EVIDENCE)
    seen = set()
    for line in result.stdout.splitlines():
        if line in fixed_evidence:
            print(line)
            seen.add(line)
            continue
        label = next((label for label in EVIDENCE_LABELS if line.startswith(label)), "")
        value = line[len(label):]
        print(label + redact(value, values))
        if label and value.strip():
            seen.add(label)
    if not dry_run and result.returncode == 0:
        missing = [field.strip() for field in (*fixed_evidence, *EVIDENCE_LABELS)
                   if field not in seen]
        if missing:
            print("run-readonly-bench: FAIL: missing scheduled NTP evidence: "
                  + ", ".join(missing), file=sys.stderr)
            return 2
    return result.returncode


def main():
    action, *args = sys.argv[1:]
    try:
        if action == "build":
            return build(*args)
        if action == "capture":
            binary, artifact = args
            shutil.copyfile(artifact, binary)
            Path(binary).chmod(0o700)
            return 0
        binary, sha, dry_run, access_supplied = args
        return run(binary, sha, dry_run == "1", access_supplied)
    except (OSError, UnicodeError):
        print("run-readonly-bench: FAIL: scheduled NTP bench could not start or read its input",
              file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
