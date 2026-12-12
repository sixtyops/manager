"""Static and refusal checks for the read-only bench wrapper.

These tests never load real credentials and never contact a device.
"""

import fcntl
import os
import re
import subprocess
import sys
from pathlib import Path

import pytest

from scripts.bench import acceptance_lock

REPO = Path(__file__).resolve().parents[1]
WRAPPER = REPO / "scripts" / "bench" / "run-readonly-bench.sh"
READONLY_TESTS = REPO / "scripts" / "bench" / "readonly-tests.txt"
DESELECT_TESTS = REPO / "scripts" / "bench" / "readonly-deselect.txt"

# Integration files that change devices or Manager state. None of them may
# be in the wrapper allowlist.
WRITE_TESTS = {
    "tests/integration/test_firmware.py",
    "tests/integration/test_config_push.py",
    "tests/integration/test_config_backup_restore.py",
    "tests/integration/test_radius_live.py",
    "tests/integration/test_live_crud.py",
    "tests/integration/test_sso_live.py",
    "tests/integration/test_manager_backup.py",
}

# The only POST targets an allowlisted test may call. Each starts a poll
# that the Manager scheduler also runs.
ALLOWED_POSTS = {
    "/api/aps/{ip}/poll",
    "/api/switches/{ip}/poll",
    "/api/configs/{ip}/poll",
    "/api/topology/refresh",
}

PORTAL_TEST = "tests/integration/test_system_surface.py::test_device_portal_surfaces_ap_switch_and_cpe"


def _read_list(path):
    return [line.strip() for line in path.read_text().splitlines() if line.strip()]


def _run(sha, tmp_path):
    marker = tmp_path / "sourced"
    access = tmp_path / "access.env"
    access.write_text(f"Manager password: do-not-print\n$(touch '{marker}')\n")
    access.chmod(0o600)
    result = subprocess.run(
        [str(WRAPPER), sha],
        cwd=REPO,
        env={"PATH": "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin", "HOME": str(tmp_path),
             "SIXTYOPS_BENCH_ACCESS_FILE": str(access),
             "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out")},
        capture_output=True,
        text=True,
        timeout=60,
    )
    return result, marker, access


def test_wrapper_refuses_wrong_sha_before_loading_access_file(tmp_path):
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=REPO, capture_output=True, text=True, check=True).stdout.strip()
    wrong = head[:-1] + ("0" if head[-1] != "0" else "1")

    result, marker, access = _run(wrong, tmp_path)

    assert result.returncode == 2
    assert "REFUSED" in result.stderr
    assert f"not {wrong}" in result.stderr
    assert not marker.exists(), "the access file was loaded before the SHA check"
    output = result.stdout + result.stderr
    assert "do-not-print" not in output
    assert str(access) not in output
    assert not (tmp_path / "out").exists()


def test_wrapper_refuses_short_sha(tmp_path):
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=REPO, capture_output=True, text=True, check=True).stdout.strip()

    result, marker, _ = _run(head[:12], tmp_path)

    assert result.returncode == 2
    assert "full 40-character" in result.stderr
    assert not marker.exists()


@pytest.mark.parametrize("manager_url", [
    "https://sixtyops-dev.infra.treehouse.mn",
    "https://other.example",
])
@pytest.mark.parametrize("mode", ["integration", "lab-update"])
def test_wrapper_checks_manager_host_before_login(tmp_path, manager_url, mode):
    base_env, repo, head = _make_bench_repo(tmp_path)
    bench_dir = repo / "scripts/bench"
    bench_dir.mkdir(parents=True)
    for source in (WRAPPER, REPO / "scripts/bench/manager_login.py", READONLY_TESTS, DESELECT_TESTS):
        target = bench_dir / source.name
        target.write_bytes(source.read_bytes())
    (bench_dir / WRAPPER.name).chmod(0o755)
    subprocess.run(["git", "add", "scripts"], cwd=repo, env=base_env, check=True)
    subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.com",
                    "-c", "commit.gpgsign=false", "commit", "-q", "-m", "fixture"], cwd=repo,
                   env=base_env, check=True)
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, capture_output=True, text=True, check=True).stdout.strip()
    access = tmp_path / "access.env"
    access.write_text(f"Manager URL: {manager_url}\nManager CA file: /tmp/manager-ca.pem\n"
                      "Manager username: devtest\nManager password: private-value\n"
                      "AP IP: 192.0.2.10\nTNS-100 IP: 192.0.2.11\n"
                      "Shared device username: bench-user\nShared device password: bench-pass\n"
                      "303L SM IP: 192.0.2.12\n")
    access.chmod(0o600)
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    login_marker = tmp_path / "login-called"
    shim = bin_dir / "python3"
    shim.write_text(f"#!/bin/sh\ncase \"$1\" in */manager_login.py) touch '{login_marker}'; exit 1 ;; -c) exit 0 ;; esac\nexec {sys.executable} \"$@\"\n")
    shim.chmod(0o700)
    ssh_marker = tmp_path / "ssh-called"
    ssh_stub = bin_dir / "ssh"
    ssh_stub.write_text(f"#!/bin/sh\ntouch '{ssh_marker}'\nexit 1\n")
    ssh_stub.chmod(0o700)
    args = [str(bench_dir / WRAPPER.name), head]
    if mode == "lab-update":
        args.extend(["--mode", mode, "--firmware-file", "release.bin"])
    result = subprocess.run(
        args, cwd=repo,
        env={"PATH": f"{bin_dir}:/usr/bin:/bin", "HOME": str(tmp_path),
             "SIXTYOPS_BENCH_PYTHON": str(shim),
             "SIXTYOPS_BENCH_DEV_HOST_ALIAS": "synthetic-host",
             "SIXTYOPS_BENCH_ACCESS_FILE": str(access),
             "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out")},
        capture_output=True, text=True, timeout=60,
    )
    assert result.returncode == 2
    output = result.stdout + result.stderr
    if manager_url.endswith("sixtyops-dev.infra.treehouse.mn"):
        assert "stored bench login for Manager dev is rejected" in output
        assert login_marker.exists()
        assert not ssh_marker.exists()
    else:
        assert "the Manager URL is not the authorized dev host" in output
        assert not login_marker.exists()
    assert "private-value" not in output
    assert "== lane:" not in result.stdout


