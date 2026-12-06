#!/usr/bin/env python3
"""Run one isolated Manager bench cycle and restore the dev service."""

import argparse
import fcntl
import hashlib
import json
import math
import os
import pwd
import re
import secrets
import shutil
import stat
import subprocess
import sys
import time
import uuid
from contextlib import ExitStack
from pathlib import Path

ROOT = Path("/var/lib/sixtyops-bench")
SPOOL = Path("/var/spool/sixtyops-bench")
PENDING_RESULT = ROOT / "result-pending.json"
HOOK = Path("/usr/local/libexec/sixtyops-bench-hook")
STORAGE_VERIFIER = HOOK.with_name("storage_verifier.py")
PREFLIGHT_HELPER = Path("/usr/bin/busybox")
ROUTE_CLIENT = Path("/usr/local/sbin/trusted_client.py")
ROUTE_CA = ROUTE_CLIENT.with_name("candidate-ca.pem")
OBSERVER = ROUTE_CLIENT.with_name("device_observer.py")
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
PROBE_LIMIT = 600
PROBE_CLEANUP_LIMIT = 30
HOOK_KILL_GRACE = 5
HOOK_NO_CREATE = 42  # The trusted hook returns this only before Docker create starts.
HOOK_CREATE_REJECTED = 48  # Docker rejected create and returned no container ID.
RECOVERY_PROBE_LIMIT = 45
RECOVERY_VOLUME_LIMIT = 30
RECOVERY_ROUTE_LIMIT = 60
REQUEST_LIMIT = 1024
RESULT_LIMIT = 8192
API_RESULT = {"version": 1, "cases": ["health", "topology"], "verdict": "PASS"}
RESULT_MAX_AGE = 40 * 60
RUN_LABEL = "com.sixtyops.bench.run"
SETUP_NAMES = {"preflight": "sixtyops-bench-preflight", "fixture-setup": "sixtyops-bench-fixture-setup"}
SETUP_FAILURES = {43: "missing host counter", 44: "freeze timeout", 45: "setup cleanup failure",
                  47: "storage verification failed"}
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


def validate_memory_result(data, count):
    measurements = {"retained_rss_mb", "peak_rss_mb", "allocation_growth_mb"}
    counts = {"configs", "successful_fetches", "stored_snapshots"}
    if (not isinstance(data, dict) or set(data) != counts | measurements
            or any(type(data[key]) is not int or data[key] != count for key in counts)):
        raise BenchError("trusted hook returned invalid memory fields or counts")
    for key in measurements:
        value = data[key]
        if type(value) not in (int, float) or not 0 <= value <= 1024 or not math.isfinite(value):
            raise BenchError("trusted hook returned an invalid memory measurement")
    if data["peak_rss_mb"] < data["retained_rss_mb"]:
        raise BenchError("trusted hook returned peak RSS below retained RSS")
    return data


def validate_interval_evidence(data):
    if not isinstance(data, dict) or set(data) != {"cgroup_peak_bytes", "host_rss_kib"}:
        raise BenchError("trusted hook returned invalid interval evidence")
    peak = data["cgroup_peak_bytes"]
    rss = data["host_rss_kib"]
    if type(peak) is not int or not 0 < peak <= 1024 ** 3:
        raise BenchError("trusted hook returned invalid cgroup peak")
    if (not isinstance(rss, dict) or set(rss) != {"baseline", "final", "sampled_max", "high_water"}
            or any(type(value) is not int or value <= 0 for value in rss.values())):
        raise BenchError("trusted hook returned invalid host RSS")


def validate_storage_evidence(data):
    if not isinstance(data, dict) or data.get("storage_verified") is not True:
        raise BenchError("trusted hook returned no storage verdict")
    validate_interval_evidence({key: value for key, value in data.items() if key != "storage_verified"})


def parse_result(snapshot):
    if len(snapshot) > RESULT_LIMIT:
        raise BenchError("bench result exceeds its size limit")
    try:
        return json.loads(snapshot, object_pairs_hook=reject_duplicate_keys)
    except (ValueError, RecursionError) as exc:
        raise BenchError("invalid bench result JSON") from exc


def write_pending_result(result):
    temp = ROOT / "result-pending.tmp"
    payload = json.dumps(result, separators=(",", ":"), allow_nan=False).encode()
    if len(payload) > RESULT_LIMIT:
        raise BenchError("bench result exceeds its size limit")
    fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "wb") as handle:
        os.fchmod(handle.fileno(), 0o600)
        handle.write(payload)
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(temp, PENDING_RESULT)
    sync_state_directory()


def store_pending_result(state, rows):
    result = {**state["request"], "run_id": state["run_id"], "storage_verified": True, **rows}
    if "acceptance" in state:
        result.update(acceptance=state["acceptance"], recovery_verified=False)
    write_pending_result(result)


