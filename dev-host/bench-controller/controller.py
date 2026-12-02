#!/usr/bin/env python3
"""Run one isolated Manager bench cycle and restore the dev service."""

import argparse
import fcntl
import json
import math
import os
import pwd
import re
import shutil
import stat
import subprocess
import sys
import time
import uuid
from pathlib import Path

ROOT = Path("/var/lib/sixtyops-bench")
SPOOL = Path("/var/spool/sixtyops-bench")
PENDING_RESULT = ROOT / "result-pending.json"
HOOK = Path("/usr/local/libexec/sixtyops-bench-hook")
RUNNER = "gh-runner-bench"
ROOT_UID = 0
CONTAINER = "sixtyops-dev"
ROLLBACK_CONTAINER = "sixtyops-dev-rollback"
IMAGE = "ghcr.io/sixtyops/manager"
WORKFLOW = "sixtyops/manager/.github/workflows/build-provenance.yml"
SIGNER_SHA = "58461f30890142ea3d2da2b45cf2dfba670f7346"
SOURCE_PREDICATE = "https://github.com/sixtyops/manager/attestations/verified-source/v1"
RUN_LIMIT = 1800
RECOVERY_LIMIT = 270
REQUEST_LIMIT = 1024
RUN_LABEL = "com.sixtyops.bench.run"
DATA_MOUNTS = (("/app/data", "64m"), ("/app/firmware", "256m"), ("/app/backups", "64m"))
DEV_TAG = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+-dev[0-9]+")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
COMMIT_SHA = re.compile(r"[0-9a-f]{40}")
REQUEST_ID = re.compile(r"[0-9]{1,20}-[0-9]{1,10}")
DOCKER = "/usr/bin/docker"
GH = "/usr/bin/gh"
TIMEOUT = "/usr/bin/timeout"


class BenchError(RuntimeError):
    pass


def validate_result(data, request):
    fields = {"digest", "version", "health", "integration", "memory_100", "memory_200"}
    if not isinstance(data, dict) or set(data) != fields:
        raise BenchError("trusted hook returned an invalid result")
    if not isinstance(data["digest"], str) or not DIGEST.fullmatch(data["digest"]):
        raise BenchError("trusted hook returned an invalid digest")
    if data["digest"] != request["digest"]:
        raise BenchError("trusted hook digest does not match the request")
    if not isinstance(data["version"], str) or not re.fullmatch(r"[A-Za-z0-9.+_-]{1,64}", data["version"]):
        raise BenchError("trusted hook returned an invalid version")
    if data["health"] not in {"healthy", "unhealthy"}:
        raise BenchError("trusted hook returned an invalid health state")
    counts = data["integration"]
    if (not isinstance(counts, dict) or set(counts) != {"passed", "failed", "skipped"}
            or any(type(value) is not int or value < 0 or value > 10000 for value in counts.values())):
        raise BenchError("trusted hook returned invalid integration counts")
    for size in (100, 200):
        memory = data[f"memory_{size}"]
        if (not isinstance(memory, dict) or set(memory) != {"retained_rss_mb", "peak_rss_mb"}
                or any(type(value) not in (int, float) or not math.isfinite(value)
                       or value < 0 or value > 4096 for value in memory.values())
                or memory["peak_rss_mb"] < memory["retained_rss_mb"]):
            raise BenchError("trusted hook returned invalid memory values")
    return data


def store_pending_result(request, data):
    temp = ROOT / "result-pending.tmp"
    fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        json.dump({"sha": request["sha"], "request_id": request["request_id"], "result": data}, handle,
                  separators=(",", ":"), allow_nan=False)
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(temp, PENDING_RESULT)
    sync_state_directory()


def retire_results():
    for old_result in SPOOL.glob("*.result.json"):
        try:
            info = old_result.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISREG(info.st_mode) and info.st_uid == ROOT_UID and info.st_nlink == 1:
            old_result.unlink()