def test_allowlist_has_no_write_test():
    allowlist = _read_list(READONLY_TESTS)

    assert allowlist, "the allowlist is empty"
    assert not set(allowlist) & WRITE_TESTS
    for path in allowlist:
        assert (REPO / path).is_file(), f"{path} does not exist"
        source = (REPO / path).read_text()
        for verb in ("put", "delete", "patch"):
            assert not re.search(rf"\.{verb}\(", source), f"{path} calls .{verb}()"
            assert f'"{verb.upper()}"' not in source, f"{path} sends {verb.upper()}"
        posts = re.findall(r'\.post\(\s*f?"([^"]+)"', source)
        posts += re.findall(r'"POST",\s*f?"([^"]+)"', source)
        post_calls = len(re.findall(r"\.post\(", source)) + source.count('"POST"')
        assert len(posts) == post_calls, f"{path} has a POST with a target this test cannot read"
        for target in posts:
            assert target in ALLOWED_POSTS, f"{path} posts to {target}"


def test_portal_credential_test_is_deselected():
    assert PORTAL_TEST in _read_list(DESELECT_TESTS)


def test_bench_and_release_share_the_readonly_allowlist():
    wrapper = WRAPPER.read_text()
    workflow = (REPO / ".github" / "workflows" / "release.yml").read_text()
    assert '"$bench_dir/readonly-tests.txt"' in wrapper
    assert '"$bench_dir/readonly-deselect.txt"' in wrapper
    assert "scripts/bench/readonly-tests.txt" in workflow
    assert "scripts/bench/readonly-deselect.txt" in workflow


def test_wrapper_has_no_tracing_or_environment_dump():
    code = [
        line for line in WRAPPER.read_text().splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]
    for line in code:
        assert not re.search(r"\bset\s+-[a-z]*x", line), line
        assert not re.search(r"\b(printenv|declare\s+-p|export\s+-p|typeset\s+-p)\b", line), line
        assert not re.search(r"(^|[|;&]\s*)env\s*($|[|;&])", line.strip()), line


def test_wrapper_extracts_archive_from_file_not_pipe():
    source = WRAPPER.read_text()

    assert 'git archive "$source_sha" > "$archive_file"' in source
    assert 'tar -x -f "$archive_file" -C "$code_dir"' in source
    assert 'git archive HEAD | tar' not in source


def test_wrapper_parses_access_file_and_never_sources_it():
    source = WRAPPER.read_text()
    assert not re.search(r"^\s*(\.|source)\s+\"?\$access_file", source, re.MULTILINE)
    assert 'done < "$access_file"' in source


def test_wrapper_refuses_unknown_mode(tmp_path):
    result = subprocess.run(
        [str(WRAPPER), "0" * 40, "--mode", "firmware"],
        cwd=REPO, capture_output=True, text=True, timeout=60,
    )
    assert result.returncode == 2
    assert "unknown mode" in result.stderr


def test_wrapper_refuses_short_access_value(tmp_path):
    # redact.py does not replace values shorter than 3 characters, so the
    # wrapper must stop before it runs a mode.
    base_env = {"PATH": "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin", "HOME": str(tmp_path)}
    repo = tmp_path / "repo"
    repo.mkdir()
    (repo / "README").write_text("bench\n")
    for cmd in (
        ["git", "init", "-q"],
        ["git", "add", "README"],
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false",
         "commit", "-q", "-m", "init"],
        ["git", "update-ref", "refs/remotes/origin/main", "HEAD"],
    ):
        subprocess.run(cmd, cwd=repo, env=base_env, check=True, capture_output=True)
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, env=base_env,
                          capture_output=True, text=True, check=True).stdout.strip()
    access = tmp_path / "access.env"
    access.write_text("Manager URL: https://sixtyops-dev.infra.treehouse.mn\n"
                      "Manager username: bench-user\nManager password: q7\n")
    access.chmod(0o600)
    # A stub Python passes the dependency check. The refusal must come first,
    # so no lane runs with this stub.
    stub = tmp_path / "python"
    stub.write_text("#!/bin/sh\nexit 0\n")
    stub.chmod(0o755)

    result = subprocess.run(
        [str(WRAPPER), head],
        cwd=repo,
        env={**base_env, "SIXTYOPS_BENCH_ACCESS_FILE": str(access),
             "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out"),
             "SIXTYOPS_BENCH_PYTHON": str(stub)},
        capture_output=True, text=True, timeout=60,
    )

    output = result.stdout + result.stderr
    assert result.returncode == 2
    assert "value is too short" in output
    assert "== lane:" not in output
    assert "q7" not in output
    assert "bench-user" not in output


def _make_bench_repo(tmp_path, *, live_wrapper=False, archive_paths=(), test_source=None):
    base_env = {"PATH": "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin", "HOME": str(tmp_path)}
    repo = tmp_path / "repo"
    repo.mkdir()
    (repo / "README").write_text("bench\n")
    if live_wrapper:
        wrapper = repo / WRAPPER.relative_to(REPO)
        wrapper.parent.mkdir(parents=True)
        wrapper.write_bytes(WRAPPER.read_bytes())
        (wrapper.parent / "acceptance_lock.py").touch()
    for path in archive_paths:
        target = repo / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes((REPO / path).read_bytes())
    if test_source is not None:
        (repo / "acceptance/hardware/test_live.py").write_text(test_source)
    for cmd in (
        ["git", "init", "-q"],
        ["git", "add", "."],
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"],
        ["git", "update-ref", "refs/remotes/origin/main", "HEAD"],
    ):
        subprocess.run(cmd, cwd=repo, env=base_env, check=True, capture_output=True)
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, env=base_env,
                          capture_output=True, text=True, check=True).stdout.strip()
    return base_env, repo, head