def retire_results():
    for old_result in (SPOOL / "results").glob("*.json"):
        if not old_result.name.endswith((".result.json", ".acceptance.json")):
            continue
        try:
            info = old_result.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISREG(info.st_mode) and info.st_uid == ROOT_UID and info.st_nlink == 1:
            old_result.unlink()


def read_pending_result(state=None, *, clock=time.time):
    try:
        fd = os.open(PENDING_RESULT, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return None
    with os.fdopen(fd, "rb") as handle:
        info = os.fstat(handle.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != ROOT_UID
                or stat.S_IMODE(info.st_mode) != 0o600 or info.st_nlink != 1
                or info.st_size > RESULT_LIMIT):
            raise BenchError("invalid pending bench result file")
        pending = parse_result(handle.read(RESULT_LIMIT + 1))
    bindings = {"sha": COMMIT_SHA, "digest": DIGEST, "request_id": REQUEST_ID,
                "run_id": re.compile(r"[0-9a-f]{32}")}
    optional = {"storage_verified", "acceptance", "recovery_verified"}
    if (not isinstance(pending, dict)
            or pending.keys() - optional != bindings.keys() | {"memory_100", "memory_200"}
            or any(not isinstance(pending[key], str) or not pattern.fullmatch(pending[key])
                   for key, pattern in bindings.items())):
        raise BenchError("invalid pending bench result envelope")
    for size in (100, 200):
        validate_memory_result(pending[f"memory_{size}"], size)
    if state is not None and (
            pending["run_id"] != state["run_id"]
            or any(pending[key] != state.get("request", {}).get(key) for key in ("request_id", "sha", "digest"))):
        raise BenchError("pending bench result does not match the saved run")
    age = clock() - info.st_mtime
    acceptance = pending.get("acceptance")
    if state is not None and acceptance != state.get("acceptance"):
        raise BenchError("pending acceptance does not match the saved run")
    if "acceptance" in pending or "recovery_verified" in pending:
        validate_acceptance(acceptance)
        if state is not None and state.get("lab_access") != "verified":
            raise BenchError("saved lab access was not verified")
        if type(pending.get("recovery_verified")) is not bool:
            raise BenchError("invalid acceptance recovery verdict")
        if state is None and pending["recovery_verified"] is not True:
            raise BenchError("pending acceptance has no verified recovery")
        age = clock() - acceptance["completed_at"]
    if pending.get("storage_verified") is not True or not 0 <= age < RESULT_MAX_AGE:
        PENDING_RESULT.unlink()
        sync_state_directory()
        return None
    return pending


def publish_pending_result(pending):
    if pending is None:
        return
    spool = check_spool()
    results = SPOOL / "results"
    private = {"run_id", "storage_verified", "acceptance", "recovery_verified"}
    result = {key: value for key, value in pending.items() if key not in private}
    request_id = result["request_id"]
    retire_results()
    acceptance = pending.get("acceptance")
    if acceptance is not None:
        if pending["recovery_verified"] is not True:
            raise BenchError("cannot publish acceptance before recovery")
        evidence = {
            **{key: result[key] for key in ("request_id", "sha", "digest")},
            **acceptance, "run_id": pending["run_id"], "schema_version": 1, "verdict": "PASS",
            "storage_verified": True, "recovery_verified": True,
        }
        write_public_result(results, f"{request_id}.acceptance.json", evidence, spool.st_gid)
    write_public_result(results, f"{request_id}.result.json", result, spool.st_gid)
    results_fd = os.open(results, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(results_fd)
    finally:
        os.close(results_fd)
    PENDING_RESULT.unlink()
    sync_state_directory()


def write_public_result(results, filename, result, group):
    temp = SPOOL / ".claim" / (filename + ".tmp")
    payload = json.dumps(result, separators=(",", ":"), allow_nan=False).encode() + b"\n"
    if len(payload) > RESULT_LIMIT:
        raise BenchError("bench result exceeds its size limit")
    try:
        fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "wb") as handle:
            os.fchown(handle.fileno(), ROOT_UID, group)
            os.fchmod(handle.fileno(), 0o640)
            handle.write(payload)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temp, results / filename)
    finally:
        temp.unlink(missing_ok=True)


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


def check_storage_verifier():
    for parent in reversed(STORAGE_VERIFIER.parents):
        trusted_path(parent, stat.S_ISDIR, 0o022)
    info = trusted_path(STORAGE_VERIFIER, stat.S_ISREG, 0o022)
    if not info.st_mode & stat.S_IROTH:
        raise BenchError("storage verifier must be readable by its unprivileged user")


def check_user_namespace(budget):
    options = json.loads(budget.docker("info", "--format", "{{json .SecurityOptions}}"))
    if not options or not any(option.split(",")[0] == "name=userns" for option in options):
        raise BenchError("Docker user namespace remapping is required")


