"""Offline checks for the Rust peer poll wrapper mode."""

import subprocess
import sys
from pathlib import Path

from tests.test_bench_wrapper import REPO, WRAPPER, _make_bench_repo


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
    cargo = bins / "cargo"
    cargo.write_text(
        "#!/bin/sh\n"
        "[ -z \"${SIXTYOPS_BENCH_MANAGER_ACCESS_FILE:-}\" ] || exit 10\n"
        "[ -z \"${SIXTYOPS_BENCH_AP_ACCESS_FILE:-}\" ] || exit 11\n"
        "[ -z \"${SIXTYOPS_TEST_PASS:-}\" ] || exit 12\n"
        "[ -z \"${SIXTYOPS_BENCH_REDACT_1:-}\" ] || exit 14\n"
        "mkdir -p \"$CARGO_TARGET_DIR/debug\"\n"
        "shared_target=\"$HOME/.cache/manager/cargo-target/1.100.1-aarch64-apple-darwin/debug\"\n"
        "mkdir -p \"$shared_target\"\n"
        "printf '#!/bin/sh\\necho shared-target-executable-ran >&2\\nexit 15\\n' > \"$shared_target/sixtyops-manager\"\n"
        "cat > \"$CARGO_TARGET_DIR/debug/sixtyops-manager\" <<'RUNNER'\n"
        "#!/bin/sh\n"
        "case \"$0\" in */sixtyops-rust-bench-*/sixtyops-manager) ;; *) exit 13 ;; esac\n"
        "[ -n \"$SIXTYOPS_BENCH_MANAGER_ACCESS_FILE\" ] || exit 3\n"
        "[ -n \"$SIXTYOPS_BENCH_AP_ACCESS_FILE\" ] || exit 3\n"
        "[ \"$1\" = __rust-peer-poll ] && [ \"$2\" = --dry-run ] || exit 4\n"
        "echo 'reserved-target-executable-ran'\n"
        "echo 'rust-peer-poll: PASS: dry-run; no device contact'\n"
        "RUNNER\nchmod 700 \"$CARGO_TARGET_DIR/debug/sixtyops-manager\"\n"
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