@pytest.mark.parametrize("changed_path", [
    "scripts/bench/run-readonly-bench.sh",
    "acceptance/hardware/dev_bench.py",
    "acceptance/conftest.py",
    "conftest.py",
    "pyproject.toml",
    "invoked wrapper",
    None,
])
def test_live_wrapper_refuses_candidate_bench_changes_or_missing_reservation(tmp_path, changed_path):
    env, repo, _ = _make_bench_repo(tmp_path, live_wrapper=True)

    def git(*args):
        return subprocess.run(["git", *args], cwd=repo, env=env, check=True,
                              capture_output=True, text=True).stdout.strip()

    def commit():
        git("add", ".")
        git("-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false",
            "commit", "-q", "-m", "bench fixture")

    reservation = []
    invoked_wrapper = WRAPPER
    if changed_path == "invoked wrapper":
        invoked_wrapper = tmp_path / WRAPPER.name
        invoked_wrapper.write_bytes(WRAPPER.read_bytes() + b"\n")
        invoked_wrapper.chmod(0o755)
        reservation = ["--owner-reservation", "offline-proof"]
    elif changed_path:
        changed = repo / changed_path
        changed.parent.mkdir(parents=True, exist_ok=True)
        with changed.open("a") as file:
            file.write("\n# Candidate change\n")
        commit()
        reservation = ["--owner-reservation", "offline-proof"]

    result = subprocess.run(
        [str(invoked_wrapper), git("rev-parse", "HEAD"), "--mode", "hardware-acceptance", *reservation],
        cwd=repo, env=env, capture_output=True, text=True, timeout=10,
    )
    assert result.returncode == 2
    expected = {
        "invoked wrapper": "the live wrapper differs from merged origin/main",
        None: "requires --owner-reservation RUN",
    }.get(changed_path, "live bench code or pytest hooks differ from merged origin/main")
    assert expected in result.stderr


@pytest.mark.parametrize("writer", ["firmware integration", "PoE", "lab-update", "hardware-acceptance"])
def test_bench_writer_refuses_after_recovery_holder_dies(tmp_path, writer):
    _local_lock_shim(tmp_path)
    env = {**os.environ, "HOME": str(tmp_path), "PATH": f"{tmp_path}:{os.environ['PATH']}",
           "dev_host": "fake-host", "bench_dir": str(WRAPPER.parent)}
    docs = (REPO / "docs/dev-hardware-validation.md").read_text()
    manual_command = docs.split("### Reserve the shared bench", 1)[1].split("```sh\n", 1)[1].split("```", 1)[0]
    with subprocess.Popen(["bash", "-c", manual_command.replace("ssh -T", "exec ssh -T")],
                          cwd=REPO, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as holder:
        try:
            assert holder.stdout.readline() == b"ACQUIRED\n"
            assert acceptance_lock.exchange(holder.stdout.fileno(), holder.stdin.fileno(),
                                            "reserve", {"snapshot": 1})
        finally:
            holder.kill()
            holder.wait(timeout=5)

    if writer in ("firmware integration", "PoE"):
        section = "### Lab firmware authority" if writer == "firmware integration" else "### Power-cycle"
        procedure = docs.split(section, 1)[1].split("\n### ", 1)[0]
        assert "(#reserve-the-shared-bench)" in procedure
        command = manual_command
    else:
        wrapper = WRAPPER.read_text()
        lock_functions = wrapper.split('dev_lock_pid=""', 1)[1].split("redacted_status() {", 1)[0]
        lane = wrapper.split(f"\n    {writer})\n", 1)[1].split(";;", 1)[0]
        assert 'acquire_dev_hardware_lock "$SIXTYOPS_BENCH_DEV_HOST_ALIAS"' in lane
        command = 'dev_lock_pid=""' + lock_functions + '\nacquire_dev_hardware_lock "$dev_host"'
    result = subprocess.run(["bash", "-c", command], cwd=REPO, env=env, input="",
                            capture_output=True, text=True, timeout=10)
    assert result.returncode == 1
    assert "ACQUIRED" not in result.stdout


def _local_lock_shim(tmp_path):
    ssh = tmp_path / "ssh"
    ssh.write_text(
        f"#!{sys.executable}\n"
        "import fcntl, os, shlex, sys\n"
        "assert sys.argv[1:3] == ['-T', 'fake-host']\n"
        "if sys.argv[3] == 'hostname':\n"
        "    print('manager-dev01')\n"
        "    sys.exit(0)\n"
        "flock, option, path, python, *args = shlex.split(sys.argv[3])\n"
        "assert (flock, option, path, python) == "
        "('flock', '-n', '/var/lock/sixtyops-dev-hardware.lock', 'python3')\n"
        "fd = os.open(os.path.join(os.environ['HOME'], 'bench.lock'), os.O_CREAT | os.O_RDWR, 0o600)\n"
        "fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)\n"
        "os.set_inheritable(fd, True)\n"
        "os.execv(sys.executable, [sys.executable, *args])\n"
    )
    ssh.chmod(0o700)


def _access_file(path, contents, mode=0o600):
    path.write_text(contents)
    path.chmod(mode)
    return path


def test_live_wrapper_passes_lock_pipes_to_pytest(tmp_path):
    tmp_path = tmp_path.resolve()
    env, repo, head = _make_bench_repo(
        tmp_path,
        live_wrapper=True,
        archive_paths=(
            "pyproject.toml",
            "acceptance/hardware/__init__.py",
            "acceptance/hardware/deadline.py",
            "acceptance/hardware/dev_bench.py",
            "acceptance/hardware/stage.py",
            "scripts/bench/acceptance_lock.py",
            "scripts/bench/lab_update.py",
            "scripts/bench/manager_login.py",
            "scripts/bench/readonly_stop.py",
            "scripts/bench/redact.py",
            "scripts/bench/trusted_api/client.py",
        ),
        test_source="""\
import os

from .dev_bench import from_environment
from .stage import LOCK_PATH


def test_lock():
    bench = from_environment()
    assert bench.has_lock(LOCK_PATH), "Dev hardware lock unavailable"
    assert bench.ready()
    assert bench.has_lock(LOCK_PATH)
    assert all(not os.get_inheritable(fd) for fd in bench.fds)
    print("Lock challenge passed")
""",
    )
    manager = _access_file(tmp_path / "manager.env",
                           "Manager URL: https://sixtyops-dev.infra.treehouse.mn\n"
                           "Manager CA file: /tmp/ca.pem\nManager username: fake-user\n"
                           "Manager password: fake-manager-pass\n")
    ap = _access_file(tmp_path / "ap.env",
                      f"AP IP: 192.0.2.20\nAP serial: fake-serial\nAP certificate SHA256: {'a' * 64}\n"
                      "Shared device username: fake-user\nShared device password: fake-ap-pass\n"
                      "AP owner reservation: 192.0.2.20 fake-serial offline-proof\n")
    _local_lock_shim(tmp_path)

    result = subprocess.run(
        [str(WRAPPER), head, "--mode", "hardware-acceptance", "--owner-reservation", "offline-proof"],
        cwd=repo, capture_output=True, text=True, timeout=15,
        env={**env, "PATH": f"{tmp_path}:{env['PATH']}",
             "SIXTYOPS_BENCH_MANAGER_ACCESS_FILE": str(manager),
             "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(ap),
             "SIXTYOPS_BENCH_DEV_HOST_ALIAS": "fake-host",
             "SIXTYOPS_BENCH_PYTHON": sys.executable,
             "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out")},
    )

    assert result.returncode == 0, result.stdout + result.stderr
    assert "Lock challenge passed" in result.stdout
    assert "overall: PASS" in result.stdout
    with (tmp_path / "bench.lock").open("rb") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    assert not (tmp_path / ".local/state/sixtyops-bench/dev-hardware-recovery.jsonl").exists()