def check_spool_mount():
    mounts = Path("/proc/self/mountinfo").read_text().splitlines()
    if not any(line.split()[3:5] == ["/", str(SPOOL)] and line.split(" - ")[1].startswith("tmpfs ")
               for line in mounts):
        raise BenchError("request spool must be a tmpfs limited to 1 MiB and 64 inodes")
    storage = os.statvfs(SPOOL)
    if storage.f_blocks * storage.f_frsize > 1024**2 or not 0 < storage.f_files <= 64:
        raise BenchError("request spool must be a tmpfs limited to 1 MiB and 64 inodes")


def check_spool():
    info = trusted_path(SPOOL, stat.S_ISDIR, 0o007)
    if not info.st_mode & stat.S_ISVTX:
        raise BenchError("request spool must have the sticky bit set")
    check_spool_mount()
    trusted_path(SPOOL / ".claim", stat.S_ISDIR, 0o077)
    results = trusted_path(SPOOL / "results", stat.S_ISDIR, 0o027)
    if stat.S_IMODE(results.st_mode) != 0o750 or results.st_gid != info.st_gid:
        raise BenchError("invalid bench result directory mode or group")
    return info


def preflight():
    check_hook()
    check_spool()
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


def remove_memory_probes(budget, state):
    pending = state.get("memory_probes", {})
    if isinstance(pending, list):
        pending = dict.fromkeys(pending)
        state["memory_probes"] = pending

    for name, known_id in list(pending.items()):
        container_id = named_container(budget, name)
        if container_id is None:
            if known_id is None:
                if name in state.get("memory_probe_rejections", []):
                    state["memory_probe_rejections"].remove(name)
                    del pending[name]
                    record_state(state)
                    continue
                # Docker can finish a pending create after an empty lookup.
                continue
            ids = budget.docker("container", "ls", "-aq", "--no-trunc",
                                "--filter", f"id={known_id}").splitlines()
            if ids:
                raise BenchError("memory probe container identity changed")
        else:
            candidate = inspect(budget, container_id)
            if (known_id not in (None, container_id)
                    or candidate["Id"] != container_id or candidate["Name"] != f"/{name}"
                    or candidate["Image"] != state["candidate_image_id"]
                    or (candidate["Config"]["Labels"] or {}).get(RUN_LABEL) != state["run_id"]):
                raise BenchError("memory probe name is occupied by a different container")
            if known_id is None:
                pending[name] = container_id
                record_state(state)
            if budget.docker("rm", "-f", container_id, timeout=15) != container_id:
                raise BenchError("Docker did not confirm memory probe removal")
        budget.remaining()
        del pending[name]
        record_state(state)

    if pending:
        raise BenchError("memory probe creation is still unconfirmed")


def restore_service(budget, state):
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


def remove_disposable_volumes(budget, state):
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
    remaining = budget.docker("volume", "ls", "-q", "--filter",
                              f"label={RUN_LABEL}={state['run_id']}").splitlines()
    if set(remaining).intersection(state["volumes"]):
        raise BenchError("disposable volume removal is unconfirmed")


def confirm_setup_removed(budget, name, container_id):
    if not isinstance(container_id, str) or not re.fullmatch(r"[0-9a-f]{64}", container_id):
        raise BenchError("invalid saved setup container ID")
    if named_container(budget, name):
        raise BenchError("Docker did not confirm setup container removal")
    if budget.docker("container", "ls", "-aq", "--no-trunc", "--filter", f"id={container_id}"):
        raise BenchError("setup container identity changed")


def clear_setup_record():
    (ROOT / "previous.json").unlink()
    sync_state_directory()


def recover_probe_setup(budget, state):
    name = state["setup_container"]
    if name not in SETUP_NAMES.values():
        raise BenchError("invalid saved setup container name")
    container_id = named_container(budget, name)
    known_id = state.get("setup_container_id")
    if container_id is None and known_id is None:
        raise BenchError("setup container creation is still unconfirmed")
    if container_id is not None:
        candidate = inspect(budget, container_id)
        if (known_id not in (None, container_id)
                or candidate["Id"] != container_id or candidate["Name"] != f"/{name}"
                or candidate["Image"] != state["candidate_image_id"]
                or (candidate["Config"]["Labels"] or {}).get(RUN_LABEL) != state["run_id"]):
            raise BenchError("setup container name is occupied by a different container")
        if known_id is None:
            state["setup_container_id"] = container_id
            record_state(state)
        known_id = container_id
        docker_state = candidate["State"]
        if docker_state["Running"]:
            deadline = time.monotonic() + min(5, budget.remaining())
            budget.command([str(HOOK), "recover-freeze", container_id, str(deadline)],
                           "probe recovery freeze", timeout=6)
            remove = ("rm", "-f", container_id)
        elif docker_state.get("Status") in ("created", "exited"):
            remove = ("rm", container_id)
        else:
            raise BenchError("setup container state does not allow recovery removal")
        if budget.docker(*remove, timeout=15) != container_id:
            raise BenchError("Docker did not confirm setup container removal")
    confirm_setup_removed(budget, name, known_id)
    clear_setup_record()


def candidate_route(budget, state):
    from candidate_route import CandidateRoute

    return CandidateRoute(budget, state, record_state, named_container, inspect)


