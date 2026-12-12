"""Offline checks for the scheduled NTP wrapper."""

import os
import signal
import subprocess
import sys
import time

import pytest

from tests.test_bench_wrapper import WRAPPER, _make_bench_repo


@pytest.fixture
def bench(tmp_path, request):
    run_name = getattr(request, "param", "fixture-run")
    env, repo, head = _make_bench_repo(tmp_path)
    (repo / "rust").mkdir()
    bins = tmp_path / "bin"
    bins.mkdir()
    runtime = tmp_path / "runtime"
    runtime.mkdir()
    summary = tmp_path / "summary"
    access = tmp_path / "ap-access.txt"
    access.write_text(
        'AP IP: 192.0.2.21\nAP certificate SHA256: ' + 'ab' * 32 + '\n'
        'AP model: TNA-301\nAP firmware: 1.2.3\nAP serial: fixture-serial\n'
        'Shared device username: fake-user\nShared device password: fake-"password\\value\n'
        f'AP owner reservation: 192.0.2.21 fixture-serial {run_name}\n'
        'NTP server: ntp.example.invalid\n'
    )
    access.chmod(0o600)

    def executable(name, source):
        path = bins / name
        path.write_text(f"#!{sys.executable}\n{source}")
        path.chmod(0o700)
        return path

    executable("rustc", """import sys
print("rustc 1.100.1 fixture" if sys.argv[1] == "--version" else "host: fixture-host")
""")
    executable("cargo", f"""import json, os, pathlib, subprocess, sys
assert pathlib.Path.cwd() == pathlib.Path({str(repo / 'rust')!r})
assert sys.argv[1:8] == [
    "run", "--locked", "--features", "device-bench", "--example",
    "tachyon_scheduled_ntp_bench", "--config",
]
assert os.environ["MANAGER_BENCH_SHA"] == {head!r}
assert not any(key.startswith(("SIXTYOPS_", "TEST_")) for key in os.environ)
assert not list(pathlib.Path({str(runtime)!r}).rglob("input.json"))
pathlib.Path({str(tmp_path / 'built')!r}).touch()
runner = json.loads(sys.argv[8].split("=", 1)[1])
subprocess.run([*runner, {str(bins / 'example')!r}], check=True)
""")
    executable("example", f"""import json, os, pathlib, stat, sys, time
assert not any(key.startswith(("SIXTYOPS_", "MANAGER_")) for key in os.environ)
path = pathlib.Path(sys.stdin.readline().rstrip("\\n"))
assert sys.stdin.read() == ""
assert stat.S_IMODE(path.parent.stat().st_mode) == 0o700
assert stat.S_IMODE(path.stat().st_mode) == 0o600
data = json.loads(path.read_text())
proof = pathlib.Path(data["access_file"])
assert proof.parent == path.parent
assert stat.S_IMODE(proof.stat().st_mode) == 0o600
assert proof.read_text().splitlines() == [
    "AP IP: 192.0.2.21",
    "AP serial: fixture-serial",
    "AP owner reservation: 192.0.2.21 fixture-serial " + {run_name!r},
]
assert data["address"] == "192.0.2.21:443"
assert data["pin"] == [171] * 32
assert data["run_name"] == {run_name!r}
assert data["server"] == "ntp.example.invalid"
assert data["username"] == "fake-user"
assert data["password"] == 'fake-"password\\\\value'
missing = pathlib.Path({str(tmp_path / 'missing-evidence')!r})

def evidence(line):
    if sys.argv[1:] or not missing.exists() or not line.startswith(missing.read_text()):
        print(line)

evidence("SHA " + {head!r})
evidence("Target TNA-301 firmware 1.2.3")
print("hidden", data["address"], data["serial"], data["username"], json.dumps(data["password"]))
print("Reservation", data["run_name"])
if sys.argv[1:] == ["--dry-run"]:
    print("Dry run passed.")
else:
    assert not sys.argv[1:]
    if pathlib.Path({str(tmp_path / 'pause')!r}).exists():
        pathlib.Path({str(tmp_path / 'running')!r}).touch()
        time.sleep(30)
    evidence("Job 1")
    evidence("ap_pending -> held (required config gate evidence source unavailable)")
    evidence("State held")
    evidence("Outbound config write requests 0")
    evidence('NTP before {{"enabled":true,"servers":["ntp.example.invalid"]}}')
    evidence('NTP after {{"enabled":true,"servers":["ntp.example.invalid"]}}')
    if pathlib.Path({str(tmp_path / 'fail')!r}).exists():
        sys.exit(7)
""")

    env.update(
        PATH=f"{bins}{os.pathsep}{env['PATH']}",
        TMPDIR=str(runtime.resolve()),
        SIXTYOPS_BENCH_AP_ACCESS_FILE=str(access.resolve()),
        SIXTYOPS_BENCH_PYTHON=sys.executable,
        SIXTYOPS_BENCH_SUMMARY_DIR=str(summary),
        SIXTYOPS_TEST_PASS="ambient-private-value",
    )
    return [str(WRAPPER), head, "--mode", "rust-scheduled-ntp"], env, repo, access