@pytest.mark.parametrize("entry,accepted", [
    ("", False),
    ("192.0.2.20 fake-serial another-run", False),
    ("192.0.2.21 fake-serial offline-proof", False),
    ("192.0.2.20 other-serial offline-proof", False),
    ("192.0.2.20 fake-serial offline-proof", True),
])
def test_live_wrapper_checks_protected_reservation_before_ssh(tmp_path, entry, accepted):
    tmp_path = tmp_path.resolve()
    env, repo, head = _make_bench_repo(tmp_path, live_wrapper=True)
    manager = _access_file(tmp_path / "manager.env",
                           "Manager URL: https://sixtyops-dev.infra.treehouse.mn\n"
                           "Manager CA file: /tmp/ca.pem\nManager username: fake-user\n"
                           "Manager password: fake-manager-pass\n")
    ap = _access_file(tmp_path / "ap.env",
                      "AP IP: 192.0.2.20\nAP serial: fake-serial\nAP certificate SHA256: fake-cert\n"
                      "Shared device username: fake-user\nShared device password: fake-ap-pass\n"
                      + (f"AP owner reservation: {entry}\n" if entry else ""))
    ssh_stub = tmp_path / "ssh"
    ssh_stub.write_text('#!/bin/sh\nprintf "%s\\n" "$*" > "$SSH_CALLS"\nexit 1\n')
    ssh_stub.chmod(0o755)
    calls = tmp_path / "ssh-calls"
    result = subprocess.run(
        [str(WRAPPER), head, "--mode", "hardware-acceptance", "--owner-reservation", "offline-proof"],
        cwd=repo, capture_output=True, text=True, timeout=10,
        env={**env, "PATH": f"{tmp_path}:{env['PATH']}", "SSH_CALLS": str(calls),
             "SIXTYOPS_BENCH_MANAGER_ACCESS_FILE": str(manager),
             "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(ap),
             "SIXTYOPS_BENCH_DEV_HOST_ALIAS": "fake-host",
             "SIXTYOPS_BENCH_PYTHON": "/usr/bin/true",
             "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out")},
    )
    output = result.stdout + result.stderr
    if accepted:
        assert result.returncode == 1, output
        assert calls.read_text().splitlines() == ["-T fake-host hostname"]
    else:
        assert result.returncode == 2, output
        assert "the protected owner reservation does not match the selected AP and run" in output
        assert not calls.exists()
    assert "fake-ap-pass" not in output
    assert "fake-manager-pass" not in output