def route_config():
    config = ROOT / "candidate-route.json"
    if not os.path.lexists(config):
        return None
    from candidate_route import settings

    for path in (config, ROOT / "candidate-route.key", ROOT / "candidate-route.pem"):
        trusted_path(path, stat.S_ISREG, 0o077)
    for path in (ROUTE_CLIENT, ROUTE_CA):
        trusted_path(path, stat.S_ISREG, 0o022)
    return settings(json.loads(config.read_text(encoding="utf-8")))


def fingerprint(data):
    payload = json.dumps(data, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()
    return "sha256:" + hashlib.sha256(payload).hexdigest()


def suite_revision():
    installed = Path(__file__).resolve().parent
    suite = (Path(__file__), HOOK, STORAGE_VERIFIER, OBSERVER, ROUTE_CLIENT,
             installed / "candidate_route.py", installed / "lab_firmware.py",
             HOOK.with_name("memory_probe.py"), HOOK.with_name("memory_probe_contract.py"),
             ROUTE_CLIENT.with_name("manifest.json"))
    revisions = {}
    for path in suite:
        trusted_path(path, stat.S_ISREG, 0o022)
        revisions[path.name] = hashlib.sha256(path.read_bytes()).hexdigest()
    return fingerprint(revisions)


def approved_lab_request(request):
    path = ROOT / "lab-approval.json"
    info = trusted_path(path, stat.S_ISREG, 0o077)
    if info.st_nlink != 1 or info.st_size > RESULT_LIMIT:
        raise BenchError("invalid lab approval file")
    with path.open("rb") as handle:
        approval = parse_result(handle.read(RESULT_LIMIT + 1))
    expected = {key: request[key] for key in ("request_id", "sha", "digest")}
    if (not isinstance(approval, dict) or set(approval) != {"request", "firmware"}
            or approval["request"] != expected or not isinstance(approval["firmware"], dict)):
        raise BenchError("lab approval does not match the request")
    path.unlink()
    sync_state_directory()
    return approval["firmware"]


def validate_api_result(result):
    if not isinstance(result, dict) or result != API_RESULT or type(result["version"]) is not int:
        raise BenchError("invalid trusted API result")


def validate_acceptance(evidence):
    try:
        if (set(evidence) != {"suite_revision", "lab_manifest", "completed_at", "api", "devices"}
                or any(not DIGEST.fullmatch(evidence[key]) for key in ("suite_revision", "lab_manifest"))
                or type(evidence["completed_at"]) not in (int, float)
                or not math.isfinite(evidence["completed_at"])
                or set(evidence["devices"]) != {"ap", "cpe"}):
            raise ValueError()
        validate_api_result(evidence["api"])
        for phases in evidence["devices"].values():
            if set(phases) != {"baseline", "target", "restored", "final"}:
                raise ValueError()
            baseline = phases["baseline"]
            previous = -1
            for phase in ("baseline", "target", "restored", "final"):
                row = phases[phase]
                if (set(row) != {"model", "serial", "firmware", "active_bank", "started", "observed"}
                        or any(not isinstance(row[key], str) or not 0 < len(row[key]) <= 128
                               for key in ("model", "serial", "firmware"))
                        or any(row[key] != baseline[key] for key in ("model", "serial"))
                        or type(row["active_bank"]) is not int or row["active_bank"] not in (1, 2)
                        or any(type(row[key]) not in (int, float) or not math.isfinite(row[key])
                               for key in ("started", "observed"))
                        or not previous < row["started"] <= row["observed"]
                        or any((row[key] != baseline[key]) != (phase == "target")
                               for key in ("firmware", "active_bank"))):
                    raise ValueError()
                previous = row["observed"]
        devices = evidence["devices"]
        if devices["ap"]["baseline"]["serial"] == devices["cpe"]["baseline"]["serial"]:
            raise ValueError()
        if devices["cpe"]["restored"]["observed"] >= devices["ap"]["target"]["started"]:
            raise ValueError()
    except (KeyError, TypeError, AttributeError, ValueError, OverflowError):
        raise BenchError("invalid lab acceptance evidence") from None


def acceptance_evidence(state, observer, suite, manifest, *, clock=time.time, monotonic=time.monotonic):
    lab = state.get("lab_firmware", {})
    completed = lab.get("completed", {})
    if (state.get("accounts") != "verified" or state.get("inventory") != "verified"
            or not state["candidate_route"].get("candidate_removed")
            or lab.get("active") is not None or set(completed) != {"ap", "cpe"}):
        raise BenchError("lab acceptance is incomplete")
    boundary = monotonic()
    evidence = {
        "suite_revision": suite, "lab_manifest": manifest, "completed_at": clock(), "api": API_RESULT,
        "devices": {
            role: {"baseline": state["device_observer"]["baseline"][role], **completed[role],
                   "final": observer.post_operation(role, after=boundary)}
            for role in ("ap", "cpe")
        },
    }
    validate_acceptance(evidence)
    return evidence


def candidate_inputs(devices):
    config = ROOT / "candidate-inputs.json"
    info = trusted_path(config, stat.S_ISREG, 0o077)
    if not 0 < info.st_size <= 8192:
        raise BenchError("invalid candidate input manifest size")
    try:
        inputs = json.loads(config.read_text(encoding="utf-8"), object_pairs_hook=reject_duplicate_keys)
        if (inputs["endpoints"] != [list(endpoint) for endpoint in devices]
                or any(not isinstance(inputs[key], str) or not inputs[key]
                       for key in ("username", "password"))
                or not isinstance(inputs["firmware"], dict)
                or not inputs["firmware"]):
            raise ValueError()
    except (KeyError, TypeError, ValueError, RecursionError):
        raise BenchError("invalid candidate input manifest or approved endpoints") from None
    return inputs


def record_device_baseline(devices, inputs, state):
    for parent in reversed(OBSERVER.parents):
        trusted_path(parent, stat.S_ISDIR, 0o022)
    trusted_path(OBSERVER, stat.S_ISREG, 0o022)
    from device_observer import DeviceObserver, ObservationError, approved_devices

    path = ROOT / "device-observer.json"
    info = trusted_path(path, stat.S_ISREG, 0o077)
    if not 0 < info.st_size <= 8192 or info.st_nlink != 1:
        raise BenchError("invalid device observer manifest file")
    try:
        manifest = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=reject_duplicate_keys)
        approved = approved_devices(manifest, devices, (inputs["username"], inputs["password"]))
    except (ValueError, RecursionError, ObservationError):
        raise BenchError("invalid device observer manifest") from None
    state["lab_devices"] = {
        role: {key: row[key] for key in ("address", "port", "serial", "model", "certificate_sha256")}
        for role, row in manifest.items()
    }
    observer = DeviceObserver(approved, state, record_state)
    try:
        observer.baseline()
    except ObservationError as exc:
        raise BenchError(str(exc)) from None
    return observer


