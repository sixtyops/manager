"""Offline checks for the Rust peer poll wrapper mode."""

import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

import pytest

from tests.test_bench_wrapper import REPO, WRAPPER, _make_bench_repo


def test_shared_target_link_copy_precedes_competing_build(tmp_path):
    cargo = shutil.which("cargo") or next(
        (str(path) for path in Path.home().glob(".rustup/toolchains/*/bin/cargo") if path.is_file()),
        None,
    )
    if not cargo:
        pytest.skip("cargo is unavailable")
    host_linker = shutil.which("cc")
    if not host_linker:
        pytest.skip("host linker is unavailable")

    target = tmp_path / "target"
    checkouts = []
    for marker in ("first", "second"):
        checkout = tmp_path / marker
        (checkout / "src").mkdir(parents=True)
        (checkout / "Cargo.toml").write_text(
            '[package]\nname = "marker-bin"\nversion = "0.1.0"\nedition = "2021"\n'
        )
        (checkout / "src/main.rs").write_text(
            f'fn main() {{ println!("{marker}"); }}\n'
        )
        checkouts.append(checkout)

    run_dir = tmp_path / "private"
    run_dir.mkdir(mode=0o700)
    ready = tmp_path / "link-paused"
    release = tmp_path / "release-link"
    private_binary = run_dir / "marker-bin"
    linker = run_dir / "linker"
    linker.write_text(
        "#!/usr/bin/env python3\n"
        "import os, shutil, subprocess, sys, time\n"
        f"subprocess.run([{host_linker!r}, *sys.argv[1:]], check=True)\n"
        "args = sys.argv[1:]\n"
        "output = args[args.index('-o') + 1]\n"
        f"open({str(ready)!r}, 'w').close()\n"
        f"while not os.path.exists({str(release)!r}): time.sleep(0.01)\n"
        f"shutil.copy2(output, {str(private_binary)!r})\n"
        f"os.chmod({str(private_binary)!r}, 0o700)\n"
    )
    linker.chmod(0o700)
    env = {**os.environ, "CARGO_TARGET_DIR": str(target)}
    first = subprocess.Popen(
        [cargo, "rustc", "--offline", "--bin", "marker-bin", "--", "-C", f"linker={linker}"],
        cwd=checkouts[0], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        deadline = time.monotonic() + 30
        while not ready.exists() and first.poll() is None and time.monotonic() < deadline:
            time.sleep(0.02)
        assert ready.exists(), "first build did not reach the paused linker"
        second = subprocess.Popen(
            [cargo, "rustc", "--offline", "--bin", "marker-bin"],
            cwd=checkouts[1], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        time.sleep(0.5)
        assert second.poll() is None, "competing build did not wait for the shared target lock"
        release.touch()
        first_out, first_err = first.communicate(timeout=30)
        second_out, second_err = second.communicate(timeout=30)
        assert first.returncode == 0, first_out + first_err
        assert second.returncode == 0, second_out + second_err
        result = subprocess.run([str(private_binary)], capture_output=True, text=True, check=True)
        assert result.stdout.strip() == "first"
    finally:
        release.touch()
        if first.poll() is None:
            first.kill()
            first.wait()
        if "second" in locals() and second.poll() is None:
            second.kill()
            second.wait()


def test_rust_peer_poll_refuses_head_without_feature_entrypoint(tmp_path):
    base_env, repo, head = _make_bench_repo(tmp_path, live_wrapper=True)
    wrapper = repo / "scripts/bench/run-readonly-bench.sh"
    wrapper.chmod(0o755)
    subprocess.run(["git", "add", "scripts/bench/run-readonly-bench.sh"], cwd=repo, env=base_env, check=True)
    subprocess.run(
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.com",
         "-c", "commit.gpgsign=false", "commit", "--amend", "-q", "--no-edit"],
        cwd=repo, env=base_env, check=True,
    )
    head = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=repo, env=base_env,
        capture_output=True, text=True, check=True,
    ).stdout.strip()
    subprocess.run(["git", "update-ref", "refs/remotes/origin/main", head], cwd=repo, env=base_env, check=True)
    manager = tmp_path / "manager-access.txt"
    manager.write_text("Manager URL: https://sixtyops-dev.infra.treehouse.mn\n")
    manager.chmod(0o600)
    ap = tmp_path / "ap-access.txt"
    ap.write_text(
        "AP IP: 192.0.2.21\nAP serial: bench-ap-serial\nAP certificate SHA256: " + "a" * 64 + "\n"
        "Shared device username: bench-device-user\nShared device password: fake-device-password\n"
    )
    ap.chmod(0o600)

    result = subprocess.run(
        [str(wrapper), head, "--mode", "rust-peer-poll", "--dry-run"],
        cwd=repo,
        env={
            **base_env,
            "PATH": "/usr/bin:/bin:/opt/homebrew/bin",
            "SIXTYOPS_BENCH_MANAGER_ACCESS_FILE": str(manager),
            "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(ap),
            "SIXTYOPS_BENCH_PYTHON": sys.executable,
            "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "summary"),
        },
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 2
    assert "checked-out head lacks the feature-gated bench subcommand" in result.stdout + result.stderr
    assert "fake-device-password" not in result.stdout + result.stderr


def test_rust_peer_poll_dry_run_uses_fake_binary_and_access_files(tmp_path):
    base_env, repo, head = _make_bench_repo(tmp_path)
    subprocess.run(["git", "update-ref", "refs/remotes/origin/main", head], cwd=repo, env=base_env, check=True)
    for relative in (
        "scripts/bench/run-readonly-bench.sh",
        "scripts/bench/redact.py",
        "rust/Cargo.toml",
        "rust/src/main.rs",
    ):
        target = repo / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes((REPO / relative).read_bytes())
    cargo_toml = repo / "rust/Cargo.toml"
    cargo_toml.write_text(cargo_toml.read_text() + "\n[features]\nbench = []\n")
    main_rs = repo / "rust/src/main.rs"
    main_rs.write_text(main_rs.read_text() + "\n// __rust-peer-poll feature-gated fixture entrypoint\n")
    (repo / "scripts/bench/run-readonly-bench.sh").chmod(0o755)
    subprocess.run(["git", "add", "scripts", "rust"], cwd=repo, env=base_env, check=True)
    subprocess.run(
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.com",
         "-c", "commit.gpgsign=false", "commit", "-q", "-m", "fixture"],
        cwd=repo, env=base_env, check=True,
    )
    head = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=repo, env=base_env,
        capture_output=True, text=True, check=True,
    ).stdout.strip()

    manager = tmp_path / "manager-access.txt"
    manager.write_text("Manager URL: https://sixtyops-dev.infra.treehouse.mn\nManager password: fake-manager-password\n")
    manager.chmod(0o600)
    ap = tmp_path / "ap-access.txt"
    ap.write_text(
        "AP IP: 192.0.2.21\nAP serial: bench-ap-serial\nAP certificate SHA256: " + "a" * 64 + "\n"
        "Shared device username: bench-device-user\nShared device password: fake-device-password\n"
        "303X SM IP: 192.0.2.22\n303X SM serial: bench-cpe-serial\n"
        "303X SM MAC: 02:00:00:00:00:22\n303X SM certificate SHA256: " + "b" * 64 + "\n"
    )
    ap.chmod(0o600)

    bins = tmp_path / "bin"
    bins.mkdir()
    rustc = bins / "rustc"
    rustc.write_text(
        "#!/bin/sh\n"
        "if [ \"$1\" = --version ]; then echo 'rustc 1.100.1 (fixture)'; "
        "else printf 'host: aarch64-apple-darwin\\n'; fi\n"
    )
    rustc.chmod(0o700)
    cc = bins / "cc"
    cc.write_text(
        "#!/bin/sh\n"
        "while [ $# -gt 0 ]; do if [ \"$1\" = -o ]; then shift; output=$1; break; fi; shift; done\n"
        "cat > \"$output\" <<'RUNNER'\n"
        "#!/bin/sh\n"
        "case \"$0\" in */sixtyops-rust-bench-*/sixtyops-manager) ;; *) exit 13 ;; esac\n"
        "[ -n \"$SIXTYOPS_BENCH_MANAGER_ACCESS_FILE\" ] || exit 3\n"
        "[ -n \"$SIXTYOPS_BENCH_AP_ACCESS_FILE\" ] || exit 3\n"
        "[ \"$1\" = __rust-peer-poll ] && [ \"$2\" = --dry-run ] || exit 4\n"
        "echo 'reserved-target-executable-ran'\n"
        "echo 'rust-peer-poll: PASS: dry-run; no device contact'\n"
        "RUNNER\nchmod 700 \"$output\"\n"
    )
    cc.chmod(0o700)
    cargo = bins / "cargo"
    cargo.write_text(
        "#!/bin/sh\n"
        "[ -z \"${SIXTYOPS_BENCH_MANAGER_ACCESS_FILE:-}\" ] || exit 10\n"
        "[ -z \"${SIXTYOPS_BENCH_AP_ACCESS_FILE:-}\" ] || exit 11\n"
        "[ -z \"${SIXTYOPS_TEST_PASS:-}\" ] || exit 12\n"
        "[ -z \"${SIXTYOPS_BENCH_REDACT_1:-}\" ] || exit 14\n"
        "linker=\n"
        "while [ $# -gt 0 ]; do case $1 in linker=*) linker=${1#linker=} ;; esac; shift; done\n"
        "[ -n \"$linker\" ] || exit 16\n"
        "mkdir -p \"$CARGO_TARGET_DIR/debug\"\n"
        "\"$linker\" -o \"$CARGO_TARGET_DIR/debug/sixtyops-manager\"\n"
        "printf '#!/bin/sh\\necho shared-target-executable-ran >&2\\nexit 15\\n' > \"$CARGO_TARGET_DIR/debug/sixtyops-manager\"\n"
        "chmod 700 \"$CARGO_TARGET_DIR/debug/sixtyops-manager\"\n"
    )
    cargo.chmod(0o700)

    result = subprocess.run(
        [str(repo / "scripts/bench/run-readonly-bench.sh"), head,
         "--mode", "rust-peer-poll", "--dry-run"],
        cwd=repo,
        env={
            **base_env,
            "PATH": f"{bins}:/usr/bin:/bin:/opt/homebrew/bin:/opt/homebrew/opt/rustup/bin",
            "SIXTYOPS_BENCH_MANAGER_ACCESS_FILE": str(manager),
            "SIXTYOPS_BENCH_AP_ACCESS_FILE": str(ap),
            "SIXTYOPS_BENCH_PYTHON": sys.executable,
            "SIXTYOPS_TEST_PASS": "ambient-private-value",
            "SIXTYOPS_BENCH_REDACT_1": "ambient-redaction-value",
            "SIXTYOPS_BENCH_SUMMARY_DIR": str(tmp_path / "summary"),
        },
        capture_output=True,
        text=True,
        timeout=60,
    )

    output = result.stdout + result.stderr
    assert result.returncode == 0, output
    assert "reserved-target-executable-ran" in output
    assert "shared-target-executable-ran" not in output
    assert "rust-peer-poll: PASS: dry-run; no device contact" in output
    assert "fake-manager-password" not in output
    assert "fake-device-password" not in output
    assert "bench-device-user" not in output
    summaries = list((tmp_path / "summary").glob("*.summary.txt"))
    assert len(summaries) == 1
    summary = summaries[0].read_text()
    assert "input_validation: PASS" in summary
    assert "overall: PASS" not in summary
    assert "== lane result:" not in summary
    assert "rust-peer-poll:" not in summary


def test_rust_peer_poll_dry_run_refuses_protected_path_change(tmp_path):
    base_env, repo, head = _make_bench_repo(tmp_path)
    subprocess.run(["git", "update-ref", "refs/remotes/origin/main", head], cwd=repo, env=base_env, check=True)
    protected = repo / "tests/integration/test_fixture.py"
    protected.parent.mkdir(parents=True)
    protected.write_text("protected change\n")
    subprocess.run(["git", "add", "tests/integration/test_fixture.py"], cwd=repo, env=base_env, check=True)
    subprocess.run(
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.com",
         "-c", "commit.gpgsign=false", "commit", "-q", "-m", "fixture"],
        cwd=repo, env=base_env, check=True,
    )
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, env=base_env,
                          capture_output=True, text=True, check=True).stdout.strip()
    result = subprocess.run(
        [str(WRAPPER), head, "--mode", "rust-peer-poll", "--dry-run"],
        cwd=repo, env=base_env, capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 2
    assert "commit changes test infrastructure" in result.stderr