@pytest.mark.parametrize("redact_status,tee_status,expected_status", [(0, 0, 0), (17, 0, 17), (0, 19, 19)])
def test_live_wrapper_rejects_failed_output_pipeline(tmp_path, redact_status, tee_status, expected_status):
    tmp_path = tmp_path.resolve()
    env, repo, head = _make_bench_repo(tmp_path, live_wrapper=True)
    manager = _access_file(tmp_path / "manager.env",
                           "Manager URL: https://sixtyops-dev.infra.treehouse.mn\n"
                           "Manager CA file: /tmp/ca.pem\nManager username: fake-user\n"
                           "Manager password: fake-manager-pass\n")
    ap = _access_file(tmp_path / "ap.env",
                      "AP IP: 192.0.2.20\nAP serial: fake-serial\nAP certificate SHA256: fake-cert\n"
                      "Shared device username: fake-user\nShared device password: fake-ap-pass\n"
                      "AP owner reservation: 192.0.2.20 fake-serial offline-proof\n")
    ssh = tmp_path / "ssh"
    ssh.write_text('#!/bin/sh\ncase "$3" in\n'
                   "  hostname) echo manager-dev01 ;;\n"
                   "  flock*) echo ACQUIRED; cat >/dev/null ;;\n"
                   "  *) exit 90 ;;\nesac\n")
    python = tmp_path / "python"
    python.write_text('#!/bin/sh\ncase "$2" in\n'
                      f"  */redact.py) cat; exit {redact_status} ;;\n"
                      '  -c) case "$3" in *pytest.main*) echo "fake pytest passed" >&2 ;; esac ;;\n'
                      "  *) exit 91 ;;\nesac\n")
    tee = tmp_path / "tee"
    tee.write_text(f'#!/bin/sh\n/usr/bin/tee "$@" || exit $?\nexit {tee_status}\n')
    for stub in (ssh, python, tee):
        stub.chmod(0o700)
    output_dir = tmp_path / "out"

    result = subprocess.run(
        [str(WRAPPER), head, "--mode", "hardware-acceptance", "--owner-reservation", "offline-proof"],
        cwd=repo, capture_output=True, text=True, timeout=10,
        env={**env, "PATH": f"{tmp_path}:{env['PATH']}",
             "SIXTYOPS_BENCH_MANAGER_ACCESS_FILE": str(manager),
             "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(ap),
             "SIXTYOPS_BENCH_DEV_HOST_ALIAS": "fake-host",
             "SIXTYOPS_BENCH_PYTHON": str(python),
             "SIXTYOPS_BENCH_SUMMARY_DIR": str(output_dir)},
    )

    assert "fake pytest passed" in result.stdout
    assert result.returncode == expected_status, result.stdout + result.stderr
    summary = next(output_dir.glob("*.summary.txt")).read_text()
    expected_result = "PASS" if expected_status == 0 else f"FAIL (exit {expected_status})"
    assert f"overall: {expected_result}\n" in summary


def _run_local_poll(tmp_path, *, manager=None, ap=None, legacy=None, python_stub=None, env_extra=None):
    base_env, repo, head = _make_bench_repo(tmp_path)
    calls = tmp_path / "calls"
    stub = python_stub or (tmp_path / "python")
    if python_stub is None:
        stub.write_text("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$BENCH_CALLS_FILE\"\n"
                        "case \"$1\" in *redact.py) cat; exit 0 ;; esac\n"
                        "case \"$1\" in *readonly_poll.py) echo 'readonly-poll: DONE' ;; esac\nexit 0\n")
        stub.chmod(0o755)
    env = {**base_env, "SIXTYOPS_BENCH_PYTHON": str(stub), "BENCH_CALLS_FILE": str(calls),
           "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out")}
    if manager is not None:
        env["SIXTYOPS_BENCH_MANAGER_ACCESS_FILE"] = str(manager)
    if ap is not None:
        env["SIXTYOPS_BENCH_AP_ACCESS_FILE"] = str(ap)
    if legacy is not None:
        env["SIXTYOPS_BENCH_ACCESS_FILE"] = str(legacy)
    if env_extra is not None:
        env.update(env_extra)
    result = subprocess.run([str(WRAPPER), head, "--mode", "local-poll"], cwd=repo,
                            env=env, capture_output=True, text=True, timeout=60)
    return result, calls


def test_wrapper_accepts_separate_ap_source_and_does_not_source_values(tmp_path):
    marker = tmp_path / "must-not-exist"
    ap = _access_file(tmp_path / "ap.env",
                      f"AP IP: 192.0.2.20\nShared device username: synthetic-user\n"
                      f"Shared device password: $(touch {marker})\n")

    result, calls = _run_local_poll(tmp_path, ap=ap)

    assert result.returncode == 0, result.stderr
    assert "readonly_poll.py" in calls.read_text()
    assert not marker.exists()
    assert "synthetic-user" not in result.stdout + result.stderr


def test_wrapper_keeps_legacy_single_file_for_ap_mode(tmp_path):
    legacy = _access_file(tmp_path / "legacy.env",
                          "AP IP: 192.0.2.20\nShared device username: synthetic-user\n"
                          "Shared device password: synthetic-password\n")

    result, calls = _run_local_poll(tmp_path, legacy=legacy)

    assert result.returncode == 0, result.stderr
    assert "readonly_poll.py" in calls.read_text()


@pytest.mark.parametrize("source", ["ap", "legacy"])
def test_wrapper_accepts_scheduled_ntp_fields_in_shared_access_file(tmp_path, source):
    access = _access_file(tmp_path / "shared.env",
                          "AP IP: 192.0.2.20\nShared device username: synthetic-user\n"
                          "Shared device password: synthetic-password\n"
                          "AP model: TNA-301\nAP firmware: 1.2.3\nNTP server: ntp.example.invalid\n")

    result, calls = _run_local_poll(tmp_path, **{source: access})

    assert result.returncode == 0, result.stdout + result.stderr
    assert "readonly_poll.py" in calls.read_text()


def test_integration_uses_both_separate_sources_with_synthetic_values(tmp_path):
    base_env, repo, head = _make_bench_repo(tmp_path)
    manager = _access_file(tmp_path / "manager.env",
                            "Manager URL: https://sixtyops-dev.infra.treehouse.mn\n"
                            "Manager username: synthetic-manager\n"
                            "Manager password: synthetic-password\n")
    ap = _access_file(tmp_path / "ap.env",
                      "AP IP: 192.0.2.20\nTNS-100 IP: 192.0.2.21\n")
    calls = tmp_path / "calls"
    stub = tmp_path / "python"
    stub.write_text("#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$BENCH_CALLS_FILE\"\n"
                    "case \"$1\" in *redact.py) cat ;; esac\nexit 0\n")
    stub.chmod(0o755)
    result = subprocess.run(
        [str(WRAPPER), head, "--mode", "integration"], cwd=repo,
        env={**base_env, "SIXTYOPS_BENCH_MANAGER_ACCESS_FILE": str(manager),
             "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(ap),
             "SIXTYOPS_BENCH_PYTHON": str(stub), "BENCH_CALLS_FILE": str(calls),
             "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out")},
        capture_output=True, text=True, timeout=60)

    assert result.returncode == 0, result.stdout + result.stderr
    assert "-m pytest" in calls.read_text()
    assert "synthetic-manager" not in result.stdout + result.stderr
    assert "synthetic-password" not in result.stdout + result.stderr