def provision_candidate(budget, base, inputs, bootstrap, *, acceptance=False):
    firmware = ROOT / "candidate-firmware"
    trusted_path(firmware, stat.S_ISDIR, 0o077)
    account = pwd.getpwnam("nobody")
    with ExitStack() as files:
        artifacts = []
        for filename, digest in inputs["firmware"].items():
            if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
                raise BenchError("invalid approved firmware digest")
            path = firmware / digest
            trusted_path(path, stat.S_ISREG, 0o077)
            source = files.enter_context(path.open("rb"))
            artifacts.append((filename, digest, source.fileno()))
        plan = {
            "bootstrap": bootstrap,
            "operator": secrets.token_urlsafe(32),
            "defaults": {"enabled": True, "username": inputs["username"], "password": inputs["password"]},
            "artifacts": artifacts,
        }
        mode = "--acceptance" if acceptance else "--provision"
        output = budget.command(
            ["/usr/bin/python3", "-I", str(ROUTE_CLIENT), mode, base, str(ROUTE_CA)],
            "verified candidate account and input provisioning", timeout=120, discard_output=not acceptance,
            input=json.dumps(plan), pass_fds=tuple(fd for _, _, fd in artifacts),
            user=account.pw_uid, group=account.pw_gid, extra_groups=[], env={},
        )

    if acceptance:
        if len(output) > 2048:
            raise BenchError("trusted API result exceeds its size limit")
        validate_api_result(parse_result(output))
    return plan["operator"]


class CandidateFirmwareAPI:
    def __init__(self, budget, base, operator):
        self.budget = budget
        self.base = base
        self.operator = operator

    def command(self, action, **fields):
        account = pwd.getpwnam("nobody")
        return self.budget.command(
            ["/usr/bin/python3", "-I", str(ROUTE_CLIENT), "--lab-firmware", self.base, str(ROUTE_CA)],
            "candidate lab firmware API command", timeout=25,
            input=json.dumps({"operator": self.operator, "action": action, **fields}),
            user=account.pw_uid, group=account.pw_gid, extra_groups=[], env={},
        )

    def start(self, ip, image):
        return self.command("start", ip=ip, image=image)

    def status(self, job, role, ip):
        return self.command("status", job=job, role=role, ip=ip)