def publish_pending_result():
    try:
        info = PENDING_RESULT.lstat()
    except FileNotFoundError:
        return
    if (not stat.S_ISREG(info.st_mode) or info.st_uid != ROOT_UID
            or info.st_nlink != 1 or info.st_size > 8192):
        raise BenchError("invalid pending bench result")
    pending = json.loads(PENDING_RESULT.read_text(encoding="utf-8"))
    if not isinstance(pending, dict) or set(pending) != {"sha", "request_id", "result"}:
        raise BenchError("invalid pending bench result")
    sha = pending["sha"]
    if not isinstance(sha, str) or not COMMIT_SHA.fullmatch(sha):
        raise BenchError("invalid pending result SHA")
    request_id = pending["request_id"]
    if not isinstance(request_id, str) or not REQUEST_ID.fullmatch(request_id):
        raise BenchError("invalid pending result request ID")
    result = validate_result(pending["result"], {"digest": pending["result"].get("digest")})
    result = {"request_id": request_id, **result}
    retire_results()
    temp = SPOOL / ".claim" / f"result-{request_id}.tmp"
    fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    os.fchown(fd, ROOT_UID, SPOOL.stat().st_gid)
    os.fchmod(fd, 0o640)
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        json.dump(result, handle, separators=(",", ":"), allow_nan=False)
        handle.write("\n")
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(temp, SPOOL / f"{request_id}.result.json")
    spool_fd = os.open(SPOOL, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(spool_fd)
    finally:
        os.close(spool_fd)
    PENDING_RESULT.unlink()
    sync_state_directory()


class Budget:
    def __init__(self, seconds):
        self.end = time.monotonic() + seconds

    def remaining(self):
        seconds = self.end - time.monotonic()
        if seconds <= 0:
            raise BenchError("bench time budget expired")
        return seconds

    def command(self, args, operation, timeout=60, *, discard_output=False, **kwargs):
        output = subprocess.DEVNULL if discard_output else subprocess.PIPE
        try:
            result = subprocess.run(
                args, check=True, text=True, stdout=output, stderr=output,
                timeout=min(timeout, self.remaining()), **kwargs,
            )
            return None if discard_output else result.stdout.strip()
        except (subprocess.SubprocessError, OSError) as exc:
            raise BenchError(f"{operation} failed") from exc

    def docker(self, *args, timeout=60, **kwargs):
        operation = " ".join(args[:2]) if args[0] in ("container", "volume", "image") else args[0]
        return self.command([DOCKER, *args], f"Docker {operation}", timeout,
                            discard_output=args[0] == "exec", **kwargs)


def validate_request(data):
    if not isinstance(data, dict) or set(data) != {"digest", "sha", "tag", "request_id"}:
        raise ValueError("request must contain digest, sha, tag, and request_id")
    for key, pattern in (("digest", DIGEST), ("sha", COMMIT_SHA), ("tag", DEV_TAG)):
        if not isinstance(data[key], str) or not pattern.fullmatch(data[key]):
            raise ValueError("invalid request " + key)
    if not isinstance(data["request_id"], str) or not REQUEST_ID.fullmatch(data["request_id"]):
        raise ValueError("invalid request request_id")
    return data


def trusted_path(path, kind, forbidden_mode):
    try:
        info = path.lstat()
    except OSError as exc:
        raise BenchError(f"required path is unavailable: {path}") from exc
    if not kind(info.st_mode) or info.st_uid != ROOT_UID or info.st_mode & forbidden_mode:
        raise BenchError(f"unsafe ownership, type, or mode: {path}")
    return info


def check_hook():
    for parent in reversed(HOOK.parents):
        trusted_path(parent, stat.S_ISDIR, 0o022)
    info = trusted_path(HOOK, stat.S_ISREG, 0o022)
    if not info.st_mode & stat.S_IXUSR:
        raise BenchError("trusted hook must be executable by root")


def check_user_namespace(budget):
    options = json.loads(budget.docker("info", "--format", "{{json .SecurityOptions}}"))
    if not options or not any(option.split(",")[0] == "name=userns" for option in options):
        raise BenchError("Docker user namespace remapping is required")


def check_spool():
    info = trusted_path(SPOOL, stat.S_ISDIR, 0o007)
    if not info.st_mode & stat.S_ISVTX:
        raise BenchError("request spool must have the sticky bit set")
    trusted_path(SPOOL / ".claim", stat.S_ISDIR, 0o077)


def preflight():
    check_hook()
    check_spool()
    mounts = Path("/proc/self/mountinfo").read_text().splitlines()
    storage = os.statvfs(SPOOL)
    if not any(line.split()[4] == str(SPOOL) and line.split(" - ")[1].startswith("tmpfs ")
               for line in mounts) or storage.f_blocks * storage.f_frsize > 1024**2 or storage.f_files > 64:
        raise BenchError("request spool must be a tmpfs limited to 1 MiB and 64 inodes")
    pwd.getpwnam(RUNNER)
    budget = Budget(60)
    help_text = budget.command([GH, "attestation", "verify", "--help"], "GitHub CLI support check")
    if "--signer-digest" not in help_text:
        raise BenchError("GitHub CLI must support --signer-digest")
    budget.command([GH, "auth", "status", "--hostname", "github.com"], "GitHub CLI authentication")
    check_user_namespace(budget)


def verify_image(budget, image, request):
    args = [GH, "attestation", "verify", f"oci://{image}", "--repo", "sixtyops/manager",
            "--signer-workflow", WORKFLOW, "--signer-digest", SIGNER_SHA,
            "--deny-self-hosted-runners"]
    budget.command(args, "build provenance verification", timeout=120)
    verified = json.loads(budget.command(
        [*args, "--predicate-type", SOURCE_PREDICATE, "--format", "json"],
        "verified source attestation check", timeout=120,
    ))
    for result in verified:
        statement = result["verificationResult"]["statement"]
        if (statement["predicateType"] == SOURCE_PREDICATE
                and statement["predicate"] == {"tag": request["tag"], "sha": request["sha"]}
                and any(subject["name"] == IMAGE and subject["digest"].get("sha256") == request["digest"][7:]
                        for subject in statement["subject"])):
            return
    raise BenchError("verified attestation does not match the requested digest, SHA, and tag")


def sync_state_directory():
    fd = os.open(ROOT, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def record_state(state):
    temp = ROOT / "previous.tmp"
    fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        json.dump(state, handle)
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(temp, ROOT / "previous.json")
    sync_state_directory()


def inspect(budget, container_id):
    return json.loads(budget.docker("container", "inspect", container_id))[0]


def named_container(budget, name):
    ids = budget.docker("container", "ls", "-aq", "--no-trunc", "--filter", f"name=^/{name}$").splitlines()
    if len(ids) > 1:
        raise BenchError("Docker returned multiple containers for one reserved name")
    return ids[0] if ids else None


def wait_health(budget, container_id):
    end = min(budget.end, time.monotonic() + 120)
    while time.monotonic() < end:
        try:
            budget.docker(
                "exec", container_id, "python", "-c",
                "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8000/healthz', timeout=3)",
                timeout=min(8, end - time.monotonic()),
            )
            return
        except BenchError:
            time.sleep(max(0, min(2, end - time.monotonic())))
    raise BenchError("container health check failed")


def restore():
    saved = ROOT / "previous.json"
    if not saved.exists():
        publish_pending_result()
        return
    budget = Budget(RECOVERY_LIMIT)
    state = json.loads(saved.read_text(encoding="utf-8"))
    original_id = state["container_id"]
    original = inspect(budget, original_id)
    if (original["Id"] != original_id or original["Image"] != state["image_id"]
            or original["Name"] not in (f"/{CONTAINER}", f"/{ROLLBACK_CONTAINER}")):
        raise BenchError("saved container identity does not match Docker")

    current_id = named_container(budget, CONTAINER)
    if original["Name"] == f"/{ROLLBACK_CONTAINER}":
        if current_id:
            candidate = inspect(budget, current_id)
            if (candidate["Id"] != current_id or candidate["Image"] != state["candidate_image_id"]
                    or (candidate["Config"]["Labels"] or {}).get(RUN_LABEL) != state["run_id"]):
                raise BenchError("dev container name is occupied by a different run")
            budget.docker("rm", "-f", current_id, timeout=30)
        budget.docker("rename", original_id, CONTAINER, timeout=15)
    elif current_id != original_id:
        raise BenchError("dev container name does not match saved identity")

    if state.get("stop_pending"):
        if original["State"]["Running"]:
            budget.docker("stop", "--time", "20", original_id, timeout=35)
            budget.docker("wait", original_id, timeout=35)
            original = inspect(budget, original_id)
            if original["State"]["Running"]:
                raise BenchError("original container stop is still pending")
        state["stop_pending"] = False
        record_state(state)
    if not original["State"]["Running"]:
        budget.docker("start", original_id, timeout=30)
    wait_health(budget, original_id)
    original = inspect(budget, original_id)
    if not original["State"]["Running"]:
        raise BenchError("restored container stopped during recovery")
    if (original["Id"], original["Image"], original["Name"]) != (original_id, state["image_id"], f"/{CONTAINER}"):
        raise BenchError("restored container identity does not match saved state")

    owned = budget.docker("volume", "ls", "-q", "--filter", f"label={RUN_LABEL}={state['run_id']}").splitlines()
    failures = []
    for volume in state["volumes"]:
        if volume in owned:
            try:
                budget.docker("volume", "rm", volume, timeout=15)
            except BenchError:
                failures.append(volume)
    if failures:
        raise BenchError("failed to remove disposable volumes: " + ", ".join(failures))
    saved.unlink()
    sync_state_directory()
    publish_pending_result()


def run_candidate(request):
    budget = Budget(RUN_LIMIT)
    check_hook()
    check_user_namespace(budget)
    image = f"{IMAGE}@{request['digest']}"
    verify_image(budget, image, request)
    budget.docker("pull", image, timeout=300)
    candidate_image = budget.docker("image", "inspect", "--format", "{{.Id}}", image)

    if named_container(budget, ROLLBACK_CONTAINER):
        raise BenchError("rollback container name is already occupied")
    current = inspect(budget, CONTAINER)
    current_ref = current["Config"]["Image"]
    if not re.fullmatch(re.escape(IMAGE) + r"(?::[\w][\w.-]{0,127})?(?:@sha256:[0-9a-f]{64})?", current_ref):
        raise BenchError("current container image is outside the fixed Manager image")
    if (current["Name"] != f"/{CONTAINER}" or not current["State"]["Running"]
            or not DIGEST.fullmatch(current["Image"]) or not DIGEST.fullmatch(candidate_image)):
        raise BenchError("could not identify the running dev container and candidate image")

    run_id = uuid.uuid4().hex
    volumes = [f"bench-{run_id}-{i}" for i in range(len(DATA_MOUNTS))]
    state = {"container_id": current["Id"], "image_id": current["Image"], "image": current_ref,
             "config": current["Config"], "host_config": current["HostConfig"],
             "candidate_image_id": candidate_image, "run_id": run_id, "volumes": volumes,
             "stop_pending": True}
    record_state(state)
    budget.docker("stop", "--time", "20", current["Id"], timeout=35)
    state["stop_pending"] = False
    record_state(state)
    budget.docker("rename", current["Id"], ROLLBACK_CONTAINER, timeout=15)
    args = ["run", "-d", "--name", CONTAINER, "--network", "none", "--cgroupns", "private",
            "--pull", "never", "--label", f"{RUN_LABEL}={run_id}", "--read-only",
            "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
            "--log-driver", "local", "--log-opt", "max-size=10m", "--log-opt", "max-file=2",
            "--pids-limit", "256", "--memory", "2g", "--cpus", "2",
            "--tmpfs", "/tmp:rw,nosuid,nodev,noexec,size=16m", "--user", "1500:1500",
            "--entrypoint", "python"]
    for volume, (path, size) in zip(volumes, DATA_MOUNTS):
        budget.docker("volume", "create", "--label", f"{RUN_LABEL}={run_id}", "--driver", "local",
                      "--opt", "type=tmpfs", "--opt", "device=tmpfs",
                      "--opt", f"o=size={size},mode=1777,nosuid,nodev,noexec", volume)
        labels = json.loads(budget.docker("volume", "inspect", "--format", "{{json .Labels}}", volume))
        if not labels or labels.get(RUN_LABEL) != run_id:
            raise BenchError("disposable volume name is occupied by a different run")
        args += ["--mount", f"type=volume,src={volume},dst={path},volume-nocopy"]
    args += ["--env", "ADMIN_USERNAME=bench", "--env", "ADMIN_PASSWORD", image, "-m", "updater.app"]
    candidate_id = budget.docker(*args, timeout=120, env={**os.environ, "ADMIN_PASSWORD": "bench-only"})
    budget.docker(
        "exec", candidate_id, "python", "-c",
        "from pathlib import Path; from tempfile import TemporaryFile; "
        "mapping = Path('/proc/self/uid_map').read_text().split(); "
        "assert mapping[0] == '0' and int(mapping[1]) > 0; "
        "[TemporaryFile(dir=path).close() for path in ('/app/data', '/app/firmware', '/app/backups')]",
    )
    wait_health(budget, candidate_id)
    try:
        seconds = int(budget.remaining()) - 5
        if seconds < 1:
            raise BenchError("bench time budget expired")
        result = subprocess.run(
            [TIMEOUT, "--signal=TERM", "--kill-after=5", str(seconds), str(HOOK)],
            check=True, capture_output=True, text=True, timeout=budget.remaining(),
            env={**os.environ, "SIXTYOPS_BENCH_DIGEST": request["digest"],
                 "SIXTYOPS_BENCH_TAG": request["tag"], "SIXTYOPS_BENCH_SHA": request["sha"],
                 "SIXTYOPS_BENCH_CANDIDATE": CONTAINER},
        )
        if len(result.stdout) > 8192:
            raise BenchError("trusted hook result exceeds its size limit")
        try:
            output = json.loads(result.stdout)
        except (json.JSONDecodeError, TypeError) as exc:
            raise BenchError("trusted hook returned invalid JSON") from exc
        store_pending_result(request, validate_result(output, request))
    except (subprocess.SubprocessError, OSError) as exc:
        raise BenchError("trusted bench hook failed") from exc


def reject_duplicate_keys(pairs):
    data = dict(pairs)
    if len(data) != len(pairs):
        raise ValueError("duplicate request key")
    return data


def read_request(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as handle:
        info = os.fstat(handle.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != pwd.getpwnam(RUNNER).pw_uid
                or info.st_nlink != 1 or info.st_size > REQUEST_LIMIT):
            raise ValueError("invalid request file type, owner, link count, or size")
        snapshot = handle.read(REQUEST_LIMIT + 1)
    if len(snapshot) > REQUEST_LIMIT:
        raise ValueError("request exceeds size limit")
    return validate_request(json.loads(snapshot, object_pairs_hook=reject_duplicate_keys))


def retire_claim(path):
    if stat.S_ISDIR(path.lstat().st_mode):
        shutil.rmtree(path)
    else:
        path.unlink()


def process_request(path):
    check_spool()
    if PENDING_RESULT.exists():
        print("bench request rejected: a completed result needs recovery", file=sys.stderr)
        return
    claimed = SPOOL / ".claim" / "request.json"
    try:
        retire_claim(claimed)
    except FileNotFoundError:
        pass
    else:
        print("bench request discarded: previous intake was interrupted", file=sys.stderr)
    try:
        path.rename(claimed)
    except FileNotFoundError:
        return
    try:
        if (ROOT / "previous.json").exists():
            print("bench request rejected: recovery is incomplete", file=sys.stderr)
            return
        try:
            request = read_request(claimed)
        except (OSError, ValueError, RecursionError):
            print("bench request rejected: invalid request file or JSON", file=sys.stderr)
            return
    finally:
        retire_claim(claimed)
    retire_results()
    run_candidate(request)


def main():
    parser = argparse.ArgumentParser()
    action = parser.add_mutually_exclusive_group()
    action.add_argument("--recover", action="store_true")
    action.add_argument("--preflight", action="store_true")
    action.add_argument("request", type=Path, nargs="?")
    args = parser.parse_args()
    if not (args.recover or args.preflight or args.request == SPOOL / "request.json"):
        parser.error("use --recover, --preflight, or the fixed request path")
    trusted_path(ROOT, stat.S_ISDIR, 0o077)
    flags = os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK
    with os.fdopen(os.open(ROOT / "controller.lock", flags, 0o600), "rb") as lock:
        info = os.fstat(lock.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != ROOT_UID
                or info.st_nlink != 1 or stat.S_IMODE(info.st_mode) != 0o600):
            raise BenchError("invalid controller lock")
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if args.recover:
            restore()
        elif args.preflight:
            preflight()
        else:
            process_request(args.request)
    return 0


def print_failure(exc):
    message = str(exc) if isinstance(exc, BenchError) else type(exc).__name__
    print(f"bench controller failed: {message}", file=sys.stderr)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as exc:
        print_failure(exc)
        sys.exit(1)