def test_integration_requires_both_sources_before_pytest(tmp_path):
    base_env, repo, head = _make_bench_repo(tmp_path)
    ap = _access_file(tmp_path / "ap.env", "AP IP: 192.0.2.20\nTNS-100 IP: 192.0.2.21\n")
    calls = tmp_path / "calls"
    stub = tmp_path / "python"
    stub.write_text("#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$BENCH_CALLS_FILE\"\nexit 0\n")
    stub.chmod(0o755)
    result = subprocess.run(
        [str(WRAPPER), head, "--mode", "integration"], cwd=repo,
        env={**base_env, "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(ap),
             "SIXTYOPS_BENCH_PYTHON": str(stub), "BENCH_CALLS_FILE": str(calls)},
        capture_output=True, text=True, timeout=60)

    assert result.returncode == 2
    assert "Manager and AP access sources are required" in result.stdout + result.stderr
    assert not calls.exists() or "-m pytest" not in calls.read_text()


@pytest.mark.parametrize("contents", [
    "AP IP: 192.0.2.20\nAP IP: 192.0.2.21\n",
    "Manager URL: https://example.invalid\n",
])
def test_wrapper_rejects_duplicate_and_wrong_source_keys_before_lane(tmp_path, contents):
    ap = _access_file(tmp_path / "ap.env", contents)

    result, calls = _run_local_poll(tmp_path, ap=ap)

    output = result.stdout + result.stderr
    assert result.returncode == 2
    assert "REFUSED" in output
    assert "== lane:" not in output
    assert not calls.exists() or "readonly_poll.py" not in calls.read_text()
    assert "example.invalid" not in output


@pytest.mark.parametrize("bad_path", ["symlink-file", "symlink-parent", "inside-repo", "directory"])
def test_wrapper_rejects_unsafe_access_source_path(tmp_path, bad_path):
    base_env, repo, head = _make_bench_repo(tmp_path)
    safe = _access_file(tmp_path / "safe.env", "AP IP: 192.0.2.20\n")
    if bad_path == "symlink-file":
        access = tmp_path / "alias.env"
        access.symlink_to(safe)
    elif bad_path == "symlink-parent":
        parent = tmp_path / "alias-dir"
        parent.symlink_to(tmp_path, target_is_directory=True)
        access = parent / safe.name
    elif bad_path == "inside-repo":
        access = repo / ".git" / "inside.env"
        access.write_text("AP IP: 192.0.2.20\n")
        access.chmod(0o600)
    else:
        access = tmp_path / "directory"
        access.mkdir()
    result = subprocess.run([str(WRAPPER), head, "--mode", "local-poll"], cwd=repo,
                            env={**base_env, "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(access)},
                            capture_output=True, text=True, timeout=60)
    assert result.returncode == 2
    assert "REFUSED" in result.stderr
    assert str(access) not in result.stdout + result.stderr


def test_wrapper_rejects_access_source_mode_other_than_600_or_400(tmp_path):
    ap = _access_file(tmp_path / "ap.env", "AP IP: 192.0.2.20\n", mode=0o640)

    result, calls = _run_local_poll(tmp_path, ap=ap)

    assert result.returncode == 2
    assert "mode must be 600 or 400" in result.stderr
    assert not calls.exists()


def test_wrapper_rejects_nonowned_source_when_chown_is_available(tmp_path):
    if os.geteuid() != 0:
        pytest.skip("changing file ownership requires root")
    ap = _access_file(tmp_path / "ap.env", "AP IP: 192.0.2.20\n")
    os.chown(ap, 65534, 65534)

    result, calls = _run_local_poll(tmp_path, ap=ap)

    assert result.returncode == 2
    assert "not owned by the current user" in result.stderr
    assert not calls.exists()


def test_wrapper_fails_closed_on_missing_fields_before_lane(tmp_path):
    ap = _access_file(tmp_path / "ap.env", "AP IP: 192.0.2.20\n")

    result, calls = _run_local_poll(tmp_path, ap=ap)

    assert result.returncode == 2
    assert "required access fields are missing" in result.stdout + result.stderr
    assert "== lane:" not in result.stdout + result.stderr
    assert not calls.exists() or "readonly_poll.py" not in calls.read_text()


def test_inherited_ap_values_do_not_fill_missing_ap_file_fields(tmp_path):
    ap = _access_file(tmp_path / "ap.env", "AP IP: 192.0.2.20\n")
    inherited = {
        "SIXTYOPS_TEST_AP_IP": "198.51.100.20",
        "SIXTYOPS_TEST_CONFIG_AP_IP": "198.51.100.20",
        "SIXTYOPS_BENCH_AP_IP": "198.51.100.20",
        "SIXTYOPS_BENCH_AP_USER": "synthetic-inherited-user",
        "SIXTYOPS_BENCH_AP_PASS": "synthetic-inherited-password",
    }

    result, calls = _run_local_poll(tmp_path, ap=ap, env_extra=inherited)

    output = result.stdout + result.stderr
    assert result.returncode == 2
    assert "required access fields are missing" in output
    assert "== lane:" not in output
    assert "synthetic-inherited" not in output
    assert not calls.exists() or "readonly_poll.py" not in calls.read_text()


def test_inherited_manager_values_do_not_fill_missing_manager_file_fields(tmp_path):
    base_env, repo, head = _make_bench_repo(tmp_path)
    manager = _access_file(tmp_path / "manager.env",
                            "Manager URL: https://sixtyops-dev.infra.treehouse.mn\n"
                            "Manager username: synthetic-manager\n")
    ap = _access_file(tmp_path / "ap.env",
                      "AP IP: 192.0.2.20\nTNS-100 IP: 192.0.2.21\n")
    calls = tmp_path / "calls"
    stub = tmp_path / "python"
    stub.write_text("#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$BENCH_CALLS_FILE\"\nexit 0\n")
    stub.chmod(0o755)
    result = subprocess.run(
        [str(WRAPPER), head, "--mode", "integration"], cwd=repo,
        env={**base_env, "SIXTYOPS_BENCH_MANAGER_ACCESS_FILE": str(manager),
             "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(ap),
             "SIXTYOPS_TEST_PASS": "synthetic-inherited-password",
             "SIXTYOPS_BENCH_PYTHON": str(stub), "BENCH_CALLS_FILE": str(calls)},
        capture_output=True, text=True, timeout=60)

    output = result.stdout + result.stderr
    assert result.returncode == 2
    assert "required access fields are missing" in output
    assert "synthetic-inherited-password" not in output
    assert not calls.exists() or "-m pytest" not in calls.read_text()


@pytest.mark.parametrize(("duration_args", "expected"), [([], "3"), (["--duration-min", "9"], "9")])
def test_session_proof_duration_defaults_short_and_keeps_override(tmp_path, duration_args, expected):
    base_env = {"PATH": "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin", "HOME": str(tmp_path)}
    repo = tmp_path / "repo"
    repo.mkdir()
    (repo / "README").write_text("bench\n")
    for cmd in (
        ["git", "init", "-q"],
        ["git", "add", "README"],
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false",
         "commit", "-q", "-m", "init"],
        ["git", "update-ref", "refs/remotes/origin/main", "HEAD"],
    ):
        subprocess.run(cmd, cwd=repo, env=base_env, check=True, capture_output=True)
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, env=base_env,
                          capture_output=True, text=True, check=True).stdout.strip()
    access = tmp_path / "access.env"
    access.write_text("AP IP: 192.0.2.20\nShared device username: bench-user\n"
                      "Shared device password: bench-password\n")
    access.chmod(0o600)
    calls = tmp_path / "python-calls.txt"
    stub = tmp_path / "python"
    stub.write_text("#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$BENCH_CALLS_FILE\"\n"
                    "case \"$1\" in\n"
                    "  *redact.py) cat ;;\n"
                    "  *session_proof.py) echo 'session-proof: DONE' ;;\n"
                    "esac\nexit 0\n")
    stub.chmod(0o755)

    result = subprocess.run(
        [str(WRAPPER), head, "--mode", "session-proof", *duration_args],
        cwd=repo,
        env={**base_env, "SIXTYOPS_BENCH_ACCESS_FILE": str(access),
             "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out"),
             "SIXTYOPS_BENCH_PYTHON": str(stub), "BENCH_CALLS_FILE": str(calls)},
        capture_output=True, text=True, timeout=60,
    )

    assert result.returncode == 0, result.stderr
    session_call = next(line for line in calls.read_text().splitlines() if "session_proof.py" in line)
    assert f"--duration-min {expected}" in session_call