def run_lab_firmware(budget, route, operator, observer, state, plan, inputs, *,
                     operator_approved_hardware=False):
    if operator_approved_hardware is not True:
        raise BenchError("operator approval is required for lab firmware writes")
    runner_path = OBSERVER.with_name("lab_firmware.py")
    trusted_path(runner_path, stat.S_ISREG, 0o022)
    from candidate_route import policy
    from lab_firmware import LabFirmwareError, LabFirmwareRunner

    network_settings = route_config()
    if network_settings is None or route.state is not state:
        raise BenchError("approved lab route is missing")
    interface, endpoints = network_settings
    if (inputs["endpoints"] != [list(endpoint) for endpoint in endpoints]
            or route.route["rules"] != policy(route.route["name"], route.route["address"], interface, endpoints)):
        raise BenchError("approved lab route differs from the firmware inputs")
    route.check_rules()
    with route.proxy(ROOT / "candidate-route.pem", ROOT / "candidate-route.key") as base:
        api = CandidateFirmwareAPI(budget, base, operator)
        state["inventory"] = "pending"
        record_state(state)
        api.command("enroll", ap=endpoints[0][0], cpe=endpoints[1][0],
                    username=inputs["username"], password=inputs["password"])
        state["inventory"] = "verified"
        record_state(state)
        runner = LabFirmwareRunner(api, observer, state, record_state)
        try:
            runner.run(plan, endpoints, inputs["firmware"],
                       operator_approved_hardware=operator_approved_hardware)
        except LabFirmwareError as exc:
            raise BenchError(str(exc)) from None


def restore():
    saved = ROOT / "previous.json"
    if not saved.exists():
        # A prior restore can finish before publication succeeds.
        pending = read_pending_result()
        if pending is not None:
            sync_state_directory()
            publish_pending_result(pending)
        return
    budget = Budget(RECOVERY_LIMIT)
    state = json.loads(saved.read_text(encoding="utf-8"))
    if "setup_container" in state:
        recover_probe_setup(budget, state)
        return
    lab_blocked = (state.get("lab_access") == "pending"
                   or state.get("lab_firmware", {}).get("active") is not None)
    if lab_blocked and state.get("lab_host_recovered"):
        raise BenchError("lab firmware recovery is unverified")
    failures = []

    def recover(operation, action, limit, reserve=0):
        phase = Budget(limit)
        phase.end = min(phase.end, budget.end - reserve)
        try:
            action(phase, state)
        except Exception as exc:
            detail = str(exc) if isinstance(exc, BenchError) else type(exc).__name__
            failures.append(f"{operation}: {detail}")
            return False
        return True

    reserved = RECOVERY_PROBE_LIMIT + RECOVERY_VOLUME_LIMIT
    route_limit = RECOVERY_ROUTE_LIMIT if "candidate_route" in state else 0
    restored = recover("service restore", restore_service, RECOVERY_LIMIT - reserved - route_limit,
                       reserved + route_limit)
    route_removed = not route_limit or recover(
        "candidate route cleanup", lambda phase, saved: candidate_route(phase, saved).cleanup(),
        route_limit, reserved)
    recover("probe cleanup", remove_memory_probes, RECOVERY_PROBE_LIMIT, RECOVERY_VOLUME_LIMIT)
    if restored and route_removed:
        recover("volume cleanup", remove_disposable_volumes, RECOVERY_VOLUME_LIMIT)
    if failures:
        raise BenchError(" | ".join(failures))
    if lab_blocked:
        state["lab_host_recovered"] = True
        record_state(state)
        raise BenchError("lab firmware recovery is unverified")
    pending = read_pending_result(state)
    if pending is not None and "acceptance" in pending:
        pending["recovery_verified"] = True
        write_pending_result(pending)
    saved.unlink()
    sync_state_directory()
    publish_pending_result(pending)


def check_probe_setup(budget, digest, candidate_image, run_id, lock_fds):
    for parent in reversed(PREFLIGHT_HELPER.parents):
        trusted_path(parent, stat.S_ISDIR, 0o022)
    helper = trusted_path(PREFLIGHT_HELPER, stat.S_ISREG, 0o022)
    if not helper.st_mode & stat.S_IXOTH:
        raise BenchError("the preflight helper must be executable by the remapped container user")
    for count in (None, 100, 200):
        mode = "preflight" if count is None else "fixture-setup"
        operation = "memory probe host preflight" if count is None else "memory probe fixture setup"
        seconds = min(65, budget.remaining())
        deadline = time.monotonic() + seconds - 2
        name = SETUP_NAMES[mode]
        if named_container(budget, name):
            raise BenchError("reserved bench setup container already exists")
        state = {"setup_container": name, "candidate_image_id": candidate_image, "run_id": run_id}
        record_state(state)
        saved = ROOT / "previous.json"
        try:
            args = [str(HOOK), mode, digest, str(deadline), run_id]
            if count is not None:
                args.append(str(count))
            output = budget.command(args, operation, timeout=seconds, pass_fds=lock_fds)
        except BenchError as error:
            cause = error.__cause__
            if isinstance(cause, subprocess.TimeoutExpired):
                raise BenchError(f"{operation} failed (setup timeout)") from error
            if (isinstance(cause, (FileNotFoundError, PermissionError))
                    or isinstance(cause, subprocess.CalledProcessError)
                    and cause.returncode == HOOK_NO_CREATE):
                clear_setup_record()
            if isinstance(cause, subprocess.CalledProcessError):
                if cause.returncode in (43, 46, 47):
                    saved_id = json.loads(saved.read_text(encoding="utf-8")).get("setup_container_id")
                    confirm_setup_removed(budget, name, saved_id)
                    clear_setup_record()
                reason = SETUP_FAILURES.get(cause.returncode)
                if cause.returncode == 47:
                    print(f"memory probe {count} storage verdict: FAIL", flush=True)
                if reason:
                    raise BenchError(f"{operation} failed ({reason})") from error
            raise
        saved_id = json.loads(saved.read_text(encoding="utf-8")).get("setup_container_id")
        confirm_setup_removed(budget, name, saved_id)
        clear_setup_record()
        if count is not None:
            evidence = parse_result(output)
            validate_storage_evidence(evidence)
            print(f"memory probe {count} storage verdict: PASS", flush=True)
            print(f"memory probe {count} frozen interval evidence: {json.dumps(evidence)}", flush=True)