@pytest.mark.parametrize("scenario", [
    "dry-run", "live", "failure", "missing", "env-fallback", "access-wins",
    "missing-secret-env", "sha-mismatch",
])
def test_scheduled_ntp_wrapper(bench, tmp_path, scenario):
    command, env, repo, access = bench
    if scenario == "dry-run":
        command.append("--dry-run")
    if scenario == "failure":
        (tmp_path / "fail").touch()
    if scenario in ("missing", "missing-secret-env"):
        access.write_text("")
    if scenario in ("env-fallback", "access-wins", "missing-secret-env"):
        env.update(
            SIXTYOPS_BENCH_AP_MODEL="TNA-301" if scenario == "env-fallback" else "wrong-model",
            SIXTYOPS_BENCH_AP_FIRMWARE="1.2.3" if scenario == "env-fallback" else "wrong-firmware",
            SIXTYOPS_BENCH_NTP_SERVER=(
                "ntp.example.invalid" if scenario == "env-fallback" else "wrong-server"
            ),
        )
    if scenario == "env-fallback":
        access.write_text(
            'AP IP: 192.0.2.21\nAP certificate SHA256: ' + 'ab' * 32 + '\n'
            'AP serial: fixture-serial\nShared device username: fake-user\n'
            'Shared device password: fake-"password\\value\n'
            'AP owner reservation: 192.0.2.21 fixture-serial fixture-run\n'
        )
    if scenario == "sha-mismatch":
        command[1] = "0" * 40
    result = subprocess.run(command, cwd=repo, env=env, capture_output=True, text=True, timeout=30)
    output = result.stdout + result.stderr
    assert not list((tmp_path / "runtime").iterdir())
    if scenario == "sha-mismatch":
        assert result.returncode == 2
        assert "HEAD is" in output
        assert not (tmp_path / "built").exists()
        return

    assert (tmp_path / "built").is_file()
    summary, = (tmp_path / "summary").glob("*.summary.txt")
    log, = (tmp_path / "summary").glob("*.log")
    for text in (output, summary.read_text(), log.read_text()):
        for private in ("192.0.2.21", "fixture-serial", "fake-user", "password", "fixture-run",
                        str(access)):
            assert private not in text
    if scenario in ("missing", "missing-secret-env"):
        assert result.returncode == 2, output
        assert "Missing access key AP IP" in output
    elif scenario == "dry-run":
        assert result.returncode == 0, output
        assert "input_validation: PASS" in summary.read_text()
        assert "overall:" not in summary.read_text()
        assert "Job 1" not in output
    else:
        assert result.returncode == (7 if scenario == "failure" else 0), output
        for evidence in (f"SHA {command[1]}", "Target TNA-301 firmware 1.2.3", "Job 1",
                         "held (required config gate evidence source unavailable)",
                         "State held", "Outbound config write requests 0",
                         "NTP before", "NTP after"):
            assert evidence in summary.read_text()


@pytest.mark.parametrize("bench", ["held"], indirect=True)
def test_scheduled_ntp_preserves_evidence_when_reservation_matches_label(bench, tmp_path):
    command, env, repo, _ = bench
    result = subprocess.run(command, cwd=repo, env=env, capture_output=True, text=True, timeout=30)

    assert result.returncode == 0, result.stdout + result.stderr
    summary, = (tmp_path / "summary").glob("*.summary.txt")
    assert "ap_pending -> held (required config gate evidence source unavailable)" in summary.read_text()
    assert "State held" in summary.read_text()
    assert "Reservation [REDACTED]" in result.stdout
    assert "Reservation held" not in result.stdout


@pytest.mark.parametrize("label", [
    "SHA ", "Target ", "Job ", "ap_pending -> held ", "State ",
    "Outbound config write requests ", "NTP before ", "NTP after ",
])
def test_scheduled_ntp_fails_without_required_live_evidence(bench, tmp_path, label):
    command, env, repo, _ = bench
    (tmp_path / "missing-evidence").write_text(label)

    result = subprocess.run(command, cwd=repo, env=env, capture_output=True, text=True, timeout=30)

    assert result.returncode == 2, result.stdout + result.stderr
    assert "missing scheduled NTP evidence" in result.stdout
    summary, = (tmp_path / "summary").glob("*.summary.txt")
    assert "overall: FAIL" in summary.read_text()


def test_scheduled_ntp_removes_input_on_interrupt(bench, tmp_path):
    command, env, repo, _ = bench
    (tmp_path / "pause").touch()
    process = subprocess.Popen(
        command, cwd=repo, env=env, start_new_session=True,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        deadline = time.monotonic() + 10
        running = tmp_path / "running"
        while not running.exists() and process.poll() is None and time.monotonic() < deadline:
            time.sleep(0.02)
        assert running.exists(), "the stub example did not reach the live phase"
        assert list((tmp_path / "runtime").rglob("input.json"))
        os.killpg(process.pid, signal.SIGINT)
        process.communicate(timeout=10)
        assert process.returncode == 130
        assert not list((tmp_path / "runtime").iterdir())
    finally:
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