def test_lab_update_refuses_non_dev_url_and_missing_firmware_file(tmp_path):
    base_env, repo, head = _make_bench_repo(tmp_path)
    manager = _access_file(tmp_path / "manager.env",
                            "Manager URL: https://example.invalid\nManager CA file: /tmp/ca.pem\n"
                            "Manager username: synthetic-user\nManager password: synthetic-pass\n")
    ap = _access_file(tmp_path / "ap.env", "AP IP: 192.0.2.20\nShared device username: bench-user\n"
                      "Shared device password: bench-pass\n303L SM IP: 192.0.2.45\n")
    stub = tmp_path / "python"
    stub.write_text("#!/bin/sh\nexit 0\n")
    stub.chmod(0o755)
    common = {**base_env, "SIXTYOPS_BENCH_MANAGER_ACCESS_FILE": str(manager),
              "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(ap),
              "SIXTYOPS_BENCH_DEV_HOST_ALIAS": "synthetic-host",
              "SIXTYOPS_BENCH_PYTHON": str(stub),
              "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out")}
    bad_host = subprocess.run([str(WRAPPER), head, "--mode", "lab-update", "--firmware-file", "x.bin"],
                              cwd=repo, env=common, capture_output=True, text=True, timeout=60)
    missing_file = subprocess.run([str(WRAPPER), head, "--mode", "lab-update"],
                                   cwd=repo, env=common, capture_output=True, text=True, timeout=60)
    both_banks = subprocess.run([str(WRAPPER), head, "--mode", "lab-update",
                                 "--firmware-file", "x.bin", "--bank-mode", "both"],
                                cwd=repo, env=common, capture_output=True, text=True, timeout=60)
    assert bad_host.returncode == 2
    assert "not the authorized dev host" in bad_host.stdout + bad_host.stderr
    assert missing_file.returncode == 2
    assert "requires --firmware-file" in missing_file.stderr
    assert both_banks.returncode == 2
    assert "--bank-mode must be one" in both_banks.stderr