def run_candidate(request, lock_fds=()):
    budget = Budget(RUN_LIMIT)
    network_settings = route_config()
    check_hook()
    check_storage_verifier()
    check_user_namespace(budget)
    image = f"{IMAGE}@{request['digest']}"
    verify_image(budget, image, request)
    approval = approved_lab_request(request) if network_settings else None
    suite = suite_revision() if network_settings else None
    budget.docker("pull", image, timeout=300)
    candidate_image = budget.docker("image", "inspect", "--format", "{{.Id}}", image)

    declared_volumes = json.loads(budget.docker("image", "inspect", "--format", "{{json .Config.Volumes}}", image))
    if declared_volumes not in (None, {}):
        raise BenchError("candidate image must not declare Docker volumes")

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
    check_probe_setup(budget, request["digest"], candidate_image, run_id, lock_fds)
    volumes = [f"bench-{run_id}-{i}" for i in range(len(DATA_MOUNTS))]
    state = {"container_id": current["Id"], "image_id": current["Image"], "image": current_ref,
             "config": current["Config"], "host_config": current["HostConfig"],
             "candidate_image_id": candidate_image, "run_id": run_id, "volumes": volumes,
             "stop_pending": not network_settings,
             "request": {key: request[key] for key in ("request_id", "sha", "digest")}}
    if network_settings:
        inputs = candidate_inputs(network_settings[1])
        observer = record_device_baseline(network_settings[1], inputs, state)
        from lab_firmware import approved_plan

        approved = approved_plan(approval, network_settings[1], inputs["firmware"],
                                 state["device_observer"]["baseline"])
        manifest = fingerprint({"interface": network_settings[0], "devices": state["lab_devices"],
                                "firmware": approved})
    else:
        record_state(state)
    route = candidate_route(budget, state) if network_settings else None
    if route:
        route.prepare(*network_settings, allow_devices=False)
        state["stop_pending"] = True
        record_state(state)
    budget.docker("stop", "--time", "20", current["Id"], timeout=35)
    state["stop_pending"] = False
    record_state(state)
    budget.docker("rename", current["Id"], ROLLBACK_CONTAINER, timeout=15)
    args = ["run", "-d", "--name", CONTAINER, "--network", "none", "--cgroupns", "private",
            "--pull", "never", "--label", f"{RUN_LABEL}={run_id}", "--read-only",
            "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
            "--log-driver", "none",
            "--pids-limit", "256", "--memory", "2g", "--cpus", "2",
            "--tmpfs", f"/tmp:rw,nosuid,nodev,noexec,size={144 if route else 16}m",
            "--user", "1500:1500",
            "--entrypoint", "python"]
    if route:
        args[:6] = ["create", "--name", route.route["name"], "--network", route.route["network_id"],
                    "--ip", route.route["address"], "--dns", "127.0.0.1"]
    for volume, (path, size) in zip(volumes, DATA_MOUNTS):
        budget.docker("volume", "create", "--label", f"{RUN_LABEL}={run_id}", "--driver", "local",
                      "--opt", "type=tmpfs", "--opt", "device=tmpfs",
                      "--opt", f"o=size={size},mode=1777,nosuid,nodev,noexec", volume)
        labels = json.loads(budget.docker("volume", "inspect", "--format", "{{json .Labels}}", volume))
        if not labels or labels.get(RUN_LABEL) != run_id:
            raise BenchError("disposable volume name is occupied by a different run")
        args += ["--mount", f"type=volume,src={volume},dst={path},volume-nocopy"]
    args += ["--env", "ADMIN_USERNAME=bench", "--env", "ADMIN_PASSWORD", image, "-m", "updater.app"]
    bootstrap = secrets.token_urlsafe(32)
    options = {"timeout": 120, "env": {**os.environ, "ADMIN_PASSWORD": bootstrap}}
    candidate_id = (route.start(args, route.route["name"], **options) if route
                    else budget.docker(*args, **options))
    budget.docker(
        "exec", candidate_id, "python", "-c",
        "from pathlib import Path; from tempfile import TemporaryFile; "
        "mapping = Path('/proc/self/uid_map').read_text().split(); "
        "assert mapping[0] == '0' and int(mapping[1]) > 0; "
        "[TemporaryFile(dir=path).close() for path in ('/app/data', '/app/firmware', '/app/backups')]",
    )
    wait_health(budget, candidate_id)
    if route:
        state["accounts"] = "pending"
        record_state(state)
        with route.proxy(ROOT / "candidate-route.pem", ROOT / "candidate-route.key") as base:
            operator = provision_candidate(budget, base, inputs, bootstrap, acceptance=True)
        state["accounts"] = "verified"
        state["lab_access"] = "pending"
        record_state(state)
        route.admit_devices(*network_settings)
        run_lab_firmware(budget, route, operator, observer, state, approval, inputs,
                         operator_approved_hardware=True)
        route.cleanup()
        state["acceptance"] = acceptance_evidence(state, observer, suite, manifest)
        state["lab_access"] = "verified"
        record_state(state)
    probe_names = [f"bench-{run_id}-memory-{count}" for count in (100, 200)]
    if any(named_container(budget, name) for name in probe_names):
        raise BenchError("memory probe container name is already occupied")
    rows = {}
    for count, name in zip((100, 200), probe_names):
        rows[f"memory_{count}"] = run_memory_probe(budget, state, request["digest"], name, count)
    budget.remaining()
    if route and suite_revision() != suite:
        raise BenchError("installed trusted suite changed during the run")
    store_pending_result(state, rows)


