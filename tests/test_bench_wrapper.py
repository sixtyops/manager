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


def test_rust_release_keeps_bench_evidence_gate():
    workflow = (REPO / ".github" / "workflows" / "release.yml").read_text()
    assert "verify-release-bench" in workflow
    assert "scripts/verify_release_bench.py" in workflow
    assert "needs.verify-release-bench.outputs.digest" in workflow
    assert "scripts/bench/readonly-tests.txt" not in workflow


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
    access = _access_file(tmp_path / "manager.env", "Manager password: q7\n")
    result, _ = _run_ntp_dry_run(tmp_path, legacy=access)
    assert result.returncode == 2
    assert "value is too short" in result.stdout + result.stderr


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


@pytest.mark.parametrize("writer", ["hardware-acceptance"])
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
            "scripts/bench/manager_login.py",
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
        assert "input_validation: PASS" not in result.stdout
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


def _run_ntp_dry_run(tmp_path, *, manager=None, ap=None, legacy=None, python_stub=None, env_extra=None):
    base_env, repo, head = _make_bench_repo(tmp_path)
    calls = tmp_path / "calls"
    rustc = tmp_path / "rustc"
    rustc.write_text("#!/bin/sh\nprintf 'rustc mock-version\\nhost: mock-host\\n'\n")
    rustc.chmod(0o755)
    stub = python_stub or (tmp_path / "python")
    if python_stub is None:
        stub.write_text("""#!/bin/sh
printf '%s\\n' "$3" >> "$BENCH_CALLS_FILE"
case "$3" in
    build) touch "$7"; chmod 700 "$7" ;;
    run) cat >/dev/null ;;
esac
""")
        stub.chmod(0o755)
    env = {**base_env, "PATH": f"{tmp_path}:{base_env['PATH']}",
           "SIXTYOPS_BENCH_PYTHON": str(stub), "BENCH_CALLS_FILE": str(calls),
           "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "out")}
    if manager is not None:
        env["SIXTYOPS_BENCH_MANAGER_ACCESS_FILE"] = str(manager)
    if ap is not None:
        env["SIXTYOPS_BENCH_AP_ACCESS_FILE"] = str(ap)
    if legacy is not None:
        env["SIXTYOPS_BENCH_ACCESS_FILE"] = str(legacy)
    if env_extra is not None:
        env.update(env_extra)
    result = subprocess.run([str(WRAPPER), head, "--mode", "rust-scheduled-ntp", "--dry-run"], cwd=repo,
                            env=env, capture_output=True, text=True, timeout=60)
    return result, calls


def test_wrapper_accepts_separate_ap_source_and_does_not_source_values(tmp_path):
    marker = tmp_path / "must-not-exist"
    ap = _access_file(tmp_path / "ap.env",
                      f"AP IP: 192.0.2.20\nShared device username: synthetic-user\n"
                      f"Shared device password: $(touch {marker})\n")

    result, calls = _run_ntp_dry_run(tmp_path, ap=ap)

    assert result.returncode == 0, result.stderr
    assert "input_validation: PASS" in result.stdout
    assert not marker.exists()
    assert "synthetic-user" not in result.stdout + result.stderr


def test_wrapper_keeps_legacy_single_file_for_ap_mode(tmp_path):
    legacy = _access_file(tmp_path / "legacy.env",
                          "AP IP: 192.0.2.20\nShared device username: synthetic-user\n"
                          "Shared device password: synthetic-password\n")

    result, calls = _run_ntp_dry_run(tmp_path, legacy=legacy)

    assert result.returncode == 0, result.stderr
    assert "input_validation: PASS" in result.stdout


@pytest.mark.parametrize("source", ["ap", "legacy"])
def test_wrapper_accepts_scheduled_ntp_fields_in_shared_access_file(tmp_path, source):
    access = _access_file(tmp_path / "shared.env",
                          "AP IP: 192.0.2.20\nShared device username: synthetic-user\n"
                          "Shared device password: synthetic-password\n"
                          "AP model: TNA-301\nAP firmware: 1.2.3\nNTP server: ntp.example.invalid\n")

    result, calls = _run_ntp_dry_run(tmp_path, **{source: access})

    assert result.returncode == 0, result.stdout + result.stderr
    assert "input_validation: PASS" in result.stdout


@pytest.mark.parametrize("contents", [
    "AP IP: 192.0.2.20\nAP IP: 192.0.2.21\n",
    "Manager URL: https://example.invalid\n",
])
def test_wrapper_rejects_duplicate_and_wrong_source_keys_before_lane(tmp_path, contents):
    ap = _access_file(tmp_path / "ap.env", contents)

    result, calls = _run_ntp_dry_run(tmp_path, ap=ap)

    output = result.stdout + result.stderr
    assert result.returncode == 2
    assert "REFUSED" in output
    assert "input_validation: PASS" not in output
    assert "input_validation: FAIL" in output
    assert "example.invalid" not in output


def test_wrapper_rejects_access_source_mode_other_than_600_or_400(tmp_path):
    ap = _access_file(tmp_path / "ap.env", "AP IP: 192.0.2.20\n", mode=0o640)

    result, calls = _run_ntp_dry_run(tmp_path, ap=ap)

    assert result.returncode == 2
    assert "mode must be 600 or 400" in result.stderr
    assert "input_validation: PASS" not in result.stdout


def test_wrapper_rejects_nonowned_source_when_chown_is_available(tmp_path):
    if os.geteuid() != 0:
        pytest.skip("changing file ownership requires root")
    ap = _access_file(tmp_path / "ap.env", "AP IP: 192.0.2.20\n")
    os.chown(ap, 65534, 65534)

    result, calls = _run_ntp_dry_run(tmp_path, ap=ap)

    assert result.returncode == 2
    assert "not owned by the current user" in result.stderr
    assert "input_validation: PASS" not in result.stdout