@pytest.mark.parametrize("host_matches,helper_fails,job_running,holder_confirms", [
    (True, False, False, True), (False, False, False, True),
    (True, True, False, True), (True, False, True, True),
    (True, False, False, False),
])
@pytest.mark.parametrize("approved_key", ["303L SM IP", "303X SM IP"])
def test_lab_update_validates_host_holds_and_releases_lock(
        tmp_path, host_matches, helper_fails, job_running, holder_confirms, approved_key):
    base_env, repo, head = _make_bench_repo(tmp_path)
    manager = _access_file(tmp_path / "manager.env",
                            "Manager URL: https://sixtyops-dev.infra.treehouse.mn\n"
                            "Manager CA file: /tmp/ca.pem\nManager username: synthetic-user\n"
                            "Manager password: synthetic-pass\n")
    ap = _access_file(tmp_path / "ap.env", "AP IP: 192.0.2.20\nShared device username: bench-user\n"
                      f"Shared device password: bench-pass\n{approved_key}: 192.0.2.45\n")
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    state = tmp_path / "lock-held"
    python_stub = tmp_path / "python"
    calls = tmp_path / "python-calls"
    python_stub.write_text("#!/bin/sh\ncase \"$1\" in *lab_update.py|*readonly_poll.py) echo \"$1\" >> \"$PYTHON_CALLS\" ;; esac\ncase \"$1\" in *lab_update.py) [ -e \"$LOCK_STATE\" ] || exit 90; echo 00000000000000000000000000000001 || exit 91; read -r reply || exit 92; exec >&2; [ \"$reply\" = 00000000000000000000000000000001 ] || exit 93; printf '%s\\n%s\\n' \"$SIXTYOPS_BENCH_SM_303L_IP\" \"$SIXTYOPS_BENCH_SM_303X_IP\" > \"$APPROVAL_OUT\"; if [ \"$JOB_RUNNING\" = 1 ]; then echo 'lab-update: FAIL: job still running; closing the SSH lock session'; exit 75; fi; [ \"$HELPER_FAIL\" = 1 ] && exit 1 ;; esac\nexit 0\n")
    python_stub.chmod(0o755)
    ssh_stub = bin_dir / "ssh"
    ssh_stub.write_text("#!/bin/sh\nif [ \"$1\" = -T ] && [ \"$3\" = hostname ]; then echo \"$SSH_HOSTNAME\"; exit 0; fi\n"
                        "if [ \"$1\" = -T ] && printf %s \"$3\" | grep -q '^flock -n /var/lock/sixtyops-dev-hardware.lock python3 -c '; then "
                        "echo \"$3\" > \"$LOCK_COMMAND\"; if [ \"$HOLDER_CONFIRMS\" != 1 ]; then echo DENIED; exit 1; fi; "
                        "touch \"$LOCK_STATE\"; trap 'rm -f \"$LOCK_STATE\"' EXIT; trap 'exit 0' TERM; echo ACQUIRED; cat; exit 0; fi\n")
    ssh_stub.chmod(0o755)
    bench_env = {**base_env, "PATH": f"{bin_dir}:/usr/bin:/bin", "PYTHON_CALLS": str(calls),
                 "LOCK_STATE": str(state), "LOCK_BUSY": "0",
                 "LOCK_COMMAND": str(tmp_path / "lock-command"), "HELPER_FAIL": "1" if helper_fails else "0",
                 "JOB_RUNNING": "1" if job_running else "0", "APPROVAL_OUT": str(tmp_path / "approval-out"),
                 "HOLDER_CONFIRMS": "1" if holder_confirms else "0",
                 "SSH_HOSTNAME": "manager-dev01" if host_matches else "other-host",
                 "SIXTYOPS_BENCH_MANAGER_ACCESS_FILE": str(manager),
                 "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(ap),
                 "SIXTYOPS_BENCH_DEV_HOST_ALIAS": "synthetic-host",
                 "SIXTYOPS_BENCH_PYTHON": str(python_stub),
                 "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out")}
    result = subprocess.run(
        [str(WRAPPER), head, "--mode", "lab-update", "--firmware-file", "release.bin"],
        cwd=repo,
        env=bench_env,
        capture_output=True, text=True, timeout=60)

    output = result.stdout + result.stderr
    if not host_matches:
        assert result.returncode == 1, output
        assert "SSH alias does not reach" in output
        assert not state.exists()
        assert not calls.exists()
    elif not holder_confirms:
        assert result.returncode == 1, output
        assert "shared dev hardware lock is held or unavailable" in output
        assert not calls.exists()
        assert not state.exists()
    elif helper_fails:
        assert result.returncode == 1
        assert not state.exists()
    elif job_running:
        assert result.returncode == 75
        assert "lab-update: FAIL: job still running; closing the SSH lock session" in output
        assert not state.exists()
    else:
        assert result.returncode == 0, output
        assert "lab_update.py" in calls.read_text()
        assert "readonly_poll.py" in calls.read_text()
        assert not state.exists()
        approved_values = [line for line in (tmp_path / "approval-out").read_text().splitlines() if line]
        assert approved_values == ["192.0.2.45"]
        assert "192.0.2.45" not in output
    if host_matches and holder_confirms and not job_running:
        assert "flock -n /var/lock/sixtyops-dev-hardware.lock python3" in (tmp_path / "lock-command").read_text()


@pytest.mark.parametrize("approval_lines", [
    "", "303L SM IP: \n303X SM IP: ",
])
@pytest.mark.parametrize("target", ["ap", "cpe"])
def test_lab_update_requires_nonempty_explicit_cpe_approval(tmp_path, approval_lines, target):
    base_env, repo, head = _make_bench_repo(tmp_path)
    manager = _access_file(tmp_path / "manager.env",
                            "Manager URL: https://sixtyops-dev.infra.treehouse.mn\n"
                            "Manager CA file: /tmp/ca.pem\nManager username: synthetic-user\n"
                            "Manager password: synthetic-pass\n")
    content = "AP IP: 192.0.2.20\nShared device username: bench-user\nShared device password: bench-pass\n"
    content += approval_lines + "\n"
    ap = _access_file(tmp_path / "ap.env", content)
    python_stub = tmp_path / "python"
    python_stub.write_text("#!/bin/sh\nexit 0\n")
    python_stub.chmod(0o755)
    result = subprocess.run(
        [str(WRAPPER), head, "--mode", "lab-update", "--firmware-file", "x.bin",
         "--target", target],
        cwd=repo,
        env={**base_env, "SIXTYOPS_BENCH_MANAGER_ACCESS_FILE": str(manager),
             "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(ap),
             "SIXTYOPS_BENCH_DEV_HOST_ALIAS": "synthetic-host",
             "SIXTYOPS_BENCH_PYTHON": str(python_stub),
             "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out")},
        capture_output=True, text=True, timeout=60)

    assert result.returncode == 2
    assert "requires at least one approved SM IP" in result.stdout + result.stderr