def run_memory_probe(run_budget, state, digest, name, count):
    budget = Budget(PROBE_LIMIT)
    budget.end = min(budget.end, run_budget.end)
    hook_end = budget.end - PROBE_CLEANUP_LIMIT
    work_end = hook_end - HOOK_KILL_GRACE
    if work_end - time.monotonic() < 1:
        raise BenchError("insufficient bench time for a memory probe")
    pending = state.setdefault("memory_probes", {})
    pending[name] = None
    record_state(state)
    seconds = int(work_end - time.monotonic())
    if seconds < 1:
        del pending[name]
        record_state(state)
        raise BenchError("insufficient bench time for a memory probe")

    try:
        result = subprocess.run(
            [TIMEOUT, "--signal=TERM", f"--kill-after={HOOK_KILL_GRACE}", str(seconds),
             str(HOOK), digest, state["run_id"], name, str(count), str(work_end)],
            check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            timeout=max(0, hook_end - time.monotonic()),
        )
    except (FileNotFoundError, PermissionError) as exc:
        del pending[name]
        record_state(state)
        raise BenchError("trusted bench hook launcher could not start") from exc
    except (subprocess.SubprocessError, OSError) as exc:
        hook_error = BenchError("trusted bench hook failed")
        if isinstance(exc, subprocess.CalledProcessError) and exc.returncode == HOOK_NO_CREATE:
            del pending[name]
            record_state(state)
        elif isinstance(exc, subprocess.CalledProcessError) and exc.returncode == HOOK_CREATE_REJECTED:
            state.setdefault("memory_probe_rejections", []).append(name)
            record_state(state)
            try:
                remove_memory_probes(budget, state)
            except Exception as cleanup_error:
                detail = str(cleanup_error) if isinstance(cleanup_error, BenchError) else type(cleanup_error).__name__
                hook_error.add_note(f"probe cleanup: {detail}")
        else:
            try:
                remove_memory_probes(budget, state)
            except Exception as cleanup_error:
                detail = str(cleanup_error) if isinstance(cleanup_error, BenchError) else type(cleanup_error).__name__
                hook_error.add_note(f"probe cleanup: {detail}")
        raise hook_error from exc

    try:
        budget.remaining()
        output = parse_result(result.stdout)
        key = f"memory_{count}"
        if not isinstance(output, dict) or set(output) != {key}:
            raise BenchError("trusted hook returned the wrong memory row")
        row = validate_memory_result(output[key], count)
    finally:
        remove_memory_probes(budget, state)
    budget.remaining()
    return row


def reject_duplicate_keys(pairs):
    data = dict(pairs)
    if len(data) != len(pairs):
        raise ValueError("duplicate JSON key")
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


def process_request(path, lock_fds=()):
    check_spool()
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
        if os.path.lexists(PENDING_RESULT):
            print("bench request rejected: a completed result needs recovery", file=sys.stderr)
            return
        saved = ROOT / "previous.json"
        if saved.exists():
            state = json.loads(saved.read_text(encoding="utf-8"))
            if "setup_container" not in state:
                print("bench request rejected: recovery is incomplete", file=sys.stderr)
                return
            recover_probe_setup(Budget(RECOVERY_PROBE_LIMIT), state)
        try:
            request = read_request(claimed)
        except (OSError, ValueError, RecursionError):
            print("bench request rejected: invalid request file or JSON", file=sys.stderr)
            return
    finally:
        retire_claim(claimed)
    retire_results()
    run_candidate(request, lock_fds)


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
            process_request(args.request, (lock.fileno(),))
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
